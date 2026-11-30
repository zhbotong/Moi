//! Agent 信号驱动策略核心（`AgentSignalCore`）：
//! 慢周期 Agent 通过 `CoreControl::InjectSignal(Value)` 异步注入方向性信号（`long` / `short` / `flat`、置信度与 TTL），
//! 热路径由纯确定性 Rust 引擎结合实时盘口、硬止盈/止损/追踪止损、`GlobalRisk` 与 `DirectionalLimits` 执行。

use crate::directional_core::{DirectionalExitParams, DirectionalTarget};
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
pub struct AgentSignalCfg {
    pub min_confidence: f64,
    pub default_ttl_ms: i64,
    /// `"hold"`（到期不再开新仓，已有仓位按 TP/SL 管理）或 `"flatten"`（到期平仓）
    pub on_expiry_action: String,
    pub order_usd: f64,
    pub allow_flip: bool,
}

impl Default for AgentSignalCfg {
    fn default() -> Self {
        Self {
            min_confidence: 0.65,
            default_ttl_ms: 15 * 60 * 1000,
            on_expiry_action: "hold".into(),
            order_usd: 300.0,
            allow_flip: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSignalParams {
    pub signal: AgentSignalCfg,
    pub exit: DirectionalExitParams,
    pub policy: DirectionalLimits,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InjectedSignal {
    pub symbol: String,
    pub bias: String,
    pub confidence: f64,
    #[serde(default)]
    pub ttl_ms: Option<i64>,
    #[serde(default = "default_scale")]
    pub max_notional_scale: f64,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub source: String,
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Clone, Debug)]
struct ActiveSignal {
    bias: String,
    confidence: f64,
    scale: f64,
    received_ms: i64,
    expires_at_ms: i64,
    rationale: String,
    source: String,
}

#[derive(Default)]
struct TargetState {
    book: Book,
    connected: bool,
    last_book_ms: i64,
    cooldown_until_ms: i64,
    active_signal: Option<ActiveSignal>,
}

impl TargetState {
    fn mid(&self) -> Option<f64> {
        let (b, a) = (self.book.best_bid()?, self.book.best_ask()?);
        let (bf, af) = (b.px.to_f64(), a.px.to_f64());
        if bf > 0.0 && af > 0.0 {
            Some((bf + af) / 2.0)
        } else {
            None
        }
    }
}

pub struct AgentSignalCore {
    pub params: AgentSignalParams,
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

impl AgentSignalCore {
    pub fn new(params: AgentSignalParams, targets: Vec<DirectionalTarget>, global_risk: GlobalRiskLimits) -> Self {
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

    fn handle_inject_signal(&mut self, val: Value, now_ms: i64) {
        let parsed: InjectedSignal = match serde_json::from_value(val) {
            Ok(s) => s,
            Err(e) => {
                self.events.push(json!({ "AgentSignalRejected": { "reason": format!("信号格式无效：{e}") } }));
                return;
            }
        };
        let bias = parsed.bias.trim().to_ascii_lowercase();
        if !matches!(bias.as_str(), "long" | "short" | "flat") {
            self.events.push(json!({ "AgentSignalRejected": { "symbol": parsed.symbol, "reason": "bias 必须为 long / short / flat" } }));
            return;
        }
        let Some(idx) = self.targets.iter().position(|t| t.symbol.eq_ignore_ascii_case(&parsed.symbol)) else {
            self.events.push(json!({ "AgentSignalRejected": { "symbol": parsed.symbol, "reason": "标的未在当前 Bot 的目标列表中" } }));
            return;
        };
        let ttl = parsed.ttl_ms.unwrap_or(self.params.signal.default_ttl_ms).clamp(5_000, 24 * 3600 * 1000);
        self.states[idx].active_signal = Some(ActiveSignal {
            bias: bias.clone(),
            confidence: parsed.confidence.clamp(0.0, 1.0),
            scale: parsed.max_notional_scale.clamp(0.1, 1.0),
            received_ms: now_ms,
            expires_at_ms: now_ms + ttl,
            rationale: parsed.rationale,
            source: parsed.source,
        });
        self.events.push(json!({
            "AgentSignalReceived": {
                "symbol": parsed.symbol,
                "bias": bias,
                "confidence": parsed.confidence,
                "ttl_ms": ttl,
            }
        }));
    }
}

impl BotCore for AgentSignalCore {
    fn kind(&self) -> &'static str {
        "agent_signal"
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
            }
            Payload::Bbo { bid, ask } => {
                st.book = st.book.overlay_bbo(*bid, *ask);
                st.last_book_ms = ev.ts_wall_ms;
                st.connected = true;
            }
            Payload::BookDelta { bids, asks, .. } => {
                st.book.apply(bids, asks);
                st.last_book_ms = ev.ts_wall_ms;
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
                            self.events.push(json!({ "AgentSignalClosed": closed }));
                        }
                    } else {
                        self.book.on_open_fill(lane, venue.id(), target, side, qty, px.to_f64(), fee_usd, ts_ms);
                        self.events.push(json!({
                            "AgentSignalOpened": { "target": target, "side": format!("{side:?}"), "qty": qty.to_f64(), "px": px.to_f64() }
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

        let unrealized = self.book.total_unrealized_usd(|i| self.mark_px(i));
        let slice = [self.margin.clone()];
        let evs = self.risk.tick_margins(day_key, self.margin.equity_usd, unrealized, &[(self.lane, slice.as_slice())]);
        for e in evs {
            self.events.push(json!({ "Risk": format!("{e:?}") }));
        }
        if self.risk.must_halt() {
            return;
        }

        // 1) 已有持仓退出检查（Kill L3 / 止盈 / 止损 / 追踪止损 / 最长持仓 / 信号到期或反向平仓）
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
            let sig = self.states.get(idx as usize).and_then(|s| s.active_signal.as_ref());
            let sig_expired = sig.is_some_and(|s| now_ms > s.expires_at_ms);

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
                } else if let Some(s) = sig {
                    if sig_expired && self.params.signal.on_expiry_action == "flatten" {
                        Some("signal-expired")
                    } else if !sig_expired && s.bias == "flat" {
                        Some("agent-flat")
                    } else if !sig_expired
                        && self.params.signal.allow_flip
                        && ((pos.side == Side::Buy && s.bias == "short") || (pos.side == Side::Sell && s.bias == "long"))
                    {
                        Some("agent-flip")
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(r) = reason {
                self.submit_close(idx, r, now_ms, out);
            }
        }

        // 2) 空仓开仓检查：必须有未过期且置信度达标的信号，并通过全局 + 策略风控
        if !self.risk.allows_open() || self.flattening {
            return;
        }
        for idx in 0..self.targets.len() {
            let idx_u16 = idx as u16;
            if !self.targets[idx].enabled || self.book.pos(idx_u16).is_some() || self.exec.is_busy(self.lane, idx_u16) {
                continue;
            }
            let st = &self.states[idx];
            if !st.connected || now_ms < st.cooldown_until_ms {
                continue;
            }
            let Some(sig) = &st.active_signal else { continue };
            if now_ms > sig.expires_at_ms || sig.confidence < self.params.signal.min_confidence {
                continue;
            }
            let side = match sig.bias.as_str() {
                "long" => Side::Buy,
                "short" => Side::Sell,
                _ => continue,
            };
            let Some(mid) = st.mid() else { continue };
            let order_usd = self.params.signal.order_usd * sig.scale.clamp(0.1, 1.0);
            let qty = self.round_qty(idx, order_usd / mid);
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
                    reason: format!("agent_signal:{}", sig.bias),
                },
                now_ms,
                out,
            );
        }
    }

    fn on_control(&mut self, ctl: CoreControl, now_ms: i64, out: &mut Vec<Command>) {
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
            CoreControl::Unfreeze { .. } | CoreControl::SetLaneEnabled { .. } => {}
            CoreControl::InjectSignal(v) => self.handle_inject_signal(v, now_ms),
        }
    }

    fn set_global_risk(&mut self, limits: GlobalRiskLimits, external_notional_usd: f64) {
        self.risk.limits = limits;
        self.risk.set_external_notional(external_notional_usd);
    }

    fn apply_hot_params(&mut self, params_json: &Value) -> Result<Vec<String>, String> {
        let next: AgentSignalParams = serde_json::from_value(params_json.clone()).map_err(|e| format!("参数解析失败：{e}"))?;
        self.params = next;
        Ok(vec![])
    }

    fn stop_flat(&self, _now_ms: i64) -> bool {
        self.book.positions().next().is_none() && !self.exec.has_inflight()
    }

    fn snapshot(&self, now_ms: i64) -> BotCoreSnapshot {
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
        let signals: Vec<Value> = self
            .targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let sig = self.states[i].active_signal.as_ref().map(|s| {
                    json!({
                        "bias": s.bias,
                        "confidence": s.confidence,
                        "scale": s.scale,
                        "received_ms": s.received_ms,
                        "expires_at_ms": s.expires_at_ms,
                        "expired": now_ms > s.expires_at_ms,
                        "rationale": s.rationale,
                        "source": s.source,
                    })
                });
                json!({ "symbol": t.symbol, "connected": self.states[i].connected, "mid": self.states[i].mid(), "active_signal": sig })
            })
            .collect();
        BotCoreSnapshot {
            strategy_kind: "agent_signal".into(),
            notional_usd: notional,
            realized_today_usd: self.book.realized_usd_today,
            realized_total_usd: self.book.realized_usd_total,
            unrealized_usd: unrealized,
            paused: self.risk.paused(),
            kill: format!("{:?}", self.risk.kill()),
            open_positions: positions.len(),
            detail: json!({ "positions": positions, "signals": signals, "margin": self.margin }),
        }
    }

    fn persist_state(&self) -> Option<Value> {
        Some(json!({ "positions": self.book.snapshot_positions() }))
    }

    fn restore_state(&mut self, state: Value) -> Result<(), String> {
        let list: Vec<DirectionalPos> = if let Some(arr) = state.get("positions") {
            serde_json::from_value(arr.clone()).map_err(|e| format!("恢复持仓失败：{e}"))?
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
                bids: vec![Level { px: Px::from_f64(bid), qty: Qty::from_f64(10.0) }],
                asks: vec![Level { px: Px::from_f64(ask), qty: Qty::from_f64(10.0) }],
                nonce: None,
            },
        }
    }

    #[test]
    fn agent_signal_opens_on_high_confidence_and_takes_profit() {
        let targets = vec![DirectionalTarget { symbol: "BTC".into(), venue: Venue::Hyperliquid, qty_step: 0.001, enabled: true }];
        let mut core = AgentSignalCore::new(AgentSignalParams::default(), targets, GlobalRiskLimits::default());
        core.on_margin_update(LaneId(0), Venue::Hyperliquid, MarginView { equity_usd: 10_000.0, margin_used_usd: 0.0, available_usd: 10_000.0 });
        let mut out = Vec::new();
        core.on_control(CoreControl::Resume, 1000, &mut out);
        core.on_event(&snap_event(1000, 100.0, 100.02), &mut out);
        core.on_tick(1000, 1, &mut out);
        assert!(out.is_empty(), "无信号不开仓");

        // 低于 min_confidence（0.65）的信号被忽略
        core.on_control(
            CoreControl::InjectSignal(json!({ "symbol": "BTC", "bias": "long", "confidence": 0.4, "ttl_ms": 60_000 })),
            1100,
            &mut out,
        );
        core.on_tick(1100, 1, &mut out);
        assert!(out.is_empty(), "低置信度信号不开仓");

        // 高置信度信号触发开多
        core.on_control(
            CoreControl::InjectSignal(json!({ "symbol": "BTC", "bias": "long", "confidence": 0.85, "ttl_ms": 10_000, "source": "copilot" })),
            1200,
            &mut out,
        );
        core.on_tick(1200, 1, &mut out);
        assert_eq!(out.len(), 1, "高置信度信号触发开多");

        let (cid, qty) = match &out[0] {
            Command::Place(p) => (p.cid, p.qty),
            _ => panic!("expected place"),
        };
        out.clear();
        core.on_order_event(
            &OrderEvent {
                ts_ms: 1250,
                cid,
                kind: OrderEventKind::Fill { px: Px::from_f64(100.02), qty, fee_usd: 0.02 },
            },
            1250,
            &mut out,
        );
        core.on_order_event(
            &OrderEvent { ts_ms: 1250, cid, kind: OrderEventKind::Done { reason: DoneReason::Filled } },
            1250,
            &mut out,
        );

        // 价格上涨 20bp（> 止盈 15bp），确定性止盈触发
        core.on_event(&snap_event(2000, 100.25, 100.27), &mut out);
        core.on_tick(2000, 1, &mut out);
        assert_eq!(out.len(), 1, "达到止盈线自动减仓平仓");
    }
}
