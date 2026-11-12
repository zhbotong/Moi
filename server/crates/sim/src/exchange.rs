//! 模拟交易所：确定性（带种子的伪随机）、可注入故障。
//! 订单经过“延迟 → 到达 → 按当时的订单簿保守撮合 → 回报/持仓流延迟送达”。
//! Hyperliquid（Hyperliquid）吃单端到端约 0.9 秒，Lighter 约 0.4 秒（含 300ms 减速带），可配置。

use moi_core::trade::{ClientId, DoneReason, LaneId, MarginView, OrderEvent, OrderEventKind, OrderReq, PositionUpdate, Side};
use moi_core::{Px, Qty, Venue, SCALE};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// 撮合所需的订单簿访问
pub trait BookAccess {
    /// 买入取卖盘（升序），卖出取买盘（降序）
    fn levels(&self, pair: u16, venue: Venue, buy: bool, n: usize) -> Vec<(f64, f64)>;
    fn taker_fee_bp(&self, pair: u16, venue: Venue) -> f64;
    fn maker_fee_bp(&self, pair: u16, venue: Venue) -> f64;
    fn mid(&self, pair: u16, venue: Venue) -> Option<f64>;
    /// (买一, 卖一)
    fn best(&self, pair: u16, venue: Venue) -> Option<(f64, f64)>;
    /// 下单数量步长（0 = 不取整）。真实交易所的成交量一定是步长的整数倍，模拟盘的成交也必须如此
    fn qty_step(&self, _pair: u16) -> f64 {
        0.0
    }
}

/// 向下取整到步长的整数倍（`step <= 0` 时原样返回）。容差防止 0.3/0.1 这类浮点误差少算一步
fn floor_to_step(x: f64, step: f64) -> f64 {
    if step <= 0.0 {
        x
    } else {
        ((x / step) + 1e-9).floor() * step
    }
}

impl BookAccess for moi_strategy::Engine {
    fn levels(&self, pair: u16, venue: Venue, buy: bool, n: usize) -> Vec<(f64, f64)> {
        moi_strategy::Engine::levels(self, pair as usize, venue, buy, n)
    }
    fn taker_fee_bp(&self, pair: u16, venue: Venue) -> f64 {
        moi_strategy::Engine::taker_fee_bp(self, pair as usize, venue)
    }
    fn maker_fee_bp(&self, pair: u16, venue: Venue) -> f64 {
        moi_strategy::Engine::maker_fee_bp(self, pair as usize, venue)
    }
    fn mid(&self, pair: u16, venue: Venue) -> Option<f64> {
        moi_strategy::Engine::mid(self, pair as usize, venue)
    }
    fn best(&self, pair: u16, venue: Venue) -> Option<(f64, f64)> {
        moi_strategy::Engine::best_bid_ask(self, pair as usize, venue)
    }
    fn qty_step(&self, pair: u16) -> f64 {
        moi_strategy::Engine::qty_step(self, pair as usize).to_f64()
    }
}

#[derive(Clone, Debug)]
pub struct SimConfig {
    pub seed: u64,
    pub hl_latency_ms: i64,
    pub lighter_latency_ms: i64,
    pub jitter_ms: i64,
    /// 撮合后回报送达的延迟
    pub report_delay_ms: i64,
    /// 持仓流相对成交的延迟
    pub pos_delay_ms: i64,
    /// 保守成交模型：只能吃到显示数量的这一比例（其余被别的流量吃掉）
    pub depth_haircut: f64,
    pub init_equity_usd: f64,
    pub leverage: f64,
    pub margin_period_ms: i64,
    /// Hyperliquid 挂单（ALO）到达交易所的延迟；撤单延迟（HL 文档：撤单与 ALO 约 380ms）
    pub maker_latency_ms: i64,
    pub cancel_latency_ms: i64,
    /// 同一个挂单两次成交之间的最小间隔（避免同一份显示流动性被反复消耗）
    pub resting_fill_gap_ms: i64,
}
impl Default for SimConfig {
    fn default() -> Self {
        Self { seed: 42, hl_latency_ms: 900, lighter_latency_ms: 400, jitter_ms: 150, report_delay_ms: 40, pos_delay_ms: 300, depth_haircut: 0.5, init_equity_usd: 5_000.0, leverage: 3.0, margin_period_ms: 1000, maker_latency_ms: 400, cancel_latency_ms: 400, resting_fill_gap_ms: 1000 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SimOut {
    Order(OrderEvent),
    Position(PositionUpdate),
    Margin { lane: LaneId, venue: Venue, view: MarginView },
    /// 只有真实网关会发：私有流断开、持仓轮询连续失败、全撤失败……（模拟交易所不会出现）
    Alert(moi_core::trade::AlertLevel, String),
}

#[derive(Default, Debug)]
pub struct Faults {
    /// 下一批订单被拒（按交易所）
    pub reject_next: VecDeque<(Venue, String)>,
    /// 该交易所接下来 n 个订单的回报丢失（订单照常执行，持仓流照常送达）
    pub drop_reports: HashMap<Venue, u32>,
    /// 该交易所额外延迟（毫秒）
    pub extra_latency_ms: HashMap<Venue, i64>,
    /// 该交易所接下来 n 个订单只成交这一比例
    pub fill_frac_next: HashMap<Venue, (u32, f64)>,
    /// 该交易所暂时拒绝一切订单（如 LULD 卡住）
    pub halted: HashMap<Venue, bool>,
}

#[derive(Debug, Clone)]
struct SimOrder {
    /// 原始请求：调试时看（`Debug` 输出里有它），模拟交易所自己不再读它
    #[allow(dead_code)]
    req: OrderReq,
    filled: Qty,
    events: Vec<(i64, OrderEventKind)>,
    /// 已经通过对账报告过（再次对账不重复报告，与真实网关一致）
    reconciled: bool,
}

#[derive(Debug, Clone)]
struct Resting {
    req: OrderReq,
    remaining: Qty,
    last_fill_ms: i64,
}

enum Item {
    Arrive(OrderReq, bool /*report dropped*/),
    Cancel(ClientId),
    Emit(SimOut),
}

pub struct SimExchange {
    pub cfg: SimConfig,
    pub faults: Faults,
    rng: u64,
    seq: u64,
    queue: BTreeMap<(i64, u64), Item>,
    pos: HashMap<(LaneId, Venue, u16), i64>,
    orders: HashMap<ClientId, SimOrder>,
    /// 在簿上挂着的 ALO 订单（用 BTreeMap 保证遍历顺序确定）
    resting: BTreeMap<ClientId, Resting>,
    lanes: Vec<LaneId>,
    last_margin_ms: i64,
    pub fills: u64,
}

impl SimExchange {
    pub fn new(cfg: SimConfig, lanes: Vec<LaneId>) -> Self {
        let rng = cfg.seed.max(1);
        Self { cfg, faults: Faults::default(), rng, seq: 0, queue: BTreeMap::new(), pos: HashMap::new(), orders: HashMap::new(), resting: BTreeMap::new(), lanes, last_margin_ms: 0, fills: 0 }
    }

    fn rand(&mut self) -> u64 {
        // SplitMix64：确定性
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn push(&mut self, at: i64, it: Item) {
        self.seq += 1;
        self.queue.insert((at, self.seq), it);
    }

    pub fn position(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty {
        Qty(self.pos.get(&(lane, venue, pair)).copied().unwrap_or(0))
    }

    pub fn latency(&mut self, venue: Venue) -> i64 {
        let base = if venue == Venue::Hyperliquid { self.cfg.hl_latency_ms } else { self.cfg.lighter_latency_ms };
        let jitter = if self.cfg.jitter_ms > 0 { (self.rand() % (self.cfg.jitter_ms as u64 * 2 + 1)) as i64 - self.cfg.jitter_ms } else { 0 };
        (base + jitter + self.faults.extra_latency_ms.get(&venue).copied().unwrap_or(0)).max(5)
    }

    /// 提交订单：经延迟后到达交易所
    pub fn submit(&mut self, req: &OrderReq, now_ms: i64) {
        let lat = if req.tif == moi_core::trade::Tif::Alo && req.venue == Venue::Hyperliquid {
            let extra = self.faults.extra_latency_ms.get(&req.venue).copied().unwrap_or(0);
            (self.cfg.maker_latency_ms + extra).max(5)
        } else {
            self.latency(req.venue)
        };
        let drop = match self.faults.drop_reports.get_mut(&req.venue) {
            Some(n) if *n > 0 => {
                *n -= 1;
                true
            }
            _ => false,
        };
        self.orders.insert(req.cid, SimOrder { req: req.clone(), filled: Qty::ZERO, events: vec![], reconciled: false });
        self.push(now_ms + lat, Item::Arrive(req.clone(), drop));
    }

    /// 撤单：经撤单延迟后到达交易所；订单若还挂着就撤掉并回报 Done(Canceled)，若已经成交/结束则无事发生。
    /// 撤单与成交的先后由到达时间决定：撤单到达前发生的成交照常成交。
    pub fn cancel(&mut self, cid: ClientId, now_ms: i64) {
        let extra = self.faults.extra_latency_ms.get(&Venue::Hyperliquid).copied().unwrap_or(0);
        self.push(now_ms + (self.cfg.cancel_latency_ms + extra).max(5), Item::Cancel(cid));
    }

    /// 撤掉某 lane 某交易所（可选某品种）的全部挂单
    pub fn cancel_all(&mut self, lane: LaneId, venue: Venue, pair: Option<u16>, now_ms: i64) {
        let cids: Vec<ClientId> = self.resting.iter().filter(|(c, r)| c.lane == lane.0 && r.req.venue == venue && pair.map_or(true, |p| r.req.pair == p)).map(|(c, _)| *c).collect();
        for c in cids {
            self.cancel(c, now_ms);
        }
    }

    pub fn resting_count(&self) -> usize {
        self.resting.len()
    }

    /// 对账：返回订单的真实状态（成交与终态），在 `report_delay` 后送达
    pub fn reconcile(&mut self, cid: ClientId, now_ms: i64) {
        let Some(o) = self.orders.get_mut(&cid) else { return };
        if o.events.is_empty() || o.reconciled {
            return; // 订单还没到达交易所（稍后再对账）或已经报告过
        }
        o.reconciled = true;
        let evs: Vec<(i64, OrderEventKind)> = o.events.clone();
        let at = now_ms + self.cfg.report_delay_ms;
        for (i, (ts, k)) in evs.into_iter().enumerate() {
            // 事件时间是订单在交易所执行的时间，送达时间是现在之后
            self.push(at + i as i64, Item::Emit(SimOut::Order(OrderEvent { ts_ms: ts, cid, kind: k })));
        }
    }

    /// 取出到期的输出；到达的订单按 `books`（当前订单簿）撮合。
    pub fn poll(&mut self, now_ms: i64, books: &dyn BookAccess) -> Vec<SimOut> {
        let mut out = Vec::new();
        loop {
            let Some((&(at, seq), _)) = self.queue.iter().next() else { break };
            if at > now_ms {
                break;
            }
            let item = self.queue.remove(&(at, seq)).unwrap();
            match item {
                Item::Emit(o) => out.push(o),
                Item::Arrive(req, drop) => self.on_arrive(req, drop, at, books),
                Item::Cancel(cid) => self.on_cancel(cid, at),
            }
        }
        self.fill_resting(now_ms, books);
        // 周期性的保证金视图
        if now_ms - self.last_margin_ms >= self.cfg.margin_period_ms {
            self.last_margin_ms = now_ms;
            for lane in self.lanes.clone() {
                for v in [Venue::Hyperliquid, Venue::Lighter] {
                    out.push(SimOut::Margin { lane, venue: v, view: self.margin_view(lane, v, books) });
                }
            }
        }
        // 刚由 on_arrive 排入、且已到期的事件也要在本次返回
        loop {
            let Some((&(at, seq), _)) = self.queue.iter().next() else { break };
            if at > now_ms {
                break;
            }
            if let Some(Item::Emit(o)) = self.queue.remove(&(at, seq)) {
                out.push(o);
            }
        }
        out
    }

    fn margin_view(&self, lane: LaneId, venue: Venue, books: &dyn BookAccess) -> MarginView {
        let mut notional = 0.0;
        for ((l, v, p), q) in &self.pos {
            if *l == lane && *v == venue {
                notional += (*q as f64 / SCALE as f64).abs() * books.mid(*p, venue).unwrap_or(0.0);
            }
        }
        let used = notional / self.cfg.leverage;
        MarginView { equity_usd: self.cfg.init_equity_usd, margin_used_usd: used, available_usd: (self.cfg.init_equity_usd - used).max(0.0) }
    }

    fn on_cancel(&mut self, cid: ClientId, at: i64) {
        if self.resting.remove(&cid).is_none() {
            return;
        }
        let rd = self.cfg.report_delay_ms;
        if let Some(o) = self.orders.get_mut(&cid) {
            o.events.push((at, OrderEventKind::Done { reason: DoneReason::Canceled }));
        }
        self.push(at + rd, Item::Emit(SimOut::Order(OrderEvent { ts_ms: at, cid, kind: OrderEventKind::Done { reason: DoneReason::Canceled } })));
    }

    /// 挂单成交（保守）：只有对手方价格严格穿过我们的价格才成交（不假设排在队首），
    /// 只能吃到穿价那几档显示数量的 `depth_haircut`，成交价是我们自己的挂单价，按 maker 费率计费。
    fn fill_resting(&mut self, now_ms: i64, books: &dyn BookAccess) {
        let cids: Vec<ClientId> = self.resting.keys().copied().collect();
        for cid in cids {
            let r = self.resting[&cid].clone();
            if now_ms - r.last_fill_ms < self.cfg.resting_fill_gap_ms {
                continue;
            }
            let buy = r.req.side == Side::Buy;
            let p = r.req.limit_px.to_f64();
            // 我们买：看卖盘，卖价 < 我们的买价才算被吃到；我们卖：看买盘，买价 > 我们的卖价
            let avail: f64 = books
                .levels(r.req.pair, r.req.venue, buy, 40)
                .into_iter()
                .take_while(|(px, _)| if buy { *px < p - 1e-9 } else { *px > p + 1e-9 })
                .map(|(_, q)| q * self.cfg.depth_haircut)
                .sum();
            let fill = floor_to_step(avail.min(r.remaining.to_f64()), books.qty_step(r.req.pair));
            if fill <= 1e-12 {
                continue;
            }
            let fq = Qty::from_f64(fill);
            if fq.0 <= 0 {
                continue;
            }
            let fee = fill * p * books.maker_fee_bp(r.req.pair, r.req.venue) / 1e4;
            let rd = self.cfg.report_delay_ms;
            let lane = LaneId(cid.lane);
            let e = self.pos.entry((lane, r.req.venue, r.req.pair)).or_insert(0);
            *e += fq.0 * r.req.side.sign();
            let size = Qty(*e);
            self.fills += 1;
            self.push(now_ms + self.cfg.pos_delay_ms, Item::Emit(SimOut::Position(PositionUpdate { ts_ms: now_ms, lane, venue: r.req.venue, pair: r.req.pair, size })));
            let remaining = Qty((r.remaining.0 - fq.0).max(0));
            let done = remaining.0 <= 1;
            let mut evs = vec![OrderEventKind::Fill { qty: fq, px: r.req.limit_px, fee_usd: fee }];
            if done {
                evs.push(OrderEventKind::Done { reason: DoneReason::Filled });
                self.resting.remove(&cid);
            } else if let Some(x) = self.resting.get_mut(&cid) {
                x.remaining = remaining;
                x.last_fill_ms = now_ms;
            }
            if let Some(o) = self.orders.get_mut(&cid) {
                o.filled.0 += fq.0;
                for k in &evs {
                    o.events.push((now_ms, k.clone()));
                }
            }
            for (i, k) in evs.into_iter().enumerate() {
                self.push(now_ms + rd + i as i64, Item::Emit(SimOut::Order(OrderEvent { ts_ms: now_ms, cid, kind: k })));
            }
        }
    }

    fn on_arrive(&mut self, req: OrderReq, drop_reports: bool, at: i64, books: &dyn BookAccess) {
        let rd = self.cfg.report_delay_ms;
        let mut evs: Vec<OrderEventKind> = vec![];
        // ALO（post-only）：会立即成交的直接拒绝，否则挂在簿上等对手方穿价
        if req.tif == moi_core::trade::Tif::Alo {
            let crosses = books.best(req.pair, req.venue).map_or(false, |(bid, ask)| {
                let p = req.limit_px.to_f64();
                if req.side == Side::Buy { p >= ask - 1e-9 } else { p <= bid + 1e-9 }
            });
            if self.faults.halted.get(&req.venue).copied().unwrap_or(false) {
                evs.push(OrderEventKind::Rejected { reason: "交易所暂停交易（模拟 LULD/停牌）".into() });
            } else if let Some(i) = self.faults.reject_next.iter().position(|(v, _)| *v == req.venue) {
                let (_, reason) = self.faults.reject_next.remove(i).unwrap();
                evs.push(OrderEventKind::Rejected { reason });
            } else if crosses {
                evs.push(OrderEventKind::Rejected { reason: "Post only order would have immediately matched".into() });
            } else {
                evs.push(OrderEventKind::Acked);
                self.resting.insert(req.cid, Resting { remaining: req.qty, req: req.clone(), last_fill_ms: i64::MIN / 2 });
            }
            let evs: Vec<(i64, OrderEventKind)> = evs.into_iter().map(|k| (at, k)).collect();
            if let Some(o) = self.orders.get_mut(&req.cid) {
                o.events = evs.clone();
            }
            if !drop_reports {
                for (i, (ts, k)) in evs.into_iter().enumerate() {
                    self.push(at + rd + i as i64, Item::Emit(SimOut::Order(OrderEvent { ts_ms: ts, cid: req.cid, kind: k })));
                }
            }
            return;
        }
        if self.faults.halted.get(&req.venue).copied().unwrap_or(false) {
            evs.push(OrderEventKind::Rejected { reason: "交易所暂停交易（模拟 LULD/停牌）".into() });
        } else if let Some(i) = self.faults.reject_next.iter().position(|(v, _)| *v == req.venue) {
            let (_, reason) = self.faults.reject_next.remove(i).unwrap();
            evs.push(OrderEventKind::Rejected { reason });
        } else {
            evs.push(OrderEventKind::Acked);
            let buy = req.side == Side::Buy;
            let mut remaining = req.qty.to_f64();
            // reduce-only：只能减仓
            let cur = self.position(LaneId(req.cid.lane), req.venue, req.pair).0;
            if req.reduce_only {
                let reducible = if buy { (-cur).max(0) } else { cur.max(0) } as f64 / SCALE as f64;
                remaining = remaining.min(reducible);
            }
            let frac = match self.faults.fill_frac_next.get_mut(&req.venue) {
                Some((n, f)) if *n > 0 => {
                    *n -= 1;
                    Some(*f)
                }
                _ => None,
            };
            if let Some(f) = frac {
                remaining *= f;
            }
            let limit = req.limit_px.to_f64();
            let fee_bp = books.taker_fee_bp(req.pair, req.venue);
            let step = books.qty_step(req.pair);
            let mut filled = 0.0;
            for (px, qty) in books.levels(req.pair, req.venue, buy, 40) {
                if remaining <= 1e-12 {
                    break;
                }
                if (buy && px > limit + 1e-9) || (!buy && px < limit - 1e-9) {
                    break;
                }
                let take = floor_to_step(remaining.min(qty * self.cfg.depth_haircut), step);
                if take <= 1e-12 {
                    continue;
                }
                remaining -= take;
                filled += take;
                evs.push(OrderEventKind::Fill { qty: Qty::from_f64(take), px: Px::from_f64(px), fee_usd: take * px * fee_bp / 1e4 });
            }
            if filled > 0.0 {
                self.fills += 1;
                let delta = Qty::from_f64(filled).0 * req.side.sign();
                let e = self.pos.entry((LaneId(req.cid.lane), req.venue, req.pair)).or_insert(0);
                *e += delta;
                let size = Qty(*e);
                // 快照的状态时间 = 成交发生的时间；送达晚 pos_delay
                let pu = PositionUpdate { ts_ms: at, lane: LaneId(req.cid.lane), venue: req.venue, pair: req.pair, size };
                self.push(at + self.cfg.pos_delay_ms, Item::Emit(SimOut::Position(pu)));
            }
            let all = Qty::from_f64(filled) >= req.qty || (req.qty.0 - Qty::from_f64(filled).0) <= 1;
            evs.push(OrderEventKind::Done { reason: if all { DoneReason::Filled } else { DoneReason::Expired } });
        }
        let evs: Vec<(i64, OrderEventKind)> = evs.into_iter().map(|k| (at, k)).collect();
        if let Some(o) = self.orders.get_mut(&req.cid) {
            o.events = evs.clone();
            for (_, e) in &evs {
                if let OrderEventKind::Fill { qty, .. } = e {
                    o.filled.0 += qty.0;
                }
            }
        }
        if !drop_reports {
            for (i, (ts, k)) in evs.into_iter().enumerate() {
                let t = at + rd + i as i64; // 同一订单的回报保持顺序；事件时间仍是执行时间
                self.push(t, Item::Emit(SimOut::Order(OrderEvent { ts_ms: ts, cid: req.cid, kind: k })));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::{Class, Tif};

    struct Books;
    impl BookAccess for Books {
        fn levels(&self, _: u16, venue: Venue, buy: bool, _: usize) -> Vec<(f64, f64)> {
            let _ = venue;
            if buy { vec![(100.02, 10.0), (100.04, 10.0)] } else { vec![(100.00, 10.0), (99.98, 10.0)] }
        }
        fn taker_fee_bp(&self, _: u16, venue: Venue) -> f64 {
            if venue == Venue::Hyperliquid { 0.9 } else { 0.0 }
        }
        fn maker_fee_bp(&self, _: u16, venue: Venue) -> f64 {
            if venue == Venue::Hyperliquid { 0.3 } else { 0.0 }
        }
        fn mid(&self, _: u16, _: Venue) -> Option<f64> {
            Some(100.01)
        }
        fn best(&self, _: u16, _: Venue) -> Option<(f64, f64)> {
            Some((100.00, 100.02))
        }
    }

    fn req(side: Side, qty: f64, limit: f64, venue: Venue) -> OrderReq {
        OrderReq { cid: ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 }, venue, pair: 0, side, qty: Qty::from_f64(qty), limit_px: Px::from_f64(limit), tif: Tif::Ioc, reduce_only: false, class: Class::Open, expire_ms: None }
    }

    #[test]
    fn latency_fill_and_position_stream_timing() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        x.submit(&req(Side::Buy, 2.0, 100.03, Venue::Hyperliquid), 1_000);
        // 到达前什么都没有
        assert!(x.poll(1_800, &Books).iter().all(|o| matches!(o, SimOut::Margin { .. })));
        // 900ms 到达 + 40ms 回报：Acked/Fill/Done
        let evs = x.poll(1_960, &Books);
        let kinds: Vec<_> = evs.iter().filter_map(|o| if let SimOut::Order(e) = o { Some(e.kind.clone()) } else { None }).collect();
        assert!(matches!(kinds[0], OrderEventKind::Acked));
        // 限价 100.03 只能吃第一档：10×50% = 5 ≥ 2，全部成交
        assert!(matches!(kinds[1], OrderEventKind::Fill { .. }));
        assert!(matches!(kinds.last().unwrap(), OrderEventKind::Done { reason: DoneReason::Filled }));
        // 持仓流晚 300ms
        assert!(!evs.iter().any(|o| matches!(o, SimOut::Position(_))));
        let later = x.poll(2_300, &Books);
        assert!(later.iter().any(|o| matches!(o, SimOut::Position(p) if p.size == Qty::from_f64(2.0))));
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(2.0));
    }

    #[test]
    fn conservative_haircut_limit_and_expiry() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        // 想买 8，限价只够吃第一档（5 可得）→ 部分成交，Expired
        x.submit(&req(Side::Buy, 8.0, 100.03, Venue::Lighter), 0);
        let evs = x.poll(1_000, &Books);
        let fills: f64 = evs.iter().filter_map(|o| if let SimOut::Order(OrderEvent { kind: OrderEventKind::Fill { qty, .. }, .. }) = o { Some(qty.to_f64()) } else { None }).sum();
        assert!((fills - 5.0).abs() < 1e-9);
        assert!(evs.iter().any(|o| matches!(o, SimOut::Order(OrderEvent { kind: OrderEventKind::Done { reason: DoneReason::Expired }, .. }))));
    }

    /// 每档数量带零头的盘口（半数深度后落在步长之间），步长 0.001
    struct Stepped;
    impl BookAccess for Stepped {
        fn levels(&self, p: u16, v: Venue, buy: bool, n: usize) -> Vec<(f64, f64)> {
            Books.levels(p, v, buy, n).into_iter().map(|(px, _)| (px, 0.123)).collect()
        }
        fn taker_fee_bp(&self, p: u16, v: Venue) -> f64 {
            Books.taker_fee_bp(p, v)
        }
        fn maker_fee_bp(&self, p: u16, v: Venue) -> f64 {
            Books.maker_fee_bp(p, v)
        }
        fn mid(&self, p: u16, v: Venue) -> Option<f64> {
            Books.mid(p, v)
        }
        fn best(&self, p: u16, v: Venue) -> Option<(f64, f64)> {
            Books.best(p, v)
        }
        fn qty_step(&self, _: u16) -> f64 {
            0.001
        }
    }

    #[test]
    fn fills_are_whole_multiples_of_the_qty_step() {
        // 每档显示 0.123，半数深度 = 0.0615：不取整就会得到 0.0615 这种真实交易所不可能给出的成交量
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        x.submit(&req(Side::Buy, 0.5, 100.05, Venue::Hyperliquid), 0);
        let evs = x.poll(2_000, &Stepped);
        let fills: Vec<i64> = evs.iter().filter_map(|o| if let SimOut::Order(OrderEvent { kind: OrderEventKind::Fill { qty, .. }, .. }) = o { Some(qty.0) } else { None }).collect();
        assert_eq!(fills.len(), 2, "两档各成交一次");
        let step = Qty::from_f64(0.001).0;
        assert!(fills.iter().all(|q| *q > 0 && q % step == 0), "成交量必须是步长的整数倍：{fills:?}");
        // 0.0615 向下取整到 0.061，两档共 0.122；持仓与成交量一致
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(0.122));
        // 没有步长信息时保持原样（不取整）
        let mut y = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        y.submit(&req(Side::Buy, 0.5, 100.05, Venue::Hyperliquid), 0);
        let _ = y.poll(2_000, &Books);
        assert_eq!(y.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(0.5));
    }

    #[test]
    fn faults_reject_drop_reports_halt() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        x.faults.reject_next.push_back((Venue::Lighter, "nonce".into()));
        x.submit(&req(Side::Buy, 1.0, 101.0, Venue::Lighter), 0);
        let evs = x.poll(1_000, &Books);
        assert!(evs.iter().any(|o| matches!(o, SimOut::Order(OrderEvent { kind: OrderEventKind::Rejected { .. }, .. }))));
        // 丢回报：订单执行了，持仓流还在，回报没有
        x.faults.drop_reports.insert(Venue::Lighter, 1);
        let mut r = req(Side::Buy, 1.0, 101.0, Venue::Lighter);
        r.cid.intent = 2;
        x.submit(&r, 2_000);
        let evs = x.poll(3_000, &Books);
        assert!(!evs.iter().any(|o| matches!(o, SimOut::Order(_))));
        assert!(evs.iter().any(|o| matches!(o, SimOut::Position(_))) || x.poll(3_300, &Books).iter().any(|o| matches!(o, SimOut::Position(_))));
        // 对账能取回真实回报
        x.reconcile(r.cid, 3_500);
        let evs = x.poll(3_600, &Books);
        assert!(evs.iter().any(|o| matches!(o, SimOut::Order(OrderEvent { kind: OrderEventKind::Fill { .. }, .. }))));
        // 停牌
        x.faults.halted.insert(Venue::Hyperliquid, true);
        let mut r = req(Side::Sell, 1.0, 99.0, Venue::Hyperliquid);
        r.cid.intent = 3;
        x.submit(&r, 4_000);
        let evs = x.poll(5_000, &Books);
        assert!(evs.iter().any(|o| matches!(o, SimOut::Order(OrderEvent { kind: OrderEventKind::Rejected { .. }, .. }))));
    }

    /// 可调的订单簿：买一/卖一与各档
    struct Moving {
        bids: Vec<(f64, f64)>,
        asks: Vec<(f64, f64)>,
    }
    impl BookAccess for Moving {
        fn levels(&self, _: u16, _: Venue, buy: bool, _: usize) -> Vec<(f64, f64)> {
            if buy { self.asks.clone() } else { self.bids.clone() }
        }
        fn taker_fee_bp(&self, _: u16, _: Venue) -> f64 {
            0.9
        }
        fn maker_fee_bp(&self, _: u16, _: Venue) -> f64 {
            0.3
        }
        fn mid(&self, _: u16, _: Venue) -> Option<f64> {
            Some((self.bids[0].0 + self.asks[0].0) / 2.0)
        }
        fn best(&self, _: u16, _: Venue) -> Option<(f64, f64)> {
            Some((self.bids[0].0, self.asks[0].0))
        }
    }
    fn alo(side: Side, qty: f64, px: f64, intent: u64) -> OrderReq {
        OrderReq { tif: Tif::Alo, cid: ClientId { lane: 0, intent, leg: 0, attempt: 0 }, ..req(side, qty, px, Venue::Hyperliquid) }
    }
    fn order_kinds(evs: &[SimOut]) -> Vec<OrderEventKind> {
        evs.iter().filter_map(|o| if let SimOut::Order(e) = o { Some(e.kind.clone()) } else { None }).collect()
    }

    #[test]
    fn alo_rests_then_fills_only_when_price_trades_through() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        let mut book = Moving { bids: vec![(100.00, 10.0)], asks: vec![(100.02, 10.0)] };
        // 卖单挂在 100.05（卖盘上方，不穿价）：400ms 后到达并挂着
        x.submit(&alo(Side::Sell, 3.0, 100.05, 1), 0);
        let evs = x.poll(600, &book);
        assert_eq!(order_kinds(&evs), vec![OrderEventKind::Acked]);
        assert_eq!(x.resting_count(), 1);
        // 买一涨到 100.05：只是“触价”，不算穿价（不假设排在队首），不成交
        book.bids = vec![(100.05, 10.0)];
        book.asks = vec![(100.07, 10.0)];
        assert!(order_kinds(&x.poll(1_000, &book)).is_empty());
        // 买一涨到 100.06 > 100.05：穿价，只能吃到显示数量的 50%（5）→ 3 全部成交，maker 费率
        book.bids = vec![(100.06, 10.0)];
        book.asks = vec![(100.08, 10.0)];
        x.poll(2_000, &book);
        let evs = x.poll(2_100, &book);
        let kinds = order_kinds(&evs);
        assert!(matches!(&kinds[0], OrderEventKind::Fill { qty, px, fee_usd } if *qty == Qty::from_f64(3.0) && *px == Px::from_f64(100.05) && (*fee_usd - 3.0 * 100.05 * 0.3 / 1e4).abs() < 1e-9), "{kinds:?}");
        assert!(matches!(kinds[1], OrderEventKind::Done { reason: DoneReason::Filled }));
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(-3.0));
        assert_eq!(x.resting_count(), 0);
    }

    #[test]
    fn alo_that_would_cross_is_rejected_post_only() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        let book = Moving { bids: vec![(100.00, 10.0)], asks: vec![(100.02, 10.0)] };
        x.submit(&alo(Side::Buy, 1.0, 100.02, 2), 0); // 买价 = 卖一：会立即成交
        let kinds = order_kinds(&x.poll(600, &book));
        assert!(matches!(&kinds[..], [OrderEventKind::Rejected { reason }] if reason.contains("Post only")));
        assert_eq!(x.resting_count(), 0);
    }

    #[test]
    fn cancel_races_with_fill_by_arrival_time() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        let mut book = Moving { bids: vec![(100.00, 10.0)], asks: vec![(100.02, 10.0)] };
        x.submit(&alo(Side::Sell, 2.0, 100.05, 3), 0);
        x.poll(600, &book);
        // 撤单发出（400ms 后到达），挂单仍在：撤掉并回报 Done(Canceled)
        x.cancel(ClientId { lane: 0, intent: 3, leg: 0, attempt: 0 }, 700);
        let kinds = order_kinds(&x.poll(1_200, &book));
        assert!(matches!(&kinds[..], [OrderEventKind::Done { reason: DoneReason::Canceled }]), "{kinds:?}");
        assert_eq!(x.resting_count(), 0);
        // 撤单到达前已经被打掉：撤单是空操作（订单已 Filled）
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        book.bids = vec![(100.00, 10.0)];
        x.submit(&alo(Side::Sell, 2.0, 100.05, 4), 0);
        x.poll(600, &book);
        x.cancel(ClientId { lane: 0, intent: 4, leg: 0, attempt: 0 }, 1_000); // 1400ms 才到
        book.bids = vec![(100.06, 10.0)];
        book.asks = vec![(100.08, 10.0)];
        x.poll(1_100, &book); // 此刻成交
        let kinds = order_kinds(&x.poll(1_500, &book));
        assert!(kinds.iter().all(|k| !matches!(k, OrderEventKind::Done { reason: DoneReason::Canceled })), "{kinds:?}");
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(-2.0));
    }

    #[test]
    fn deterministic_latency_with_seed() {
        let mk = || SimExchange::new(SimConfig::default(), vec![LaneId(0)]);
        let (mut a, mut b) = (mk(), mk());
        let la: Vec<i64> = (0..10).map(|_| a.latency(Venue::Hyperliquid)).collect();
        let lb: Vec<i64> = (0..10).map(|_| b.latency(Venue::Hyperliquid)).collect();
        assert_eq!(la, lb);
        assert!(la.iter().all(|l| (750..=1050).contains(l)));
        assert!(la.windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn reduce_only_clips_to_position() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        x.submit(&req(Side::Buy, 2.0, 100.03, Venue::Lighter), 0);
        x.poll(1_000, &Books);
        let mut r = req(Side::Sell, 5.0, 99.9, Venue::Lighter);
        r.cid.intent = 9;
        r.reduce_only = true;
        x.submit(&r, 2_000);
        x.poll(3_000, &Books);
        // 只能平掉 2
        assert_eq!(x.position(LaneId(0), Venue::Lighter, 0), Qty::ZERO);
    }
}
