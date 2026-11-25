//! 决策：开仓（C.3 + 2.5）、lot 平仓（C.4）、第一腿选择。

use crate::params::TradeParams;
use moi_accounts::{FirstLeg, LaneCfg};
use moi_core::trade::{Dir, LaneId};
use moi_core::{Qty, Venue};
use moi_portfolio::Lot;
use moi_risk::{Reject, RiskLimits};
use moi_strategy::{Engine, SessionInfo};

#[derive(Clone, Debug)]
pub struct OpenChoice {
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

/// 给限价 / 守护滑点留出余量，两侧都按较高价格折算单笔上限。
pub(crate) fn capped_qty(p: &TradeParams, eng: &Engine, pair: u16, q: Qty, room: f64) -> Qty {
    if p.sizing.is_none() { return q; }
    let i = pair as usize;
    let px = [Venue::Hyperliquid, Venue::Lighter].into_iter()
        .filter_map(|v| eng.best_bid_ask(i, v).map(|(_, ask)| ask)).fold(0.0, f64::max)
        * ((p.guard.slip_cap_bp.max(p.first_leg_tol_bp) + 1.0) / 1e4).exp();
    if px <= 0.0 || !room.is_finite() { return Qty::ZERO; }
    let step = eng.qty_step(i).0.max(1);
    let cap = Qty::from_f64(room.max(0.0) / px).0 / step * step;
    Qty(q.0.min(cap))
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
        let q = capped_qty(p, eng, pair, Qty((raw / step) * step), p.sizing.as_ref().map_or(f64::INFINITY, |s| s.max_order_usd));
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
            best = Some(OpenChoice { qty: q, layer, margin_bp: ev.margin_bp, threshold_bp: thr, score, lane: None });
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
