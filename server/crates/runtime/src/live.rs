//! 实盘接入：运行时只拿到“建好的网关 + 非机密的账户标识”，**永远拿不到任何密钥**。
//!
//! 密钥的取用、网关的建立在 API 层（那里有保险库的主密钥和签名器）：解密 → 建网关 → 用完即清零，
//! 然后把 `LiveAttach` 交给运行时。运行时负责的是：把实盘 Bot 钳在安全范围内、启动对账、自动暂停、状态持久化。
//!
//! **这条路径从未在真实交易所上跑过**：所有测试都用 mock 交易所。

use moi_core::trade::{LaneId, MarginView, PositionUpdate};
use moi_core::Venue;
use moi_live::GwHealth;
use moi_risk::RiskLimits;
use moi_sim::LiveSink;
use moi_strategy::LighterTier;
use moi_trader::hotparams::ParamSet;
use serde::Serialize;
use std::sync::Arc;

/// 实盘下守护两次补单之间至少隔多久：持仓流有延迟，补单太快会在持仓还没更新时重复补（Top 的设计要求 ≥ 1200ms）
pub const MIN_LIVE_ATTEMPT_GAP_MS: i64 = 1200;
/// Bot 每隔这么久跑一次 tick（守护也只在 tick 里动）；算守护窗口余量用
const BOT_TICK_MS: i64 = 200;
/// 试用期：完成这么多个实盘来回之后才允许解除
pub const PROBATION_ROUND_TRIPS: i64 = 20;
/// 试用期：或者第一次实盘启动之后过了这么久
pub const PROBATION_HOURS: i64 = 72;

/// 一条 lane 的标识（全是公开信息）。lane 号固定 0：一个实盘 Bot 就是一条 lane。
#[derive(Clone, Debug)]
pub struct LaneAttach {
    pub tier: LighterTier,
    /// Hyperliquid 主 / 子账户地址
    pub hl_account: String,
    /// Hyperliquid agent（签名者）地址
    pub hl_signer: String,
    pub lighter_l1: String,
    pub lighter_account_index: i64,
}

/// 实盘 Bot 的安全钳制
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct LiveLimits {
    /// 试用期：层数钳到 1、单笔名义额钳到 `probation_u_usd`
    pub probation: bool,
    pub probation_u_usd: f64,
    /// 配置文件里的总名义额上限（界面改不了）；0 = 不额外限制
    pub total_notional_ceiling_usd: f64,
    /// 系统自停（私有流断开、轮询连续失败）之后，连接恢复并**连续稳定**这么多秒就自动恢复交易；0 = 不自动恢复，一律人工。
    /// 交易所的暂时性限制（如 Hyperliquid 网络升级后只收 post-only）造成的拒单自停等它的 10 倍。
    /// 别的拒单（保证金不足、参数错…）、全撤失败等原因造成的自停不受它影响，永远要人工恢复
    pub auto_resume_secs: i64,
}

/// 建好的实盘接入件
pub struct LiveAttach {
    pub sink: Box<dyn LiveSink>,
    pub lane: LaneAttach,
    /// 启动时从两所拉到的持仓
    pub positions: Vec<PositionUpdate>,
    /// 启动时的保证金：必须在第一个 tick 之前交给交易核心，否则风控把“权益未知”当 100% 占用，立刻 kill L2
    pub margins: Vec<(LaneId, Venue, MarginView)>,
    pub leverage_errors: Vec<String>,
    /// 这次启动的意图序号起点（高水位 + 步长，见 `Store::reserve_intent_base`）
    pub intent_base: u64,
    pub hl_account_id: i64,
    pub lt_account_id: i64,
    pub limits: LiveLimits,
    pub health: Arc<GwHealth>,
    /// 启动时做过的钳制说明（运行时在交出前填好）
    pub clamps: Vec<String>,
    /// 上次运行留下的 lot（运行时从库里读出填好）：实盘重启后必须先恢复，启动对账才能核对“交易所持仓 = lot 推算”
    pub restored_lots: Option<String>,
}

/// 守护的时间窗口（从发现敞口起算）至少要多长，才够 `attempts` 次尝试都发得出去：
/// 第 1 次在宽限期之后，之后每次至少隔 `gap_ms`，再加上 tick 粒度（每次尝试最多晚一个 tick）和一点抖动的余量。
///
/// 窗口不够的话，守护会在重试次数用完之前就因“超窗”冻结——实盘把补单间隔钳到 1200ms 之后，默认 3 秒的补腿窗口
/// 只够发 2 次（模板里“最多 4 次、滑点阶梯到 45bp”根本走不到），带着未对冲的敞口就停下来等人了。
pub(crate) fn guard_window_needed_ms(grace_ms: i64, attempts: u32, gap_ms: i64) -> i64 {
    let n = i64::from(attempts.max(1));
    grace_ms + (n - 1) * gap_ms + n * BOT_TICK_MS + 400
}

fn widen_guard_window(what: &str, attempts: u32, window_ms: &mut i64, grace_ms: i64, gap_ms: i64) -> Option<String> {
    let need = guard_window_needed_ms(grace_ms, attempts, gap_ms);
    (*window_ms < need).then(|| {
        let note = format!("守护{what}窗口 {window_ms}ms → {need}ms（补单间隔 {gap_ms}ms 下，{attempts} 次尝试要这么久才发得完，否则没试够就冻结）");
        *window_ms = need;
        note
    })
}

/// 把一套参数钳到实盘允许的范围。返回做了哪些钳制（给人看，写进启动事件）。
pub fn clamp_params(p: &mut ParamSet, l: &LiveLimits) -> Vec<String> {
    let mut notes = Vec::new();
    if p.trade.guard.min_attempt_gap_ms < MIN_LIVE_ATTEMPT_GAP_MS {
        notes.push(format!("守护补单间隔 {}ms → {MIN_LIVE_ATTEMPT_GAP_MS}ms（实盘的持仓流有延迟，补得太快会重复补）", p.trade.guard.min_attempt_gap_ms));
        p.trade.guard.min_attempt_gap_ms = MIN_LIVE_ATTEMPT_GAP_MS;
    }
    // 间隔拉长之后，窗口也要跟着放宽（见 `guard_window_needed_ms`）。用两档宽限期里较长的那个：不知道会落在哪一档
    {
        let grace = p.trade.t_grace_standard_ms.max(p.trade.t_grace_premium_ms);
        let gap = p.trade.guard.min_attempt_gap_ms;
        let g = &mut p.trade.guard;
        notes.extend(widen_guard_window("补腿", g.complete_attempts, &mut g.complete_window_ms, grace, gap));
        notes.extend(widen_guard_window("回滚", g.rollback_attempts, &mut g.rollback_window_ms, grace, gap));
    }
    if l.probation {
        if p.trade.layers > 1 || p.strategy.layers > 1 {
            notes.push(format!("层数 {} → 1（试用期）", p.trade.layers.max(p.strategy.layers)));
            // 引擎（阈值层数）和交易核心（可开层数）各有一份，必须一起钳——参数校验也要求两个值一致
            p.trade.layers = 1;
            p.strategy.layers = 1;
        }
        if p.strategy.u_usd > l.probation_u_usd {
            notes.push(format!("单笔名义额 ${:.0} → ${:.0}（试用期）", p.strategy.u_usd, l.probation_u_usd));
            p.strategy.u_usd = l.probation_u_usd;
        }
    }
    notes
}

/// 把全局风控限额钳到实盘允许的范围（总名义额不超过配置文件里的上限）
pub fn clamp_risk(r: &mut RiskLimits, l: &LiveLimits) -> Option<String> {
    if l.total_notional_ceiling_usd > 0.0 && r.max_total_notional_usd > l.total_notional_ceiling_usd {
        let note = format!("总名义额上限 ${:.0} → ${:.0}（配置文件 live_max_total_notional_usd）", r.max_total_notional_usd, l.total_notional_ceiling_usd);
        r.max_total_notional_usd = l.total_notional_ceiling_usd;
        return Some(note);
    }
    None
}

/// 实盘状态（放进 Bot 快照里给界面看）
#[derive(Clone, Debug, Serialize)]
pub struct LiveStatus {
    pub probation: bool,
    pub probation_u_usd: f64,
    /// 启动时做过的钳制说明
    pub clamps: Vec<String>,
    /// Lighter 私有订单流是否连着（Lighter 下单的结果只来自它；断了就不能恢复交易）
    pub lighter_stream_up: bool,
    /// Hyperliquid 私有流是否连着（只有 E3 挂单依赖它）
    pub hl_stream_up: bool,
    /// 启动对账发现的问题（非空 = 相关 lane 已冻结）
    pub startup_issues: Vec<String>,
    /// 系统自己暂停开仓的原因（私有流断开、持仓轮询连续失败、连续拒单……）。人工恢复交易后清掉；None = 没有被系统暂停过（或已恢复）
    pub auto_pause: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(probation: bool) -> LiveLimits {
        LiveLimits { probation, probation_u_usd: 25.0, total_notional_ceiling_usd: 1000.0, auto_resume_secs: 30 }
    }

    #[test]
    fn probation_pins_layers_and_size_and_every_live_run_gets_a_safe_guard_gap() {
        let mut p = ParamSet::template();
        p.trade.layers = 4;
        p.strategy.layers = 4;
        p.strategy.u_usd = 500.0;
        p.trade.guard.min_attempt_gap_ms = 0;
        let notes = clamp_params(&mut p, &limits(true));
        assert_eq!((p.trade.layers, p.strategy.layers, p.strategy.u_usd, p.trade.guard.min_attempt_gap_ms), (1, 1, 25.0, MIN_LIVE_ATTEMPT_GAP_MS), "引擎和交易核心的层数必须一起钳");
        assert_eq!(notes.len(), 4, "间隔、守护窗口、层数、单笔额：{notes:?}");
        assert_eq!(p.trade.guard.complete_window_ms, guard_window_needed_ms(800, 4, MIN_LIVE_ATTEMPT_GAP_MS), "补腿窗口放宽到够发完全部尝试");
        assert_eq!(p.trade.guard.rollback_window_ms, 6_000, "回滚窗口本来就够：不动");
        // 已经在安全范围内：不改、不啰嗦
        assert!(clamp_params(&mut p, &limits(true)).is_empty());
        // 试用期解除后：层数和单笔额由模板决定，但守护间隔仍然钳住
        let mut q = ParamSet::template();
        q.trade.layers = 4;
        q.strategy.layers = 4;
        q.strategy.u_usd = 500.0;
        q.trade.guard.min_attempt_gap_ms = 100;
        let notes = clamp_params(&mut q, &limits(false));
        assert_eq!((q.trade.layers, q.strategy.layers, q.strategy.u_usd, q.trade.guard.min_attempt_gap_ms), (4, 4, 500.0, MIN_LIVE_ATTEMPT_GAP_MS));
        assert_eq!(notes.len(), 2, "间隔 + 守护窗口：{notes:?}");
        // 比下限更保守的间隔不会被调小；窗口够宽就不动
        q.trade.guard.min_attempt_gap_ms = 5_000;
        q.trade.guard.complete_window_ms = 20_000;
        q.trade.guard.rollback_window_ms = 20_000;
        assert!(clamp_params(&mut q, &limits(false)).is_empty());
        assert_eq!(q.trade.guard.min_attempt_gap_ms, 5_000);
        // 间隔拉得更长、窗口跟不上时，窗口也会被放宽（而不是悄悄少试几次）
        q.trade.guard.complete_window_ms = 3_000;
        let notes = clamp_params(&mut q, &limits(false));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(q.trade.guard.complete_window_ms, guard_window_needed_ms(800, 4, 5_000));
    }

    /// 守护在“敞口一直不消除”的情况下，从发现到冻结之间实际发了几次单、最后一次的滑点是多少。
    /// 用真的 `Guard` 按 Bot 的 200ms tick 推进；`complete` = 补腿可行（落后那所能交易），否则只能回滚。
    fn guard_attempts_until_freeze(p: &ParamSet, complete: bool) -> (usize, f64) {
        use moi_core::trade::LaneId;
        use moi_core::{Qty, Venue};
        use moi_execution::{Guard, GuardAction, GuardView};
        struct View {
            grace: i64,
            complete: bool,
        }
        impl GuardView for View {
            fn watch(&self) -> Vec<(LaneId, u16)> {
                vec![(LaneId(0), 0)]
            }
            // Hyperliquid 先成交了空 2，Lighter 一直没对上
            fn pos(&self, _: LaneId, v: Venue, _: u16) -> Qty {
                Qty::from_f64(if v == Venue::Hyperliquid { -2.0 } else { 0.0 })
            }
            fn expected_pos(&self, _: LaneId, _: Venue, _: u16) -> Qty {
                Qty::ZERO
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
                false
            }
            fn guard_inflight(&self, _: LaneId, _: u16) -> bool {
                false
            }
            fn tradable(&self, v: Venue, _: u16) -> bool {
                self.complete || v == Venue::Hyperliquid
            }
            fn cost_bp(&self, _: Venue, _: u16, _: bool, _: Qty) -> Option<f64> {
                Some(3.0)
            }
            fn latency_ms(&self, _: Venue) -> i64 {
                400
            }
            fn sigma_1s(&self, _: u16) -> f64 {
                1.0
            }
            fn t_grace_ms(&self, _: LaneId) -> i64 {
                self.grace
            }
        }
        let view = View { grace: p.trade.t_grace_standard_ms, complete };
        let mut g = Guard::new(p.trade.guard.clone());
        let (mut orders, mut last_slip) = (0, 0.0);
        let mut t = 0;
        while t < 120_000 {
            for a in g.tick(t, &view) {
                match a {
                    GuardAction::Order { slip_bp, .. } => {
                        orders += 1;
                        last_slip = slip_bp;
                    }
                    GuardAction::Freeze { .. } => return (orders, last_slip),
                    GuardAction::Resolved { .. } => unreachable!("敞口没有被消除"),
                }
            }
            t += BOT_TICK_MS;
        }
        panic!("守护既没有消除敞口也没有冻结");
    }

    #[test]
    fn a_live_clamped_guard_gets_all_its_attempts_before_it_freezes() {
        // 默认模板：补腿最多 4 次（滑点 15 → 25 → 35 → 45bp），回滚最多 2 次。
        // 实盘把补单间隔钳到 1200ms 之后，如果窗口不跟着放宽，补腿只来得及发 2 次就冻结了
        let template = ParamSet::template();
        let mut unclamped_gap_only = template.clone();
        unclamped_gap_only.trade.guard.min_attempt_gap_ms = MIN_LIVE_ATTEMPT_GAP_MS;
        assert_eq!(guard_attempts_until_freeze(&unclamped_gap_only, true).0, 2, "只钳了间隔、没放宽窗口：这就是之前的 bug");

        let mut live = template.clone();
        clamp_params(&mut live, &limits(true));
        assert_eq!(guard_attempts_until_freeze(&live, true), (4, 45.0), "补腿：4 次都发出去，滑点阶梯走满");
        assert_eq!(guard_attempts_until_freeze(&live, false), (2, 25.0), "回滚：2 次都发出去");

        // 模板把次数调到上限、守护宽限调到上限时也一样
        let mut big = template;
        big.trade.guard.complete_attempts = 8;
        big.trade.guard.rollback_attempts = 8;
        big.trade.t_grace_standard_ms = 5_000;
        big.trade.t_grace_premium_ms = 5_000;
        clamp_params(&mut big, &limits(false));
        assert_eq!(guard_attempts_until_freeze(&big, true).0, 8);
        assert_eq!(guard_attempts_until_freeze(&big, false).0, 8);
    }

    #[test]
    fn the_config_ceiling_caps_total_notional_and_zero_means_no_extra_cap() {
        let mut r = RiskLimits { max_total_notional_usd: 20_000.0, ..RiskLimits::default() };
        assert!(clamp_risk(&mut r, &limits(true)).is_some());
        assert_eq!(r.max_total_notional_usd, 1000.0);
        assert!(clamp_risk(&mut r, &limits(true)).is_none(), "已经在上限之内");
        let mut r = RiskLimits { max_total_notional_usd: 20_000.0, ..RiskLimits::default() };
        let none = LiveLimits { total_notional_ceiling_usd: 0.0, ..limits(false) };
        assert!(clamp_risk(&mut r, &none).is_none());
        assert_eq!(r.max_total_notional_usd, 20_000.0);
    }
}
