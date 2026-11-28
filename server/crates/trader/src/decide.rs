//! 决策：开仓（C.3 + 2.5）、lot 平仓（C.4）、第一腿选择。

use crate::params::TradeParams;
use moi_accounts::{FirstLeg, LaneCfg};
use moi_core::trade::{Dir, LaneId, Side};
use moi_core::{bp_ln, Qty, Venue};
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
    if !room.is_finite() { return q; }
    let i = pair as usize;
    let px = [Venue::Hyperliquid, Venue::Lighter].into_iter()
        .filter_map(|v| eng.best_bid_ask(i, v).map(|(_, ask)| ask)).fold(0.0, f64::max)
        * ((p.guard.slip_cap_bp.max(p.first_leg_tol_bp) + 1.0) / 1e4).exp();
    if px <= 0.0 || !room.is_finite() { return Qty::ZERO; }
    let step = eng.qty_step(i).0.max(1);
    let cap = Qty::from_f64(room.max(0.0) / px).0 / step * step;
    Qty(q.0.min(cap))
}

/// 在候选数量（含模板网格与按盘口深度自动缩量后的候选）上取使 `q·(M(q) − E_k)` 最大者；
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
    let pair_max_order = meta.overrides.max_order_usd.unwrap_or(f64::INFINITY);
    let max_order_usd = p.sizing.as_ref().map_or(f64::INFINITY, |s| s.max_order_usd).min(pair_max_order);
    let mut candidates: Vec<Qty> = Vec::with_capacity(p.size_grid_max + 5);
    for m in 1..=p.size_grid_max {
        let raw = (u.0 as f64 * m as f64 * size_mult) as i64;
        candidates.push(capped_qty(p, eng, pair, Qty((raw / step) * step), max_order_usd));
    }
    // 盘口深度或剩余额度小于单笔上限时自动向下缩量，避免因固定规模超深度而直接错失机会
    let (sa, sb) = dir.open_sides();
    let slip = eng.params().depth_slip_bp;
    let da = eng.depth_usd(i, Venue::Hyperliquid, sa == Side::Sell, slip);
    let db = eng.depth_usd(i, Venue::Lighter, sb == Side::Sell, slip);
    let cap_usd = (eng.params().depth_frac * da.min(db) * 0.99).min(max_order_usd);
    if let (Some(ma), Some(mb)) = (eng.mid(i, Venue::Hyperliquid), eng.mid(i, Venue::Lighter)) {
        let mid_ref = (ma + mb) / 2.0;
        if mid_ref > 0.0 && cap_usd.is_finite() && cap_usd >= min_notional {
            let cap_q = Qty(((cap_usd / mid_ref * moi_core::SCALE as f64).floor() as i64 / step) * step);
            candidates.push(capped_qty(p, eng, pair, cap_q, max_order_usd));
        }
    }
    if p.sizing.is_some() || max_order_usd.is_finite() {
        for frac in [0.75, 0.5, 0.25] {
            let raw = (u.0 as f64 * size_mult * frac) as i64;
            candidates.push(capped_qty(p, eng, pair, Qty((raw / step) * step), max_order_usd));
        }
    }
    candidates.sort_by_key(|q| std::cmp::Reverse(q.0));
    candidates.dedup();
    let mut best: Option<OpenChoice> = None;
    for q in candidates {
        if q.0 < step || q.to_f64() < meta.lighter_min_base {
            continue;
        }
        let Some(ev) = eng.eval_dir(i, dir, q, now_ms) else { continue };
        if ev.notional_usd < min_notional || !ev.depth_ok || !ev.luld_ok || !ev.entry_edge_ok || !ev.cost_ratio_ok {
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

/// 第一腿（慢腿 / 薄腿）：`Auto` 根据配置往返延迟、当次执行方向的两所深度与点差动态选择。
/// 当两所延迟悬殊（`lat_hi >= 3 * lat_lo && lat_hi - lat_lo >= 200`）时恒先打慢腿（未成交零敞口，
/// 成交后快腿迅速对冲）；延迟接近时优先先打深度明显更薄的一侧，深度接近时先打延迟更高或点差更宽的一侧。
pub fn pick_first(lane: &LaneCfg, eng: &Engine, pair: u16, dir: Dir, is_close: bool, p: &TradeParams) -> Venue {
    match lane.first_leg {
        FirstLeg::Hyperliquid => Venue::Hyperliquid,
        FirstLeg::Lighter => Venue::Lighter,
        FirstLeg::Auto => {
            let lat_a = p.latency_hl_ms.max(0);
            let lat_b = p.latency_lighter_ms.max(0);
            let (lat_hi, lat_lo, slow_venue) = if lat_a >= lat_b {
                (lat_a, lat_b, Venue::Hyperliquid)
            } else {
                (lat_b, lat_a, Venue::Lighter)
            };
            if lat_hi >= lat_lo.saturating_mul(3) && lat_hi - lat_lo >= 200 {
                return slow_venue;
            }
            let i = pair as usize;
            let (sa, sb) = if is_close { dir.close_sides() } else { dir.open_sides() };
            let slip = eng.params().depth_slip_bp;
            let da = eng.depth_usd(i, Venue::Hyperliquid, sa == Side::Sell, slip);
            let db = eng.depth_usd(i, Venue::Lighter, sb == Side::Sell, slip);
            if da > 0.0 && db > 0.0 {
                if da < db * 0.5 {
                    return Venue::Hyperliquid;
                }
                if db < da * 0.5 {
                    return Venue::Lighter;
                }
            }
            if lat_a != lat_b {
                return slow_venue;
            }
            let sp_a = eng.spread_bp(i, Venue::Hyperliquid).unwrap_or(0.0);
            let sp_b = eng.spread_bp(i, Venue::Lighter).unwrap_or(0.0);
            if sp_b > sp_a { Venue::Lighter } else { Venue::Hyperliquid }
        }
    }
}

/// 计算一个 lot 当前的即时净盈亏（bp）与止损线（bp），供平仓决策和止损防插针确认共用。
pub fn lot_pnl_and_stop(l: &Lot, eng: &Engine, limits: &RiskLimits) -> Option<(f64, f64)> {
    let i = l.pair as usize;
    let eps = eng.close_cost_bp(i, l.dir, l.qty)?;
    let (fa, fb) = eng.pair_fees(i);
    let est_close_fee_bp = fa.taker_bp + fb.taker_bp;
    let fees_open_bp = l.fees_usd / l.notional_open_usd.max(1e-9) * 1e4;
    let pnl = l.entry_edge_bp - eps + l.funding_bp - fees_open_bp - est_close_fee_bp;
    let stop = limits.s_stop(eng.sigma_x(i));
    Some((pnl, stop))
}

/// lot 的平仓决策：止损 > 时间止损（有利资金费可适度延展）> 止盈（结合 x−μ 均值回归程度、时间衰减与同向库存偏斜，资金费有利时在整点前推迟）。
#[allow(dead_code)]
pub fn decide_close(p: &TradeParams, limits: &RiskLimits, l: &Lot, eng: &Engine, now_ms: i64, info: SessionInfo) -> Option<&'static str> {
    decide_close_with_inventory(p, limits, l, eng, now_ms, info, 1)
}

/// 带同向持仓数 `same_dir_lots` 的平仓决策：当同方向开仓笔数 `> 1` 时，按 `(same_dir_lots - 1) * inventory_skew_bp`
/// 降低衰减止盈目标（下限仍锁定在 `p.p_floor_bp`），加快重仓品种的库存周转。
pub fn decide_close_with_inventory(
    p: &TradeParams,
    limits: &RiskLimits,
    l: &Lot,
    eng: &Engine,
    now_ms: i64,
    info: SessionInfo,
    same_dir_lots: usize,
) -> Option<&'static str> {
    let i = l.pair as usize;
    let (pnl, stop) = lot_pnl_and_stop(l, eng, limits)?;
    let age_ms = now_ms - l.open_ts;
    if pnl <= -stop {
        return Some("stop");
    }
    let (fa_r, fb_r) = eng.funding_bp_h(i);
    let rate = match l.dir {
        Dir::Plus => fa_r - fb_r,
        Dir::Minus => fb_r - fa_r,
    };
    // 时间止损：RTH 开的 lot 最长 h_max_rth_hours；非交易时段开的 lot 持有到下一个开盘后 N 分钟。
    // 若当前净资金费明显有利且未深套，则软化时间止损（最多延长至 2× h_max_rth_hours），避免在正 carry 仓位上强行吃点差割肉。
    let opened_rth = eng.session_info_of(i, l.open_ts).state.is_rth();
    let time_due = if opened_rth {
        age_ms as f64 >= p.h_max_rth_hours * 3_600_000.0
    } else {
        info.state.is_rth() && info.mins_since_open.map_or(false, |m| m >= p.off_hours_exit_after_open_min) && age_ms > 3_600_000
    };
    let carry_favors_hold = p.funding_defer_min_bp_h > 0.0
        && rate > p.funding_defer_min_bp_h
        && pnl > -stop / 2.0
        && (age_ms as f64) < p.h_max_rth_hours * 2.0 * 3_600_000.0;
    if time_due && !carry_favors_hold {
        return Some("time-stop");
    }
    let p_floor = eng.pair_meta(i).overrides.p_floor_bp.unwrap_or(p.p_floor_bp);
    let age_min = age_ms as f64 / 60_000.0;
    let skew_bp = if p.inventory_skew_bp > 0.0 && same_dir_lots > 1 {
        (same_dir_lots - 1) as f64 * p.inventory_skew_bp
    } else {
        0.0
    };
    let decayed_target = p_floor.max(p.p0_bp * (-age_min / p.tau_decay_min).exp() - skew_bp);
    // 价差相对中枢 μ 的剩余偏离：<= 0 表示已回归穿过 μ
    let rem_dev = eng.mid(i, Venue::Hyperliquid).zip(eng.mid(i, Venue::Lighter)).map(|(ma, mb)| {
        let x = bp_ln(ma, mb);
        let mu = eng.mu(i);
        match l.dir {
            Dir::Plus => x - mu,
            Dir::Minus => mu - x,
        }
    });
    let reverted = rem_dev.is_some_and(|d| d <= 0.0);
    let target = if reverted { p_floor } else { decayed_target };
    if pnl >= target {
        // 尚未回归到 μ 且此刻同方向仍高于 L0 开仓阈值：继续持有等回归，避免刚止盈下个 tick 又立刻重开白交手续费
        if !reverted && age_min < p.tau_decay_min {
            if let Some(ev) = eng.eval_dir(i, l.dir, l.qty, now_ms) {
                if ev.thresholds_bp.first().is_some_and(|t0| ev.margin_bp >= *t0) {
                    return None;
                }
            }
        }
        // 资金费感知：下一个整点资金费对该 lot 有利，且离整点不远 → 推迟到整点之后（不得违反止损）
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
