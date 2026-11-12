//! E1 顺序执行：先打慢腿，成交后立即对冲快腿（2.7.1、C.5）。
//! 同一个 `Exec` 还托管守护的订单（leg = 2），让所有订单共用一张表与同一套回报处理。

use crate::order::{OrderRec, OrderState};
use crate::price::PriceRule;
use moi_core::trade::{ClientId, Class, Command, Dir, LaneId, OrderEvent, OrderEventKind, OrderReq, Side, Tif};
use moi_core::{Px, Qty, Venue};
use std::collections::HashMap;

/// 行情只读接口（由 Engine 适配）
pub trait Quotes {
    /// 在某所按买/卖吃掉 `q` 的均价；深度不足为 None
    fn vwap(&self, pair: u16, venue: Venue, buy: bool, q: Qty) -> Option<f64>;
    /// (买一, 卖一)
    fn best(&self, pair: u16, venue: Venue) -> Option<(f64, f64)>;
    fn sigma_1s(&self, pair: u16) -> f64;
    fn rule(&self, pair: u16, venue: Venue) -> PriceRule;
    fn qty_step(&self, pair: u16) -> Qty;
}

#[derive(Clone, Debug)]
pub enum IntentKind {
    Open { layer: usize, expected_margin_bp: f64, mu_bp: f64 },
    Close { lot: u64, reason: String },
}

#[derive(Clone, Debug)]
pub struct IntentSpec {
    pub lane: LaneId,
    pub pair: u16,
    pub dir: Dir,
    pub kind: IntentKind,
    pub qty: Qty,
    /// 第一腿（慢腿）所在交易所
    pub first: Venue,
    /// 第一腿的限价：Taker 时是 IOC 保护价，Maker 时是挂单价（均已取整）
    pub first_limit: Px,
    pub mode: ExecMode,
}

/// E1 = 先吃单再对冲；E3 = 先在 Hyperliquid 挂 post-only 单，成交后在 Lighter 吃单对冲
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExecMode {
    Taker,
    Maker,
}

impl IntentSpec {
    pub fn is_close(&self) -> bool {
        matches!(self.kind, IntentKind::Close { .. })
    }
    /// 这个意图在某所的方向
    pub fn side_on(&self, venue: Venue) -> Side {
        let (a, b) = if self.is_close() { self.dir.close_sides() } else { self.dir.open_sides() };
        if venue == Venue::Hyperliquid { a } else { b }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IntentState {
    /// 第一腿在途
    First,
    /// 对冲腿在途
    Hedge,
    /// E3：挂单在簿上等成交
    Resting,
    /// E3：撤单（或改价前的撤单）已发出，等确认
    Canceling,
    Completed,
    /// 第一腿无成交，无敞口
    Aborted,
    /// 交给守护
    Handover,
}

/// 一条腿的累计：沿意图方向的成交与反向（回滚）成交分开记。
#[derive(Clone, Debug, Default)]
pub struct LegAcc {
    pub open_qty: f64,
    pub open_cost: f64,
    pub rev_qty: f64,
    pub rev_cost: f64,
    pub fees_usd: f64,
}
impl LegAcc {
    pub fn net_qty(&self) -> f64 {
        self.open_qty - self.rev_qty
    }
    pub fn open_avg(&self) -> Option<f64> {
        (self.open_qty > 0.0).then(|| self.open_cost / self.open_qty)
    }
}

impl Intent {
    pub fn mode_is_maker(&self) -> bool {
        self.spec.mode == ExecMode::Maker
    }
}

#[derive(Clone, Debug)]
pub struct Intent {
    pub id: u64,
    pub spec: IntentSpec,
    pub state: IntentState,
    pub created_ms: i64,
    /// 下标 = venue.code()
    pub legs: [LegAcc; 2],
    pub first_cid: ClientId,
    pub second_cid: Option<ClientId>,
    pub hedge_qty: Qty,
    // ---- 以下仅 Maker（E3）使用
    pub maker_cid: ClientId,
    pub maker_px: Px,
    pub maker_acked: bool,
    /// 撤单要等挂单被交易所确认（Acked）后才能发：否则撤单先到、挂单后到，会留下一张撤不掉的单
    pub cancel_pending: bool,
    pub maker_open: bool,
    pub pending_requote: Option<Px>,
    pub hedges: Vec<ClientId>,
    pub hedge_seq: u8,
    /// 已成交但还不足一个最小步长、暂未对冲的零头
    pub carry: Qty,
    pub step: Qty,
    pub rest_since: i64,
    pub requotes: u32,
    pub cancel_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExecOut {
    /// 每一笔成交（给持仓账本与统计）
    Fill { intent: u64, lane: LaneId, pair: u16, venue: Venue, side: Side, qty: Qty, px: Px, fee_usd: f64, guard: bool, ts_ms: i64 },
    Completed { intent: u64 },
    Aborted { intent: u64, reason: String },
    /// 交给对冲守护
    Handover { intent: u64, residual: Qty, reason: String },
    /// 订单被拒（统计用）
    Rejected { intent: u64, venue: Venue, reason: String },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ExecParams {
    /// 等待第一腿成交的超时
    pub t1_ms: i64,
    /// 等待对冲腿的超时
    pub t2_ms: i64,
    pub hedge_slip_floor_bp: f64,
    pub hedge_slip_sigma_mult: f64,
    /// 未终结订单仍视为“在途覆盖”的最长时间
    pub cover_max_ms: i64,
    /// 守护订单多久没有终态就转为未知并对账
    pub guard_watch_ms: i64,
}
impl Default for ExecParams {
    fn default() -> Self {
        Self { t1_ms: 2500, t2_ms: 1200, hedge_slip_floor_bp: 15.0, hedge_slip_sigma_mult: 3.0, cover_max_ms: 3000, guard_watch_ms: 2500 }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TimerKind {
    T1,
    T2,
    /// 订单结果未知时，每隔一段时间重新对账（订单可能很晚才到达交易所）
    Recon(ClientId),
    /// 守护订单的看门狗：超时仍没有终态就转 Unknown 并对账
    GuardWatch(ClientId),
    /// E3 的对冲单 / 撤单看门狗：同样的处理
    HedgeWatch(ClientId),
    CancelWatch(ClientId),
}

const RECON_EVERY_MS: i64 = 2_000;
const RECON_GIVE_UP_MS: i64 = 30_000;

/// 守护下单请求
#[derive(Clone, Debug)]
pub struct GuardOrder {
    pub lane: LaneId,
    pub pair: u16,
    pub venue: Venue,
    pub side: Side,
    pub qty: Qty,
    pub limit_px: Px,
    pub reduce_only: bool,
    pub attempt: u8,
    /// 归属的（已交接的）意图；没有则为 0
    pub intent: u64,
}

pub struct Exec {
    pub params: ExecParams,
    intents: HashMap<u64, Intent>,
    orders: HashMap<ClientId, OrderRec>,
    timers: HashMap<u64, (u64, TimerKind)>,
    next_intent: u64,
    next_timer: u64,
}

impl Exec {
    pub fn new(params: ExecParams) -> Self {
        Self { params, intents: HashMap::new(), orders: HashMap::new(), timers: HashMap::new(), next_intent: 1, next_timer: 1 }
    }

    /// 把意图序号的起点抬到 `base` 之后（下一个意图是 `base + 1`），只升不降。
    ///
    /// **每次启动都必须调用**，`base` 要大于上一次运行用过的所有序号（运行时把高水位持久化，每次启动再加一个大步长）。
    /// 原因：Lighter 的 `client_order_index` 里没有随机部分，序号一旦复用，上一次运行里某个订单的迟到回报
    /// 会被当成这一次某个新意图的成交（幽灵成交）。Top 每次启动都从 1 开始，这是它的一个隐患。
    pub fn set_intent_base(&mut self, base: u64) {
        if base >= self.next_intent {
            self.next_intent = base + 1;
        }
    }
    /// 下一个将要分配的意图序号（持久化成高水位用）
    pub fn next_intent_id(&self) -> u64 {
        self.next_intent
    }

    pub fn intent(&self, id: u64) -> Option<&Intent> {
        self.intents.get(&id)
    }
    pub fn order(&self, cid: &ClientId) -> Option<&OrderRec> {
        self.orders.get(cid)
    }
    pub fn orders(&self) -> impl Iterator<Item = &OrderRec> {
        self.orders.values()
    }
    pub fn intents(&self) -> impl Iterator<Item = &Intent> {
        self.intents.values()
    }

    /// 该 (lane, 品种) 上是否有未了结的意图（第一腿、对冲腿在途，或已交接给守护但还没结算）。
    /// 开新仓/平仓前用来串行化：同一个 (lane, 品种) 同一时刻只处理一个意图，否则两个意图的敞口会混在一起无法归属。
    pub fn busy(&self, lane: LaneId, pair: u16) -> bool {
        self.intents.values().any(|i| i.spec.lane == lane && i.spec.pair == pair && matches!(i.state, IntentState::First | IntentState::Hedge | IntentState::Handover | IntentState::Resting | IntentState::Canceling))
    }
    /// 已交接意图的“领先腿”（第一腿所在的交易所）——守护补腿应当动另一所
    pub fn handover_lead(&self, lane: LaneId, pair: u16) -> Option<Venue> {
        self.guard_intent(lane, pair).and_then(|id| self.intents.get(&id)).map(|i| i.spec.first)
    }
    /// 守护成交应当归属的意图：优先是已交接的；否则是仍在挂单的 E3 意图——守护可能在挂单意图收尾之前就介入
    /// （例如对冲单只成交了一部分），它补的那一腿必须算进这个意图，开出的 lot 数量才是真实的对冲量。
    pub fn guard_intent(&self, lane: LaneId, pair: u16) -> Option<u64> {
        self.handover_intent(lane, pair).or_else(|| {
            self.intents
                .values()
                .filter(|i| i.spec.lane == lane && i.spec.pair == pair && matches!(i.state, IntentState::Resting | IntentState::Canceling))
                .map(|i| i.id)
                .max()
        })
    }
    /// 是否有可能产生对冲的在途订单：对冲守护据此避免与进行中的 E1 重复补腿
    pub fn covered(&self, lane: LaneId, pair: u16, now_ms: i64) -> bool {
        self.orders.values().any(|o| {
            o.req.cid.lane == lane.0
                && o.req.pair == pair
                && !o.state.is_terminal()
                && now_ms - o.sent_ms <= self.params.cover_max_ms
        })
    }
    /// 该 (lane, 品种) 上是否还有未终结的订单。超过 60 秒仍没有结果的订单视为已放弃（对账早已用尽），不再算在途，
    /// 否则一个永远收不到回报的订单会让这个品种永远处于“有在途订单”的状态。
    pub fn has_pending_orders(&self, lane: LaneId, pair: u16, now_ms: i64) -> bool {
        self.orders.values().any(|o| o.req.cid.lane == lane.0 && o.req.pair == pair && !o.state.is_terminal() && now_ms - o.sent_ms < 60_000)
    }
    /// 有交接中的意图的 (lane, 品种, 创建时间)
    pub fn handover_keys(&self) -> Vec<(LaneId, u16, i64)> {
        let mut v: Vec<(LaneId, u16, i64)> = self.intents.values().filter(|i| i.state == IntentState::Handover).map(|i| (i.spec.lane, i.spec.pair, i.created_ms)).collect();
        v.sort();
        v
    }
    pub fn guard_inflight(&self, lane: LaneId, pair: u16) -> bool {
        self.orders.values().any(|o| o.req.cid.lane == lane.0 && o.req.pair == pair && o.req.cid.leg == 2 && !o.state.is_terminal())
    }
    /// 最近一个已交接给守护的意图（守护成交归属它）
    pub fn handover_intent(&self, lane: LaneId, pair: u16) -> Option<u64> {
        self.intents.values().filter(|i| i.spec.lane == lane && i.spec.pair == pair && i.state == IntentState::Handover).map(|i| i.id).max()
    }
    pub fn handover_intents(&self, lane: LaneId, pair: u16) -> Vec<u64> {
        let mut v: Vec<u64> = self.intents.values().filter(|i| i.spec.lane == lane && i.spec.pair == pair && i.state == IntentState::Handover).map(|i| i.id).collect();
        v.sort();
        v
    }

    fn timer(&mut self, at_ms: i64, intent: u64, kind: TimerKind, out: &mut Vec<Command>) {
        let token = self.next_timer;
        self.next_timer += 1;
        self.timers.insert(token, (intent, kind));
        out.push(Command::Timer { at_ms, token });
    }

    /// 开始一个意图：发第一腿 IOC。
    pub fn start(&mut self, spec: IntentSpec, now_ms: i64, out: &mut Vec<Command>) -> u64 {
        let id = self.next_intent;
        self.next_intent += 1;
        let cid = ClientId { lane: spec.lane.0, intent: id, leg: 0, attempt: 0 };
        let class = if spec.is_close() { Class::Close } else { Class::Open };
        let req = OrderReq {
            cid,
            venue: spec.first,
            pair: spec.pair,
            side: spec.side_on(spec.first),
            qty: spec.qty,
            limit_px: spec.first_limit,
            tif: Tif::Ioc,
            reduce_only: spec.is_close(),
            class,
            expire_ms: None,
        };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        self.timer(now_ms + self.params.t1_ms, id, TimerKind::T1, out);
        self.intents.insert(
            id,
            Intent { id, spec, state: IntentState::First, created_ms: now_ms, legs: Default::default(), first_cid: cid, second_cid: None, hedge_qty: Qty::ZERO, maker_cid: cid, maker_px: Px::ZERO, maker_acked: false, cancel_pending: false, maker_open: false, pending_requote: None, hedges: vec![], hedge_seq: 0, carry: Qty::ZERO, step: Qty(1), rest_since: now_ms, requotes: 0, cancel_reason: None },
        );
        id
    }

    /// 守护下单（IOC，Guard 优先级）
    pub fn place_guard(&mut self, g: GuardOrder, now_ms: i64, out: &mut Vec<Command>) -> ClientId {
        let intent = if g.intent != 0 {
            g.intent
        } else {
            let i = self.next_intent;
            self.next_intent += 1;
            i
        };
        // 同一意图下可能有多次守护尝试：attempt 递增保证 cid 唯一
        let cid = ClientId { lane: g.lane.0, intent, leg: 2, attempt: g.attempt };
        let req = OrderReq { cid, venue: g.venue, pair: g.pair, side: g.side, qty: g.qty, limit_px: g.limit_px, tif: Tif::Ioc, reduce_only: g.reduce_only, class: Class::Guard, expire_ms: None };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        self.timer(now_ms + self.params.guard_watch_ms, intent, TimerKind::GuardWatch(cid), out);
        cid
    }

    pub fn on_order_event(&mut self, ev: &OrderEvent, now_ms: i64, q: &dyn Quotes, out: &mut Vec<Command>, res: &mut Vec<ExecOut>) {
        let Some(rec) = self.orders.get_mut(&ev.cid) else {
            tracing::warn!("收到未知订单的回报 {:?}", ev.cid);
            return;
        };
        let fill = rec.apply(&ev.kind, ev.ts_ms);
        let (pair, venue, side, lane, leg) = (rec.req.pair, rec.req.venue, rec.req.side, LaneId(rec.req.cid.lane), rec.req.cid.leg);
        let terminal = rec.state.is_terminal();
        let reject = rec.reject_reason.clone();
        let intent_id = ev.cid.intent;

        if let Some((qty, px, fee)) = fill {
            if let Some(it) = self.intents.get_mut(&intent_id) {
                let intended = it.spec.side_on(venue);
                let acc = &mut it.legs[venue.code() as usize];
                if side == intended {
                    acc.open_qty += qty.to_f64();
                    acc.open_cost += qty.to_f64() * px.to_f64();
                } else {
                    acc.rev_qty += qty.to_f64();
                    acc.rev_cost += qty.to_f64() * px.to_f64();
                }
                acc.fees_usd += fee;
            }
            res.push(ExecOut::Fill { intent: intent_id, lane, pair, venue, side, qty, px, fee_usd: fee, guard: leg == 2, ts_ms: ev.ts_ms });
        }
        if let OrderState::Rejected = self.orders.get(&ev.cid).map(|o| o.state).unwrap_or(OrderState::New) {
            res.push(ExecOut::Rejected { intent: intent_id, venue, reason: reject.clone().unwrap_or_default() });
        }
        // E3 挂单意图：成交即对冲，终态推进收尾
        if leg != 2 && self.intents.get(&intent_id).map_or(false, |i| i.mode_is_maker()) {
            if leg == 0 {
                if matches!(ev.kind, OrderEventKind::Acked) {
                    self.maker_acked(intent_id, ev.cid, out);
                }
                if let Some((qty, _, _)) = fill {
                    self.maker_fill(intent_id, qty, now_ms, q, out);
                }
                if terminal {
                    self.maker_order_done(intent_id, ev.cid, now_ms, out);
                }
            } else if terminal {
                // 对冲单只成交了一部分：有进展就立刻补齐剩余（不等守护的宽限期）；一点都没成交（被拒/停牌）则留给守护的价格阶梯
                let (asked, got) = self.orders.get(&ev.cid).map_or((Qty::ZERO, Qty::ZERO), |o| (o.req.qty, o.filled));
                if got.0 > 0 && got.0 < asked.0 {
                    if let Some(it) = self.intents.get_mut(&intent_id) {
                        it.carry = Qty(it.carry.0 + asked.0 - got.0);
                    }
                    self.maker_fill(intent_id, Qty::ZERO, now_ms, q, out);
                }
            }
            self.maybe_finalize_maker(intent_id, res);
            return;
        }
        if !terminal || leg == 2 {
            return;
        }
        // 只有意图的第一腿 / 对冲腿的终态才推进状态机
        let Some(state) = self.intents.get(&intent_id).map(|i| i.state) else { return };
        match (leg, state) {
            (0, IntentState::First) => self.on_first_done(intent_id, now_ms, q, out, res),
            (1, IntentState::Hedge) => self.on_second_done(intent_id, res),
            _ => {}
        }
    }

    fn on_first_done(&mut self, id: u64, now_ms: i64, q: &dyn Quotes, out: &mut Vec<Command>, res: &mut Vec<ExecOut>) {
        let (spec, first_cid) = {
            let it = &self.intents[&id];
            (it.spec.clone(), it.first_cid)
        };
        let rec = &self.orders[&first_cid];
        let step = q.qty_step(spec.pair);
        let filled = Qty((rec.filled.0 / step.0.max(1)) * step.0.max(1)); // 对冲数量向下取整到步长，零头记为灰尘
        if filled.0 <= 0 {
            let reason = rec.reject_reason.clone().unwrap_or_else(|| "第一腿未成交".into());
            self.intents.get_mut(&id).unwrap().state = IntentState::Aborted;
            res.push(ExecOut::Aborted { intent: id, reason });
            return;
        }
        let second = if spec.first == Venue::Hyperliquid { Venue::Lighter } else { Venue::Hyperliquid };
        let side = spec.side_on(second);
        let buy = side == Side::Buy;
        let (px_ref, slip_bp) = {
            let slip = self.params.hedge_slip_floor_bp.max(self.params.hedge_slip_sigma_mult * q.sigma_1s(spec.pair));
            let px = q.vwap(spec.pair, second, buy, filled).or_else(|| q.best(spec.pair, second).map(|(b, a)| if buy { a } else { b }));
            (px, slip)
        };
        let Some(px_ref) = px_ref else {
            // 对冲所没有盘口：无法定价，立即交给守护（守护会按持仓处理）
            let it = self.intents.get_mut(&id).unwrap();
            it.state = IntentState::Handover;
            it.hedge_qty = filled;
            res.push(ExecOut::Handover { intent: id, residual: filled, reason: "对冲所无盘口".into() });
            return;
        };
        let lim = if buy { px_ref * (1.0 + slip_bp / 1e4) } else { px_ref * (1.0 - slip_bp / 1e4) };
        let limit_px = q.rule(spec.pair, second).round(lim, side);
        let cid = ClientId { lane: spec.lane.0, intent: id, leg: 1, attempt: 0 };
        let req = OrderReq {
            cid,
            venue: second,
            pair: spec.pair,
            side,
            qty: filled,
            limit_px,
            tif: Tif::Ioc,
            reduce_only: spec.is_close(),
            class: Class::Guard, // 对冲腿用最高优先级的令牌
            expire_ms: None,
        };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        self.timer(now_ms + self.params.t2_ms, id, TimerKind::T2, out);
        let it = self.intents.get_mut(&id).unwrap();
        it.state = IntentState::Hedge;
        it.second_cid = Some(cid);
        it.hedge_qty = filled;
    }

    fn on_second_done(&mut self, id: u64, res: &mut Vec<ExecOut>) {
        let (hedge_qty, cid, pair) = {
            let it = &self.intents[&id];
            (it.hedge_qty, it.second_cid.unwrap(), it.spec.pair)
        };
        let s = self.orders[&cid].filled;
        let _ = pair;
        let residual = Qty(hedge_qty.0 - s.0);
        let it = self.intents.get_mut(&id).unwrap();
        // 容差：一个最小步长以内视为完成（与对冲数量向下取整一致）
        if residual.0 <= 0 {
            it.state = IntentState::Completed;
            res.push(ExecOut::Completed { intent: id });
        } else {
            it.state = IntentState::Handover;
            res.push(ExecOut::Handover { intent: id, residual, reason: "对冲腿未完全成交".into() });
        }
    }

    // ---------------------------------------------------------------- E3：Hyperliquid 挂单 + Lighter 吃单对冲

    /// 开始一个挂单意图：在第一腿所在的交易所挂 post-only 单。`step` 是数量步长（对冲数量向下取整用）。
    pub fn start_maker(&mut self, mut spec: IntentSpec, step: Qty, now_ms: i64, out: &mut Vec<Command>) -> u64 {
        spec.mode = ExecMode::Maker;
        let id = self.next_intent;
        self.next_intent += 1;
        let cid = ClientId { lane: spec.lane.0, intent: id, leg: 0, attempt: 0 };
        let req = OrderReq {
            cid,
            venue: spec.first,
            pair: spec.pair,
            side: spec.side_on(spec.first),
            qty: spec.qty,
            limit_px: spec.first_limit,
            tif: Tif::Alo,
            reduce_only: false,
            class: Class::Open,
            expire_ms: None,
        };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        let px = spec.first_limit;
        self.intents.insert(
            id,
            Intent {
                id, spec, state: IntentState::Resting, created_ms: now_ms, legs: Default::default(), first_cid: cid, second_cid: None, hedge_qty: Qty::ZERO,
                maker_cid: cid, maker_px: px, maker_acked: false, cancel_pending: false, maker_open: true, pending_requote: None, hedges: vec![], hedge_seq: 0,
                carry: Qty::ZERO, step: Qty(step.0.max(1)), rest_since: now_ms, requotes: 0, cancel_reason: None,
            },
        );
        id
    }

    fn maker_acked(&mut self, id: u64, cid: ClientId, out: &mut Vec<Command>) {
        let Some(it) = self.intents.get_mut(&id) else { return };
        if cid != it.maker_cid {
            return;
        }
        it.maker_acked = true;
        if it.cancel_pending {
            it.cancel_pending = false;
            out.push(Command::Cancel { cid: it.maker_cid });
        }
    }

    /// 挂单（部分）成交：立即在对冲所吃单。不足一个步长的零头先攒着，下次一起对冲。
    fn maker_fill(&mut self, id: u64, qty: Qty, now_ms: i64, q: &dyn Quotes, out: &mut Vec<Command>) {
        let (spec, step, carry, seq, state) = {
            let it = &self.intents[&id];
            (it.spec.clone(), it.step.0.max(1), it.carry, it.hedge_seq, it.state)
        };
        let total = Qty(carry.0 + qty.0);
        let hq = Qty((total.0 / step) * step);
        // 已交给守护的意图不再自己对冲（否则会和守护重复补腿）；敞口由守护按持仓处理
        if hq.0 <= 0 || seq >= 60 || !matches!(state, IntentState::Resting | IntentState::Canceling) {
            self.intents.get_mut(&id).unwrap().carry = total;
            return;
        }
        let second = if spec.first == Venue::Hyperliquid { Venue::Lighter } else { Venue::Hyperliquid };
        let side = spec.side_on(second);
        let buy = side == Side::Buy;
        let slip = self.params.hedge_slip_floor_bp.max(self.params.hedge_slip_sigma_mult * q.sigma_1s(spec.pair));
        let Some(px_ref) = q.vwap(spec.pair, second, buy, hq).or_else(|| q.best(spec.pair, second).map(|(b, a)| if buy { a } else { b })) else {
            // 对冲所没有盘口：先不发，守护会按持仓处理
            self.intents.get_mut(&id).unwrap().carry = total;
            return;
        };
        let lim = if buy { px_ref * (1.0 + slip / 1e4) } else { px_ref * (1.0 - slip / 1e4) };
        let cid = ClientId { lane: spec.lane.0, intent: id, leg: 1, attempt: seq };
        let req = OrderReq {
            cid,
            venue: second,
            pair: spec.pair,
            side,
            qty: hq,
            limit_px: q.rule(spec.pair, second).round(lim, side),
            tif: Tif::Ioc,
            reduce_only: false,
            class: Class::Guard,
            expire_ms: None,
        };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        self.timer(now_ms + self.params.t2_ms, id, TimerKind::HedgeWatch(cid), out);
        let it = self.intents.get_mut(&id).unwrap();
        it.hedges.push(cid);
        it.hedge_seq += 1;
        it.carry = Qty(total.0 - hq.0);
    }

    /// 挂单订单终结（成交完、被撤、被拒）。改价流程里，撤单确认后在新价重新挂出剩余数量。
    fn maker_order_done(&mut self, id: u64, cid: ClientId, now_ms: i64, out: &mut Vec<Command>) {
        let Some(it) = self.intents.get_mut(&id) else { return };
        if cid != it.maker_cid {
            return; // 旧订单（已被改价撤掉的）的终态不影响当前挂单
        }
        it.maker_open = false;
        let Some(px) = it.pending_requote.take() else { return };
        if it.state != IntentState::Canceling {
            return;
        }
        let filled = Qty::from_f64(it.legs[it.spec.first.code() as usize].open_qty);
        let step = it.step.0.max(1);
        let remaining = Qty(((it.spec.qty.0 - filled.0).max(0) / step) * step);
        if remaining.0 <= 0 {
            return;
        }
        let attempt = it.maker_cid.attempt.wrapping_add(1);
        let ncid = ClientId { attempt, ..it.maker_cid };
        let req = OrderReq {
            cid: ncid,
            venue: it.spec.first,
            pair: it.spec.pair,
            side: it.spec.side_on(it.spec.first),
            qty: remaining,
            limit_px: px,
            tif: Tif::Alo,
            reduce_only: false,
            class: Class::Requote,
            expire_ms: None,
        };
        it.maker_cid = ncid;
        it.maker_px = px;
        it.maker_acked = false;
        it.maker_open = true;
        it.state = IntentState::Resting;
        it.requotes += 1;
        self.orders.insert(ncid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
    }

    fn maybe_finalize_maker(&mut self, id: u64, res: &mut Vec<ExecOut>) {
        let Some(it) = self.intents.get(&id) else { return };
        if !matches!(it.state, IntentState::Resting | IntentState::Canceling) || it.maker_open || it.pending_requote.is_some() {
            return;
        }
        if it.hedges.iter().any(|c| self.orders.get(c).map_or(false, |o| !o.state.is_terminal())) {
            return; // 还有对冲单没有结果
        }
        let (a, b) = (&it.legs[it.spec.first.code() as usize], &it.legs[1 - it.spec.first.code() as usize]);
        let filled = Qty::from_f64(a.net_qty());
        let hedged = Qty::from_f64(b.net_qty());
        let step = it.step.0.max(1);
        let reason = it.cancel_reason.clone();
        let it = self.intents.get_mut(&id).unwrap();
        if filled.0 < step {
            it.state = IntentState::Aborted;
            res.push(ExecOut::Aborted { intent: id, reason: reason.unwrap_or_else(|| "挂单未成交".into()) });
            return;
        }
        let residual = Qty(filled.0 - hedged.0);
        if residual.0 < step {
            it.state = IntentState::Completed;
            res.push(ExecOut::Completed { intent: id });
        } else {
            it.state = IntentState::Handover;
            res.push(ExecOut::Handover { intent: id, residual, reason: "挂单已成交但对冲不足".into() });
        }
    }

    /// 撤掉挂单（毒性、超时、暂停、风控等）。挂单还没被确认时先记下，等 Acked 再发撤单。
    pub fn cancel_maker(&mut self, id: u64, reason: &str, now_ms: i64, out: &mut Vec<Command>) {
        let Some(it) = self.intents.get_mut(&id) else { return };
        if !it.mode_is_maker() || it.state != IntentState::Resting {
            return;
        }
        it.state = IntentState::Canceling;
        it.cancel_reason = Some(reason.to_string());
        it.pending_requote = None;
        let cid = it.maker_cid;
        if it.maker_acked {
            out.push(Command::Cancel { cid });
        } else {
            it.cancel_pending = true;
        }
        self.timer(now_ms + 3_000, id, TimerKind::CancelWatch(cid), out);
    }

    /// 改价：先撤旧单，撤单确认后在新价挂出剩余数量（不并存两张单，避免双倍成交）
    pub fn requote_maker(&mut self, id: u64, new_px: Px, now_ms: i64, out: &mut Vec<Command>) {
        let Some(it) = self.intents.get_mut(&id) else { return };
        if !it.mode_is_maker() || it.state != IntentState::Resting || !it.maker_acked {
            return;
        }
        it.state = IntentState::Canceling;
        it.pending_requote = Some(new_px);
        let cid = it.maker_cid;
        out.push(Command::Cancel { cid });
        self.timer(now_ms + 3_000, id, TimerKind::CancelWatch(cid), out);
    }

    /// 硬超时：挂单意图一直没有收尾（订单状态不明）时强制交给守护
    pub fn force_handover(&mut self, id: u64, reason: &str, res: &mut Vec<ExecOut>) {
        if let Some(it) = self.intents.get_mut(&id) {
            if matches!(it.state, IntentState::Resting | IntentState::Canceling) {
                it.state = IntentState::Handover;
                res.push(ExecOut::Handover { intent: id, residual: Qty::ZERO, reason: reason.to_string() });
            }
        }
    }

    pub fn on_timer(&mut self, token: u64, now_ms: i64, out: &mut Vec<Command>, res: &mut Vec<ExecOut>) {
        let Some((id, kind)) = self.timers.remove(&token) else { return };
        if let TimerKind::GuardWatch(cid) | TimerKind::HedgeWatch(cid) | TimerKind::CancelWatch(cid) = kind {
            if let Some(o) = self.orders.get_mut(&cid) {
                if !o.state.is_terminal() {
                    o.apply(&moi_core::trade::OrderEventKind::Unknown, now_ms);
                    out.push(Command::Reconcile { cid });
                    self.timer(now_ms + RECON_EVERY_MS, id, TimerKind::Recon(cid), out);
                }
            }
            return;
        }
        if let TimerKind::Recon(cid) = kind {
            // 订单还没有终态且没超过上限：再对账一次并重新计时（意图即使已被结算也照做，避免丢掉迟到的成交）
            if let Some(o) = self.orders.get(&cid) {
                if !o.state.is_terminal() && now_ms - o.sent_ms < RECON_GIVE_UP_MS {
                    out.push(Command::Reconcile { cid });
                    self.timer(now_ms + RECON_EVERY_MS, id, TimerKind::Recon(cid), out);
                }
            }
            return;
        }
        let Some(state) = self.intents.get(&id).map(|i| i.state) else { return };
        match (kind, state) {
            (TimerKind::T1, IntentState::First) => {
                // 第一腿结果未知：不重发，立即对账；守护按持仓判断是否有敞口
                let cid = self.intents[&id].first_cid;
                if let Some(o) = self.orders.get_mut(&cid) {
                    o.apply(&moi_core::trade::OrderEventKind::Unknown, now_ms);
                }
                out.push(Command::Reconcile { cid });
                self.timer(now_ms + RECON_EVERY_MS, id, TimerKind::Recon(cid), out);
                self.intents.get_mut(&id).unwrap().state = IntentState::Handover;
                res.push(ExecOut::Handover { intent: id, residual: Qty::ZERO, reason: "第一腿超时，结果未知".into() });
            }
            (TimerKind::T2, IntentState::Hedge) => {
                let (cid, hedge_qty) = {
                    let it = &self.intents[&id];
                    (it.second_cid.unwrap(), it.hedge_qty)
                };
                let filled = self.orders[&cid].filled;
                if let Some(o) = self.orders.get_mut(&cid) {
                    o.apply(&moi_core::trade::OrderEventKind::Unknown, now_ms);
                }
                out.push(Command::Reconcile { cid });
                self.timer(now_ms + RECON_EVERY_MS, id, TimerKind::Recon(cid), out);
                self.intents.get_mut(&id).unwrap().state = IntentState::Handover;
                res.push(ExecOut::Handover { intent: id, residual: Qty((hedge_qty.0 - filled.0).max(0)), reason: "对冲腿超时，结果未知".into() });
            }
            _ => {}
        }
    }

    /// 取走一个意图的结算信息并从表里移除它（Completed 或守护处理完 Handover 之后调用）。
    pub fn settle(&mut self, id: u64) -> Option<Settlement> {
        let it = self.intents.remove(&id)?;
        let a = &it.legs[Venue::Hyperliquid.code() as usize];
        let b = &it.legs[Venue::Lighter.code() as usize];
        let (na, nb) = (a.net_qty(), b.net_qty());
        let matched = na.min(nb).max(0.0);
        // 回滚（反向成交）产生的已实现盈亏：反向成交相对其对应的开仓均价
        let rollback_pnl = |l: &LegAcc, intended: Side| -> f64 {
            match (l.open_avg(), l.rev_qty > 0.0) {
                (Some(o), true) => {
                    let r = l.rev_cost / l.rev_qty;
                    // 意图方向是买：先买 o 后卖 r → (r − o)·q；意图是卖：先卖 o 后买 r → (o − r)·q
                    (if intended == Side::Buy { r - o } else { o - r }) * l.rev_qty
                }
                _ => 0.0,
            }
        };
        let rb = rollback_pnl(a, it.spec.side_on(Venue::Hyperliquid)) + rollback_pnl(b, it.spec.side_on(Venue::Lighter));
        Some(Settlement {
            intent: it.id,
            spec: it.spec.clone(),
            matched_qty: Qty::from_f64(matched),
            px_a: a.open_avg(),
            px_b: b.open_avg(),
            fees_usd: a.fees_usd + b.fees_usd,
            rollback_pnl_usd: rb,
            notional_a: a.open_cost,
            notional_b: b.open_cost,
        })
    }

    /// 清理已终结订单（保留最近 `keep` 条，防止内存增长）
    pub fn gc(&mut self, keep: usize) {
        if self.orders.len() <= keep {
            return;
        }
        let live_intents: std::collections::HashSet<u64> = self.intents.keys().copied().collect();
        let mut dead: Vec<(i64, ClientId)> = self
            .orders
            .iter()
            .filter(|(c, o)| o.state.is_terminal() && !live_intents.contains(&c.intent))
            .map(|(c, o)| (o.done_ms.unwrap_or(o.sent_ms), *c))
            .collect();
        dead.sort();
        let drop_n = self.orders.len().saturating_sub(keep).min(dead.len());
        for (_, c) in dead.into_iter().take(drop_n) {
            self.orders.remove(&c);
        }
    }
}

/// 一个意图结算后的结果（Trader 据此建 lot / 平 lot）
#[derive(Clone, Debug)]
pub struct Settlement {
    pub intent: u64,
    pub spec: IntentSpec,
    pub matched_qty: Qty,
    pub px_a: Option<f64>,
    pub px_b: Option<f64>,
    pub fees_usd: f64,
    pub rollback_pnl_usd: f64,
    pub notional_a: f64,
    pub notional_b: f64,
}

/// 计算第一腿限价：成交后 `M(q)` 仍 ≥ `E_k − tol`（2.7.1 第 2 步）。
/// `hedge_px` 是对冲腿当前的 VWAP（Plus 时 B 的卖盘 `B_ask`，Minus 时 B 的买盘 `B_bid`，first = Hyperliquid 的情形）。
/// 返回未取整的价格，调用方再用 `PriceRule::round` 取整。
pub fn first_leg_limit(dir: Dir, first: Venue, other_vwap: f64, mu_bp: f64, threshold_bp: f64, tol_bp: f64) -> f64 {
    let t = threshold_bp - tol_bp;
    match (first, dir) {
        // 先打 Hyperliquid：Plus 是卖 A，M⁺ = ln(A_bid/B_ask) − μ ≥ T ⇒ A_bid ≥ B_ask·exp((μ+T)/1e4)
        (Venue::Hyperliquid, Dir::Plus) => other_vwap * ((mu_bp + t) / 1e4).exp(),
        // Minus 是买 A，M⁻ = ln(B_bid/A_ask) + μ ≥ T ⇒ A_ask ≤ B_bid·exp((μ−T)/1e4)
        (Venue::Hyperliquid, Dir::Minus) => other_vwap * ((mu_bp - t) / 1e4).exp(),
        // 先打 Lighter：Plus 是买 B，ln(A_bid/B_ask) ≥ μ+T ⇒ B_ask ≤ A_bid·exp(−(μ+T)/1e4)
        (Venue::Lighter, Dir::Plus) => other_vwap * (-(mu_bp + t) / 1e4).exp(),
        // Minus 是卖 B，ln(B_bid/A_ask) ≥ T−μ ⇒ B_bid ≥ A_ask·exp((T−μ)/1e4)
        (Venue::Lighter, Dir::Minus) => other_vwap * ((t - mu_bp) / 1e4).exp(),
    }
}

/// 平仓时第一腿的限价：只要总平仓成本不超过允许的 `max_close_cost_bp` 即可。
/// Plus 平仓 = 买回 A、卖出 B：ε⁺ = ln(A_ask/B_bid)；Minus 平仓 = 卖出 A、买回 B：ε⁻ = ln(B_ask/A_bid)。
pub fn first_leg_close_limit(dir: Dir, first: Venue, other_vwap: f64, max_close_cost_bp: f64) -> f64 {
    let c = max_close_cost_bp / 1e4;
    match (first, dir) {
        // 先买回 A：A_ask ≤ B_bid·exp(c)
        (Venue::Hyperliquid, Dir::Plus) => other_vwap * c.exp(),
        // 先卖出 A：ln(B_ask/A_bid) ≤ c ⇒ A_bid ≥ B_ask·exp(−c)
        (Venue::Hyperliquid, Dir::Minus) => other_vwap * (-c).exp(),
        // 先卖出 B：ln(A_ask/B_bid) ≤ c ⇒ B_bid ≥ A_ask·exp(−c)
        (Venue::Lighter, Dir::Plus) => other_vwap * (-c).exp(),
        // 先买回 B：ln(B_ask/A_bid) ≤ c ⇒ B_ask ≤ A_bid·exp(c)
        (Venue::Lighter, Dir::Minus) => other_vwap * c.exp(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::ClientId;

    #[test]
    fn intent_base_only_moves_forward_and_survives_in_client_ids() {
        let mut e = Exec::new(ExecParams::default());
        assert_eq!(e.next_intent_id(), 1);
        // 重启后把起点抬到上次的高水位之后
        e.set_intent_base(1_000_000);
        assert_eq!(e.next_intent_id(), 1_000_001);
        // 只升不降：误传一个更小的值不能让序号倒退（倒退就是复用）
        e.set_intent_base(5);
        assert_eq!(e.next_intent_id(), 1_000_001);
        e.set_intent_base(1_000_001);
        assert_eq!(e.next_intent_id(), 1_000_002);
        // 大序号仍然能完整放进两种客户端 ID（Lighter 只留了 32 位，HL 留了 48 位）
        let c = ClientId { lane: 3, intent: 3_000_000_123, leg: 1, attempt: 2 };
        assert_eq!(ClientId::from_lt(c.to_lt()), c);
        assert_eq!(ClientId::from_hl(c.to_hl([1, 2, 3, 4, 5])), Some(c));
    }
}
