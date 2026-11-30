//! 通用 `BotCore` 纸面 / 回测运行器（`CoreRunner`）与单交易所模拟盘口（`SingleVenueBooks`）。
//!
//! 解决 `Runner` 仅支持双所价差套利（`Engine + Trader`）的限制，使 `DirectionalCore` 及未来的
//! `MarketMakingCore` / `FundingArbCore` 都能共用 `SimExchange` 进行纸面交易与确定性单所回测。

use crate::exchange::{BookAccess, SimConfig, SimExchange, SimOut};
use moi_book::Book;
use moi_core::trade::{Command, LaneId};
use moi_core::{Event, LinkState, Payload, Venue, PAIR_NONE};
use moi_risk::GlobalRiskLimits;
use moi_strategy::et_day_key;
use moi_strategy_api::{BotCore, BotCoreSnapshot, CoreControl};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct SingleMarketMeta {
    pub venue: Venue,
    pub qty_step: f64,
    pub taker_fee_bp: f64,
    pub maker_fee_bp: f64,
    pub stale_ms: i64,
}

impl Default for SingleMarketMeta {
    fn default() -> Self {
        Self { venue: Venue::Hyperliquid, qty_step: 0.001, taker_fee_bp: 4.5, maker_fee_bp: 1.5, stale_ms: 15_000 }
    }
}

struct MarketBookState {
    meta: SingleMarketMeta,
    book: Book,
    connected: bool,
    last_ts_ms: i64,
}

/// 单交易所（或按标的指定交易所）的 `BookAccess` 实现，供 `SimExchange` 撮合与回测使用。
pub struct SingleVenueBooks {
    markets: Vec<MarketBookState>,
}

impl SingleVenueBooks {
    pub fn new(metas: Vec<SingleMarketMeta>) -> Self {
        let markets = metas
            .into_iter()
            .map(|meta| MarketBookState { meta, book: Book::new(), connected: false, last_ts_ms: 0 })
            .collect();
        Self { markets }
    }

    pub fn on_event(&mut self, ev: &Event) {
        if ev.pair == PAIR_NONE {
            let up = matches!(ev.payload, Payload::Link(LinkState::Up));
            for m in &mut self.markets {
                if m.meta.venue == ev.venue {
                    m.connected = up;
                    if !up {
                        m.book.clear();
                    }
                }
            }
            return;
        }
        let Some(m) = self.markets.get_mut(ev.pair as usize) else { return };
        if m.meta.venue != ev.venue {
            return;
        }
        match &ev.payload {
            Payload::Link(LinkState::Up) => m.connected = true,
            Payload::Link(LinkState::Down) => {
                m.connected = false;
                m.book.clear();
            }
            Payload::BookSnapshot { bids, asks, .. } => {
                m.book.replace(bids, asks);
                m.connected = true;
                m.last_ts_ms = ev.ts_wall_ms;
            }
            Payload::Bbo { bid, ask } => {
                m.book = m.book.overlay_bbo(*bid, *ask);
                m.connected = true;
                m.last_ts_ms = ev.ts_wall_ms;
            }
            Payload::BookDelta { bids, asks, .. } => {
                m.book.apply(bids, asks);
                m.last_ts_ms = ev.ts_wall_ms;
            }
            Payload::Ctx(_) => {}
        }
    }
}

impl BookAccess for SingleVenueBooks {
    fn levels(&self, pair: u16, venue: Venue, buy: bool, n: usize) -> Vec<(f64, f64)> {
        let Some(m) = self.markets.get(pair as usize) else { return vec![] };
        if m.meta.venue != venue {
            return vec![];
        }
        if buy {
            m.book.top(moi_book::Side::Ask, n)
        } else {
            m.book.top(moi_book::Side::Bid, n)
        }
    }

    fn tradable(&self, pair: u16, venue: Venue, now_ms: i64) -> bool {
        let Some(m) = self.markets.get(pair as usize) else { return false };
        m.meta.venue == venue && m.connected && m.last_ts_ms > 0 && now_ms - m.last_ts_ms <= m.meta.stale_ms
    }

    fn taker_fee_bp(&self, pair: u16, _venue: Venue) -> f64 {
        self.markets.get(pair as usize).map_or(4.5, |m| m.meta.taker_fee_bp)
    }

    fn maker_fee_bp(&self, pair: u16, _venue: Venue) -> f64 {
        self.markets.get(pair as usize).map_or(1.5, |m| m.meta.maker_fee_bp)
    }

    fn mid(&self, pair: u16, venue: Venue) -> Option<f64> {
        let (b, a) = self.best(pair, venue)?;
        Some((b + a) / 2.0)
    }

    fn best(&self, pair: u16, venue: Venue) -> Option<(f64, f64)> {
        let m = self.markets.get(pair as usize)?;
        if m.meta.venue != venue {
            return None;
        }
        let b = m.book.best_bid()?.px.to_f64();
        let a = m.book.best_ask()?.px.to_f64();
        if b > 0.0 && a > 0.0 { Some((b, a)) } else { None }
    }

    fn qty_step(&self, pair: u16) -> f64 {
        self.markets.get(pair as usize).map_or(0.0, |m| m.meta.qty_step)
    }
}

/// 驱动任意 `Box<dyn BotCore>` 的纸面 / 回测运行器。
pub struct CoreRunner {
    pub core: Box<dyn BotCore>,
    pub books: SingleVenueBooks,
    pub sim: SimExchange,
    timers: BTreeMap<(i64, u64), ()>,
    pub events: Vec<Value>,
    pub orders_placed: u64,
}

impl CoreRunner {
    pub fn new(core: Box<dyn BotCore>, books: SingleVenueBooks, cfg: SimConfig) -> Self {
        let sim = SimExchange::new(cfg, vec![LaneId(0)]);
        Self { core, books, sim, timers: BTreeMap::new(), events: Vec::new(), orders_placed: 0 }
    }

    pub fn market(&mut self, ev: &Event) {
        self.books.on_event(ev);
        let mut cmds = Vec::new();
        self.core.on_event(ev, &mut cmds);
        self.handle(cmds, ev.ts_wall_ms);
    }

    pub fn tick(&mut self, now_ms: i64) {
        let mut cmds = Vec::new();
        let outs = self.sim.poll(now_ms, &self.books);
        for o in outs {
            match o {
                SimOut::Order(ev) => self.core.on_order_event(&ev, now_ms, &mut cmds),
                SimOut::Position(p) => self.core.on_position_update(&p),
                SimOut::Margin { lane, venue, view } => self.core.on_margin_update(lane, venue, view),
                SimOut::Alert(level, msg) => {
                    self.events.push(serde_json::json!({ "Alert": { "level": format!("{level:?}"), "msg": msg } }));
                }
            }
        }
        let due: Vec<(i64, u64)> = self.timers.range(..=(now_ms, u64::MAX)).map(|(k, _)| *k).collect();
        for k in due {
            self.timers.remove(&k);
            self.core.on_timer(k.1, now_ms, &mut cmds);
        }
        self.core.on_tick(now_ms, et_day_key(now_ms), &mut cmds);
        self.handle(cmds, now_ms);
        self.events.extend(self.core.drain_events());
    }

    pub fn control(&mut self, ctl: CoreControl, now_ms: i64) {
        let mut cmds = Vec::new();
        self.core.on_control(ctl, now_ms, &mut cmds);
        self.handle(cmds, now_ms);
        self.events.extend(self.core.drain_events());
    }

    pub fn set_global_risk(&mut self, limits: GlobalRiskLimits, external_notional_usd: f64) {
        self.core.set_global_risk(limits, external_notional_usd);
    }

    pub fn apply_hot_params(&mut self, params_json: &Value) -> Result<Vec<String>, String> {
        self.core.apply_hot_params(params_json)
    }

    pub fn stop_flat(&self, now_ms: i64) -> bool {
        self.core.stop_flat(now_ms)
    }

    pub fn snapshot(&self, now_ms: i64) -> BotCoreSnapshot {
        self.core.snapshot(now_ms)
    }

    pub fn drain_events(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.events)
    }

    fn handle(&mut self, cmds: Vec<Command>, now_ms: i64) {
        for c in cmds {
            match c {
                Command::Place(req) => {
                    self.orders_placed += 1;
                    self.sim.submit(&req, now_ms);
                }
                Command::Cancel { cid } => {
                    self.sim.cancel(cid, now_ms);
                }
                Command::CancelAll { lane, venue, pair } => {
                    self.sim.cancel_all(lane, venue, pair, now_ms);
                }
                Command::Timer { at_ms, token } => {
                    self.timers.insert((at_ms, token), ());
                }
                Command::Reconcile { cid } => {
                    self.sim.reconcile(cid, now_ms);
                }
                Command::Alert { level, msg } => {
                    self.events.push(serde_json::json!({ "Alert": { "level": format!("{level:?}"), "msg": msg } }));
                }
            }
        }
    }
}

/// 单交易所确定性回放：按事件流与固定 tick 步长推进 `CoreRunner`，返回期末快照与总下单数。
pub fn run_core_replay(runner: &mut CoreRunner, events: &[Event], tick_step_ms: i64) -> BotCoreSnapshot {
    let step = tick_step_ms.max(50);
    let mut last_tick = events.first().map_or(0, |e| e.ts_wall_ms);
    for ev in events {
        while last_tick + step <= ev.ts_wall_ms {
            last_tick += step;
            runner.tick(last_tick);
        }
        runner.market(ev);
    }
    let end_ms = events.last().map_or(last_tick, |e| e.ts_wall_ms) + 2_000;
    while last_tick < end_ms {
        last_tick = (last_tick + step).min(end_ms);
        runner.tick(last_tick);
    }
    runner.snapshot(last_tick)
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::{Level, Px, Qty};
    use moi_trader::{DirectionalCore, DirectionalParams, DirectionalTarget};

    fn ev(ts: i64, bid: f64, ask: f64) -> Event {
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
    fn core_runner_single_venue_replay_is_deterministic_and_completes_round_trip() {
        let mut params = DirectionalParams::default();
        params.signal.warmup_samples = 5;
        params.signal.entry_z = 1.5;
        params.signal.min_edge_bp = 10.0;
        params.signal.order_usd = 500.0;
        params.exit.take_profit_bp = 12.0;

        let mut events = Vec::new();
        for i in 0..8 {
            events.push(ev(10_000 + i * 1_000, 99.99, 100.01));
        }
        // 拉升 +35bp 触发做空
        for i in 0..5 {
            events.push(ev(18_000 + i * 1_000, 100.34, 100.36));
        }
        // 回归到 100.02 触发止盈平仓
        for i in 0..5 {
            events.push(ev(23_000 + i * 1_000, 100.01, 100.03));
        }

        let run_once = || {
            let core = Box::new(DirectionalCore::new(
                params.clone(),
                vec![DirectionalTarget { symbol: "BTC".into(), venue: Venue::Hyperliquid, qty_step: 0.001, enabled: true }],
                GlobalRiskLimits::default(),
            ));
            let books = SingleVenueBooks::new(vec![SingleMarketMeta::default()]);
            let mut cfg = SimConfig::default();
            cfg.hl_latency_ms = 50;
            cfg.jitter_ms = 0;
            let mut runner = CoreRunner::new(core, books, cfg);
            runner.tick(10_000);
            runner.control(CoreControl::Resume, 10_000);
            let snap = run_core_replay(&mut runner, &events, 200);
            (snap, runner.orders_placed)
        };

        let (s1, n1) = run_once();
        let (s2, n2) = run_once();
        assert_eq!(n1, n2, "两次单所回放必须确定性一致");
        assert!(n1 >= 2, "应完成至少一次开仓+平仓，orders={n1}");
        assert_eq!(s1.open_positions, 0);
        assert!(s1.realized_total_usd > 0.0, "应实现正收益: {:?}", s1);
        assert!((s1.realized_total_usd - s2.realized_total_usd).abs() < 1e-12);
    }
}
