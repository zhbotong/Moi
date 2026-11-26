//! 对冲守护（2.8、C.6）：独立于策略的安全闭环。Trader 提供本 Bot 真实成交推算的持仓，
//! 账户快照仅用于核对归属；净敞口持续超过 `T_grace` 且没有未决订单时介入。

use moi_core::trade::{LaneId, Side};
use moi_core::{Qty, Venue};
use std::collections::{HashMap, HashSet};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// 补腿：在“落后”的那一所补上缺失的对冲
    Complete,
    /// 回滚：把多出来的那一腿平掉
    Rollback,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GuardParams {
    pub dust_usd: f64,
    pub complete_attempts: u32,
    pub complete_window_ms: i64,
    pub rollback_attempts: u32,
    pub rollback_window_ms: i64,
    pub slip_start_bp: f64,
    pub slip_step_bp: f64,
    pub slip_cap_bp: f64,
    /// 两次守护下单之间的最小间隔：实盘里持仓流有延迟，给它时间追上上一笔守护成交，避免重复对冲（模拟里为 0）
    pub min_attempt_gap_ms: i64,
}
impl Default for GuardParams {
    fn default() -> Self {
        Self { dust_usd: 5.0, complete_attempts: 4, complete_window_ms: 3000, rollback_attempts: 2, rollback_window_ms: 6000, slip_start_bp: 15.0, slip_step_bp: 10.0, slip_cap_bp: 55.0, min_attempt_gap_ms: 0 }
    }
}

pub trait GuardView {
    /// 需要检查的 (lane, 品种)
    fn watch(&self) -> Vec<(LaneId, u16)>;
    fn pos(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty;
    /// 由未平 lot 推算的“应有持仓”（没有 lot 则为 0）。偏离它的那一所是先动的“领先腿”，另一所才是该补的“落后腿”——
    /// 开仓时领先腿多出一份持仓，平仓时领先腿少了一份持仓，两种情况补腿的方向正好相反，只看持仓大小会选错。
    fn expected_pos(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty;
    /// 已确认成交中多出来的那一腿；没有则 None
    fn lead_venue(&self, lane: LaneId, pair: u16) -> Option<Venue>;
    fn mid_px(&self, pair: u16) -> Option<f64>;
    fn step(&self, pair: u16) -> Qty;
    /// 已确认归属本 Bot 的成交必须逐笔消除，不能按美元 dust 直接销账。
    fn confirmed_exposure(&self) -> bool { false }
    /// 回滚使用原交易所的数量精度，可能比跨所对冲步长更细。
    fn venue_step(&self, pair: u16, _venue: Venue) -> Qty { self.step(pair) }
    /// 有在途订单（包括未知状态但仍未过期的）覆盖
    fn covered(&self, lane: LaneId, pair: u16, now_ms: i64) -> bool;
    fn guard_inflight(&self, lane: LaneId, pair: u16) -> bool;
    /// 该所现在能否交易（例如 Hyperliquid 被 LULD 卡住时为 false）
    fn tradable(&self, venue: Venue, pair: u16) -> bool;
    /// 该所能否实际接受这笔数量和方向的守护单（例如 HL 对非全平仓单要求名义额 ≥ $10）
    fn can_order(&self, _lane: LaneId, venue: Venue, pair: u16, _side: Side, _qty: Qty) -> bool {
        self.tradable(venue, pair)
    }
    /// 在某所交易 `qty` 相对中间价的预期滑点（bp）；盘口不足为 None
    fn cost_bp(&self, venue: Venue, pair: u16, buy: bool, qty: Qty) -> Option<f64>;
    /// 该所一次往返的大致耗时（毫秒）：回滚走慢腿时这段时间内的价格漂移也是成本
    fn latency_ms(&self, venue: Venue) -> i64;
    fn sigma_1s(&self, pair: u16) -> f64;
    fn t_grace_ms(&self, lane: LaneId) -> i64;
}

#[derive(Clone, Debug, PartialEq)]
pub enum GuardAction {
    Order { lane: LaneId, pair: u16, venue: Venue, side: Side, qty: Qty, slip_bp: f64, reduce_only: bool, plan: Plan, attempt: u8 },
    /// 重试用尽或两所都不可交易：冻结该品种，发 P0 告警，等待人工
    Freeze { lane: LaneId, pair: u16, net: Qty, reason: String },
    /// 敞口已回到容忍度以内
    Resolved { lane: LaneId, pair: u16 },
}

#[derive(Clone, Debug)]
struct Episode {
    t0: i64,
    attempts: u32,
    last_attempt_ms: i64,
}

pub struct Guard {
    pub params: GuardParams,
    episodes: HashMap<(LaneId, u16), Episode>,
    frozen: HashSet<(LaneId, u16)>,
    pub interventions: u64,
}

impl Guard {
    pub fn new(params: GuardParams) -> Self {
        Self { params, episodes: HashMap::new(), frozen: HashSet::new(), interventions: 0 }
    }
    pub fn is_frozen(&self, lane: LaneId, pair: u16) -> bool {
        self.frozen.contains(&(lane, pair))
    }
    pub fn frozen(&self) -> Vec<(LaneId, u16)> {
        let mut v: Vec<_> = self.frozen.iter().copied().collect();
        v.sort();
        v
    }
    /// 外部发现无法解释的持仓不一致时，直接冻结（不再自动交易该 lane 品种）
    pub fn force_freeze(&mut self, lane: LaneId, pair: u16) {
        self.frozen.insert((lane, pair));
        self.episodes.remove(&(lane, pair));
    }
    pub fn unfreeze(&mut self, lane: LaneId, pair: u16) {
        self.frozen.remove(&(lane, pair));
        self.episodes.remove(&(lane, pair));
    }
    /// 任何品种上有没有正在处理的敞口或冻结（运行时据此决定能不能自动恢复交易）
    pub fn has_exposure(&self) -> bool {
        !self.episodes.is_empty() || !self.frozen.is_empty()
    }
    /// 是否有正在处理的敞口（用来禁止同品种新开仓）
    pub fn exposed(&self, lane: LaneId, pair: u16) -> bool {
        self.episodes.contains_key(&(lane, pair)) || self.frozen.contains(&(lane, pair))
    }

    pub fn tick(&mut self, now_ms: i64, v: &dyn GuardView) -> Vec<GuardAction> {
        let mut out = Vec::new();
        let watch = v.watch();
        // 意图结算后不再由守护接管，清掉旧 episode，避免永远阻止后续交易。
        // 冻结须由人工解除，不能因 watch 缩小而被清除。
        self.episodes.retain(|key, _| {
            if watch.contains(key) { return true; }
            if !self.frozen.contains(key) { out.push(GuardAction::Resolved { lane: key.0, pair: key.1 }); }
            false
        });
        for (lane, pair) in watch {
            let key = (lane, pair);
            let (pa, pb) = (v.pos(lane, Venue::Hyperliquid, pair), v.pos(lane, Venue::Lighter, pair));
            let n = pa.0 + pb.0;
            let step = v.step(pair).0.max(1);
            let px = v.mid_px(pair).unwrap_or(0.0);
            let abs_n = n.abs();
            let usd = abs_n as f64 / moi_core::SCALE as f64 * px;
            if if v.confirmed_exposure() { abs_n <= 1 } else { abs_n < step || usd <= self.params.dust_usd } {
                if self.episodes.remove(&key).is_some() {
                    out.push(GuardAction::Resolved { lane, pair });
                }
                continue;
            }
            if self.frozen.contains(&key) {
                continue;
            }
            if v.covered(lane, pair, now_ms) {
                // 有在途订单覆盖：暂不介入，但保留 episode 起点以便累计（避免被覆盖时反复归零）
                continue;
            }
            if v.guard_inflight(lane, pair) {
                continue;
            }
            let (t0, attempts0, last_att) = {
                let ep = self.episodes.entry(key).or_insert(Episode { t0: now_ms, attempts: 0, last_attempt_ms: i64::MIN / 2 });
                (ep.t0, ep.attempts, ep.last_attempt_ms)
            };
            if attempts0 > 0 && now_ms - last_att < self.params.min_attempt_gap_ms {
                continue;
            }
            if attempts0 == 0 && now_ms - t0 < v.t_grace_ms(lane) {
                continue;
            }
            // 选方案：偏离“应有持仓”较小的一所是落后腿，在它上面补；回滚则动领先腿
            let lag = match v.lead_venue(lane, pair) {
                Some(Venue::Hyperliquid) => Venue::Lighter,
                Some(Venue::Lighter) => Venue::Hyperliquid,
                None => {
                    let dev_a = (pa.0 - v.expected_pos(lane, Venue::Hyperliquid, pair).0).abs();
                    let dev_b = (pb.0 - v.expected_pos(lane, Venue::Lighter, pair).0).abs();
                    if dev_a < dev_b { Venue::Hyperliquid } else { Venue::Lighter }
                }
            };
            let lead = if lag == Venue::Hyperliquid { Venue::Lighter } else { Venue::Hyperliquid };
            let complete_qty = Qty((abs_n / step) * step);
            let rollback_step = v.venue_step(pair, lead).0.max(1);
            let rollback_qty = Qty((abs_n / rollback_step) * rollback_step);
            let side = if n > 0 { Side::Sell } else { Side::Buy };
            let (ok_c, ok_r) = (
                complete_qty.0 > 0 && v.can_order(lane, lag, pair, side, complete_qty),
                rollback_qty.0 > 0 && v.can_order(lane, lead, pair, side, rollback_qty),
            );
            let plan = match (ok_c, ok_r) {
                (false, false) => {
                    self.frozen.insert(key);
                    out.push(GuardAction::Freeze { lane, pair, net: Qty(n), reason: "敞口低于交易所最小下单额/精度，或两所都不可交易；保留成交等待处理".into() });
                    continue;
                }
                (true, false) => Plan::Complete,
                (false, true) => Plan::Rollback,
                (true, true) => {
                    let c = v.cost_bp(lag, pair, side == Side::Buy, complete_qty).unwrap_or(f64::MAX);
                    // 回滚成本 = 慢腿滑点 + 往返期间的价格漂移 σ·√(t)
                    let r = v.cost_bp(lead, pair, side == Side::Buy, rollback_qty).map(|s| s + v.sigma_1s(pair) * (v.latency_ms(lead) as f64 / 1000.0).sqrt()).unwrap_or(f64::MAX);
                    if c <= r { Plan::Complete } else { Plan::Rollback }
                }
            };
            let qty = match plan { Plan::Complete => complete_qty, Plan::Rollback => rollback_qty };
            let (max_att, window) = match plan {
                Plan::Complete => (self.params.complete_attempts, self.params.complete_window_ms),
                Plan::Rollback => (self.params.rollback_attempts, self.params.rollback_window_ms),
            };
            let attempt = attempts0 + 1;
            if attempt > max_att || now_ms - t0 > window {
                self.frozen.insert(key);
                self.episodes.remove(&key);
                out.push(GuardAction::Freeze { lane, pair, net: Qty(n), reason: format!("重试用尽（{:?}，第 {} 次，已 {}ms）", plan, attempt, now_ms - t0) });
                continue;
            }
            if let Some(ep) = self.episodes.get_mut(&key) {
                ep.attempts = attempt;
                ep.last_attempt_ms = now_ms;
            }
            self.interventions += 1;
            let venue = if plan == Plan::Complete { lag } else { lead };
            let pos_v = v.pos(lane, venue, pair).0;
            // 只要这一单是在减少该所已有的同向持仓，就标 reduce-only：不会把持仓翻到另一边
            let reduce_only = pos_v.signum() == n.signum() && pos_v.abs() >= qty.0;
            let slip = (self.params.slip_start_bp + self.params.slip_step_bp * (attempt - 1) as f64).min(self.params.slip_cap_bp);
            out.push(GuardAction::Order { lane, pair, venue, side, qty, slip_bp: slip, reduce_only, plan, attempt: attempt as u8 });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct V {
        watched: bool,
        pa: i64,
        pb: i64,
        covered: bool,
        inflight: bool,
        tradable_a: bool,
        tradable_b: bool,
        cost_a: f64,
        cost_b: f64,
        grace: i64,
        calls: RefCell<u32>,
    }
    impl V {
        fn new(pa: f64, pb: f64) -> Self {
            Self { watched: true, pa: Qty::from_f64(pa).0, pb: Qty::from_f64(pb).0, covered: false, inflight: false, tradable_a: true, tradable_b: true, cost_a: 5.0, cost_b: 3.0, grace: 800, calls: RefCell::new(0) }
        }
    }
    impl GuardView for V {
        fn watch(&self) -> Vec<(LaneId, u16)> {
            if self.watched { vec![(LaneId(0), 0)] } else { vec![] }
        }
        fn pos(&self, _: LaneId, venue: Venue, _: u16) -> Qty {
            Qty(if venue == Venue::Hyperliquid { self.pa } else { self.pb })
        }
        fn expected_pos(&self, _: LaneId, _: Venue, _: u16) -> Qty {
            Qty(0)
        }
        fn lead_venue(&self, _: LaneId, _: u16) -> Option<Venue> {
            None
        }
        fn mid_px(&self, _: u16) -> Option<f64> {
            Some(100.0)
        }
        fn step(&self, _: u16) -> Qty {
            Qty::from_f64(0.001)
        }
        fn covered(&self, _: LaneId, _: u16, _: i64) -> bool {
            *self.calls.borrow_mut() += 1;
            self.covered
        }
        fn guard_inflight(&self, _: LaneId, _: u16) -> bool {
            self.inflight
        }
        fn tradable(&self, venue: Venue, _: u16) -> bool {
            if venue == Venue::Hyperliquid { self.tradable_a } else { self.tradable_b }
        }
        fn cost_bp(&self, venue: Venue, _: u16, _: bool, _: Qty) -> Option<f64> {
            Some(if venue == Venue::Hyperliquid { self.cost_a } else { self.cost_b })
        }
        fn latency_ms(&self, venue: Venue) -> i64 {
            if venue == Venue::Hyperliquid { 900 } else { 400 }
        }
        fn sigma_1s(&self, _: u16) -> f64 {
            1.0
        }
        fn t_grace_ms(&self, _: LaneId) -> i64 {
            self.grace
        }
    }

    #[test]
    fn removing_a_settled_intent_clears_its_episode_but_never_a_freeze() {
        let mut g = Guard::new(GuardParams::default());
        let mut v = V::new(-2.0, 0.0);
        g.tick(0, &v);
        assert!(g.exposed(LaneId(0), 0));
        v.watched = false;
        assert!(matches!(&g.tick(900, &v)[..], [GuardAction::Resolved { .. }]));
        assert!(!g.has_exposure());
        g.force_freeze(LaneId(0), 0);
        g.tick(1000, &v);
        assert!(g.is_frozen(LaneId(0), 0));
    }

    #[test]
    fn dust_and_balanced_do_nothing() {
        let mut g = Guard::new(GuardParams::default());
        assert!(g.tick(0, &V::new(-2.0, 2.0)).is_empty());
        // 0.01 × 100 = $1 的灰尘
        assert!(g.tick(0, &V::new(-0.01, 0.0)).is_empty());
    }

    #[test]
    fn waits_for_grace_then_completes_on_fast_leg() {
        let mut g = Guard::new(GuardParams::default());
        // Hyperliquid 空 2（第一腿已成交），Lighter 还没对冲：落后的是 Lighter
        let v = V::new(-2.0, 0.0);
        assert!(g.tick(1_000, &v).is_empty()); // 首次看到敞口，开始计时
        assert!(g.tick(1_500, &v).is_empty()); // 未到 800ms
        let a = g.tick(1_900, &v);
        match &a[..] {
            [GuardAction::Order { venue, side, qty, plan, attempt, slip_bp, reduce_only, .. }] => {
                assert_eq!(*venue, Venue::Lighter);
                assert_eq!(*side, Side::Buy);
                assert_eq!(*qty, Qty::from_f64(2.0));
                assert_eq!(*plan, Plan::Complete);
                assert_eq!(*attempt, 1);
                assert_eq!(*slip_bp, 15.0);
                assert!(!reduce_only);
            }
            x => panic!("{x:?}"),
        }
        assert_eq!(g.interventions, 1);
    }

    #[test]
    fn covered_or_inflight_blocks_intervention() {
        let mut g = Guard::new(GuardParams::default());
        let mut v = V::new(-2.0, 0.0);
        v.covered = true;
        assert!(g.tick(5_000, &v).is_empty());
        v.covered = false;
        v.inflight = true;
        assert!(g.tick(6_000, &v).is_empty());
    }

    #[test]
    fn retries_widen_slippage_then_freeze() {
        let mut g = Guard::new(GuardParams::default());
        let v = V::new(-2.0, 0.0);
        g.tick(0, &v);
        let mut slips = vec![];
        for i in 0..4 {
            let a = g.tick(900 + i * 300, &v);
            if let [GuardAction::Order { slip_bp, attempt, .. }] = &a[..] {
                assert_eq!(*attempt as i64, i + 1);
                slips.push(*slip_bp);
            } else {
                panic!("{a:?}");
            }
        }
        assert_eq!(slips, vec![15.0, 25.0, 35.0, 45.0]);
        // 第 5 次：重试用尽 → 冻结
        let a = g.tick(2_200, &v);
        assert!(matches!(&a[..], [GuardAction::Freeze { .. }]), "{a:?}");
        assert!(g.is_frozen(LaneId(0), 0));
        // 冻结后不再动作，直到人工解除
        assert!(g.tick(9_999, &v).is_empty());
        g.unfreeze(LaneId(0), 0);
        assert!(!g.is_frozen(LaneId(0), 0));
    }

    #[test]
    fn min_attempt_gap_lets_the_position_stream_catch_up() {
        let mut g = Guard::new(GuardParams { min_attempt_gap_ms: 1_200, complete_window_ms: 10_000, ..GuardParams::default() });
        let v = V::new(-2.0, 0.0);
        g.tick(0, &v);
        assert!(matches!(&g.tick(900, &v)[..], [GuardAction::Order { attempt: 1, .. }]));
        // 持仓流还没更新（仍有敞口），但间隔不够：不重复下单
        assert!(g.tick(1_500, &v).is_empty());
        assert!(g.tick(2_000, &v).is_empty());
        assert!(matches!(&g.tick(2_200, &v)[..], [GuardAction::Order { attempt: 2, .. }]));
    }

    #[test]
    fn window_expiry_freezes_even_with_attempts_left() {
        let mut g = Guard::new(GuardParams::default());
        let v = V::new(-2.0, 0.0);
        g.tick(0, &v);
        assert!(matches!(&g.tick(900, &v)[..], [GuardAction::Order { .. }]));
        // 3 秒窗口已过
        assert!(matches!(&g.tick(3_500, &v)[..], [GuardAction::Freeze { .. }]));
    }

    #[test]
    fn rollback_when_cheaper_or_when_fast_leg_blocked() {
        // Hyperliquid 被 LULD 卡住 → 补腿只能走 Lighter（Complete 本就在 Lighter），这里反过来：Lighter 不可交易
        let mut g = Guard::new(GuardParams::default());
        let mut v = V::new(-2.0, 0.0);
        v.tradable_b = false; // 落后的 Lighter 不可交易 → 只能回滚 Hyperliquid 的空头
        g.tick(0, &v);
        let a = g.tick(900, &v);
        match &a[..] {
            [GuardAction::Order { venue, side, plan, reduce_only, .. }] => {
                assert_eq!(*venue, Venue::Hyperliquid);
                assert_eq!(*side, Side::Buy); // 买回空头
                assert_eq!(*plan, Plan::Rollback);
                assert!(*reduce_only);
            }
            x => panic!("{x:?}"),
        }
        // 两所都不可交易 → 冻结
        let mut g = Guard::new(GuardParams::default());
        let mut v = V::new(-2.0, 0.0);
        v.tradable_a = false;
        v.tradable_b = false;
        g.tick(0, &v);
        assert!(matches!(&g.tick(900, &v)[..], [GuardAction::Freeze { .. }]));
        // 成本比较：补腿更贵时回滚（回滚走 Hyperliquid：滑点 + 漂移）
        let mut g = Guard::new(GuardParams::default());
        let mut v = V::new(-2.0, 0.0);
        v.cost_b = 40.0; // 补腿很贵
        v.cost_a = 2.0; // 回滚很便宜（加上 σ·√0.9≈0.95）
        g.tick(0, &v);
        assert!(matches!(&g.tick(900, &v)[..], [GuardAction::Order { plan: Plan::Rollback, .. }]));
    }

    #[test]
    fn close_handover_completes_on_the_leg_that_still_holds_position() {
        // 平仓时 Hyperliquid 先平掉了（持仓 0），Lighter 还多着 2：应当在 Lighter 上卖出 2（reduce-only），
        // 而不是在 Hyperliquid 上再开一份空头来“对冲”
        struct C(V);
        impl GuardView for C {
            fn watch(&self) -> Vec<(LaneId, u16)> { self.0.watch() }
            fn pos(&self, l: LaneId, v: Venue, p: u16) -> Qty { self.0.pos(l, v, p) }
            fn expected_pos(&self, _: LaneId, venue: Venue, _: u16) -> Qty {
                // lot 还在：Hyperliquid 应空 2，Lighter 应多 2
                Qty::from_f64(if venue == Venue::Hyperliquid { -2.0 } else { 2.0 })
            }
            fn lead_venue(&self, _: LaneId, _: u16) -> Option<Venue> { None }
            fn mid_px(&self, p: u16) -> Option<f64> { self.0.mid_px(p) }
            fn step(&self, p: u16) -> Qty { self.0.step(p) }
            fn covered(&self, l: LaneId, p: u16, n: i64) -> bool { self.0.covered(l, p, n) }
            fn guard_inflight(&self, l: LaneId, p: u16) -> bool { self.0.guard_inflight(l, p) }
            fn tradable(&self, v: Venue, p: u16) -> bool { self.0.tradable(v, p) }
            fn cost_bp(&self, v: Venue, p: u16, b: bool, q: Qty) -> Option<f64> { self.0.cost_bp(v, p, b, q) }
            fn latency_ms(&self, v: Venue) -> i64 { self.0.latency_ms(v) }
            fn sigma_1s(&self, p: u16) -> f64 { self.0.sigma_1s(p) }
            fn t_grace_ms(&self, l: LaneId) -> i64 { self.0.t_grace_ms(l) }
        }
        let v = C(V::new(0.0, 2.0));
        let mut g = Guard::new(GuardParams::default());
        g.tick(0, &v);
        match &g.tick(900, &v)[..] {
            [GuardAction::Order { venue, side, plan, reduce_only, qty, .. }] => {
                assert_eq!((*venue, *side, *plan), (Venue::Lighter, Side::Sell, Plan::Complete));
                assert!(*reduce_only && *qty == Qty::from_f64(2.0));
            }
            x => panic!("{x:?}"),
        }
    }

    #[test]
    fn resolved_after_exposure_clears() {
        let mut g = Guard::new(GuardParams::default());
        g.tick(0, &V::new(-2.0, 0.0));
        g.tick(900, &V::new(-2.0, 0.0));
        let a = g.tick(1_500, &V::new(-2.0, 2.0));
        assert_eq!(a, vec![GuardAction::Resolved { lane: LaneId(0), pair: 0 }]);
        assert!(!g.exposed(LaneId(0), 0));
    }
}
