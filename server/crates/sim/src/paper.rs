//! 纸面 / 回测运行器：把引擎、交易核心和模拟交易所接在一起，按时间推进。
//! 实盘用同一个 `Trader`，只是把 `SimExchange` 换成真实网关。

use crate::exchange::{SimExchange, SimOut};
use moi_core::trade::{AlertLevel, Command};
use moi_core::{BookTrace, Event, Payload, PAIR_NONE};
use moi_strategy::{et_day_key, Engine, EngineOut};
use moi_trader::{TradeEvent, Trader};
use std::collections::BTreeMap;

/// 真实网关的接入点：`Runner` 把需要发往交易所的命令交给它，并在每个 tick 取回它收到的回报 / 持仓 / 保证金。
/// 实现者在 `moi-live`；这里只定义接口，所以模拟、回测、实盘用同一个 `Runner`。
pub trait LiveSink: Send {
    /// 提交 `Place` / `Cancel` / `CancelAll` / `Reconcile`（其它命令 `Runner` 自己处理）
    fn submit(&mut self, cmd: &Command, now_ms: i64);
    /// 取走自上次以来收到的消息
    fn poll(&mut self) -> Vec<SimOut>;
    fn update_books(&mut self, _pair: u16, _books: [BookTrace; 2]) {}
    fn take_diagnostics(&mut self) -> Vec<serde_json::Value> { Vec::new() }
}

pub struct Runner {
    pub engine: Engine,
    pub trader: Trader,
    pub sim: SimExchange,
    /// 有它就走真实网关，`sim` 不再收到任何命令（纸面 / 回测时为 None）
    pub live: Option<Box<dyn LiveSink>>,
    timers: BTreeMap<(i64, u64), ()>,
    pub alerts: Vec<(AlertLevel, String)>,
    /// 真实网关发来的告警（私有流断开、持仓轮询连续失败、全撤失败…）。运行时取走后据此自动暂停；不取就一直攒着
    pub gw_alerts: Vec<(AlertLevel, String)>,
    pub log: Vec<TradeEvent>,
    pub orders_placed: u64,
    engine_out: Vec<EngineOut>,
    /// 引擎的输出（5 秒价差 bar、估计器状态、要求重订订单簿）。默认直接丢弃（回测 / 单测不需要）；
    /// 运行时用 `collect_engine_outputs()` 打开后自己 `take` 走，不取就会一直攒着。
    pub outs: Vec<EngineOut>,
    collect: bool,
}

impl Runner {
    pub fn new(engine: Engine, trader: Trader, sim: SimExchange) -> Self {
        Self { engine, trader, sim, live: None, timers: BTreeMap::new(), alerts: Vec::new(), gw_alerts: Vec::new(), log: Vec::new(), orders_placed: 0, engine_out: Vec::new(), outs: Vec::new(), collect: false }
    }

    /// 保留引擎输出，由调用方从 `outs` 里取走（运行时需要把 bar / 状态落库、把重订请求转给行情）
    pub fn collect_engine_outputs(&mut self) {
        self.collect = true;
        self.sim.enable_diagnostics();
    }

    fn flush_engine_out(&mut self) {
        if self.collect {
            self.outs.append(&mut self.engine_out);
        } else {
            self.engine_out.clear();
        }
    }

    pub fn market(&mut self, ev: &Event) {
        self.engine.on_event(ev, &mut self.engine_out);
        if let Some(l) = self.live.as_mut() {
            if ev.pair == PAIR_NONE || matches!(&ev.payload, Payload::Link(_)) {
                for i in 0..self.engine.pair_count() { l.update_books(i as u16, self.engine.execution_books(i)); }
            } else if (ev.pair as usize) < self.engine.pair_count() {
                l.update_books(ev.pair, self.engine.execution_books(ev.pair as usize));
            }
        }
        self.flush_engine_out();
    }

    fn dispatch_outs(&mut self, outs: Vec<SimOut>, now_ms: i64, cmds: &mut Vec<Command>) {
        for o in outs {
            match o {
                SimOut::Order(ev) => self.trader.on_order_event(&ev, now_ms, &self.engine, cmds),
                SimOut::Position(p) => self.trader.on_position(&p),
                SimOut::Margin { lane, venue, view } => self.trader.on_margin(lane, venue, view),
                SimOut::Liq(u) => self.trader.on_liq(&u),
                SimOut::Leverage { venue, pair, leverage, round, ok, reason, .. } => self.trader.on_leverage(venue, pair, leverage, round, ok, &reason),
                SimOut::Alert(level, msg) => {
                    // 只有真实网关的告警要交给运行时（据此自动暂停）；纸面的（模拟强平）只进事件，不然没人取会一直攒着
                    if self.live.is_some() {
                        self.gw_alerts.push((level, msg.clone()));
                    }
                    self.log.push(TradeEvent::Alert { level: level_str(level), msg });
                }
            }
        }
    }

    /// 实盘事件驱动热路径：立刻消费网关通道里的新回报并把产生的命令（如第二腿对冲单）立即发出，
    /// 不等待 200ms 周期 tick。返回本次是否处理了网关消息。
    pub fn poll_live(&mut self, now_ms: i64) -> bool {
        let Some(l) = self.live.as_mut() else {
            return false;
        };
        let outs = l.poll();
        let diags = l.take_diagnostics();
        if outs.is_empty() && diags.is_empty() {
            return false;
        }
        self.log.extend(diags.into_iter().map(TradeEvent::Execution));
        let mut cmds: Vec<Command> = Vec::new();
        self.dispatch_outs(outs, now_ms, &mut cmds);
        self.handle(cmds, now_ms);
        self.log.extend(self.trader.drain_events());
        true
    }

    /// 推进到 `now_ms`：先送达模拟交易所的输出与到期定时器，再跑引擎与交易核心的 tick。
    pub fn tick(&mut self, now_ms: i64) {
        let mut cmds: Vec<Command> = Vec::new();
        let mut outs = self.sim.poll(now_ms, &self.engine);
        self.log.extend(self.sim.take_diagnostics().into_iter().map(TradeEvent::Execution));
        if let Some(l) = self.live.as_mut() {
            outs.extend(l.poll());
            self.log.extend(l.take_diagnostics().into_iter().map(TradeEvent::Execution));
        }
        self.dispatch_outs(outs, now_ms, &mut cmds);
        let due: Vec<(i64, u64)> = self.timers.range(..=(now_ms, u64::MAX)).map(|(k, _)| *k).collect();
        for k in due {
            self.timers.remove(&k);
            self.trader.on_timer(k.1, now_ms, &self.engine, &mut cmds);
        }
        self.engine.on_tick(now_ms, &mut self.engine_out);
        self.flush_engine_out();
        self.trader.on_tick(now_ms, et_day_key(now_ms), &self.engine, &mut cmds);
        self.handle(cmds, now_ms);
        self.log.extend(self.trader.drain_events());
    }

    pub fn control(&mut self, c: moi_trader::Control, now_ms: i64) {
        let mut cmds = Vec::new();
        self.trader.control(c, now_ms, &mut cmds);
        self.handle(cmds, now_ms);
        self.log.extend(self.trader.drain_events());
    }

    fn handle(&mut self, cmds: Vec<Command>, now_ms: i64) {
        for c in cmds {
            match c {
                Command::Timer { at_ms, token } => {
                    self.timers.insert((at_ms, token), ());
                }
                Command::Alert { level, msg } => self.alerts.push((level, msg)),
                // 下面四类要到交易所：有真实网关就全部交给它，模拟交易所一个字节都收不到
                other => {
                    if matches!(other, Command::Place(_)) {
                        self.orders_placed += 1;
                    }
                    if let Some(l) = self.live.as_mut() {
                        if let Command::Place(req) = &other {
                            l.update_books(req.pair, self.engine.execution_books(req.pair as usize));
                        }
                        l.submit(&other, now_ms);
                        continue;
                    }
                    match other {
                        Command::Place(req) => {
                            for stage in ["decision", "send"] {
                                self.sim.trace_order(&req, &self.engine, now_ms, now_ms, stage, serde_json::json!({}));
                            }
                            self.sim.submit(&req, now_ms);
                        },
                        Command::Cancel { cid } => self.sim.cancel(cid, now_ms),
                        Command::CancelAll { lane, venue, pair } => self.sim.cancel_all(lane, venue, pair, now_ms),
                        Command::Reconcile { cid } => self.sim.reconcile(cid, now_ms),
                        Command::SetLeverage { lane, venue, pair, leverage, round } => {
                            self.sim.set_leverage(lane, venue, pair, leverage);
                            self.trader.on_leverage(venue, pair, leverage, round, true, "模拟交易所已设置");
                        }
                        Command::Timer { .. } | Command::Alert { .. } => {}
                    }
                }
            }
        }
    }
}

fn level_str(l: AlertLevel) -> &'static str {
    match l {
        AlertLevel::P0 => "P0",
        AlertLevel::P1 => "P1",
        AlertLevel::P2 => "P2",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::SimConfig;
    use moi_accounts::{Algo, FirstLeg, LaneCfg};
    use moi_core::trade::LaneId;
    use moi_core::{CtxUpdate, Level, LinkState, PairCfg, Payload, Px, Qty, Venue, PAIR_NONE};
    use moi_strategy::{Calendar, LighterTier, PairMeta, Params};
    use moi_trader::{Control, TradeParams};

    /// 2026-11-06 16:00 UTC = 11:00 美东（RTH）
    const T0: i64 = 1_793_980_800_000;

    fn lv(p: f64, q: f64) -> Level {
        Level { px: Px::from_f64(p), qty: Qty::from_f64(q) }
    }
    fn ev(venue: Venue, ts: i64, payload: Payload) -> Event {
        Event { ts_mono_ns: 0, ts_wall_ms: ts, ts_exch_ms: Some(ts), venue, pair: 0, payload }
    }

    fn lane_with(algo: Algo) -> LaneCfg {
        LaneCfg {
            id: LaneId(0), name: "lane0".into(), group: 0, tier: LighterTier::Standard, algo, first_leg: FirstLeg::Hyperliquid, enabled: true,
            hl_account: "0xA".into(), hl_signer: "0xAgent".into(), lighter_l1: "0xL1".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
        }
    }

    fn runner() -> Runner {
        runner_layers(1)
    }

    fn runner_layers(layers: usize) -> Runner {
        runner_algo(layers, Algo::E1)
    }

    fn runner_algo(layers: usize, algo: Algo) -> Runner {
        runner_params(layers, algo, Params::default())
    }

    fn runner_params(layers: usize, algo: Algo, params: Params) -> Runner {
        let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 4, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        let engine = Engine::new(vec![(cfg, meta)], params, Calendar::nyse_default());
        let mut trader = Trader::new(TradeParams { layers, ..Default::default() }, vec![lane_with(algo)]);
        let mut cmds = vec![];
        trader.control(Control::Resume, T0, &mut cmds);
        let sim = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        Runner::new(engine, trader, sim)
    }

    /// 设置两所盘口与上下文
    fn quote(r: &mut Runner, ts: i64, a: (f64, f64), b: (f64, f64)) {
        r.market(&ev(Venue::Hyperliquid, ts, Payload::BookSnapshot { bids: vec![lv(a.0, 100.0)], asks: vec![lv(a.1, 100.0)], nonce: None }));
        r.market(&ev(Venue::Lighter, ts, Payload::BookSnapshot { bids: vec![lv(b.0, 100.0)], asks: vec![lv(b.1, 100.0)], nonce: Some(ts as u64) }));
    }
    // 稳定行情也要推真实盘口快照；Ctx 只更新参考价，不能维持盘口新鲜度。
    fn refresh_books(r: &mut Runner, ts: i64, pair: u16) {
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            let bids = r.engine.levels(pair as usize, venue, false, 20).into_iter().map(|(p, q)| lv(p, q)).collect();
            let asks = r.engine.levels(pair as usize, venue, true, 20).into_iter().map(|(p, q)| lv(p, q)).collect();
            r.market(&Event { pair, ..ev(venue, ts, Payload::BookSnapshot { bids, asks, nonce: Some(ts as u64) }) });
        }
    }
    fn alive(r: &mut Runner, ts: i64) {
        refresh_books(r, ts, 0);
        r.market(&ev(Venue::Hyperliquid, ts, Payload::Ctx(CtxUpdate { oracle: Some(100.01), funding_bp_h: Some(0.0), ..Default::default() })));
        r.market(&ev(Venue::Lighter, ts, Payload::Ctx(CtxUpdate { index: Some(100.01), funding_bp_h: Some(0.0), ..Default::default() })));
    }

    /// 预热 40 分钟（价差平稳，没有机会）；之后返回当前时间
    fn warm(r: &mut Runner) -> i64 {
        r.market(&ev(Venue::Hyperliquid, T0, Payload::Link(LinkState::Up)));
        r.market(&ev(Venue::Lighter, T0, Payload::Link(LinkState::Up)));
        let _ = PAIR_NONE;
        quote(r, T0, (100.00, 100.02), (100.00, 100.02));
        let mut t = T0;
        while t < T0 + 40 * 60_000 {
            t += 200;
            if t % 1000 == 0 {
                alive(r, t);
            }
            r.tick(t);
        }
        t
    }

    /// 把 Hyperliquid 的价格抬高 30bp（Plus 方向机会）
    fn open_opportunity(r: &mut Runner, ts: i64) {
        quote(r, ts, (100.30, 100.32), (100.00, 100.02));
    }

    fn run_for(r: &mut Runner, start: i64, ms: i64) -> i64 {
        let mut t = start;
        while t < start + ms {
            t += 200;
            if t % 1000 == 0 {
                alive(r, t);
            }
            r.tick(t);
        }
        t
    }

    #[test]
    fn stale_opportunity_with_fresh_context_never_places_an_order() {
        let mut r = runner();
        let t = warm(&mut r);
        assert!(r.engine.views(t)[0].warmed);
        open_opportunity(&mut r, t);
        // 不再更新盘口，只到达新的标记价；过期价差不能触发下单。
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            r.market(&ev(venue, t + 60_000, Payload::Ctx(CtxUpdate { mark: Some(100.0), ..Default::default() })));
        }
        r.tick(t + 60_000);
        assert_eq!(r.orders_placed, 0);
        assert!(r.engine.views(t + 60_000)[0].checks.iter().any(|c| c.code == "FRESH_A" && !c.ok));
    }

    #[test]
    fn configured_fees_are_what_the_paper_exchange_charges_and_what_the_thresholds_assume() {
        // 开一笔仓，返回（lot 的开仓手续费, 按成交价和数量用 taker 费率重算的期望值）
        let open_one = |hl_taker: f64, lt_taker: f64| {
            let mut p = Params::default();
            p.fees.hl_growth_taker_bp = hl_taker;
            p.fees.lt_standard_taker_bp = lt_taker;
            let mut r = runner_params(1, Algo::E1, p);
            let t = warm(&mut r);
            open_opportunity(&mut r, t);
            run_for(&mut r, t, 5_000);
            let lots: Vec<_> = r.trader.port.lots().collect();
            assert_eq!(lots.len(), 1, "费率 {hl_taker}/{lt_taker} 下没有开出仓：{:#?}", r.log);
            let l = lots[0];
            let q = l.qty_open.to_f64();
            (l.fees_usd, q * (l.px_a_open * hl_taker + l.px_b_open * lt_taker) / 1e4)
        };
        let (default_fee, default_expected) = open_one(0.9, 0.0);
        assert!((default_fee - default_expected).abs() < 1e-9, "默认费率：{default_fee} vs {default_expected}");
        // 把两边都调高：纸面成交收的就是调高后的费率
        let (high_fee, high_expected) = open_one(4.0, 2.0);
        assert!((high_fee - high_expected).abs() < 1e-9, "调高后：{high_fee} vs {high_expected}");
        assert!(high_fee > default_fee * 5.0, "手续费确实随配置变了：{default_fee} → {high_fee}");
    }

    #[test]
    fn a_fee_so_high_that_the_edge_no_longer_covers_it_stops_the_strategy_from_opening() {
        // 同一个 30bp 的机会：默认费率下会开；HL taker 提到 40bp 后，往返成本远超机会，不应该开
        let try_open = |hl_taker: f64| {
            let mut p = Params::default();
            p.fees.hl_growth_taker_bp = hl_taker;
            let mut r = runner_params(1, Algo::E1, p);
            let t = warm(&mut r);
            open_opportunity(&mut r, t);
            run_for(&mut r, t, 5_000);
            r.trader.port.lot_count()
        };
        assert_eq!(try_open(0.9), 1);
        assert_eq!(try_open(40.0), 0, "费率进了成本模型，机会被过滤掉");
    }

    #[test]
    fn bot_sizing_caps_the_actual_open_even_with_a_large_template_grid() {
        let mut r = runner_layers(4);
        r.trader.p.sizing = Some(moi_trader::BotSizing { leverage: 3, max_order_usd: 100.0, max_position_usd: 150.0 });
        r.trader.p.size_grid_max = 8;
        let t = warm(&mut r);
        open_opportunity(&mut r, t);
        run_for(&mut r, t, 8_000);
        assert!(r.trader.stats.lots_opened > 0, "{:?}", r.log);
        for e in &r.log {
            if let TradeEvent::Fill { qty, px, .. } = e { assert!(qty * px <= 100.0 + 1e-6, "{e:?}"); }
        }
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            let used = r.sim.position(LaneId(0), venue, 0).to_f64().abs() * r.engine.mid(0, venue).unwrap();
            assert!(used <= 150.0, "单边总仓位 {used}");
        }
        // 平仓同样分批，且平掉仓位不受已经用满的总额度阻挡。
        r.trader.p.sizing.as_mut().unwrap().max_order_usd = 50.0;
        let before = r.log.len();
        r.control(Control::Flatten, t + 8_000);
        run_for(&mut r, t + 8_000, 15_000);
        assert_eq!(r.trader.port.lot_count(), 0);
        for e in &r.log[before..] {
            if let TradeEvent::Fill { qty, px, .. } = e { assert!(qty * px <= 50.0 + 1e-6, "{e:?}"); }
        }
    }

    #[test]
    fn e1_open_and_take_profit_round_trip() {
        let mut r = runner();
        let mut t = warm(&mut r);
        assert!(r.engine.views(t)[0].warmed);
        // 无机会时不会下单
        assert_eq!(r.orders_placed, 0);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        // 开了一个 Plus lot，两腿都成交，没有敞口
        let lots: Vec<_> = r.trader.port.lots().collect();
        assert_eq!(lots.len(), 1, "events: {:#?}", r.log);
        let lot = lots[0];
        assert_eq!(lot.dir, moi_core::trade::Dir::Plus);
        assert!(lot.entry_edge_bp > 25.0 && lot.entry_edge_bp < 30.0, "edge {}", lot.entry_edge_bp);
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO);
        // Hyperliquid 空、Lighter 多，数量一致
        let q = lot.qty;
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty(-q.0));
        assert_eq!(r.sim.position(LaneId(0), Venue::Lighter, 0), q);
        assert_eq!(r.trader.stats.completed, 1);
        // 第一腿是 Hyperliquid（慢腿），第二腿是 Lighter：回报的先后顺序
        let first_fill = r.log.iter().position(|e| matches!(e, TradeEvent::Fill { venue: "hyperliquid", guard: false, .. })).unwrap();
        let second_fill = r.log.iter().position(|e| matches!(e, TradeEvent::Fill { venue: "lighter", guard: false, .. })).unwrap();
        assert!(first_fill < second_fill);

        // 价差收敛：Hyperliquid 回到原价 → 止盈平仓
        quote(&mut r, t, (100.00, 100.02), (100.00, 100.02));
        t = run_for(&mut r, t, 8_000);
        assert_eq!(r.trader.port.lot_count(), 0, "log: {:#?}", r.log.iter().rev().take(8).collect::<Vec<_>>());
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(r.sim.position(LaneId(0), Venue::Lighter, 0), Qty::ZERO);
        let closed: Vec<_> = r.trader.port.closed().collect();
        assert_eq!(closed.len(), 1);
        assert!(closed[0].net_usd > 0.0 && closed[0].gross_bp > 15.0, "{:?}", closed[0]);
        assert_eq!(closed[0].reason, "take-profit");
        assert!(r.trader.port.realized_usd_total > 0.0);
        let _ = t;
    }

    /// 每档数量带零头的深盘口（半数深度后落在步长之间）。线上 Paper Bot 的盘口就是这样的
    fn quote_odd_depth(r: &mut Runner, ts: i64, a: (f64, f64), b: (f64, f64)) {
        let side = |px: f64, up: bool| (0..8).map(|k| lv(if up { px + 0.01 * k as f64 } else { px - 0.01 * k as f64 }, 3.0 + 0.00037 * (k + 1) as f64)).collect::<Vec<_>>();
        r.market(&ev(Venue::Hyperliquid, ts, Payload::BookSnapshot { bids: side(a.0, false), asks: side(a.1, true), nonce: None }));
        r.market(&ev(Venue::Lighter, ts, Payload::BookSnapshot { bids: side(b.0, false), asks: side(b.1, true), nonce: Some(ts as u64) }));
    }

    /// 线上回归：模拟盘成交量不按步长取整时，平仓两腿差零点几个步长，lot 剩下一个永远平不掉的零头，
    /// 30 秒后被对账兜底“平账”并发一条假的 P1 告警（线上 129 个 lot 里有 16 个）
    #[test]
    fn a_round_trip_on_an_odd_sized_book_leaves_no_ghost_lot_and_raises_no_alert() {
        let mut r = runner();
        let mut t = warm(&mut r);
        quote_odd_depth(&mut r, t, (100.30, 100.32), (100.00, 100.02));
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1, "events: {:#?}", r.log);
        quote_odd_depth(&mut r, t, (100.00, 100.02), (100.00, 100.02));
        t = run_for(&mut r, t, 8_000);
        // 再等过对账兜底的 30 秒：如果还有零头 lot，这里就会被“平账”并告警
        t = run_for(&mut r, t, 45_000);
        let _ = t;
        assert_eq!(r.trader.port.lot_count(), 0, "log: {:#?}", r.log.iter().rev().take(10).collect::<Vec<_>>());
        let closed: Vec<_> = r.trader.port.closed().collect();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].reason, "take-profit");
        assert!(r.alerts.is_empty(), "不应有告警：{:?}", r.alerts);
        // 每一笔成交都是步长（0.001）的整数倍
        let step = Qty::from_f64(0.001).0;
        for e in &r.log {
            if let TradeEvent::Fill { qty, .. } = e {
                assert_eq!(Qty::from_f64(*qty).0 % step, 0, "成交量 {qty} 不是步长的整数倍");
            }
        }
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(r.sim.position(LaneId(0), Venue::Lighter, 0), Qty::ZERO);
    }

    /// 平仓时 Hyperliquid 的深度只够吃到“比 lot 少半个步长”的量（线上就是这样：0.61105 对 0.6111）：
    /// 成交只能按步长取整；任何尚未成交的尾仓仍须保留，不能靠中间价平账掩盖差额
    #[test]
    fn a_close_that_falls_half_a_step_short_leaves_no_ghost_lot_and_raises_no_alert() {
        let mut r = runner();
        let mut t = warm(&mut r);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        let q = r.trader.port.lots().next().expect("开了一个 lot").qty.to_f64();
        // Hyperliquid 卖盘只有一档：半数深度 = q − 0.0005（半个步长）
        let depth = 2.0 * (q - 0.0005);
        r.market(&ev(Venue::Hyperliquid, t, Payload::BookSnapshot { bids: vec![lv(100.00, 100.0)], asks: vec![lv(100.02, depth)], nonce: None }));
        r.market(&ev(Venue::Lighter, t, Payload::BookSnapshot { bids: vec![lv(100.00, 100.0)], asks: vec![lv(100.02, 100.0)], nonce: Some(t as u64) }));
        t = run_for(&mut r, t, 8_000);
        // HL 之后补一档深度：如果零头 lot 还在，会被继续尝试平仓
        t = run_for(&mut r, t, 45_000);
        let _ = t;
        let step = Qty::from_f64(0.001).0;
        let hl = r.sim.position(LaneId(0), Venue::Hyperliquid, 0).0;
        let lt = r.sim.position(LaneId(0), Venue::Lighter, 0).0;
        assert!(r.alerts.iter().all(|(l, _)| *l != AlertLevel::P1), "不应有 P1 告警：{:?}\n{:#?}", r.alerts, r.log.iter().rev().take(12).collect::<Vec<_>>());
        assert!(r.trader.port.closed().all(|c| c.reason != "reconcile-flat"), "不应靠对账兜底平账");
        assert!(hl.abs() <= step * 2 && lt.abs() <= step * 2, "hl={hl} lighter={lt}");
    }

    #[test]
    fn layered_entry_adds_lots_with_rising_thresholds() {
        let mut r = runner_layers(4);
        let mut t = warm(&mut r);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 30_000);
        let layers: Vec<usize> = r.trader.port.lots().map(|l| l.layer).collect();
        assert!(layers.len() >= 2 && layers.len() <= 4, "layers={layers:?}");
        let mut sorted = layers.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), layers.len(), "每一层只开一个 lot");
        // 每个 IntentStarted 的阈值随层数递增
        let thr: Vec<f64> = r.log.iter().filter_map(|e| if let TradeEvent::IntentStarted { threshold_bp: Some(t), kind, .. } = e { if kind.starts_with("open") { Some(*t) } else { None } } else { None }).collect();
        assert!(thr.windows(2).all(|w| w[1] > w[0]), "thresholds={thr:?}");
        // 名义额不超过单 lane 单品种上限
        assert!(r.trader.port.notional_usd(None, None) <= 5_000.0);
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO);
        let _ = t;
    }

    #[test]
    fn hedge_reject_is_completed_by_guard() {
        let mut r = runner();
        let mut t = warm(&mut r);
        // Lighter 的对冲腿被拒一次
        r.sim.faults.reject_next.push_back((Venue::Lighter, "模拟：签名/nonce 错误".into()));
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 8_000);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::Handover { .. })), "{:#?}", r.log);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::GuardOrder { plan: "complete", venue: "lighter", .. })));
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::GuardResolved { .. })));
        // 敞口被补齐，lot 在守护完成后建立
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO);
        assert_eq!(r.trader.port.lot_count(), 1);
        assert!(!r.trader.lane_frozen(LaneId(0)));
        assert!(r.alerts.iter().all(|(l, _)| *l != AlertLevel::P0));
        let _ = t;
    }

    #[test]
    fn persistent_hedge_failure_freezes_and_alerts() {
        let mut r = runner();
        let mut t = warm(&mut r);
        // Lighter 持续拒单（例如被限流或停牌）
        r.sim.faults.halted.insert(Venue::Lighter, true);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 20_000);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::GuardFreeze { .. })), "{:#?}", r.log);
        assert!(r.alerts.iter().any(|(l, m)| *l == AlertLevel::P0 && m.contains("UNHEDGED")));
        assert!(r.trader.lane_frozen(LaneId(0)));
        // 冻结后不再开新仓
        let placed = r.orders_placed;
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.orders_placed, placed);
        // 人工解除后若仍有敞口会重新介入；这里只检查控制通路
        r.control(Control::Unfreeze { lane: LaneId(0), pair: 0 }, t);
        assert!(!r.trader.lane_frozen(LaneId(0)));
    }

    #[test]
    fn lost_report_is_reconciled_without_double_hedge() {
        let mut r = runner();
        let mut t = warm(&mut r);
        // Hyperliquid 第一腿的回报丢失：订单实际成交了，持仓流会告诉我们
        r.sim.faults.drop_reports.insert(Venue::Hyperliquid, 1);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 10_000);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::Handover { reason, .. } if reason.contains("超时"))));
        // 最终净敞口为 0：不会既由对账补回、又由守护重复对冲
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO, "{:#?}", r.log);
        let e = r.sim.position(LaneId(0), Venue::Hyperliquid, 0).0;
        let l = r.sim.position(LaneId(0), Venue::Lighter, 0).0;
        assert_eq!(e + l, 0, "真实持仓 hl={e} lighter={l}");
        let _ = t;
    }

    #[test]
    fn kill_l3_flattens_and_blocks_new_opens() {
        let mut r = runner();
        let mut t = warm(&mut r);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1);
        r.control(Control::Kill(3), t);
        // 价差仍然很大，但 kill 下不会再开仓，并且会把 lot 平掉
        t = run_for(&mut r, t, 10_000);
        assert_eq!(r.trader.port.lot_count(), 0, "{:#?}", r.log.iter().rev().take(6).collect::<Vec<_>>());
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(r.sim.position(LaneId(0), Venue::Lighter, 0), Qty::ZERO);
        let closed: Vec<_> = r.trader.port.closed().collect();
        assert_eq!(closed[0].reason, "kill-flatten");
        let _ = t;
    }

    #[test]
    fn lowering_the_kill_level_stops_the_flatten_and_lets_the_lot_live_again() {
        let mut r = runner();
        let mut t = warm(&mut r);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1);
        // L4：全撤停机；调到 L1 之后不再强平 / 停机，只是不开新仓。价差保持很大，lot 不该被 kill-flatten 平掉
        r.control(Control::Kill(4), t);
        r.control(Control::Kill(1), t);
        assert_eq!(r.trader.risk.kill(), moi_risk::Kill::L1);
        // 价差回归之前，已有的 lot 只会因为正常止盈 / 止损离场，而不是 kill-flatten；且不会开第二个
        t = run_for(&mut r, t, 10_000);
        assert!(r.trader.port.closed().all(|c| c.reason != "kill-flatten"), "{:?}", r.trader.port.closed().collect::<Vec<_>>());
        assert_eq!(r.trader.port.lot_count() + r.trader.port.closed().count(), 1, "kill L1 下不开新仓");
        let _ = t;
    }

    #[test]
    fn the_stop_flatten_survives_any_change_of_the_global_kill() {
        let mut r = runner();
        let mut t = warm(&mut r);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1);
        // 停止 Bot：暂停并平仓。这时全局 kill 先升后降（甚至解除）都不能打断它
        r.control(Control::Flatten, t);
        r.control(Control::Kill(4), t);
        r.control(Control::Kill(1), t);
        r.control(Control::ClearKill, t);
        t = run_for(&mut r, t, 10_000);
        assert_eq!(r.trader.port.lot_count(), 0, "{:#?}", r.log.iter().rev().take(6).collect::<Vec<_>>());
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(r.trader.port.closed().next().unwrap().reason, "kill-flatten");
        let _ = t;
    }

    #[test]
    fn locked_trader_refuses_resume_until_enabled() {
        let mut r = runner();
        r.trader.control(Control::Pause, T0, &mut vec![]);
        r.trader.set_trading_enabled(false);
        r.control(Control::Resume, T0);
        assert!(r.trader.risk.paused(), "未解锁时不能恢复交易");
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::Control(m) if m.contains("未解锁"))));
        r.trader.set_trading_enabled(true);
        r.control(Control::Resume, T0);
        assert!(!r.trader.risk.paused());
    }

    #[test]
    fn startup_reconcile_checks_exchange_positions_against_restored_lots() {
        use moi_core::trade::PositionUpdate;
        // 先在一个 runner 里开出一个 lot，导出快照
        let mut r = runner();
        let t = warm(&mut r);
        open_opportunity(&mut r, t);
        run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1);
        let json = r.trader.lots_json();
        let q = r.trader.port.lots().next().unwrap().qty;

        // 重启：恢复 lot，交易所持仓与 lot 一致 → 无问题
        let mut r2 = runner();
        assert_eq!(r2.trader.restore_lots_json(&json), 1);
        let pos = |venue, size: Qty| PositionUpdate { ts_ms: 10, lane: LaneId(0), venue, pair: 0, size };
        let ok = r2.trader.reconcile_startup(&[pos(Venue::Hyperliquid, Qty(-q.0)), pos(Venue::Lighter, q)]);
        assert!(ok.is_empty(), "{ok:?}");
        assert!(!r2.trader.lane_frozen(LaneId(0)));

        // 交易所多出一份没有 lot 对应的持仓 → 报告并冻结 lane
        let mut r3 = runner();
        r3.trader.restore_lots_json(&json);
        let bad = r3.trader.reconcile_startup(&[pos(Venue::Hyperliquid, Qty(-q.0 * 2)), pos(Venue::Lighter, q)]);
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert!(bad[0].contains("hyperliquid"));
        assert!(r3.trader.lane_frozen(LaneId(0)));

        // 没有任何 lot 却有持仓：两边都报告
        let mut r4 = runner();
        let bad = r4.trader.reconcile_startup(&[pos(Venue::Hyperliquid, Qty::from_f64(-1.0)), pos(Venue::Lighter, Qty::from_f64(1.0))]);
        assert_eq!(bad.len(), 2);
    }

    /// 随机故障注入（设计 4.12）：每个种子随机安排拒单、丢回报、部分成交、延迟尖峰与短时停牌，
    /// 跑完后必须满足不变量——要么净敞口为 0，要么该 lane 被冻结并发出过 P0 告警；绝不能“悄悄留着敞口”。
    #[test]
    fn randomized_fault_injection_never_leaves_silent_exposure() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
        }
        let venues = [Venue::Hyperliquid, Venue::Lighter];
        let mut frozen_cases = 0;
        let mut clean_cases = 0;
        let n_seeds: u64 = std::env::var("ARB_FAULT_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        for seed in 1..=n_seeds {
            let mut rng = Rng(seed * 7919);
            let mut r = runner();
            // 预热只做一次再复制太麻烦：每个种子独立预热（40 分钟模拟时间，很快）
            let mut t = warm(&mut r);
            // 注入故障
            for _ in 0..rng.below(4) {
                let v = venues[rng.below(2) as usize];
                match rng.below(5) {
                    0 => r.sim.faults.reject_next.push_back((v, "随机拒单".into())),
                    1 => {
                        r.sim.faults.drop_reports.insert(v, 1 + rng.below(2) as u32);
                    }
                    2 => {
                        r.sim.faults.fill_frac_next.insert(v, (1 + rng.below(2) as u32, 0.2 + 0.1 * rng.below(8) as f64));
                    }
                    3 => {
                        r.sim.faults.extra_latency_ms.insert(v, rng.below(2500) as i64);
                    }
                    _ => {}
                }
            }
            open_opportunity(&mut r, t);
            let mut halt_until = 0i64;
            let halt_venue = venues[rng.below(2) as usize];
            let will_halt = rng.below(4) == 0;
            let halt_start = t + 500 + rng.below(3000) as i64;
            let end = t + 70_000;
            while t < end {
                t += 200;
                if t % 1000 == 0 {
                    alive(&mut r, t);
                }
                if will_halt && t >= halt_start && halt_until == 0 {
                    halt_until = t + 1_000 + rng.below(6000) as i64;
                    r.sim.faults.halted.insert(halt_venue, true);
                }
                if halt_until != 0 && t >= halt_until {
                    r.sim.faults.halted.insert(halt_venue, false);
                }
                // 机会只持续 15 秒，之后价差收敛
                if t == end - 55_000 {
                    quote(&mut r, t, (100.00, 100.02), (100.00, 100.02));
                }
                r.tick(t);
            }
            let (ea, lb) = (r.sim.position(LaneId(0), Venue::Hyperliquid, 0).0, r.sim.position(LaneId(0), Venue::Lighter, 0).0);
            let net = ea + lb;
            let frozen = r.trader.lane_frozen(LaneId(0));
            let p0 = r.alerts.iter().any(|(l, _)| *l == AlertLevel::P0);
            let step = 1_000_000i64; // 0.01，远大于 1 个最小步长，足以容忍零头
            if net.abs() > step {
                assert!(frozen && p0, "种子 {seed}：净敞口 {net} 却没有冻结/告警（hl={ea} lighter={lb}）\n{}", r.log.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>().join("\n"));
                frozen_cases += 1;
            } else {
                clean_cases += 1;
            }
            // 账本与交易所一致：Trader 看到的持仓不能与真实持仓长期不一致
            let seen = r.trader.port.net(LaneId(0), 0).0;
            assert!((seen - net).abs() <= step || frozen, "种子 {seed}：账本净敞口 {seen} ≠ 真实 {net}");
            // lot 数量不能超过两边实际持仓（不能凭空造 lot）
            let lot_qty: i64 = r.trader.port.lots().map(|l| l.qty.0).sum();
            assert!(lot_qty <= ea.abs().max(lb.abs()) + step || frozen, "种子 {seed}：lot 总量 {lot_qty} 超过持仓 hl={ea} lighter={lb}\n{:#?}", r.log.iter().filter(|e| !matches!(e, TradeEvent::Fill { .. } | TradeEvent::Control(_))).collect::<Vec<_>>());
        }
        assert!(clean_cases > 20, "大多数种子应该正常收敛：clean={clean_cases} frozen={frozen_cases}");
    }

}
