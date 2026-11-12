//! 决策：开仓（C.3 + 2.5）、lot 平仓（C.4）、第一腿选择。

use crate::params::TradeParams;
use moi_accounts::{FirstLeg, LaneCfg};
use moi_core::trade::{Dir, LaneId};
use moi_core::trade::Side;
use moi_core::{Px, Qty, Venue};
use moi_portfolio::Lot;
use moi_risk::{Reject, RiskLimits};
use moi_strategy::{Engine, SessionInfo};

#[derive(Clone, Debug)]
pub struct OpenChoice {
    /// E3：挂单价；None 表示 E1 吃单
    pub maker_px: Option<Px>,
    pub hedge_depth_usd: f64,
    pub qty: Qty,
    pub layer: usize,
    pub margin_bp: f64,
    pub threshold_bp: f64,
    pub score: f64,
    pub lane: Option<LaneId>,
}
impl OpenChoice {
    pub fn with_lane(mut self, l: LaneId) -> Self {
        self.lane = Some(l);
        self
    }
}

/// 在候选数量 `q ∈ {U, 2U, …}`（按时段仓位倍数缩放）上取使 `q·(M(q) − E_k)` 最大者；
/// 每个候选都要过深度容量、最小数量和风控额度。
#[allow(clippy::too_many_arguments)]
pub fn best_open(
    p: &TradeParams,
    eng: &Engine,
    pair: u16,
    dir: Dir,
    layer: usize,
    size_mult: f64,
    edge_mult: f64,
    now_ms: i64,
    can_open: impl Fn(f64) -> Result<(), Reject>,
) -> Option<OpenChoice> {
    let i = pair as usize;
    let u = eng.u_quantity(i)?;
    let step = eng.qty_step(i).0.max(1);
    let meta = eng.pair_meta(i);
    let min_notional = eng.params().min_notional_usd;
    let mut best: Option<OpenChoice> = None;
    for m in 1..=p.size_grid_max {
        let raw = (u.0 as f64 * m as f64 * size_mult) as i64;
        let q = Qty((raw / step) * step);
        if q.0 < step || q.to_f64() < meta.lighter_min_base {
            continue;
        }
        let Some(ev) = eng.eval_dir(i, dir, q, now_ms) else { continue };
        if ev.notional_usd < min_notional || !ev.depth_ok || !ev.luld_ok {
            continue;
        }
        let Some(thr) = ev.thresholds_bp.get(layer).map(|t| t * edge_mult) else { continue };
        if ev.margin_bp < thr {
            continue;
        }
        if can_open(ev.notional_usd).is_err() {
            continue;
        }
        let score = ev.notional_usd * (ev.margin_bp - thr);
        if best.as_ref().map_or(true, |b| score > b.score) {
            best = Some(OpenChoice { maker_px: None, hedge_depth_usd: 0.0, qty: q, layer, margin_bp: ev.margin_bp, threshold_bp: thr, score, lane: None });
        }
    }
    best
}

/// 第一腿（慢腿）：由 lane 配置决定；`Auto` 在没有在线延迟统计前按设计默认先打 Hyperliquid。
pub fn pick_first(lane: &LaneCfg, _eng: &Engine, _pair: u16) -> Venue {
    match lane.first_leg {
        FirstLeg::Hyperliquid | FirstLeg::Auto => Venue::Hyperliquid,
        FirstLeg::Lighter => Venue::Lighter,
    }
}

/// lot 的平仓决策：止损 > 时间止损 > 止盈（目标利润随持有时间衰减，资金费有利时在整点前推迟）。
pub fn decide_close(p: &TradeParams, limits: &RiskLimits, l: &Lot, eng: &Engine, now_ms: i64, info: SessionInfo) -> Option<&'static str> {
    let i = l.pair as usize;
    let eps = eng.close_cost_bp(i, l.dir, l.qty)?;
    let (fa, fb) = eng.pair_fees(i);
    let est_close_fee_bp = fa.taker_bp + fb.taker_bp;
    let fees_open_bp = l.fees_usd / l.notional_open_usd.max(1e-9) * 1e4;
    // pnl_lot = e_open − ε_close + 累计资金费 − 已付手续费 − 预计平仓手续费
    let pnl = l.entry_edge_bp - eps + l.funding_bp - fees_open_bp - est_close_fee_bp;
    let age_ms = now_ms - l.open_ts;
    let stop = limits.s_stop(eng.sigma_x(i));
    if pnl <= -stop {
        return Some("stop");
    }
    // 时间止损：RTH 开的 lot 最长 24 小时；非交易时段开的 lot 持有到下一个开盘后 30 分钟
    // 开仓当时这一对处在什么时段：按这一对自己的时段规则判断（全天候的对永远算正常时段）
    let opened_rth = eng.session_info_of(i, l.open_ts).state.is_rth();
    if opened_rth {
        if age_ms as f64 >= p.h_max_rth_hours * 3_600_000.0 {
            return Some("time-stop");
        }
    } else if info.state.is_rth() && info.mins_since_open.map_or(false, |m| m >= p.off_hours_exit_after_open_min) && age_ms > 3_600_000 {
        return Some("time-stop");
    }
    let age_min = age_ms as f64 / 60_000.0;
    let target = p.p_floor_bp.max(p.p0_bp * (-age_min / p.tau_decay_min).exp());
    if pnl >= target {
        // 资金费感知：下一个整点资金费对该 lot 有利，且离整点不远 → 推迟到整点之后（不得违反止损）
        let (fa_r, fb_r) = eng.funding_bp_h(i);
        let rate = match l.dir {
            Dir::Plus => fa_r - fb_r,
            Dir::Minus => fb_r - fa_r,
        };
        let minutes_to_hour = 60 - ((now_ms / 60_000) % 60);
        if rate > p.funding_defer_min_bp_h && minutes_to_hour <= p.funding_defer_window_min && pnl > -stop / 2.0 {
            return None;
        }
        return Some("take-profit");
    }
    None
}

#[allow(dead_code)]
fn _v(_: Venue) {}

/// E3 挂单报价：从 Lighter 对冲价反推 Hyperliquid 的挂价（2.7.3）
pub struct MakerQuote {
    pub px: Px,
    /// 该价成交后的预期边际要求（含在线 `A_sel` 与时段倍数的 E_k）
    pub threshold_bp: f64,
    pub hedge_depth_usd: f64,
}

/// 现在不该挂的原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakerNo {
    /// 目标价已经穿过 Hyperliquid 当前盘口。对已经挂着的单，这恰恰说明对手方在打我们的价——成交正在发生，不要撤
    Crosses,
    Why(&'static str),
}

impl From<&'static str> for MakerNo {
    fn from(s: &'static str) -> Self {
        MakerNo::Why(s)
    }
}

/// 计算当前应有的挂价。`Err` 说明现在不该挂（原因用于撤单事件）：
/// - 方向 Plus（卖 A、买 B）：`P = B_ask(q)·exp((μ + E_m)/1e4)`，向上取整；
/// - 方向 Minus（买 A、卖 B）：`P = B_bid(q)·exp((μ − E_m)/1e4)`，向下取整。
pub fn maker_quote(
    p: &TradeParams,
    eng: &Engine,
    pair: u16,
    dir: Dir,
    layer: usize,
    q: Qty,
    edge_mult: f64,
    a_sel_bp: f64,
    now_ms: i64,
) -> Result<MakerQuote, MakerNo> {
    let i = pair as usize;
    let ev = eng.eval_dir(i, dir, q, now_ms).ok_or("盘口深度不足")?;
    if !ev.luld_ok {
        return Err(MakerNo::Why("距 Hyperliquid LULD 带边太近或没有收盘参考价".into()));
    }
    let base = ev.thresholds_e3_bp.get(layer).copied().ok_or("层数超限")?;
    // 用在线 A_sel 校正起步值：(C + ΔA_sel + kΔ) × 时段倍数
    let thr = (base + (a_sel_bp - eng.params().a_sel_bp) * ev.session_mult) * edge_mult;
    let mu = eng.mu(i);
    let plus = dir == Dir::Plus;
    // 对冲腿：Plus 在 Lighter 买入（吃卖盘），Minus 在 Lighter 卖出（吃买盘）
    let hedge = eng.vwap(i, Venue::Lighter, plus, q).ok_or("Lighter 对冲深度不足")?;
    let (side, raw) = if plus { (Side::Sell, hedge * ((mu + thr) / 1e4).exp()) } else { (Side::Buy, hedge * ((mu - thr) / 1e4).exp()) };
    let rule = moi_execution::PriceRule::Hl { sz_decimals: eng.pair_meta(i).hl_sz_decimals };
    let px = rule.round(raw, side);
    let (bid, ask) = eng.best_bid_ask(i, Venue::Hyperliquid).ok_or("Hyperliquid 无盘口")?;
    let pf = px.to_f64();
    // post-only：卖价必须高于买一，买价必须低于卖一，否则会被拒
    if (plus && pf <= bid) || (!plus && pf >= ask) {
        return Err(MakerNo::Crosses);
    }
    let away = if plus { 1e4 * (pf / ask).ln() } else { 1e4 * (bid / pf).ln() };
    if away > p.e3_max_away_bp {
        return Err("挂价离触价太远".into());
    }
    // 挂单不吃 Hyperliquid 的深度（我们是被动成交的一方），只有 Lighter 的对冲侧深度需要够：容量 = 深度占比上限 × 10bp 内深度
    let depth = eng.depth_usd(i, Venue::Lighter, !plus, eng.params().depth_slip_bp);
    if q.to_f64() * hedge > eng.params().depth_frac * depth {
        return Err("Lighter 对冲侧深度容量不足".into());
    }
    Ok(MakerQuote { px, threshold_bp: thr, hedge_depth_usd: depth })
}

/// E3 开仓候选：单一数量（`U × 时段仓位倍数`），通过深度、风控后给出挂价
#[allow(clippy::too_many_arguments)]
pub fn best_open_e3(
    p: &TradeParams,
    eng: &Engine,
    pair: u16,
    dir: Dir,
    layer: usize,
    size_mult: f64,
    edge_mult: f64,
    a_sel_bp: f64,
    now_ms: i64,
    can_open: impl Fn(f64) -> Result<(), Reject>,
) -> Option<OpenChoice> {
    let i = pair as usize;
    let u = eng.u_quantity(i)?;
    let step = eng.qty_step(i).0.max(1);
    let q = Qty(((u.0 as f64 * size_mult) as i64 / step) * step);
    if q.0 < step || q.to_f64() < eng.pair_meta(i).lighter_min_base {
        return None;
    }
    let mq = maker_quote(p, eng, pair, dir, layer, q, edge_mult, a_sel_bp, now_ms).ok()?;
    let notional = q.to_f64() * mq.px.to_f64();
    if notional < eng.params().min_notional_usd || can_open(notional).is_err() {
        return None;
    }
    Some(OpenChoice { maker_px: Some(mq.px), hedge_depth_usd: mq.hedge_depth_usd, qty: q, layer, margin_bp: mq.threshold_bp, threshold_bp: mq.threshold_bp, score: notional, lane: None })
}
