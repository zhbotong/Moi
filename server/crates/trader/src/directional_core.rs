//! 单所方向性策略核心（`DirectionalCore`）：首个基于通用 `BotCore` + `GlobalRisk` + `DirectionalLimits`
//! + `DirectionalBook` + `SingleLegExec` 的非套利策略实现。
//!
//! 用于端到端验证多策略架构：单市场标的、单账户保证金、允许单边 Delta、固定止盈/止损/追踪止损。

use moi_book::Book;
use moi_core::trade::{Command, LaneId, MarginView, OrderEvent, PositionUpdate, Side, Tif};
use moi_core::{Event, LinkState, Payload, Px, Qty, Venue};
use moi_execution::{SingleExecOut, SingleLegExec, SingleOrderSpec};
use moi_portfolio::{DirectionalBook, DirectionalPos};
use moi_risk::{DirectionalCtx, DirectionalLimits, GlobalRisk, GlobalRiskLimits, Kill, OrderCheckCtx};
use moi_strategy_api::{BotCore, BotCoreSnapshot, CoreControl};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectionalSignalParams {
    /// `"mean_reversion"` 或 `"momentum"`
    pub mode: String,
    pub ewma_half_life_s: f64,
    pub entry_z: f64,
    pub min_edge_bp: f64,
    pub warmup_samples: u32,
    pub order_usd: f64,
}

impl Default for DirectionalSignalParams {
    fn default() -> Self {
        Self {
            mode: "mean_reversion".into(),
            ewma_half_life_s: 120.0,
            entry_z: 2.0,
            min_edge_bp: 8.0,
            warmup_samples: 30,
            order_usd: 300.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectionalExitParams {
    pub take_profit_bp: f64,
    pub stop_loss_bp: f64,
    pub trailing_stop_bp: f64,
    pub max_hold_min: f64,
    pub cooldown_ms: i64,
}

impl Default for DirectionalExitParams {
    fn default() -> Self {
        Self {
            take_profit_bp: 15.0,
            stop_loss_bp: 25.0,
            trailing_stop_bp: 10.0,
            max_hold_min: 60.0,
            cooldown_ms: 60_000,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectionalParams {
    pub signal: DirectionalSignalParams,
    pub exit: DirectionalExitParams,
    pub policy: DirectionalLimits,
}

#[derive(Clone, Debug)]
pub struct DirectionalTarget {
    pub symbol: String,
    pub venue: Venue,
    pub qty_step: f64,
    pub enabled: bool,
}

#[derive(Default)]
struct TargetState {
    book: Book,
    connected: bool,
    last_book_ms: i64,
    ewma_px: f64,
    ewma_var_bp2: f64,
    samples: u32,
    last_sample_ms: i64,
    cooldown_until_ms: i64,
}

impl TargetState {
    fn mid(&self) -> Option<f64> {
        let (b, a) = (self.book.best_bid()?, self.book.best_ask()?);
        let (bf, af) = (b.px.to_f64(), a.px.to_f64());
        if bf > 0.0 && af > 0.0 { Some((bf + af) / 2.0) } else { None }
    }

    fn update_estimator(&mut self, mid: f64, now_ms: i64, half_life_s: f64) {
        if mid <= 0.0 {
            return;
        }
        if self.samples == 0 {
            self.ewma_px = mid;
            self.ewma_var_bp2 = 4.0; // 2bp 初始方差
            self.samples = 1;
            self.last_sample_ms = now_ms;
            return;
        }
        let dt_s = ((now_ms - self.last_sample_ms).max(1) as f64) / 1000.0;
        let alpha = 1.0 - (-dt_s * std::f64::consts::LN_2 / half_life_s.max(1.0)).exp();
        let diff_bp = 1e4 * (mid / self.ewma_px).ln();
        self.ewma_px += alpha * (mid - self.ewma_px);
        self.ewma_var_bp2 = (1.0 - alpha) * self.ewma_var_bp2 + alpha * (diff_bp * diff_bp);
        self.samples = self.samples.saturating_add(1);
        self.last_sample_ms = now_ms;
    }

    fn sigma_bp(&self) -> f64 {
        self.ewma_var_bp2.sqrt().max(1.0)
    }

    fn diff_bp(&self, mid: f64) -> f64 {
        if self.ewma_px > 0.0 && mid > 0.0 {
            1e4 * (mid / self.ewma_px).ln()
        } else {
            0.0
        }
    }
}

pub struct DirectionalCore {
    pub params: DirectionalParams,
    pub targets: Vec<DirectionalTarget>,
    pub lane: LaneId,
    pub risk: GlobalRisk,
    pub book: DirectionalBook,
    pub exec: SingleLegExec,
    states: Vec<TargetState>,
    margin: MarginView,
    flattening: bool,
    events: Vec<Value>,
}

impl DirectionalCore {
    pub fn new(params: DirectionalParams, targets: Vec<DirectionalTarget>, global_risk: GlobalRiskLimits) -> Self {
        let n = targets.len();
        Self {
            params,
            targets,
            lane: LaneId(0),
            risk: GlobalRisk::new(global_risk),
            book: DirectionalBook::new(),
            exec: SingleLegExec::new(5_000),
            states: (0..n).map(|_| TargetState::default()).collect(),
            margin: MarginView::default(),
            flattening: false,
            events: Vec::new(),
        }
    }

    fn mark_px(&self, idx: u16) -> f64 {
        self.states
            .get(idx as usize)
            .and_then(TargetState::mid)
            .or_else(|| self.book.pos(idx).map(|p| p.entry_px))
            .unwrap_or(0.0)
    }

    fn round_qty(&self, idx: usize, raw_qty: f64) -> Qty {
        let step = self.targets.get(idx).map_or(0.001, |t| t.qty_step).max(1e-8);
        let steps = (raw_qty / step).floor().max(0.0);
        Qty::from_f64(steps * step)
    }

    fn submit_close(&mut self, idx: u16, reason: &str, now_ms: i64, out: &mut Vec<Command>) {
        let Some(pos) = self.book.pos(idx).cloned() else { return };
        let Some(tgt) = self.targets.get(idx as usize) else { return };
        if self.exec.is_busy(self.lane, idx) {
            return;
        }
        let close_side = pos.side.opposite();
        let ref_px = match (close_side, self.states[idx as usize].book.best_bid(), self.states[idx as usize].book.best_ask()) {
            (Side::Buy, _, Some(a)) => a.px.to_f64() * 1.003,
            (Side::Sell, Some(b), _) => b.px.to_f64() * 0.997,
            _ => pos.entry_px,
        };
        self.exec.submit(
            SingleOrderSpec {
                lane: self.lane,
                venue: tgt.venue,
                target: idx,
                side: close_side,
                qty: pos.qty,
                limit_px: Px::from_f64(ref_px),
                tif: Tif::Ioc,
                reduce_only: true,
                reason: reason.to_string(),
            },
            now_ms,
            out,
        );
    }
}

impl BotCore for DirectionalCore {
    fn kind(&self) -> &'static str {
        "directional"
    }

    fn on_event(&mut self, ev: &Event, _out: &mut Vec<Command>) {
        if ev.pair == moi_core::PAIR_NONE {
            let up = matches!(ev.payload, Payload::Link(LinkState::Up));
            for (i, st) in self.states.iter_mut().enumerate() {
                if self.targets[i].venue == ev.venue {
                    st.connected = up;
                    if !up {
                        st.book.clear();
                    }
                }
            }
            return;
        }
        let idx = ev.pair as usize;
        let Some(st) = self.states.get_mut(idx) else { return };
        if self.targets[idx].venue != ev.venue {
            return;
        }
        match &ev.payload {
            Payload::Link(LinkState::Up) => st.connected = true,
            Payload::Link(LinkState::Down) => {
                st.connected = false;
                st.book.clear();
            }
            Payload::BookSnapshot { bids, asks, .. } => {
                st.book.replace(bids, asks);
                st.last_book_ms = ev.ts_wall_ms;
                st.connected = true;
                if let Some(mid) = st.mid() {
                    st.update_estimator(mid, ev.ts_wall_ms, self.params.signal.ewma_half_life_s);
                }
            }
            Payload::Bbo { bid, ask } => {
                st.book = st.book.overlay_bbo(*bid, *ask);
                st.last_book_ms = ev.ts_wall_ms;
                st.connected = true;
                if let Some(mid) = st.mid() {
                    st.update_estimator(mid, ev.ts_wall_ms, self.params.signal.ewma_half_life_s);
                }
            }
            Payload::BookDelta { bids, asks, .. } => {
                st.book.apply(bids, asks);
                st.last_book_ms = ev.ts_wall_ms;
                if let Some(mid) = st.mid() {
                    st.update_estimator(mid, ev.ts_wall_ms, self.params.signal.ewma_half_life_s);
                }
            }
            Payload::Ctx(_) => {}
        }
    }

    fn on_order_event(&mut self, ev: &OrderEvent, now_ms: i64, _out: &mut Vec<Command>) {
        let mut res = Vec::new();
        self.exec.on_order_event(ev, &mut res);
        for item in res {
            match item {
                SingleExecOut::Fill { lane, venue, target, side, qty, px, fee_usd, ts_ms, reduce_only, reason, .. } => {
                    if reduce_only {
                        if let Some(closed) = self.book.on_close_fill(lane, venue.id(), target, qty, px.to_f64(), fee_usd, ts_ms, &reason) {
                            self.risk.on_realized_pnl(closed.net_usd);
                            if closed.reason == "stop-loss" || closed.reason == "trailing-stop" {
                                if let Some(st) = self.states.get_mut(target as usize) {
                                    st.cooldown_until_ms = now_ms + self.params.exit.cooldown_ms;
                                }
                            }
                            self.events.push(json!({ "DirectionalClosed": closed }));
                        }
                    } else {
                        self.book.on_open_fill(lane, venue.id(), target, side, qty, px.to_f64(), fee_usd, ts_ms);
                        self.events.push(json!({
                            "DirectionalOpened": { "target": target, "side": format!("{side:?}"), "qty": qty.to_f64(), "px": px.to_f64() }
                        }));
                    }
                }
                SingleExecOut::Rejected { target, reason, .. } => {
                    self.events.push(json!({ "Alert": { "level": "P1", "msg": format!("标的 #{target} 拒单：{reason}") } }));
                }
                SingleExecOut::Completed { .. } => {}
            }
        }
    }

    fn on_position_update(&mut self, upd: &PositionUpdate) {
        self.book.ledger.set_position(upd.lane, upd.venue.id(), upd.pair, upd.size, upd.ts_ms);
    }

    fn on_margin_update(&mut self, _lane: LaneId, _venue: Venue, margin: MarginView) {
        self.margin = margin;
    }

    fn on_timer(&mut self, _token: u64, _now_ms: i64, _out: &mut Vec<Command>) {}

    fn on_tick(&mut self, now_ms: i64, day_key: i64, out: &mut Vec<Command>) {
        self.exec.on_tick(now_ms, out);

        // 1) L1 全局硬风控周期检查（单腿 1 个 MarginView）
        let unrealized = self.book.total_unrealized_usd(|i| self.mark_px(i));
        let slice = [self.margin.clone()];
        let evs = self.risk.tick_margins(day_key, self.margin.equity_usd, unrealized, &[(self.lane, slice.as_slice())]);
        for e in evs {
            self.events.push(json!({ "Risk": format!("{e:?}") }));
        }
        if self.risk.must_halt() {
            return;
        }

        // 2) 检查既有持仓退出（Kill L3 / Flatten / 止盈 / 止损 / 追踪止损 / 最长持仓）
        let open_targets: Vec<u16> = self.book.positions().map(|p| p.target).collect();
        for idx in open_targets {
            let mid = self.mark_px(idx);
            if mid <= 0.0 {
                continue;
            }
            if let Some(p) = self.book.pos_mut(idx) {
                p.update_best(mid);
            }
            let Some(pos) = self.book.pos(idx) else { continue };
            let reason = if self.flattening || self.risk.must_flatten() {
                Some("kill-flatten")
            } else {
                let pnl_bp = pos.unrealized_bp(mid);
                let hold_min = (now_ms - pos.open_ts).max(0) as f64 / 60_000.0;
                if pnl_bp <= -self.params.exit.stop_loss_bp {
                    Some("stop-loss")
                } else if pnl_bp >= self.params.exit.take_profit_bp {
                    Some("take-profit")
                } else if self.params.exit.trailing_stop_bp > 0.0
                    && pnl_bp > 0.0
                    && pos.pullback_bp(mid) >= self.params.exit.trailing_stop_bp
                {
                    Some("trailing-stop")
                } else if hold_min >= self.params.exit.max_hold_min {
                    Some("time-stop")
                } else {
                    None
                }
            };
            if let Some(r) = reason {
                self.submit_close(idx, r, now_ms, out);
            }
        }

        // 3) 检查开仓信号（需通过 L1 全局硬风控 + L2 DirectionalLimits）
        if !self.risk.allows_open() || self.flattening {
            return;
        }
        for idx in 0..self.targets.len() {
            let idx_u16 = idx as u16;
            if !self.targets[idx].enabled || self.book.pos(idx_u16).is_some() || self.exec.is_busy(self.lane, idx_u16) {
                continue;
            }
            let st = &self.states[idx];
            if !st.connected || st.samples < self.params.signal.warmup_samples || now_ms < st.cooldown_until_ms {
                continue;
            }
            let Some(mid) = st.mid() else { continue };
            let diff_bp = st.diff_bp(mid);
            let z = diff_bp / st.sigma_bp();
            if diff_bp.abs() < self.params.signal.min_edge_bp || z.abs() < self.params.signal.entry_z {
                continue;
            }
            let side = if self.params.signal.mode == "momentum" {
                if z > 0.0 { Side::Buy } else { Side::Sell }
            } else if z > 0.0 {
                Side::Sell
            } else {
                Side::Buy
            };

            let qty = self.round_qty(idx, self.params.signal.order_usd / mid);
            if qty.is_zero() {
                continue;
            }
            let add_notional = qty.to_f64() * mid;
            let gross_now = self.book.total_notional_usd(|i| self.mark_px(i));
            let margins = [self.margin.clone()];
            if self
                .risk
                .can_open(&OrderCheckCtx {
                    target: idx_u16,
                    add_notional_usd: add_notional,
                    total_notional_usd: gross_now,
                    margins: &margins,
                    margin_leverage: self.params.policy.max_leverage.max(1.0),
                })
                .is_err()
            {
                continue;
            }
            if self
                .params
                .policy
                .check(&DirectionalCtx {
                    add_notional_usd: add_notional,
                    market_notional_usd: 0.0,
                    gross_exposure_usd: gross_now,
                    equity_usd: self.margin.equity_usd,
                })
                .is_err()
            {
                continue;
            }
            let limit_px = match side {
                Side::Buy => st.book.best_ask().map_or(mid, |a| a.px.to_f64()) * 1.001,
                Side::Sell => st.book.best_bid().map_or(mid, |b| b.px.to_f64()) * 0.999,
            };
            self.exec.submit(
                SingleOrderSpec {
                    lane: self.lane,
                    venue: self.targets[idx].venue,
                    target: idx_u16,
                    side,
                    qty,
                    limit_px: Px::from_f64(limit_px),
                    tif: Tif::Ioc,
                    reduce_only: false,
                    reason: format!("signal:{}", self.params.signal.mode),
                },
                now_ms,
                out,
            );
        }
    }

    fn on_control(&mut self, ctl: CoreControl, _now_ms: i64, out: &mut Vec<Command>) {
        match ctl {
            CoreControl::Pause => self.risk.pause(),
            CoreControl::Resume => {
                self.flattening = false;
                let _ = self.risk.resume();
            }
            CoreControl::Kill(lv) => {
                let k = Kill::from_level(lv);
                self.risk.set_kill(k);
                if k >= Kill::L4 {
                    for t in &self.targets {
                        out.push(Command::CancelAll { lane: self.lane, venue: t.venue, pair: None });
                    }
                }
            }
            CoreControl::ClearKill => self.risk.clear_kill(),
            CoreControl::Flatten => {
                self.flattening = true;
                self.risk.pause();
            }
            CoreControl::DisableTarget(t) => self.risk.disable_pair(t),
            CoreControl::EnableTarget(t) => self.risk.enable_pair(t),
            CoreControl::Unfreeze { .. } | CoreControl::SetLaneEnabled { .. } | CoreControl::InjectSignal(_) => {}
        }
    }

    fn set_global_risk(&mut self, limits: GlobalRiskLimits, external_notional_usd: f64) {
        self.risk.limits = limits;
        self.risk.set_external_notional(external_notional_usd);
    }

    fn apply_hot_params(&mut self, params_json: &Value) -> Result<Vec<String>, String> {
        let next: DirectionalParams = serde_json::from_value(params_json.clone()).map_err(|e| format!("参数解析失败：{e}"))?;
        let mut pending = Vec::new();
        if (next.signal.ewma_half_life_s - self.params.signal.ewma_half_life_s).abs() > 1e-9 {
            pending.push("signal.ewma_half_life_s".into());
        }
        if next.signal.warmup_samples != self.params.signal.warmup_samples {
            pending.push("signal.warmup_samples".into());
        }
        self.params.signal.mode = next.signal.mode;
        self.params.signal.entry_z = next.signal.entry_z;
        self.params.signal.min_edge_bp = next.signal.min_edge_bp;
        self.params.signal.order_usd = next.signal.order_usd;
        self.params.exit = next.exit;
        self.params.policy = next.policy;
        Ok(pending)
    }

    fn stop_flat(&self, _now_ms: i64) -> bool {
        self.book.positions().next().is_none() && !self.exec.has_inflight()
    }

    fn snapshot(&self, _now_ms: i64) -> BotCoreSnapshot {
        let notional = self.book.total_notional_usd(|i| self.mark_px(i));
        let unrealized = self.book.total_unrealized_usd(|i| self.mark_px(i));
        let positions: Vec<Value> = self
            .book
            .positions()
            .map(|p| {
                let mid = self.mark_px(p.target);
                json!({
                    "target": p.target,
                    "symbol": self.targets.get(p.target as usize).map(|t| t.symbol.as_str()).unwrap_or(""),
                    "side": format!("{:?}", p.side),
                    "qty": p.qty.to_f64(),
                    "entry_px": p.entry_px,
                    "mark_px": mid,
                    "unrealized_usd": p.unrealized_usd(mid),
                    "unrealized_bp": p.unrealized_bp(mid),
                })
            })
            .collect();
        BotCoreSnapshot {
            strategy_kind: "directional".into(),
            notional_usd: notional,
            realized_today_usd: self.book.realized_usd_today,
            realized_total_usd: self.book.realized_usd_total,
            unrealized_usd: unrealized,
            paused: self.risk.paused(),
            kill: format!("{:?}", self.risk.kill()),
            open_positions: positions.len(),
            detail: json!({ "positions": positions, "margin": self.margin }),
        }
    }

    fn persist_state(&self) -> Option<Value> {
        Some(json!({ "positions": self.book.snapshot_positions() }))
    }

    fn restore_state(&mut self, state: Value) -> Result<(), String> {
        let list: Vec<DirectionalPos> = if let Some(arr) = state.get("positions") {
            serde_json::from_value(arr.clone()).map_err(|e| format!("恢复方向性持仓失败：{e}"))?
        } else {
            Vec::new()
        };
        self.book.restore_positions(list);
        Ok(())
    }

    fn drain_events(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::{DoneReason, OrderEventKind};
    use moi_core::Level;

    fn snap_event(ts: i64, bid: f64, ask: f64) -> Event {
        Event {
            ts_mono_ns: 0,
            ts_wall_ms: ts,
            ts_exch_ms: Some(ts),
            venue: Venue::Hyperliquid,
            pair: 0,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(bid), qty: Qty::from_f64(100.0) }],
                asks: vec![Level { px: Px::from_f64(ask), qty: Qty::from_f64(100.0) }],
                nonce: None,
            },
        }
    }

    #[test]
    fn directional_mean_reversion_opens_on_single_venue_and_takes_profit() {
        let mut params = DirectionalParams::default();
        params.signal.warmup_samples = 5;
        params.signal.entry_z = 1.5;
        params.signal.min_edge_bp = 10.0;
        params.signal.order_usd = 500.0;
        params.exit.take_profit_bp = 12.0;

        let mut core = DirectionalCore::new(
            params,
            vec![DirectionalTarget { symbol: "BTC".into(), venue: Venue::Hyperliquid, qty_step: 0.001, enabled: true }],
            GlobalRiskLimits::default(),
        );
        core.on_margin_update(LaneId(0), Venue::Hyperliquid, MarginView { equity_usd: 5000.0, margin_used_usd: 0.0, available_usd: 5000.0 });
        let mut cmds = vec![];
        core.on_control(CoreControl::Resume, 1000, &mut cmds);

        // 预热在 100.00 附近
        for i in 0..6 {
            core.on_event(&snap_event(1000 + i * 1000, 99.99, 100.01), &mut cmds);
        }
        // 突然拉升 +30bp → mean_reversion 触发做空
        core.on_event(&snap_event(8000, 100.29, 100.31), &mut cmds);
        core.on_tick(8000, 1, &mut cmds);
        assert_eq!(cmds.len(), 1, "单边策略应通过 L1 全局风控并下空单");
        let cid = match &cmds[0] {
            Command::Place(r) => {
                assert_eq!(r.side, Side::Sell);
                assert!(!r.reduce_only);
                r.cid
            }
            _ => unreachable!(),
        };
        // 成交空单
        core.on_order_event(&OrderEvent { ts_ms: 8100, cid, kind: OrderEventKind::Fill { qty: Qty::from_f64(4.985), px: Px::from_f64(100.29), fee_usd: 0.05 } }, 8100, &mut cmds);
        core.on_order_event(&OrderEvent { ts_ms: 8100, cid, kind: OrderEventKind::Done { reason: DoneReason::Filled } }, 8100, &mut cmds);
        assert_eq!(core.snapshot(8100).open_positions, 1);

        // 价格回归至 100.05（盈利 > 20bp > 12bp）→ 触发止盈平仓
        cmds.clear();
        core.on_event(&snap_event(10_000, 100.04, 100.06), &mut cmds);
        core.on_tick(10_000, 1, &mut cmds);
        let close_cid = match &cmds[0] {
            Command::Place(r) => {
                assert_eq!(r.side, Side::Buy);
                assert!(r.reduce_only);
                r.cid
            }
            _ => unreachable!(),
        };
        core.on_order_event(&OrderEvent { ts_ms: 10_100, cid: close_cid, kind: OrderEventKind::Fill { qty: Qty::from_f64(4.985), px: Px::from_f64(100.06), fee_usd: 0.05 } }, 10_100, &mut cmds);
        core.on_order_event(&OrderEvent { ts_ms: 10_100, cid: close_cid, kind: OrderEventKind::Done { reason: DoneReason::Filled } }, 10_100, &mut cmds);
        assert!(core.stop_flat(10_100));
        assert!(core.book.realized_usd_total > 1.0);
        assert!(core.risk.realized_today_usd > 1.0);
    }
}
