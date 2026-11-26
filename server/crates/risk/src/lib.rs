//! moi-risk：下单前检查、组合与账户限额、熔断、边际衰减、kill 四级与启动门（2.9）。

use moi_core::trade::{AlertLevel, Dir, LaneId, MarginView};
use moi_portfolio::ClosedLot;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kill {
    None = 0,
    /// L1：暂停开仓
    L1 = 1,
    /// L2：reduce-only
    L2 = 2,
    /// L3：平掉全部 lot（IOC）
    L3 = 3,
    /// L4：全撤并停机（不再下单）
    L4 = 4,
}
impl Kill {
    pub fn from_level(n: u8) -> Kill {
        match n {
            1 => Kill::L1,
            2 => Kill::L2,
            3 => Kill::L3,
            n if n >= 4 => Kill::L4,
            _ => Kill::None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskLimits {
    pub max_pair_notional_usd: f64,
    pub max_total_notional_usd: f64,
    pub max_net_delta_usd: f64,
    pub max_net_delta_frac: f64,
    pub max_leg_leverage: f64,
    pub margin_warn: f64,
    pub margin_no_open: f64,
    pub margin_reduce: f64,
    pub daily_loss_frac: f64,
    pub trade_loss_mult: f64,
    pub edge_ewma_window: f64,
    pub edge_degrade_below: f64,
    pub edge_disable_below: f64,
    pub edge_degrade_mult: f64,
    pub edge_min_samples: u32,
    /// 止损：`S_stop = max(stop_floor_bp, stop_sigma_mult·σ_x)`
    pub stop_floor_bp: f64,
    pub stop_sigma_mult: f64,
    pub stop_cooldown_ms: i64,
    /// 止损防插针确认时长（毫秒）：亏损须持续达到止损线超过该时长才执行（单次 ≥ 2× 止损线时立即止损；0 = 立即）
    pub stop_confirm_ms: i64,
}
impl Default for RiskLimits {
    fn default() -> Self {
        Self {
            max_pair_notional_usd: 5_000.0,
            max_total_notional_usd: 20_000.0,
            max_net_delta_usd: 300.0,
            max_net_delta_frac: 0.02,
            max_leg_leverage: 3.0,
            margin_warn: 0.5,
            margin_no_open: 0.6,
            margin_reduce: 0.75,
            daily_loss_frac: 0.01,
            trade_loss_mult: 2.0,
            edge_ewma_window: 50.0,
            edge_degrade_below: 0.5,
            edge_disable_below: 0.2,
            edge_degrade_mult: 1.5,
            edge_min_samples: 10,
            stop_floor_bp: 20.0,
            stop_sigma_mult: 4.0,
            stop_cooldown_ms: 15 * 60_000,
            stop_confirm_ms: 2_500,
        }
    }
}

impl RiskLimits {
    pub fn s_stop(&self, sigma_x: f64) -> f64 {
        self.stop_floor_bp.max(self.stop_sigma_mult * sigma_x)
    }
    /// 全局净 delta 限额：±$300 或总名义额 ±2% 取较小者（总名义额很小时用后者会过紧，所以至少 $50）
    pub fn net_delta_limit(&self, total_notional_usd: f64) -> f64 {
        self.max_net_delta_usd.min((self.max_net_delta_frac * total_notional_usd).max(50.0))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reject {
    Paused,
    Kill(Kill),
    PairDisabled,
    PairNotional { now: f64, add: f64, limit: f64 },
    TotalNotional { now: f64, add: f64, limit: f64 },
    NetDelta { after: f64, limit: f64 },
    Leverage { after: f64, limit: f64 },
    Margin { util_after: f64, limit: f64 },
    ReduceOnly,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reject::Paused => write!(f, "已暂停（启动门或手动暂停）"),
            Reject::Kill(k) => write!(f, "kill {k:?}"),
            Reject::PairDisabled => write!(f, "品种已被停用"),
            Reject::PairNotional { now, add, limit } => write!(f, "单 lane 单品种名义额 ${now:.0}+${add:.0} 超过 ${limit:.0}"),
            Reject::TotalNotional { now, add, limit } => write!(f, "全局名义额 ${now:.0}+${add:.0} 超过 ${limit:.0}"),
            Reject::NetDelta { after, limit } => write!(f, "净 delta ${after:.0} 超过 ±${limit:.0}"),
            Reject::Leverage { after, limit } => write!(f, "每腿杠杆 {after:.2}x 超过 {limit:.1}x"),
            Reject::Margin { util_after, limit } => write!(f, "开仓后保证金使用率 {:.0}% 超过 {:.0}%", util_after * 100.0, limit * 100.0),
            Reject::ReduceOnly => write!(f, "reduce-only"),
        }
    }
}

/// 开仓检查的输入（由交易核心汇总）
#[derive(Clone, Debug)]
pub struct OpenCtx {
    pub lane: LaneId,
    pub pair: u16,
    pub dir: Dir,
    pub add_notional_usd: f64,
    /// 该 lane 该品种当前未平名义额
    pub pair_notional_usd: f64,
    /// 全局当前未平名义额
    pub total_notional_usd: f64,
    /// 开仓后的全局净 delta（USD，带符号）
    pub net_delta_after_usd: f64,
    /// 该 lane 当前全部未平名义额（含本次）
    pub lane_notional_after_usd: f64,
    pub margin_a: MarginView,
    pub margin_b: MarginView,
    /// 本次开仓在交易所的实际配置杠杆（缺省时回退到 `RiskLimits::max_leg_leverage`）
    pub margin_leverage: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RiskEvent {
    Alert(AlertLevel, String),
    /// 风控自己升高了 kill 级别
    KillRaised(Kill, String),
    PairDisabled(u16, String),
}

#[derive(Clone, Debug)]
struct EdgeDecay {
    ratio: f64,
    n: u32,
}

pub struct Risk {
    pub limits: RiskLimits,
    /// 人工 kill（全局风控页 / 启动时从库里恢复）。可以升也可以降
    manual_kill: Kill,
    /// 自动 kill（单日亏损熔断、保证金使用率）。只会被自动检查抬高，不受人工调低影响；`clear_kill` 一并清掉
    auto_kill: Kill,
    paused: bool,
    disabled: HashSet<u16>,
    edge: HashMap<u16, EdgeDecay>,
    day_key: i64,
    pub realized_today_usd: f64,
    warned_margin: HashSet<LaneId>,
    /// 其它 Bot 当前未平的名义额（美元）。总名义额上限是全局的：这个 Bot 自己的未平名义额加上它，才是“全局当前未平名义额”。
    /// 由运行时每秒汇总后写进来；单独跑一个 Bot（或回测）时恒为 0。
    external_notional_usd: f64,
}

impl Risk {
    /// 启动即暂停（启动门）：必须人工确认对账结果后才 `resume`
    pub fn new(limits: RiskLimits) -> Self {
        Self { limits, manual_kill: Kill::None, auto_kill: Kill::None, paused: true, disabled: HashSet::new(), edge: HashMap::new(), day_key: 0, realized_today_usd: 0.0, warned_margin: HashSet::new(), external_notional_usd: 0.0 }
    }

    /// 当前统计的是哪一天（美东日期序号）；0 = 还没 tick 过
    pub fn day_key(&self) -> i64 {
        self.day_key
    }
    /// 进程重启后恢复“今天已经实现了多少”：之后同一天的 `tick` 不会把它清零，单日亏损熔断照常按全天累计算。
    /// 不是同一天的数据不要恢复（调用方先比对日期）。非有限值一律当 0
    pub fn restore_day(&mut self, day_key: i64, realized_today_usd: f64) {
        self.day_key = day_key;
        self.realized_today_usd = if realized_today_usd.is_finite() { realized_today_usd } else { 0.0 };
    }

    pub fn set_external_notional(&mut self, usd: f64) {
        self.external_notional_usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
    }
    pub fn external_notional(&self) -> f64 {
        self.external_notional_usd
    }

    /// 当前生效的 kill 等级：人工和自动里较高的那个
    pub fn kill(&self) -> Kill {
        self.manual_kill.max(self.auto_kill)
    }
    pub fn paused(&self) -> bool {
        self.paused
    }
    pub fn pause(&mut self) {
        self.paused = true;
    }
    pub fn resume(&mut self) -> Result<(), String> {
        if self.kill() >= Kill::L1 {
            return Err(format!("kill 级别为 {:?}，先解除 kill", self.kill()));
        }
        self.paused = false;
        Ok(())
    }
    /// 设定人工 kill 等级（精确设定：调低就是调低）。自动 kill 不受影响，生效等级取两者较高的
    pub fn set_kill(&mut self, k: Kill) {
        self.manual_kill = k;
    }
    pub fn clear_kill(&mut self) {
        self.manual_kill = Kill::None;
        self.auto_kill = Kill::None;
    }
    /// 是否允许新开仓（reduce-only 以上或暂停都不行）
    pub fn allows_open(&self) -> bool {
        !self.paused && self.kill() == Kill::None
    }
    pub fn reduce_only(&self) -> bool {
        self.kill() >= Kill::L2
    }
    pub fn must_flatten(&self) -> bool {
        self.kill() >= Kill::L3
    }
    pub fn must_halt(&self) -> bool {
        self.kill() >= Kill::L4
    }
    pub fn disable_pair(&mut self, pair: u16) {
        self.disabled.insert(pair);
    }
    pub fn enable_pair(&mut self, pair: u16) {
        self.disabled.remove(&pair);
        self.edge.remove(&pair);
    }
    pub fn pair_disabled(&self, pair: u16) -> bool {
        self.disabled.contains(&pair)
    }
    /// 当前被停用的品种（手工 / 单笔大亏 / 边际衰减），升序。给界面的快照用：Bot 还在“运行”，但这些品种不会再开仓
    pub fn disabled_pairs(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.disabled.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// 边际衰减：阈值乘数（近期实现边际 / 预期边际 < 0.5 时 ×1.5）
    pub fn threshold_mult(&self, pair: u16) -> f64 {
        match self.edge.get(&pair) {
            Some(e) if e.n >= self.limits.edge_min_samples && e.ratio < self.limits.edge_degrade_below => self.limits.edge_degrade_mult,
            _ => 1.0,
        }
    }
    pub fn edge_ratio(&self, pair: u16) -> Option<f64> {
        self.edge.get(&pair).map(|e| e.ratio)
    }

    pub fn can_open(&self, c: &OpenCtx) -> Result<(), Reject> {
        if self.paused {
            return Err(Reject::Paused);
        }
        if self.kill() != Kill::None {
            return Err(Reject::Kill(self.kill()));
        }
        if self.disabled.contains(&c.pair) {
            return Err(Reject::PairDisabled);
        }
        self.size_ok(c)
    }

    /// 只做数值限额（单品种 / 总名义额、净 delta、每腿杠杆、开仓后保证金使用率），不看暂停、kill、停用。
    /// 跨所对冲用它反推“风控允许的最大名义额”，所以和 `can_open` 必须是同一份代码。
    pub fn size_ok(&self, c: &OpenCtx) -> Result<(), Reject> {
        let l = &self.limits;
        if c.pair_notional_usd + c.add_notional_usd > l.max_pair_notional_usd {
            return Err(Reject::PairNotional { now: c.pair_notional_usd, add: c.add_notional_usd, limit: l.max_pair_notional_usd });
        }
        let total_now = c.total_notional_usd + self.external_notional_usd;
        if total_now + c.add_notional_usd > l.max_total_notional_usd {
            return Err(Reject::TotalNotional { now: total_now, add: c.add_notional_usd, limit: l.max_total_notional_usd });
        }
        let nd = l.net_delta_limit(c.total_notional_usd + c.add_notional_usd);
        if c.net_delta_after_usd.abs() > nd {
            return Err(Reject::NetDelta { after: c.net_delta_after_usd, limit: nd });
        }
        // 每腿杠杆：lane 的未平名义额 / 较小一边的权益
        let eq = c.margin_a.equity_usd.min(c.margin_b.equity_usd);
        let lev = if eq > 0.0 { c.lane_notional_after_usd / eq } else { f64::INFINITY };
        if lev > l.max_leg_leverage {
            return Err(Reject::Leverage { after: lev, limit: l.max_leg_leverage });
        }
        // 开仓后保证金使用率（按实际配置杠杆估算新增占用，且不超过全局杠杆上限）
        let eff_lev = c.margin_leverage.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(l.max_leg_leverage).min(l.max_leg_leverage);
        let add_margin = c.add_notional_usd / eff_lev;
        for m in [&c.margin_a, &c.margin_b] {
            let util = if m.equity_usd > 0.0 { (m.margin_used_usd + add_margin) / m.equity_usd } else { 1.0 };
            if util > l.margin_no_open {
                return Err(Reject::Margin { util_after: util, limit: l.margin_no_open });
            }
        }
        Ok(())
    }

    /// 一个 lot 平仓结算后：更新边际衰减、单笔亏损、当日已实现。`sigma_x` 用于计算 S_stop。
    pub fn on_closed(&mut self, c: &ClosedLot, sigma_x: f64) -> Vec<RiskEvent> {
        let mut ev = Vec::new();
        self.realized_today_usd += c.net_usd;
        // 边际衰减
        if c.expected_margin_bp > 0.0 {
            let ratio = (c.realized_margin_bp / c.expected_margin_bp).clamp(-1.0, 2.0);
            let a = 2.0 / (self.limits.edge_ewma_window + 1.0);
            let e = self.edge.entry(c.pair).or_insert(EdgeDecay { ratio: 1.0, n: 0 });
            e.ratio += a * (ratio - e.ratio);
            e.n += 1;
            if e.n >= self.limits.edge_min_samples && e.ratio < self.limits.edge_disable_below && self.disabled.insert(c.pair) {
                ev.push(RiskEvent::PairDisabled(c.pair, format!("边际衰减：实现/预期 EWMA = {:.2} < {}", e.ratio, self.limits.edge_disable_below)));
                ev.push(RiskEvent::Alert(AlertLevel::P1, format!("品种 {} 因边际衰减被停用", c.pair)));
            }
        }
        // 单笔亏损超过 2×S_stop：停用该品种
        let stop = self.limits.s_stop(sigma_x);
        if c.net_bp <= -self.limits.trade_loss_mult * stop && self.disabled.insert(c.pair) {
            ev.push(RiskEvent::PairDisabled(c.pair, format!("单笔亏损 {:.1}bp 超过 {}×S_stop", c.net_bp, self.limits.trade_loss_mult)));
            ev.push(RiskEvent::Alert(AlertLevel::P0, format!("品种 {} 单笔亏损 {:.1}bp，已停用", c.pair, c.net_bp)));
        }
        ev
    }

    /// 周期检查：日切换、单日亏损熔断、保证金使用率。`unrealized_usd` 为当前未实现盈亏。
    pub fn tick(&mut self, day_key: i64, total_equity_usd: f64, unrealized_usd: f64, margins: &[(LaneId, MarginView, MarginView)]) -> Vec<RiskEvent> {
        let mut ev = Vec::new();
        if day_key != self.day_key {
            self.day_key = day_key;
            self.realized_today_usd = 0.0;
        }
        let pnl_today = self.realized_today_usd + unrealized_usd;
        if total_equity_usd > 0.0 && pnl_today < -self.limits.daily_loss_frac * total_equity_usd && self.kill() < Kill::L2 {
            self.auto_kill = Kill::L2;
            ev.push(RiskEvent::KillRaised(Kill::L2, format!("单日亏损 ${:.2} 超过权益的 {:.1}%（${:.2}）", pnl_today, self.limits.daily_loss_frac * 100.0, self.limits.daily_loss_frac * total_equity_usd)));
            ev.push(RiskEvent::Alert(AlertLevel::P0, "单日亏损熔断：转 reduce-only".into()));
        }
        for (lane, a, b) in margins {
            let util = a.utilization().max(b.utilization());
            if util >= self.limits.margin_reduce && self.kill() < Kill::L2 {
                self.auto_kill = Kill::L2;
                ev.push(RiskEvent::KillRaised(Kill::L2, format!("lane {} 保证金使用率 {:.0}% ≥ {:.0}%，主动降仓", lane.0, util * 100.0, self.limits.margin_reduce * 100.0)));
                ev.push(RiskEvent::Alert(AlertLevel::P0, format!("lane {} 保证金使用率 {:.0}%", lane.0, util * 100.0)));
            } else if util >= self.limits.margin_warn {
                if self.warned_margin.insert(*lane) {
                    ev.push(RiskEvent::Alert(AlertLevel::P1, format!("lane {} 保证金使用率 {:.0}% ≥ {:.0}%", lane.0, util * 100.0, self.limits.margin_warn * 100.0)));
                }
            } else {
                self.warned_margin.remove(lane);
            }
        }
        ev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::Dir;

    fn mv(eq: f64, used: f64) -> MarginView {
        MarginView { equity_usd: eq, margin_used_usd: used, available_usd: eq - used }
    }
    fn ctx() -> OpenCtx {
        OpenCtx {
            lane: LaneId(0), pair: 0, dir: Dir::Plus, add_notional_usd: 500.0, pair_notional_usd: 0.0, total_notional_usd: 0.0,
            net_delta_after_usd: 0.0, lane_notional_after_usd: 500.0, margin_a: mv(5000.0, 0.0), margin_b: mv(5000.0, 0.0),
            margin_leverage: None,
        }
    }
    fn running() -> Risk {
        let mut r = Risk::new(RiskLimits::default());
        r.resume().unwrap();
        r
    }
    fn closed(pair: u16, net_bp: f64, exp: f64, real: f64) -> ClosedLot {
        ClosedLot { id: 1, lane: LaneId(0), pair, dir: Dir::Plus, qty: 1.0, open_ts: 0, close_ts: 1, entry_edge_bp: 0.0, close_cost_bp: 0.0, gross_bp: net_bp, fees_bp: 0.0, funding_bp: 0.0, net_bp, net_usd: net_bp / 100.0, expected_margin_bp: exp, realized_margin_bp: real, reason: "t".into() }
    }

    #[test]
    fn startup_gate_and_kill_levels() {
        let mut r = Risk::new(RiskLimits::default());
        assert_eq!(r.can_open(&ctx()), Err(Reject::Paused));
        r.resume().unwrap();
        assert!(r.can_open(&ctx()).is_ok());
        r.set_kill(Kill::L1);
        assert_eq!(r.can_open(&ctx()), Err(Reject::Kill(Kill::L1)));
        assert!(r.resume().is_err());
        assert!(!r.reduce_only() && !r.must_flatten());
        r.set_kill(Kill::L2);
        assert!(r.reduce_only() && !r.must_flatten());
        r.set_kill(Kill::L3);
        assert!(r.must_flatten() && !r.must_halt());
        r.set_kill(Kill::L4);
        assert!(r.must_halt());
        r.clear_kill();
        assert!(r.can_open(&ctx()).is_ok());
    }

    #[test]
    fn lowering_the_manual_kill_lowers_it_but_never_lifts_an_automatic_one() {
        let mut r = Risk::new(RiskLimits::default());
        r.resume().unwrap();
        r.set_kill(Kill::L4);
        r.set_kill(Kill::L1);
        assert_eq!(r.kill(), Kill::L1, "调低就是调低");
        assert!(!r.must_halt() && !r.must_flatten() && !r.reduce_only());
        // 单日亏损熔断（自动 L2）在 manual 调低之后依然生效
        r.clear_kill();
        r.resume().unwrap();
        let ev = r.tick(1, 1000.0, -50.0, &[]);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))));
        r.set_kill(Kill::L4);
        r.set_kill(Kill::L1);
        assert_eq!(r.kill(), Kill::L2, "人工调到 L1，自动的 L2 还在");
        // 人工 kill 已经 ≥ L2 时，亏损熔断不重复报；人工调低后下一个 tick 会重新触发自动 kill
        r.clear_kill();
        r.set_kill(Kill::L3);
        assert!(r.tick(1, 1000.0, -50.0, &[]).iter().all(|e| !matches!(e, RiskEvent::KillRaised(..))));
        r.set_kill(Kill::L1);
        assert_eq!(r.kill(), Kill::L1);
        assert!(r.tick(1, 1000.0, -50.0, &[]).iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))));
        assert_eq!(r.kill(), Kill::L2);
        // 解除 kill 两种都清
        r.clear_kill();
        assert_eq!(r.kill(), Kill::None);
    }

    #[test]
    fn notional_delta_leverage_margin_limits() {
        let r = running();
        let mut c = ctx();
        c.pair_notional_usd = 4_800.0;
        assert!(matches!(r.can_open(&c), Err(Reject::PairNotional { .. })));
        let mut c = ctx();
        c.total_notional_usd = 19_800.0;
        assert!(matches!(r.can_open(&c), Err(Reject::TotalNotional { .. })));
        let mut c = ctx();
        c.net_delta_after_usd = 400.0;
        c.total_notional_usd = 10_000.0;
        assert!(matches!(r.can_open(&c), Err(Reject::NetDelta { .. })));
        let mut c = ctx();
        c.lane_notional_after_usd = 20_000.0; // 权益 5000，杠杆 4x > 3x
        assert!(matches!(r.can_open(&c), Err(Reject::Leverage { .. })));
        let mut c = ctx();
        c.margin_a = mv(1000.0, 520.0); // 加 500/3≈167 后 68.7% > 60%
        c.lane_notional_after_usd = 500.0;
        assert!(matches!(r.can_open(&c), Err(Reject::Margin { .. })));
    }

    #[test]
    fn net_delta_limit_is_smaller_of_two() {
        let l = RiskLimits::default();
        assert!((l.net_delta_limit(5_000.0) - 100.0).abs() < 1e-9); // 2% × 5000
        assert!((l.net_delta_limit(100_000.0) - 300.0).abs() < 1e-9);
        assert!((l.net_delta_limit(100.0) - 50.0).abs() < 1e-9); // 下限 $50
    }

    #[test]
    fn edge_decay_degrades_then_disables() {
        let mut r = running();
        assert_eq!(r.threshold_mult(0), 1.0);
        // 连续的“实现边际只有预期的 0.3”：先降级（×1.5），再继续变差则停用
        for _ in 0..40 {
            r.on_closed(&closed(0, 5.0, 10.0, 3.0), 4.0);
        }
        assert!(r.edge_ratio(0).unwrap() < 0.5 && r.edge_ratio(0).unwrap() > 0.3, "{:?}", r.edge_ratio(0));
        assert_eq!(r.threshold_mult(0), 1.5);
        assert!(!r.pair_disabled(0));
        let mut disabled_ev = false;
        for _ in 0..60 {
            let ev = r.on_closed(&closed(0, -5.0, 10.0, -5.0), 4.0);
            disabled_ev |= ev.iter().any(|e| matches!(e, RiskEvent::PairDisabled(0, _)));
        }
        assert!(disabled_ev && r.pair_disabled(0));
        assert_eq!(r.can_open(&ctx()), Err(Reject::PairDisabled));
        r.enable_pair(0);
        assert!(r.can_open(&ctx()).is_ok());
    }

    #[test]
    fn single_trade_loss_disables_pair() {
        let mut r = running();
        // S_stop = max(20, 4×4)=20；亏损 45bp ≥ 2×20
        let ev = r.on_closed(&closed(1, -45.0, 10.0, 10.0), 4.0);
        assert!(r.pair_disabled(1));
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::Alert(AlertLevel::P0, _))));
        assert!(!r.pair_disabled(0));
    }

    #[test]
    fn daily_loss_and_margin_kill() {
        let mut r = running();
        let m = vec![(LaneId(0), mv(5000.0, 1000.0), mv(5000.0, 1000.0))];
        assert!(r.tick(1, 10_000.0, 0.0, &m).is_empty());
        // 当日亏损 −$150 > 1% × $10000
        let ev = r.tick(1, 10_000.0, -150.0, &m);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))));
        assert!(r.reduce_only());
        // 换日清零已实现，但 kill 需人工解除
        r.tick(2, 10_000.0, 0.0, &m);
        assert!(r.reduce_only());
        r.clear_kill();
        // 保证金使用率
        let hot = vec![(LaneId(0), mv(1000.0, 800.0), mv(1000.0, 100.0))];
        let ev = r.tick(2, 10_000.0, 0.0, &hot);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))));
        let warm = vec![(LaneId(1), mv(1000.0, 550.0), mv(1000.0, 100.0))];
        r.clear_kill();
        let ev = r.tick(2, 10_000.0, 0.0, &warm);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::Alert(AlertLevel::P1, _))));
        // 同一 lane 不重复告警
        assert!(r.tick(2, 10_000.0, 0.0, &warm).is_empty());
    }

    #[test]
    fn a_restored_day_keeps_counting_and_a_new_day_still_resets() {
        let m = vec![(LaneId(0), mv(5000.0, 1000.0), mv(5000.0, 1000.0))];
        // 重启前这一天已经累计实现了 −$120（熔断线是 1% × $10000 = $100）
        let mut fresh = running();
        assert!(fresh.tick(5, 10_000.0, -30.0, &m).is_empty(), "不恢复：重启后从 0 算，−$30 的浮亏不到线");
        // 恢复了：同一天里 −$120 的已实现 + −$30 浮亏 = −$150，熔断
        let mut r = running();
        r.restore_day(5, -120.0);
        assert_eq!((r.day_key(), r.realized_today_usd), (5, -120.0));
        let ev = r.tick(5, 10_000.0, -30.0, &m);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))), "{ev:?}");
        // 同一天的后续 tick 不会清零；换了一天才清零
        assert_eq!(r.realized_today_usd, -120.0);
        r.clear_kill();
        r.tick(6, 10_000.0, 0.0, &m);
        assert_eq!((r.day_key(), r.realized_today_usd), (6, 0.0));
        // 垃圾数据当 0
        let mut g = running();
        g.restore_day(7, f64::NAN);
        assert_eq!(g.realized_today_usd, 0.0);
    }

    #[test]
    fn s_stop_formula() {
        let l = RiskLimits::default();
        assert_eq!(l.s_stop(3.0), 20.0);
        assert_eq!(l.s_stop(10.0), 40.0);
    }

    #[test]
    fn total_notional_limit_counts_other_bots_exposure() {
        let mut r = Risk::new(RiskLimits::default());
        r.resume().unwrap();
        let mut c = ctx();
        c.add_notional_usd = 500.0;
        c.total_notional_usd = 0.0;
        assert!(r.can_open(&c).is_ok(), "单独一个 bot：总名义额远低于上限");
        // 其它 bot 已经占了 19,800（上限 20,000）：这个 bot 自己是空仓，但再开 500 就超了全局上限
        r.set_external_notional(19_800.0);
        match r.can_open(&c) {
            Err(Reject::TotalNotional { now, add, limit }) => assert_eq!((now, add, limit), (19_800.0, 500.0, 20_000.0)),
            other => panic!("{other:?}"),
        }
        // 其它 bot 平仓后恢复；非法值（NaN / 负数）不会毒化限额检查
        r.set_external_notional(f64::NAN);
        assert!(r.can_open(&c).is_ok() && r.external_notional() == 0.0);
        r.set_external_notional(-5.0);
        assert_eq!(r.external_notional(), 0.0);
    }

    #[test]
    fn margin_check_uses_actual_configured_leverage_when_lower_than_global_cap() {
        let r = running();
        let mut c = ctx();
        // 默认 max_leg_leverage = 3.0，margin_no_open = 0.60。
        // 权益 1000，已用保证金 250，新增名义额 900：
        // 按全局上限 3x 算只需 300（55% ≤ 60% 会放行），但按实际 2x 杠杆需要 450（70% > 60% 必须拒绝）。
        c.margin_a = mv(1000.0, 250.0);
        c.margin_b = mv(1000.0, 250.0);
        c.add_notional_usd = 900.0;
        c.lane_notional_after_usd = 900.0;
        c.margin_leverage = None;
        assert!(r.can_open(&c).is_ok());
        c.margin_leverage = Some(2.0);
        assert!(matches!(r.can_open(&c), Err(Reject::Margin { .. })));
    }
}
