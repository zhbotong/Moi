//! 模拟交易所：确定性（带种子的伪随机）、可注入故障。
//! 订单经过“延迟 → 到达 → 按当时的订单簿保守撮合 → 回报/持仓流延迟送达”。
//! Hyperliquid（Hyperliquid）吃单端到端约 0.9 秒，Lighter 约 0.4 秒（含 300ms 减速带），可配置。

use moi_core::trade::{AlertLevel, ClientId, DoneReason, LaneId, MarginView, OrderEvent, OrderEventKind, OrderReq, PositionUpdate, Side};
use moi_core::{Px, Qty, Venue, SCALE};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// 撮合所需的订单簿访问
pub trait BookAccess {
    /// 买入取卖盘（升序），卖出取买盘（降序）
    fn levels(&self, pair: u16, venue: Venue, buy: bool, n: usize) -> Vec<(f64, f64)>;
    fn trace(&self, _pair: u16) -> [moi_core::BookTrace; 2] { Default::default() }
    fn tradable(&self, _pair: u16, _venue: Venue, _now_ms: i64) -> bool { true }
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
    fn trace(&self, pair: u16) -> [moi_core::BookTrace; 2] { self.execution_books(pair as usize) }
    fn tradable(&self, pair: u16, venue: Venue, now_ms: i64) -> bool { self.venue_ok(pair as usize, venue, now_ms) }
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
    /// 按交易所 id 指定的模拟延迟（毫秒）；未指定时回退 `hl_latency_ms`/`lighter_latency_ms`
    pub latencies_ms: BTreeMap<String, i64>,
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
    /// 保证金 / 爆仓模型（跨所对冲用）。`None` = 和以前一样：权益固定为初始权益、没有爆仓价、不会强平
    pub margin: Option<MarginModel>,
}

/// 模拟交易所的保证金模型：权益随盈亏变化，按每个品种的杠杆算占用，算出爆仓价，价格穿过爆仓价就强平。
///
/// - Hyperliquid 主 dex 可按逐仓；HIP-3 已开放全仓的标的按账户权益模拟；
/// - Lighter 按**全仓**：账户权益 = 初始 + 已实现 − 手续费 + 全部浮动盈亏，权益跌到全部仓位的维持保证金以下就强平，
///   某个仓位的爆仓价是“其它仓位价格不动时，这个品种走到哪里会触发”；
/// - 强平：按当时中间价平掉，再扣 `liq_penalty_frac × 名义额`，发一条 P1 告警。只模拟“交易所替你平掉了一条腿”，
///   另一条腿留给对冲守护处理——和真实情况一样。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MarginModel {
    /// 每个品种（引擎下标）的维持保证金率（Hyperliquid, Lighter）
    pub mmr: Vec<(f64, f64)>,
    /// Hyperliquid 每个品种是否按全仓模拟；缺项按逐仓。
    pub hl_cross: Vec<bool>,
    pub liq_penalty_frac: f64,
}
impl Default for SimConfig {
    fn default() -> Self {
        Self { seed: 42, hl_latency_ms: 900, lighter_latency_ms: 400, latencies_ms: BTreeMap::new(), jitter_ms: 150, report_delay_ms: 40, pos_delay_ms: 300, depth_haircut: 0.5, init_equity_usd: 5_000.0, leverage: 3.0, margin_period_ms: 1000, maker_latency_ms: 400, cancel_latency_ms: 400, resting_fill_gap_ms: 1000, margin: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SimOut {
    Order(OrderEvent),
    Position(PositionUpdate),
    Margin { lane: LaneId, venue: Venue, view: MarginView },
    /// 真实网关：私有流断开、持仓轮询连续失败、全撤失败……；模拟交易所只在开了保证金模型、发生强平时发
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
    submitted_ms: i64,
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

/// 一个仓位的开仓均价（保证金模型用）
#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    /// 带符号的基础币数量（与 `pos` 同步）
    size: f64,
    px: f64,
}

impl Entry {
    /// 记一笔带符号的成交，返回这笔成交实现的盈亏
    fn apply(&mut self, dq: f64, px: f64) -> f64 {
        let mut realized = 0.0;
        if self.size == 0.0 || self.size.signum() == dq.signum() {
            let n = self.size.abs() + dq.abs();
            self.px = if n > 0.0 { (self.size.abs() * self.px + dq.abs() * px) / n } else { 0.0 };
        } else {
            let closing = dq.abs().min(self.size.abs());
            realized = closing * (px - self.px) * self.size.signum();
            if dq.abs() > self.size.abs() {
                self.px = px; // 反手：剩下的部分按这笔成交价开
            }
        }
        self.size += dq;
        if self.size.abs() < 1e-12 {
            self.size = 0.0;
            self.px = 0.0;
        }
        realized
    }
}

pub struct SimExchange {
    pub cfg: SimConfig,
    pub faults: Faults,
    rng: u64,
    seq: u64,
    queue: BTreeMap<(i64, u64), Item>,
    pos: HashMap<(LaneId, Venue, u16), i64>,
    entries: HashMap<(LaneId, Venue, u16), Entry>,
    /// (已实现盈亏, 手续费)，按 (lane, 交易所)
    pnl: HashMap<(LaneId, Venue), (f64, f64)>,
    leverage: HashMap<(LaneId, Venue, u16), u32>,
    pub liquidations: u64,
    orders: HashMap<ClientId, SimOrder>,
    /// 在簿上挂着的 ALO 订单（用 BTreeMap 保证遍历顺序确定）
    resting: BTreeMap<ClientId, Resting>,
    lanes: Vec<LaneId>,
    last_margin_ms: i64,
    pub fills: u64,
    diagnostics: VecDeque<serde_json::Value>,
    diagnostics_enabled: bool,
    diagnostics_dropped: usize,
}

impl SimExchange {
    pub fn new(cfg: SimConfig, lanes: Vec<LaneId>) -> Self {
        let rng = cfg.seed.max(1);
        Self {
            cfg,
            faults: Faults::default(),
            rng,
            seq: 0,
            queue: BTreeMap::new(),
            pos: HashMap::new(),
            entries: HashMap::new(),
            pnl: HashMap::new(),
            leverage: HashMap::new(),
            liquidations: 0,
            orders: HashMap::new(),
            resting: BTreeMap::new(),
            lanes,
            last_margin_ms: 0,
            fills: 0,
            diagnostics: VecDeque::new(),
            diagnostics_enabled: false,
            diagnostics_dropped: 0,
        }
    }

    pub fn enable_diagnostics(&mut self) { self.diagnostics_enabled = true; }

    pub fn trace_order(&mut self, req: &OrderReq, books: &dyn BookAccess, decision_ms: i64, now_ms: i64, stage: &str, result: serde_json::Value) {
        if !self.diagnostics_enabled { return; }
        let mut row = moi_core::diagnostics::execution_trace(req, &books.trace(req.pair), decision_ms, now_ms, stage, result);
        row["source"] = serde_json::json!("paper");
        if self.diagnostics.len() == 2048 { self.diagnostics.pop_front(); self.diagnostics_dropped += 1; }
        self.diagnostics.push_back(row);
    }

    pub fn take_diagnostics(&mut self) -> Vec<serde_json::Value> {
        let mut rows: Vec<_> = self.diagnostics.drain(..).collect();
        if self.diagnostics_dropped > 0 {
            rows.push(serde_json::json!({"source":"paper", "stage":"overflow", "dropped":std::mem::take(&mut self.diagnostics_dropped)}));
        }
        rows
    }

    /// 设置某个品种在某所的杠杆（下一次算保证金 / 爆仓价时生效）
    pub fn set_leverage(&mut self, lane: LaneId, venue: Venue, pair: u16, leverage: u32) {
        self.leverage.insert((lane, venue, pair), leverage.max(1));
    }
    pub fn leverage_of(&self, lane: LaneId, venue: Venue, pair: u16) -> f64 {
        self.leverage.get(&(lane, venue, pair)).map_or(self.cfg.leverage, |l| *l as f64)
    }

    /// 记一笔成交到保证金账本（不改 `pos`，`pos` 由调用方改）
    fn book_fill(&mut self, lane: LaneId, venue: Venue, pair: u16, signed_qty: f64, px: f64, fee_usd: f64) {
        let realized = self.entries.entry((lane, venue, pair)).or_default().apply(signed_qty, px);
        let e = self.pnl.entry((lane, venue)).or_insert((0.0, 0.0));
        e.0 += realized;
        e.1 += fee_usd;
    }

    fn mmr_of(&self, venue: Venue, pair: u16) -> f64 {
        let m = self.cfg.margin.as_ref().and_then(|m| m.mmr.get(pair as usize).copied()).unwrap_or((0.0, 0.0));
        if venue == Venue::Hyperliquid { m.0 } else { m.1 }
    }

    /// 某个 (lane, 交易所) 的权益：初始 + 已实现 − 手续费 + 浮动盈亏（按中间价）
    fn equity(&self, lane: LaneId, venue: Venue, books: &dyn BookAccess) -> f64 {
        let (realized, fees) = self.pnl.get(&(lane, venue)).copied().unwrap_or((0.0, 0.0));
        let upnl: f64 = self.entries.iter().filter(|((l, v, _), e)| *l == lane && *v == venue && e.size != 0.0).map(|((_, _, p), e)| books.mid(*p, venue).map_or(0.0, |m| e.size * (m - e.px))).sum();
        self.cfg.init_equity_usd + realized - fees + upnl
    }

    /// 一个仓位的爆仓价（见 `MarginModel`）。没有仓位、没开保证金模型、或者算出来 ≤ 0 → None
    pub fn liq_px(&self, lane: LaneId, venue: Venue, pair: u16, books: &dyn BookAccess) -> Option<f64> {
        self.cfg.margin.as_ref()?;
        let e = self.entries.get(&(lane, venue, pair)).copied().filter(|e| e.size != 0.0)?;
        let mmr = self.mmr_of(venue, pair);
        let hl_cross = self.cfg.margin.as_ref().and_then(|m| m.hl_cross.get(pair as usize)).copied().unwrap_or(false);
        let px = if venue == Venue::Hyperliquid && !hl_cross {
            let inv_l = 1.0 / self.leverage_of(lane, venue, pair);
            if e.size > 0.0 { e.px * (1.0 - inv_l) / (1.0 - mmr) } else { e.px * (1.0 + inv_l) / (1.0 + mmr) }
        } else {
            let mid = books.mid(pair, venue)?;
            // C = 去掉这个仓位浮盈后的权益，R = 其它仓位的维持保证金
            let c = self.equity(lane, venue, books) - e.size * (mid - e.px);
            let r: f64 = self
                .entries
                .iter()
                .filter(|((l, v, p), o)| *l == lane && *v == venue && *p != pair && o.size != 0.0)
                .map(|((_, _, p), o)| self.mmr_of(venue, *p) * o.size.abs() * books.mid(*p, venue).unwrap_or(0.0))
                .sum();
            (r - c + e.size * e.px) / (e.size - mmr * e.size.abs())
        };
        (px.is_finite() && px > 0.0).then_some(px)
    }

    /// 价格穿过爆仓价的仓位：按中间价平掉、扣罚金、发告警（持仓流照常延迟送达）
    fn run_liquidations(&mut self, now_ms: i64, books: &dyn BookAccess, out: &mut Vec<SimOut>) {
        let Some(penalty) = self.cfg.margin.as_ref().map(|m| m.liq_penalty_frac) else { return };
        let mut keys: Vec<(LaneId, Venue, u16)> = self.entries.iter().filter(|(_, e)| e.size != 0.0).map(|(k, _)| *k).collect();
        keys.sort_by_key(|(l, v, p)| (l.0, v.code(), *p));
        for (lane, venue, pair) in keys {
            let (Some(liq), Some(mid)) = (self.liq_px(lane, venue, pair, books), books.mid(pair, venue)) else { continue };
            let size = self.entries[&(lane, venue, pair)].size;
            let hit = if size > 0.0 { mid <= liq } else { mid >= liq };
            if !hit {
                continue;
            }
            let fee = penalty * size.abs() * mid;
            self.book_fill(lane, venue, pair, -size, mid, fee);
            self.pos.insert((lane, venue, pair), 0);
            self.liquidations += 1;
            self.push(now_ms + self.cfg.pos_delay_ms, Item::Emit(SimOut::Position(PositionUpdate { ts_ms: now_ms, lane, venue, pair, size: Qty::ZERO })));
            out.push(SimOut::Alert(AlertLevel::P1, format!("模拟强平：{} 品种 {pair} 的{}仓 {:.6} 在 {mid:.4} 被强平（爆仓价 {liq:.4}，罚金 ${fee:.2}）", venue.as_str(), if size > 0.0 { "多" } else { "空" }, size.abs())));
        }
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
        self.orders.insert(req.cid, SimOrder { req: req.clone(), filled: Qty::ZERO, events: vec![], reconciled: false, submitted_ms: now_ms });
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
                Item::Arrive(req, drop) => self.on_arrive(req, drop, at, now_ms, books),
                Item::Cancel(cid) => self.on_cancel(cid, at),
            }
        }
        self.fill_resting(now_ms, books);
        self.run_liquidations(now_ms, books, &mut out);
        // 周期性的保证金视图（开了保证金模型的还带每个仓位的爆仓价）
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
        if self.cfg.margin.is_some() {
            let equity = self.equity(lane, venue, books);
            let used: f64 = self
                .entries
                .iter()
                .filter(|((l, v, _), e)| *l == lane && *v == venue && e.size != 0.0)
                .map(|((_, _, p), e)| e.size.abs() * books.mid(*p, venue).unwrap_or(e.px) / self.leverage_of(lane, venue, *p))
                .sum();
            return MarginView { equity_usd: equity, margin_used_usd: used, available_usd: (equity - used).max(0.0) };
        }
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
            if !books.tradable(r.req.pair, r.req.venue, now_ms) { continue; }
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
            self.book_fill(lane, r.req.venue, r.req.pair, fq.to_f64() * r.req.side.sign() as f64, p, fee);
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

    fn on_arrive(&mut self, req: OrderReq, drop_reports: bool, at: i64, evaluated_ms: i64, books: &dyn BookAccess) {
        let rd = self.cfg.report_delay_ms;
        let mut evs: Vec<OrderEventKind> = vec![];
        let decision_ms = self.orders.get(&req.cid).map_or(at, |o| o.submitted_ms);
        self.trace_order(&req, books, decision_ms, evaluated_ms, "arrival", serde_json::json!({"scheduled_arrival_ms":at, "depth_haircut":self.cfg.depth_haircut, "qty_step":books.qty_step(req.pair)}));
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
        if !books.tradable(req.pair, req.venue, evaluated_ms) {
            evs.push(OrderEventKind::Acked);
            evs.push(OrderEventKind::Done { reason: DoneReason::Expired });
        } else if self.faults.halted.get(&req.venue).copied().unwrap_or(false) {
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
                let fee_usd = take * px * fee_bp / 1e4;
                self.book_fill(LaneId(req.cid.lane), req.venue, req.pair, take * req.side.sign() as f64, px, fee_usd);
                evs.push(OrderEventKind::Fill { qty: Qty::from_f64(take), px: Px::from_f64(px), fee_usd });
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
            if all {
                evs.push(OrderEventKind::Done { reason: DoneReason::Filled });
            } else if req.tif == moi_core::trade::Tif::Gtc {
                let rem = Qty((req.qty.0 - Qty::from_f64(filled).0).max(0));
                if rem.0 > 0 {
                    self.resting.insert(req.cid, Resting { remaining: rem, req: req.clone(), last_fill_ms: at });
                } else {
                    evs.push(OrderEventKind::Done { reason: DoneReason::Filled });
                }
            } else {
                evs.push(OrderEventKind::Done { reason: DoneReason::Expired });
            }
        }
        let filled_qty: f64 = evs.iter().filter_map(|e| if let OrderEventKind::Fill { qty, .. } = e { Some(qty.to_f64()) } else { None }).sum();
        let rejected = evs.iter().any(|e| matches!(e, OrderEventKind::Rejected { .. }));
        let levels = books.levels(req.pair, req.venue, req.side == Side::Buy, 40);
        let at_limit = levels.iter().any(|(px, _)| if req.side == Side::Buy { *px <= req.limit_px.to_f64() + 1e-9 } else { *px >= req.limit_px.to_f64() - 1e-9 });
        let reducible = self.position(LaneId(req.cid.lane), req.venue, req.pair).0 * -req.side.sign();
        let outcome = if rejected { "rejected" } else if filled_qty > 0.0 { "filled" }
            else if !books.tradable(req.pair, req.venue, evaluated_ms) { "stale_book" }
            else if req.reduce_only && reducible <= 0 { "no_reducible_position" }
            else if !at_limit { "price_outside_limit" } else { "insufficient_depth_or_step" };
        self.trace_order(&req, books, decision_ms, evaluated_ms, "response", serde_json::json!({"outcome":outcome, "filled_qty":filled_qty, "scheduled_arrival_ms":at, "reports_dropped":drop_reports}));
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

    #[test]
    fn arrival_diagnostics_distinguish_price_depth_and_stale_books() {
        struct Observed { stale: bool, step: f64 }
        impl BookAccess for Observed {
            fn levels(&self,p:u16,v:Venue,b:bool,n:usize)->Vec<(f64,f64)> { Books.levels(p,v,b,n) }
            fn taker_fee_bp(&self,p:u16,v:Venue)->f64 { Books.taker_fee_bp(p,v) }
            fn maker_fee_bp(&self,p:u16,v:Venue)->f64 { Books.maker_fee_bp(p,v) }
            fn mid(&self,p:u16,v:Venue)->Option<f64> { Books.mid(p,v) }
            fn best(&self,p:u16,v:Venue)->Option<(f64,f64)> { Books.best(p,v) }
            fn qty_step(&self,_:u16)->f64 { self.step }
            fn tradable(&self,_:u16,_:Venue,_:i64)->bool { !self.stale }
            fn trace(&self,_:u16)->[moi_core::BookTrace;2] {
                let b=moi_core::BookTrace { received_ms:Some(0),exchange_ms:Some(0),connected:true,synced:true,stale_after_ms:2000,bids:vec![[100.0,10.0]],asks:vec![[100.02,10.0]] };
                [b.clone(),b]
            }
        }
        for (limit,stale,step,expected) in [(100.01,false,0.0,"price_outside_limit"),(100.03,false,10.0,"insufficient_depth_or_step"),(100.03,true,0.0,"stale_book")] {
            let mut x=SimExchange::new(SimConfig {jitter_ms:0,..Default::default()},vec![LaneId(0)]);
            x.enable_diagnostics();
            let r=req(Side::Buy,2.0,limit,Venue::Lighter);
            let books=Observed {stale,step};
            x.trace_order(&r,&books,0,0,"decision",serde_json::json!({}));
            x.submit(&r,0);
            let evs=x.poll(1000,&books);
            assert!(!evs.iter().any(|e| matches!(e,SimOut::Order(OrderEvent {kind:OrderEventKind::Fill {..},..}))));
            let traces=x.take_diagnostics();
            assert_eq!(traces.iter().map(|r|r["stage"].as_str().unwrap()).collect::<Vec<_>>(),vec!["decision","arrival","response"]);
            assert_eq!(traces[1]["stage_ms"],1000,"book is observed at poll time, not scheduled arrival time");
            assert_eq!(traces[1]["scheduled_arrival_ms"],400);
            assert_eq!(traces[2]["outcome"],expected);
            assert_eq!(traces[2]["source"],"paper");
        }
    }

    #[test]
    fn telemetry_preserves_partial_fill_quantities_and_is_bounded() {
        let mut x=SimExchange::new(SimConfig {jitter_ms:0,..Default::default()},vec![LaneId(0)]);
        x.enable_diagnostics();
        let r=req(Side::Buy,8.0,100.03,Venue::Lighter);
        x.submit(&r,0); x.poll(1000,&Books);
        let rows=x.take_diagnostics();
        assert_eq!(rows.last().unwrap()["filled_qty"],5.0);
        for _ in 0..2050 { x.trace_order(&r,&Books,0,0,"send",serde_json::json!({})); }
        let rows=x.take_diagnostics();
        assert_eq!(rows.len(),2049);
        assert_eq!(rows.last().unwrap()["dropped"],2);
        assert!(x.take_diagnostics().is_empty());
    }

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

    /// 价格可以改的盘口（中间价 ± 1bp，深度充足），保证金模型测试用
    struct Movable(std::cell::Cell<f64>);
    impl BookAccess for Movable {
        fn levels(&self, _: u16, _: Venue, buy: bool, _: usize) -> Vec<(f64, f64)> {
            let m = self.0.get();
            if buy { vec![(m * 1.0001, 100.0)] } else { vec![(m * 0.9999, 100.0)] }
        }
        fn taker_fee_bp(&self, _: u16, _: Venue) -> f64 {
            0.0
        }
        fn maker_fee_bp(&self, _: u16, _: Venue) -> f64 {
            0.0
        }
        fn mid(&self, _: u16, _: Venue) -> Option<f64> {
            Some(self.0.get())
        }
        fn best(&self, _: u16, _: Venue) -> Option<(f64, f64)> {
            Some((self.0.get() * 0.9999, self.0.get() * 1.0001))
        }
    }

    #[test]
    fn margin_model_tracks_equity_reports_liquidation_prices_and_force_closes() {
        let margin = Some(MarginModel { mmr: vec![(1.0 / 30.0, 0.03)], hl_cross: vec![false], liq_penalty_frac: 0.005 });
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, init_equity_usd: 1000.0, margin, ..Default::default() }, vec![LaneId(0)]);
        let bk = Movable(std::cell::Cell::new(100.0));
        x.set_leverage(LaneId(0), Venue::Hyperliquid, 0, 5);
        // Hyperliquid 空 2 个、Lighter 多 2 个（成交价 99.99 / 100.01）
        x.submit(&req(Side::Sell, 2.0, 99.0, Venue::Hyperliquid), 0);
        x.submit(&req(Side::Buy, 2.0, 101.0, Venue::Lighter), 0);
        let _ = x.poll(2_000, &bk);
        // 逐仓空单：entry·(1+1/5)/(1+1/30)
        let liq_hl = x.liq_px(LaneId(0), Venue::Hyperliquid, 0, &bk).unwrap();
        assert!((liq_hl - 99.99 * 1.2 / (1.0 + 1.0 / 30.0)).abs() < 1e-6, "{liq_hl}");
        // 全仓多单：权益 1000、名义额 200 → 爆仓价远低于 0 → 没有（None）
        assert!(x.liq_px(LaneId(0), Venue::Lighter, 0, &bk).is_none());
        // 权益随盈亏变：价格涨到 105，HL 空单浮亏约 2 × 5.01
        bk.0.set(105.0);
        let evs = x.poll(3_100, &bk);
        let hl_eq = evs.iter().find_map(|o| if let SimOut::Margin { venue: Venue::Hyperliquid, view, .. } = o { Some(view.equity_usd) } else { None }).unwrap();
        assert!((hl_eq - (1000.0 - 2.0 * (105.0 - 99.99))).abs() < 1e-6, "{hl_eq}");
        let used = evs.iter().find_map(|o| if let SimOut::Margin { venue: Venue::Hyperliquid, view, .. } = o { Some(view.margin_used_usd) } else { None }).unwrap();
        assert!((used - 2.0 * 105.0 / 5.0).abs() < 1e-6, "占用按这个品种的杠杆算：{used}");
        // 价格穿过爆仓价：强平 Hyperliquid 那条腿，Lighter 的不动，发 P1 告警，持仓流随后送达
        bk.0.set(liq_hl + 0.01);
        let evs = x.poll(3_300, &bk);
        assert!(evs.iter().any(|o| matches!(o, SimOut::Alert(AlertLevel::P1, m) if m.contains("模拟强平"))));
        assert_eq!(x.liquidations, 1);
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        assert_eq!(x.position(LaneId(0), Venue::Lighter, 0), Qty::from_f64(2.0));
        let later = x.poll(3_700, &bk);
        assert!(later.iter().any(|o| matches!(o, SimOut::Position(p) if p.venue == Venue::Hyperliquid && p.size == Qty::ZERO)));
        // 没开保证金模型：和以前一样，没有爆仓价、不会强平
        let mut y = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        y.submit(&req(Side::Sell, 2.0, 99.0, Venue::Hyperliquid), 0);
        bk.0.set(100.0);
        let _ = y.poll(2_000, &bk);
        assert!(y.liq_px(LaneId(0), Venue::Hyperliquid, 0, &bk).is_none());
        bk.0.set(1000.0);
        let evs = y.poll(4_000, &bk);
        assert!(!evs.iter().any(|o| matches!(o, SimOut::Alert(..))));
        assert_eq!(y.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(-2.0));
    }

    #[test]
    fn gtc_order_rests_when_unfilled_and_fills_when_price_crosses() {
        let mut x = SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]);
        let bk = Movable(std::cell::Cell::new(100.0));
        // 挂在买价 99.0（不立即穿价）：应进入 resting 簿
        let gtc = OrderReq { tif: Tif::Gtc, ..req(Side::Buy, 1.0, 99.0, Venue::Hyperliquid) };
        x.submit(&gtc, 0);
        let _ = x.poll(1_500, &bk);
        assert_eq!(x.resting_count(), 1, "未成交的 GTC 应挂在簿上");
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        // 价格跌到 98.5（卖一 < 99.0）：触发成交
        bk.0.set(98.5);
        let _ = x.poll(3_000, &bk);
        assert_eq!(x.resting_count(), 0);
        assert_eq!(x.position(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(1.0));
    }
}
