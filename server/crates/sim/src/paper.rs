//! 纸面 / 回测运行器：把引擎、交易核心和模拟交易所接在一起，按时间推进。
//! 实盘用同一个 `Trader`，只是把 `SimExchange` 换成真实网关。

use crate::exchange::{SimExchange, SimOut};
use moi_core::trade::{AlertLevel, Command};
use moi_core::Event;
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
        self.flush_engine_out();
    }

    /// 推进到 `now_ms`：先送达模拟交易所的输出与到期定时器，再跑引擎与交易核心的 tick。
    pub fn tick(&mut self, now_ms: i64) {
        let mut cmds: Vec<Command> = Vec::new();
        let mut outs = self.sim.poll(now_ms, &self.engine);
        if let Some(l) = self.live.as_mut() {
            outs.extend(l.poll());
        }
        for o in outs {
            match o {
                SimOut::Order(ev) => self.trader.on_order_event(&ev, now_ms, &self.engine, &mut cmds),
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
                        l.submit(&other, now_ms);
                        continue;
                    }
                    match other {
                        Command::Place(req) => self.sim.submit(&req, now_ms),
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
    fn alive(r: &mut Runner, ts: i64) {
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
    /// 两腿成交量对不上，lot 剩下一个不足一个步长的零头。零头必须被当作已平，而不是留一个幽灵 lot 等对账兜底并告警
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

    // ------------------------------------------------------------------ E3：Hyperliquid 挂单 + Lighter 吃单对冲

    /// 自定义各档数量的盘口（单档）
    fn quote_sz(r: &mut Runner, ts: i64, a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) {
        r.market(&ev(Venue::Hyperliquid, ts, Payload::BookSnapshot { bids: vec![lv(a.0, a.2)], asks: vec![lv(a.1, a.3)], nonce: None }));
        r.market(&ev(Venue::Lighter, ts, Payload::BookSnapshot { bids: vec![lv(b.0, b.2)], asks: vec![lv(b.1, b.3)], nonce: Some(ts as u64) }));
    }

    /// Hyperliquid 偏贵 6～12bp、买卖价差 6bp：吃单边际不够（E1 不会开），E3 在价差内约 100.12 挂卖单
    fn maker_setup(r: &mut Runner, ts: i64) {
        quote(r, ts, (100.08, 100.14), (100.00, 100.02));
    }

    fn events_of<'a>(r: &'a Runner, pred: impl Fn(&TradeEvent) -> bool + 'a) -> usize {
        r.log.iter().filter(|e| pred(e)).count()
    }

    #[test]
    fn e3_posts_maker_order_fills_and_hedges_on_lighter() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        // 挂出了一张 ALO 卖单，没有成交，没有持仓
        assert_eq!(r.sim.resting_count(), 1, "{:#?}", r.log);
        assert_eq!(r.trader.stats.makers_posted, 1);
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        let first = r.log.iter().find_map(|e| if let TradeEvent::IntentStarted { kind, first_limit, first, .. } = e { Some((kind.clone(), *first_limit, *first)) } else { None }).unwrap();
        assert!(first.0.contains("maker") && first.2 == "hyperliquid", "{first:?}");
        assert!(first.1 > 100.08 && first.1 < 100.25, "挂价应在 Hyperliquid 卖一附近：{}", first.1);
        // 价格涨过挂价（严格穿价）：被动成交，随后在 Lighter 立刻吃单对冲，lot 建立
        quote(&mut r, t, (100.30, 100.32), (100.00, 100.02));
        t = run_for(&mut r, t, 6_000);
        assert_eq!(r.trader.port.lot_count(), 1, "{:#?}", r.log);
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO);
        let lot = r.trader.port.lots().next().unwrap();
        assert!(lot.entry_edge_bp > 8.0 && lot.entry_edge_bp < 14.0, "入场边际 {}", lot.entry_edge_bp);
        // 先 Hyperliquid（maker 成交）、后 Lighter（对冲）
        let fe = r.log.iter().position(|e| matches!(e, TradeEvent::Fill { venue: "hyperliquid", guard: false, .. })).unwrap();
        let fl = r.log.iter().position(|e| matches!(e, TradeEvent::Fill { venue: "lighter", guard: false, .. })).unwrap();
        assert!(fe < fl);
        // maker 手续费 0.3bp 而不是 taker 的 0.9bp
        let fee = r.log.iter().find_map(|e| if let TradeEvent::Fill { venue: "hyperliquid", fee_usd, qty, px, .. } = e { Some(fee_usd / (qty * px) * 1e4) } else { None }).unwrap();
        assert!((fee - 0.3).abs() < 0.05, "maker 费率 {fee}bp");
        assert_eq!(r.sim.resting_count(), 0);
        assert_eq!(r.trader.stats.completed, 1);
        let _ = t;
    }

    #[test]
    fn e3_requotes_when_hedge_price_moves_favourably_and_never_has_two_orders_resting() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        let first_px = r.log.iter().find_map(|e| if let TradeEvent::IntentStarted { first_limit, .. } = e { Some(*first_limit) } else { None }).unwrap();
        // Lighter 卖一下降 2bp：目标挂价随之下降，改价以提高成交概率
        quote(&mut r, t, (100.08, 100.14), (99.98, 100.00));
        let mut max_resting = 0;
        let end = t + 4_000;
        while t < end {
            t += 200;
            if t % 1000 == 0 {
                alive(&mut r, t);
            }
            r.tick(t);
            max_resting = max_resting.max(r.sim.resting_count());
        }
        assert!(r.trader.stats.maker_requotes >= 1, "{:#?}", r.log);
        assert!(max_resting <= 1, "改价必须先撤后挂，不能并存两张单（最多 {max_resting}）");
        assert_eq!(r.sim.resting_count(), 1);
        let n = events_of(&r, |e| matches!(e, TradeEvent::Maker { what, .. } if what.starts_with("改价")));
        assert!(n >= 1);
        let _ = first_px;
    }

    #[test]
    fn e3_toxic_move_cancels_immediately() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        assert_eq!(r.sim.resting_count(), 1);
        // Lighter 卖一上涨 5bp（对冲变贵）：挂单“偏便宜”，立即撤
        quote(&mut r, t, (100.08, 100.14), (100.05, 100.07));
        t = run_for(&mut r, t, 2_000);
        assert_eq!(r.sim.resting_count(), 0, "{:#?}", r.log);
        assert_eq!(r.trader.stats.toxic_cancels, 1);
        assert!(r.trader.stats.maker_cancels >= 1);
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(r.trader.port.lot_count(), 0);
        let _ = t;
    }

    #[test]
    fn e3_post_only_rejection_is_benign() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t += 200;
        r.tick(t); // 此刻决定挂单，订单还在路上（0.4 秒）
        assert_eq!(r.trader.stats.makers_posted, 1, "{:#?}", r.log);
        // 订单到达前 Hyperliquid 买一涨到挂价之上 → 到达时会立即成交 → post-only 被拒
        quote(&mut r, t, (100.20, 100.22), (100.00, 100.02));
        t = run_for(&mut r, t, 2_000);
        assert_eq!(r.sim.resting_count(), 0);
        assert_eq!(r.trader.port.lot_count(), 0);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::IntentAborted { .. })), "{:#?}", r.log);
        assert!(!r.log.iter().any(|e| matches!(e, TradeEvent::Alert { level: "P1", .. })), "post-only 被拒不应告警");
        assert!(!r.trader.lane_frozen(LaneId(0)));
        let _ = t;
    }

    #[test]
    fn e3_pause_cancels_the_resting_order() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        assert_eq!(r.sim.resting_count(), 1);
        r.control(Control::Pause, t);
        t = run_for(&mut r, t, 3_000);
        assert_eq!(r.sim.resting_count(), 0);
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::Maker { what, .. } if what.contains("撤单"))));
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::IntentAborted { .. })));
        assert_eq!(r.trader.port.lot_count(), 0);
        let _ = t;
    }

    #[test]
    fn e3_partial_fills_are_hedged_piece_by_piece() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        assert_eq!(r.sim.resting_count(), 1);
        // 买盘只有 6 个：保守成交最多吃到 3 个（50%），而挂单约 5 个 → 只会部分成交；同一挂单一分钟内不再次成交
        r.sim.cfg.resting_fill_gap_ms = 60_000;
        quote_sz(&mut r, t, (100.30, 100.32, 6.0, 100.0), (100.00, 100.02, 100.0, 100.0));
        t = run_for(&mut r, t, 2_500);
        let hedged: f64 = r.log.iter().filter_map(|e| if let TradeEvent::Fill { venue: "lighter", qty, guard: false, .. } = e { Some(*qty) } else { None }).sum();
        let sold: f64 = r.log.iter().filter_map(|e| if let TradeEvent::Fill { venue: "hyperliquid", qty, guard: false, .. } = e { Some(*qty) } else { None }).sum();
        assert!(sold > 2.0 && sold < 4.9, "应当只部分成交：{sold}");
        assert!((hedged - sold).abs() < 0.01, "每次成交都要对冲：卖 {sold} 对冲 {hedged}");
        assert_eq!(r.trader.port.lot_count(), 0, "挂单还没收尾，lot 还不应建立\n{}", r.log.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>().join("\n"));
        // 超过最长挂单时间后撤掉剩余，收尾成 lot（数量 = 已成交部分）
        t = run_for(&mut r, t, 30_000);
        assert_eq!(r.sim.resting_count(), 0);
        assert_eq!(r.trader.port.net(LaneId(0), 0), Qty::ZERO);
        assert!(r.trader.port.lot_count() >= 1, "{:#?}", r.log);
        let lot_qty: f64 = r.trader.port.lots().map(|l| l.qty.to_f64()).sum();
        let sold_total: f64 = r.log.iter().filter_map(|e| if let TradeEvent::Fill { venue: "hyperliquid", qty, guard: false, .. } = e { Some(*qty) } else { None }).sum();
        assert!((lot_qty - sold_total).abs() < 0.01, "lot 数量 {lot_qty} 应等于成交 {sold_total}");
        let _ = t;
    }

    #[test]
    fn e3_markout_updates_a_sel_after_a_fill() {
        let mut r = runner_algo(1, Algo::E3);
        let mut t = warm(&mut r);
        maker_setup(&mut r, t);
        t = run_for(&mut r, t, 3_000);
        quote(&mut r, t, (100.30, 100.32), (100.00, 100.02));
        t = run_for(&mut r, t, 1_500);
        // 成交后 Lighter 中间价上涨 6bp（对 Plus 方向不利）→ A_sel 上调
        quote(&mut r, t, (100.30, 100.32), (100.06, 100.08));
        t = run_for(&mut r, t, 4_000);
        let snap = r.trader.snapshot(&r.engine, t);
        let a = snap.a_sel.iter().find(|(s, _)| s == "NVDA").map(|x| x.1).expect("应有 A_sel 估计");
        assert!(a > 1.5, "不利的 markout 应当抬高 A_sel（起步 1.5bp），实际 {a}");
        assert!(r.log.iter().any(|e| matches!(e, TradeEvent::Maker { what, .. } if what.starts_with("markout"))));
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

    /// E3 随机故障注入：挂单期间盘口随机游走（成交/穿价/毒性撤单/改价全都会发生），
    /// 叠加拒单、丢回报、部分成交、延迟尖峰、撤单延迟、停牌。收尾时的不变量同 E1，另外：不能留下孤儿挂单。
    #[test]
    fn randomized_e3_fault_injection_never_leaves_silent_exposure_or_orphan_orders() {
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
        let n_seeds: u64 = std::env::var("ARB_FAULT_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
        let (mut frozen_cases, mut clean_cases, mut with_makers, mut with_lots) = (0, 0, 0, 0);
        for seed in 1..=n_seeds {
            let mut rng = Rng(seed * 104_729);
            let mut r = runner_algo(1, Algo::E3);
            let mut t = warm(&mut r);
            r.sim.cfg.cancel_latency_ms = 100 + rng.below(1400) as i64;
            r.sim.cfg.maker_latency_ms = 100 + rng.below(700) as i64;
            r.sim.cfg.resting_fill_gap_ms = 200 + rng.below(3000) as i64;
            for _ in 0..rng.below(5) {
                let v = venues[rng.below(2) as usize];
                match rng.below(5) {
                    0 => r.sim.faults.reject_next.push_back((v, "随机拒单".into())),
                    1 => {
                        r.sim.faults.drop_reports.insert(v, 1 + rng.below(3) as u32);
                    }
                    2 => {
                        r.sim.faults.fill_frac_next.insert(v, (1 + rng.below(3) as u32, 0.2 + 0.1 * rng.below(8) as f64));
                    }
                    3 => {
                        r.sim.faults.extra_latency_ms.insert(v, rng.below(2500) as i64);
                    }
                    _ => {}
                }
            }
            maker_setup(&mut r, t);
            let halt_venue = venues[rng.below(2) as usize];
            let will_halt = rng.below(3) == 0;
            let halt_start = t + 500 + rng.below(8000) as i64;
            let mut halt_until = 0i64;
            let converge_at = t + 45_000;
            let end = converge_at + 100_000; // 收敛后留足时间：意图收尾、守护、对账都要走完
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
                if t < converge_at {
                    // 随机游走：Hyperliquid 的卖一在 100.08…100.45 之间跳动，Lighter 偶尔抖动；有时单档很薄（部分成交）
                    if rng.below(4) == 0 {
                        let bid = 100.08 + 0.01 * rng.below(38) as f64;
                        let lb = 100.00 + 0.01 * rng.below(3) as f64;
                        let thin = if rng.below(5) == 0 { 6.0 } else { 100.0 };
                        quote_sz(&mut r, t, (bid, bid + 0.06, thin, 100.0), (lb, lb + 0.02, 100.0, 100.0));
                    }
                } else if t == converge_at {
                    quote(&mut r, t, (100.00, 100.02), (100.00, 100.02));
                }
                r.tick(t);
            }
            let (ea, lb) = (r.sim.position(LaneId(0), Venue::Hyperliquid, 0).0, r.sim.position(LaneId(0), Venue::Lighter, 0).0);
            let net = ea + lb;
            let frozen = r.trader.lane_frozen(LaneId(0));
            let p0 = r.alerts.iter().any(|(l, _)| *l == AlertLevel::P0);
            // 容差 = 守护的“灰尘”口径（$5，低于两所最小名义额，本来就无法再对冲）：100 美元的标的 ≈ 0.05
            let step = 5_000_000i64;
            let dump = |r: &Runner| r.log.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>().join("\n");
            if net.abs() > step {
                assert!(frozen && p0, "种子 {seed}：净敞口 {net} 却没有冻结/告警（hl={ea} lighter={lb}）\n{}", dump(&r));
                frozen_cases += 1;
            } else {
                clean_cases += 1;
            }
            let seen = r.trader.port.net(LaneId(0), 0).0;
            assert!((seen - net).abs() <= step || frozen, "种子 {seed}：账本净敞口 {seen} ≠ 真实 {net}\n{}", dump(&r));
            let lot_qty: i64 = r.trader.port.lots().map(|l| l.qty.0).sum();
            assert!(lot_qty <= ea.abs().max(lb.abs()) + step || frozen, "种子 {seed}：lot 总量 {lot_qty} 超过持仓 hl={ea} lighter={lb}\n{}", dump(&r));
            assert_eq!(r.sim.resting_count(), 0, "种子 {seed}：收尾后交易所还有孤儿挂单\n{}", dump(&r));
            if r.trader.stats.makers_posted > 0 {
                with_makers += 1;
            }
            if r.trader.port.lot_count() + r.trader.port.closed().count() > 0 {
                with_lots += 1;
            }
        }
        assert!(clean_cases > n_seeds as usize / 2, "大多数种子应该正常收敛：clean={clean_cases} frozen={frozen_cases}");
        assert!(with_makers as u64 > n_seeds / 2, "测试应当真的挂出过单：{with_makers}/{n_seeds}");
        assert!(with_lots as u64 > n_seeds / 4, "测试应当真的成交过：{with_lots}/{n_seeds}");
    }

    #[test]
    fn hot_updated_params_reach_risk_exec_and_guard_of_a_running_trader() {
        let mut r = runner();
        let mut t = warm(&mut r);
        // 把单品种上限压到 1 美元：机会再大也开不了仓
        let mut tp = r.trader.params().clone();
        let orig = tp.clone();
        tp.risk.max_pair_notional_usd = 1.0;
        tp.exec.t1_ms = 4321;
        tp.guard.slip_start_bp = 21.0;
        r.trader.set_params(tp);
        assert_eq!((r.trader.risk.limits.max_pair_notional_usd, r.trader.guard.params.slip_start_bp, r.trader.exec.params.t1_ms), (1.0, 21.0, 4321));
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.orders_placed, 0, "{:#?}", r.log);
        // 放开后，同一个机会立刻可以开
        r.trader.set_params(orig);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.trader.port.lot_count(), 1, "{:#?}", r.log.iter().rev().take(6).collect::<Vec<_>>());
        let _ = t;
    }

    #[test]
    fn paused_never_opens_and_scenario_is_deterministic() {
        // 暂停时不开仓
        let mut r = runner();
        let mut t = warm(&mut r);
        r.control(Control::Pause, t);
        open_opportunity(&mut r, t);
        t = run_for(&mut r, t, 5_000);
        assert_eq!(r.orders_placed, 0);
        // 同一场景跑两次，事件日志逐字节一致
        let run = || {
            let mut r = runner();
            let t = warm(&mut r);
            open_opportunity(&mut r, t);
            let t = run_for(&mut r, t, 5_000);
            quote(&mut r, t, (100.00, 100.02), (100.00, 100.02));
            run_for(&mut r, t, 8_000);
            serde_json::to_string(&r.log).unwrap()
        };
        assert_eq!(run(), run());
        let _ = t;
    }

    // ───────────── 每对一个 session_kind（Moi 新增，Top 里时段是全局的） ─────────────

    /// 周六 11:00 美东（2026-11-07 16:00 UTC）：美股休市
    const T_SAT: i64 = 1_794_067_200_000;

    fn evp(venue: Venue, ts: i64, pair: u16, payload: Payload) -> Event {
        Event { ts_mono_ns: 0, ts_wall_ms: ts, ts_exch_ms: Some(ts), venue, pair, payload }
    }
    fn quote_p(r: &mut Runner, ts: i64, pair: u16, a: (f64, f64), b: (f64, f64)) {
        r.market(&evp(Venue::Hyperliquid, ts, pair, Payload::BookSnapshot { bids: vec![lv(a.0, 100.0)], asks: vec![lv(a.1, 100.0)], nonce: None }));
        r.market(&evp(Venue::Lighter, ts, pair, Payload::BookSnapshot { bids: vec![lv(b.0, 100.0)], asks: vec![lv(b.1, 100.0)], nonce: Some(ts as u64) }));
    }
    fn alive_p(r: &mut Runner, ts: i64, pair: u16) {
        r.market(&evp(Venue::Hyperliquid, ts, pair, Payload::Ctx(CtxUpdate { oracle: Some(100.01), funding_bp_h: Some(0.0), ..Default::default() })));
        r.market(&evp(Venue::Lighter, ts, pair, Payload::Ctx(CtxUpdate { index: Some(100.01), funding_bp_h: Some(0.0), ..Default::default() })));
    }

    /// 一个引擎、两个对：0 = 美股对（NVDA），1 = 全天候对（BTC）。
    fn runner_mixed() -> Runner {
        let mk = |sym: &str, coin: &str, id: u32| PairCfg { symbol: sym.into(), hl_coin: coin.into(), lighter_market_id: id, enabled: true, qty_step: "0.001".into() };
        let meta = |kind| PairMeta { hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 4, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, session_kind: kind, ..Default::default() };
        let engine = Engine::new(
            vec![(mk("NVDA", "io:NVDA", 15), meta(moi_strategy::SessionKind::Nyse)), (mk("BTC", "BTC", 1), meta(moi_strategy::SessionKind::Continuous))],
            Params::default(),
            Calendar::nyse_default(),
        );
        let mut trader = Trader::new(TradeParams { layers: 1, ..Default::default() }, vec![lane_with(Algo::E1)]);
        let mut cmds = vec![];
        trader.control(Control::Resume, T_SAT, &mut cmds);
        let sim = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        Runner::new(engine, trader, sim)
    }

    fn run_mixed(r: &mut Runner, start: i64, ms: i64) -> i64 {
        let mut t = start;
        while t < start + ms {
            t += 200;
            if t % 1000 == 0 {
                alive_p(r, t, 0);
                alive_p(r, t, 1);
            }
            r.tick(t);
        }
        t
    }

    #[test]
    fn weekend_nyse_pair_stays_flat_while_the_24x7_pair_opens() {
        let mut r = runner_mixed();
        for pair in [0u16, 1] {
            r.market(&evp(Venue::Hyperliquid, T_SAT, pair, Payload::Link(LinkState::Up)));
            r.market(&evp(Venue::Lighter, T_SAT, pair, Payload::Link(LinkState::Up)));
            quote_p(&mut r, T_SAT, pair, (100.00, 100.02), (100.00, 100.02));
        }
        // 周六：同一个引擎里两个对处在不同的时段
        use moi_strategy::SessionState;
        assert_eq!(r.engine.session_info_of(0, T_SAT).state, SessionState::Weekend);
        assert_eq!(r.engine.session_info_of(1, T_SAT).state, SessionState::Continuous);
        assert!(!r.engine.session_info_of(0, T_SAT).opens_allowed());
        assert!(r.engine.session_info_of(1, T_SAT).opens_allowed());

        // 预热 40 分钟（两个对都没有机会）
        let mut t = run_mixed(&mut r, T_SAT, 40 * 60_000);
        assert_eq!(r.orders_placed, 0);
        let views = r.engine.views(t);
        assert!(views[1].warmed, "24x7 对按“永远在正常时段”预热，应该已经预热好");
        assert!(!views[0].warmed, "美股对在周末没有 RTH 样本，不会预热");
        let session_gate = |pair: usize| r.engine.pair_gates(pair, t).into_iter().find(|c| c.code == "SESSION").unwrap();
        assert!(!session_gate(0).ok);
        assert!(session_gate(1).ok);

        // 两个对同时出现 30bp 的 Plus 机会：只有 24x7 的对会开
        quote_p(&mut r, t, 0, (100.30, 100.32), (100.00, 100.02));
        quote_p(&mut r, t, 1, (100.30, 100.32), (100.00, 100.02));
        t = run_mixed(&mut r, t, 5_000);
        let lots: Vec<_> = r.trader.port.lots().collect();
        assert_eq!(lots.len(), 1, "log: {:#?}", r.log.iter().rev().take(10).collect::<Vec<_>>());
        assert_eq!(lots[0].pair, 1, "开仓的必须是 24x7 的 BTC 对");
        assert_eq!(r.sim.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO, "美股对不能有仓位");
        assert!(r.sim.position(LaneId(0), Venue::Hyperliquid, 1).0 < 0);
        assert!(r.sim.position(LaneId(0), Venue::Lighter, 1).0 > 0);
        // 24x7 对的 LULD 带是关的（全天候没有带），所以没有 LULD 相关的拒绝
        assert!(r.engine.eval_dir(1, moi_core::trade::Dir::Plus, Qty::from_f64(0.5), t).unwrap().luld_ok);
        let _ = t;
    }

    #[test]
    fn restart_with_an_intent_base_never_reuses_old_intent_ids() {
        // “上一次运行”用掉了一些序号
        let mut first = runner();
        let t = warm(&mut first);
        open_opportunity(&mut first, t);
        run_for(&mut first, t, 5_000);
        assert_eq!(first.trader.port.lot_count(), 1);
        let used = first.trader.intent_high_water();
        assert!(used > 1);

        // “重启”：新进程把起点抬到高水位之后再加一个大步长（运行时就是这样做的）
        let mut second = runner();
        second.trader.set_intent_base(used + 1_000_000);
        let t = warm(&mut second);
        open_opportunity(&mut second, t);
        run_for(&mut second, t, 5_000);
        assert_eq!(second.trader.port.lot_count(), 1, "抬高起点不影响正常开仓");
        assert!(second.trader.intent_high_water() > used + 1_000_000, "新进程的意图序号必须全部落在旧高水位之上");
    }
}
