//! Pre-trade cost bounds and retry pacing. Neither policy can postpone an owned hedge.
use super::*;
use moi_core::Px;

/// Conservative per-unit proceeds from closing a slice, including actual entry fees
/// and pro-rata accrued funding (divided by `qty_open`, so slices sum to exactly 1x funding).
fn close_net_unit(l: &Lot, a: f64, b: f64, fees: (f64, f64)) -> f64 {
    let gross = match l.dir {
        Dir::Plus => l.px_a_open - a + b - l.px_b_open,
        Dir::Minus => a - l.px_a_open + l.px_b_open - b,
    };
    let q = l.qty_open.to_f64().max(1e-9);
    gross - l.fees_usd / q - (a * fees.0 + b * fees.1) / 1e4 + l.funding_bp / 1e4 * l.notional_open_usd / q
}

pub(super) fn profit_limit(p: &TradeParams, l: &Lot, eng: &Engine, first: Venue, qty: Qty, normal: f64, now: i64) -> Option<(Px, serde_json::Value)> {
    let second = other(first);
    let (a_side, b_side) = l.dir.close_sides();
    let first_side = if first == Venue::Hyperliquid { a_side } else { b_side };
    let second_side = if second == Venue::Hyperliquid { a_side } else { b_side };
    let current_first = eng.vwap(l.pair as usize, first, first_side == Side::Buy, qty)?;
    let current_second = eng.vwap(l.pair as usize, second, second_side == Side::Buy, qty)?;
    let sigma = eng.sigma_1s(l.pair as usize).max(0.0);
    // 止盈预算使用常态补腿滑点预留（tp_hedge_reserve_bp）+ 第二腿往返延迟波动缓冲
    // （第一腿已有自身限价保护，敞口风险仅在第二腿对冲往返期间）
    let hedge_slip = p.tp_hedge_reserve_bp.max(0.0);
    let second_lat_ms = if second == Venue::Hyperliquid { p.latency_hl_ms } else { p.latency_lighter_ms };
    let latency_buffer = sigma * (second_lat_ms.max(0) as f64 / 1000.0).sqrt();
    let reserve = hedge_slip + latency_buffer;
    let second_bound = current_second * (1.0 + if second_side == Side::Buy { reserve } else { -reserve } / 1e4);
    let (fa, fb) = eng.pair_fees(l.pair as usize);
    let fees = (fa.taker_bp, fb.taker_bp);
    // The decaying target triggers a take-profit decision; p_floor is the minimum
    // acceptable net return after consuming the execution budget.
    let p_floor = eng.pair_meta(l.pair as usize).overrides.p_floor_bp.unwrap_or(p.p_floor_bp);
    let trigger_target_bp = p_floor
        .max(p.p0_bp * (-((now - l.open_ts).max(0) as f64 / 60_000.0) / p.tau_decay_min).exp());
    let target_bp = p_floor;
    let floor_unit = target_bp / 1e4 * l.notional_open_usd / l.qty_open.to_f64().max(1e-9);
    // An earlier slice may have slipped beyond its budget. Carry its shortfall
    // into the remaining quantity instead of calling a loss-making final lot a TP.
    let past_net = if l.close_qty > 0.0 {
        close_net_unit(l, l.close_a_cost / l.close_qty, l.close_b_cost / l.close_qty, (0.0, 0.0)) * l.close_qty - l.close_fees_usd
    } else {
        0.0
    };
    let carried_shortfall = (floor_unit * l.close_qty - past_net).max(0.0);
    let target_unit = floor_unit + carried_shortfall / l.qty.to_f64().max(1e-9);
    let net = |px| {
        if first == Venue::Hyperliquid {
            close_net_unit(l, px, second_bound, fees)
        } else {
            close_net_unit(l, second_bound, px, fees)
        }
    };
    let slope = net(1.0) - net(0.0);
    if slope.abs() < 1e-9 || second_bound <= 0.0 {
        return None;
    }
    let bound = (target_unit - net(0.0)) / slope;
    let limit = if first_side == Side::Buy { normal.min(bound) } else { normal.max(bound) };
    if !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let rounded = EngQuotes(eng).rule(l.pair, first).round(limit, first_side);
    // Budget must leave an executable first leg at the observed depth; never submit a
    // knowingly non-marketable IOC merely to report another no-fill.
    if (first_side == Side::Buy && rounded.to_f64() < current_first - 1e-9) || (first_side == Side::Sell && rounded.to_f64() > current_first + 1e-9) {
        return None;
    }
    let planned = net(rounded.to_f64()) * qty.to_f64();
    if planned + 1e-8 < target_unit * qty.to_f64() {
        return None;
    }
    Some((
        rounded,
        serde_json::json!({"stage":"close_budget", "mode":"taker", "lot":l.id, "pair":l.pair,
        "qty":qty.to_f64(), "trigger_target_bp":trigger_target_bp, "target_bp":target_bp, "target_usd":target_unit * qty.to_f64(),
        "planned_net_usd":planned, "carried_shortfall_usd":carried_shortfall, "hedge_slip_bp":hedge_slip, "latency_buffer_bp":latency_buffer,
        "first_limit":rounded.to_f64(), "second_price_bound":second_bound}),
    ))
}

/// Hyperliquid 第一腿被动挂单（Post-Only ALO）止盈定价：
/// 挂在 HL 本侧盘口最优价（买挂买一、卖挂卖一），严格不穿越对手盘且按 HL Maker 费率 + Lighter Taker 费率满足净利下限。
pub(super) fn profit_limit_maker(p: &TradeParams, l: &Lot, eng: &Engine, qty: Qty, now: i64) -> Option<(Px, serde_json::Value)> {
    let first = Venue::Hyperliquid;
    let second = Venue::Lighter;
    let (first_side, second_side) = l.dir.close_sides();
    let (bid, ask) = eng.best_bid_ask(l.pair as usize, first)?;
    if !(bid > 0.0 && ask > bid) {
        return None;
    }
    let current_second = eng.vwap(l.pair as usize, second, second_side == Side::Buy, qty)?;
    let sigma = eng.sigma_1s(l.pair as usize).max(0.0);
    let hedge_slip = p.tp_hedge_reserve_bp.max(0.0);
    let latency_buffer = sigma * (p.latency_lighter_ms.max(0) as f64 / 1000.0).sqrt();
    let reserve = hedge_slip + latency_buffer;
    let second_bound = current_second * (1.0 + if second_side == Side::Buy { reserve } else { -reserve } / 1e4);
    let (fa, fb) = eng.pair_fees(l.pair as usize);
    let fees = (fa.maker_bp, fb.taker_bp);
    let p_floor = eng.pair_meta(l.pair as usize).overrides.p_floor_bp.unwrap_or(p.p_floor_bp);
    let trigger_target_bp = p_floor
        .max(p.p0_bp * (-((now - l.open_ts).max(0) as f64 / 60_000.0) / p.tau_decay_min).exp());
    let target_bp = p_floor;
    let floor_unit = target_bp / 1e4 * l.notional_open_usd / l.qty_open.to_f64().max(1e-9);
    let past_net = if l.close_qty > 0.0 {
        close_net_unit(l, l.close_a_cost / l.close_qty, l.close_b_cost / l.close_qty, (0.0, 0.0)) * l.close_qty - l.close_fees_usd
    } else {
        0.0
    };
    let carried_shortfall = (floor_unit * l.close_qty - past_net).max(0.0);
    let target_unit = floor_unit + carried_shortfall / l.qty.to_f64().max(1e-9);
    let passive_raw = if first_side == Side::Buy { bid } else { ask };
    let rounded = EngQuotes(eng).rule(l.pair, first).round(passive_raw, first_side);
    let rpx = rounded.to_f64();
    // 严格校验 Post-Only 不穿盘
    if (first_side == Side::Buy && rpx >= ask - 1e-9) || (first_side == Side::Sell && rpx <= bid + 1e-9) {
        return None;
    }
    let planned = close_net_unit(l, rpx, second_bound, fees) * qty.to_f64();
    if planned + 1e-8 < target_unit * qty.to_f64() {
        return None;
    }
    Some((
        rounded,
        serde_json::json!({"stage":"close_budget", "mode":"maker", "lot":l.id, "pair":l.pair,
        "qty":qty.to_f64(), "trigger_target_bp":trigger_target_bp, "target_bp":target_bp, "target_usd":target_unit * qty.to_f64(),
        "planned_net_usd":planned, "carried_shortfall_usd":carried_shortfall, "hedge_slip_bp":hedge_slip, "latency_buffer_bp":latency_buffer,
        "first_limit":rpx, "second_price_bound":second_bound}),
    ))
}

/// Taker 止盈平仓所需的第二腿滑点 + 延迟波动预留（bp），与 `profit_limit` 保持完全一致。
pub(super) fn taker_close_reserve_bp(p: &TradeParams, eng: &Engine, pair: u16, second: Venue) -> f64 {
    let sigma = eng.sigma_1s(pair as usize).max(0.0);
    let second_lat_ms = if second == Venue::Hyperliquid { p.latency_hl_ms } else { p.latency_lighter_ms };
    p.tp_hedge_reserve_bp.max(0.0) + sigma * (second_lat_ms.max(0) as f64 / 1000.0).sqrt()
}

/// 校验一张已在 HL 簿上挂出的 Maker 止盈单（固定挂单价 `resting_px`）在当前 Lighter 盘口下是否仍满足净利底线；
/// 若 Lighter 价格已朝不利方向移动导致成交后对冲将跌破 `p_floor_bp`（甚至亏损），应立刻撤掉陈旧挂单防止逆向选择。
pub(super) fn maker_resting_net_ok(p: &TradeParams, l: &Lot, eng: &Engine, resting_px: Px, qty: Qty) -> bool {
    let second = Venue::Lighter;
    let (_, second_side) = l.dir.close_sides();
    let Some(current_second) = eng.vwap(l.pair as usize, second, second_side == Side::Buy, qty) else {
        return false;
    };
    let reserve = taker_close_reserve_bp(p, eng, l.pair, second);
    let second_bound = current_second * (1.0 + if second_side == Side::Buy { reserve } else { -reserve } / 1e4);
    let (fa, fb) = eng.pair_fees(l.pair as usize);
    let fees = (fa.maker_bp, fb.taker_bp);
    let p_floor = eng.pair_meta(l.pair as usize).overrides.p_floor_bp.unwrap_or(p.p_floor_bp);
    let floor_unit = p_floor / 1e4 * l.notional_open_usd / l.qty_open.to_f64().max(1e-9);
    let past_net = if l.close_qty > 0.0 {
        close_net_unit(l, l.close_a_cost / l.close_qty, l.close_b_cost / l.close_qty, (0.0, 0.0)) * l.close_qty - l.close_fees_usd
    } else {
        0.0
    };
    let carried_shortfall = (floor_unit * l.close_qty - past_net).max(0.0);
    let target_unit = floor_unit + carried_shortfall / l.qty.to_f64().max(1e-9);
    let planned = close_net_unit(l, resting_px.to_f64(), second_bound, fees) * qty.to_f64();
    planned + 1e-8 >= target_unit * qty.to_f64()
}

#[derive(Clone, Debug, Default)]
pub(super) struct NoFillRetry {
    pub failures: u32,
    pub last_ms: i64,
    pub limit: f64,
    pub qty: i64,
}

impl NoFillRetry {
    pub fn record(&mut self, now: i64, spec: &IntentSpec) {
        if now - self.last_ms > 60_000 {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        self.last_ms = now;
        self.limit = spec.first_limit.to_f64();
        self.qty = spec.qty.0;
    }

    pub fn permits(&self, now: i64, spec: &IntentSpec) -> bool {
        let age = now.saturating_sub(self.last_ms);
        if age < 1500 {
            return false;
        }
        let delay = (1500i64.saturating_mul(1 << self.failures.min(4))).min(15_000);
        let changed = self.limit > 0.0
            && ((spec.first_limit.to_f64() / self.limit).ln().abs() * 1e4 >= 1.0
                || (spec.qty.0 as f64 - self.qty as f64).abs() >= self.qty.max(1) as f64 * 0.1);
        age >= delay || changed
    }
}

/// Separate opening direction and ordinary closing retries; safety exits never enter this map.
pub(super) fn retry_key(spec: &IntentSpec) -> Option<(LaneId, u16, u8)> {
    match &spec.kind {
        IntentKind::Open { .. } if spec.mode == ExecMode::Taker => Some((spec.lane, spec.pair, if spec.dir == Dir::Plus { 0 } else { 1 })),
        IntentKind::Close { reason, .. } if reason == "take-profit" => Some((spec.lane, spec.pair, if spec.dir == Dir::Plus { 2 } else { 3 })),
        _ => None,
    }
}
