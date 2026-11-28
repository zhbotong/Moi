//! E1 顺序执行：先打慢腿，成交后立即对冲快腿（2.7.1、C.5）。
//! 同一个 `Exec` 还托管守护的订单（leg = 2），让所有订单共用一张表与同一套回报处理。

use crate::order::{OrderRec, OrderState};
use crate::price::PriceRule;
use moi_core::trade::{ClientId, Class, Command, Dir, LaneId, OrderEvent, OrderReq, Side, Tif};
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
    /// 第一腿的 IOC 保护价（已取整）
    pub first_limit: Px,
    pub mode: ExecMode,
}

/// 第一腿执行模式：Taker（双边 IOC）或 Maker（第一腿 Post-Only ALO 挂单，成交后第二腿 IOC 对冲）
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
    /// Maker 挂单是否已发出撤单指令（防重复撤单）
    pub cancel_sent: bool,
    /// Maker 挂单已请求撤单（若下单尚未 Acked，先记下待撤，等 Acked 到达立刻发撤单，避免撤单先于下单到达交易所）
    pub cancel_pending: bool,
    /// 最近一次发出 `Command::Cancel` 的时间（用于 Handover / 迟到 Acked 时的重试去重）
    pub last_cancel_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExecOut {
    /// 每一笔成交（给持仓账本与统计）
    Fill { intent: u64, lane: LaneId, pair: u16, venue: Venue, side: Side, qty: Qty, px: Px, fee_usd: f64, guard: bool, ts_ms: i64 },
    /// 已结算意图的异步成交明细校正（不改变数量，只校正费用与成交额）
    FillAdjust { intent: u64, venue: Venue, fee_delta_usd: f64, cost_delta_usd: f64 },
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
    /// 止盈平仓在 Hyperliquid 第一腿使用 Post-Only（Maker）挂单的等待上限（毫秒；0 = 关闭，纯 IOC）
    pub maker_tp_ms: i64,
}
impl Default for ExecParams {
    fn default() -> Self {
        Self { t1_ms: 2500, t2_ms: 2500, hedge_slip_floor_bp: 15.0, hedge_slip_sigma_mult: 3.0, cover_max_ms: 3000, guard_watch_ms: 2500, maker_tp_ms: 0 }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TimerKind {
    T1,
    T2,
    /// Maker 第一腿挂单等待超时：超时即发撤单并启动 T1 撤单确认看门狗
    MakerTimeout,
    /// 订单结果未知时，每隔一段时间重新对账（订单可能很晚才到达交易所）
    Recon(ClientId),
    /// 守护订单的看门狗：超时仍没有终态就转 Unknown 并对账
    GuardWatch(ClientId),
}

const RECON_EVERY_MS: i64 = 2_000;
const RECON_GIVE_UP_MS: i64 = 30_000;
/// 迟到 Acked 或 Handover 对账发现仍在挂单时，重发撤单的最小间隔
const CANCEL_RETRY_MS: i64 = 1_000;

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
        self.intents.values().any(|i| i.spec.lane == lane && i.spec.pair == pair && matches!(i.state, IntentState::First | IntentState::Hedge | IntentState::Handover))
    }
    /// 未结算意图的实际成交增量，含守护回滚；不含账户上的手工/其他程序交易。
    pub fn position_delta(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty {
        Qty(self.intents.values().filter(|i| i.spec.lane == lane && i.spec.pair == pair)
            .map(|i| Qty::from_f64(i.legs[venue.code() as usize].net_qty()).0 * i.spec.side_on(venue).sign()).sum())
    }
    /// 不因回报超时而把订单视为已经结束。
    pub fn has_unresolved_orders(&self, lane: LaneId, pair: u16) -> bool {
        self.orders.values().any(|o| o.req.cid.lane == lane.0 && o.req.pair == pair && !o.state.is_terminal())
    }
    /// 实际成交中多出来的那一腿是领先腿；平仓与过量对冲也按真实增量判断。
    pub fn handover_lead(&self, lane: LaneId, pair: u16) -> Option<Venue> {
        let a = self.position_delta(lane, Venue::Hyperliquid, pair).0;
        let b = self.position_delta(lane, Venue::Lighter, pair).0;
        if a + b == 0 { return None; }
        Some(if a.signum() == (a + b).signum() { Venue::Hyperliquid } else { Venue::Lighter })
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

    /// 仍在挂单中（且尚未请求撤单）的 Maker 平仓意图：返回 `(intent_id, lot_id)`
    pub fn resting_maker_closes(&self) -> Vec<(u64, u64)> {
        self.intents
            .values()
            .filter_map(|i| match &i.spec.kind {
                IntentKind::Close { lot, .. } if i.state == IntentState::First && i.spec.mode == ExecMode::Maker && !i.cancel_sent && !i.cancel_pending => Some((i.id, *lot)),
                _ => None,
            })
            .collect()
    }

    /// 主动撤掉一笔仍在挂单中的 Maker 第一腿（用于止损/强平/行情变化时立刻退出挂单）。
    /// 若下单尚未收到交易所确认（`OrderState::New | Sent`），只记 `cancel_pending = true` 并启动 T1 看门狗，
    /// 不发必败的提前撤单；等 `Acked`/`Open` 到达时由 `on_order_event` 立刻补发 `Command::Cancel`。
    pub fn cancel_resting_maker(&mut self, id: u64, now_ms: i64, out: &mut Vec<Command>) -> bool {
        let Some((cid, already_pending, already_sent)) = self.intents.get(&id).and_then(|it| {
            if it.state == IntentState::First && it.spec.mode == ExecMode::Maker {
                Some((it.first_cid, it.cancel_pending, it.cancel_sent))
            } else {
                None
            }
        }) else {
            return false;
        };
        if already_sent {
            return false;
        }
        let state = self.orders.get(&cid).map(|o| o.state).unwrap_or(OrderState::Sent);
        if state.is_terminal() {
            return false;
        }
        if matches!(state, OrderState::New | OrderState::Sent) {
            let it = self.intents.get_mut(&id).unwrap();
            it.cancel_pending = true;
            if !already_pending {
                self.timer(now_ms + self.params.t1_ms, id, TimerKind::T1, out);
                return true;
            }
            return false;
        }
        let it = self.intents.get_mut(&id).unwrap();
        it.cancel_pending = true;
        it.cancel_sent = true;
        it.last_cancel_ms = Some(now_ms);
        out.push(Command::Cancel { cid });
        self.timer(now_ms + self.params.t1_ms, id, TimerKind::T1, out);
        true
    }

    /// 开始一个意图：Taker 发第一腿 IOC，Maker 发第一腿 Post-Only（ALO）。
    pub fn start(&mut self, spec: IntentSpec, now_ms: i64, out: &mut Vec<Command>) -> u64 {
        let id = self.next_intent;
        self.next_intent += 1;
        let cid = ClientId { lane: spec.lane.0, intent: id, leg: 0, attempt: 0 };
        let class = if spec.is_close() { Class::Close } else { Class::Open };
        let tif = if spec.mode == ExecMode::Maker { Tif::Alo } else { Tif::Ioc };
        let req = OrderReq {
            cid,
            venue: spec.first,
            pair: spec.pair,
            side: spec.side_on(spec.first),
            qty: spec.qty,
            limit_px: spec.first_limit,
            tif,
            reduce_only: spec.is_close(),
            class,
            expire_ms: None,
        };
        self.orders.insert(cid, OrderRec::new(req.clone(), now_ms));
        out.push(Command::Place(req));
        if spec.mode == ExecMode::Maker {
            self.timer(now_ms + self.params.maker_tp_ms.max(500), id, TimerKind::MakerTimeout, out);
        } else {
            self.timer(now_ms + self.params.t1_ms, id, TimerKind::T1, out);
        }
        self.intents.insert(
            id,
            Intent { id, spec, state: IntentState::First, created_ms: now_ms, legs: Default::default(), first_cid: cid, second_cid: None, hedge_qty: Qty::ZERO, cancel_sent: false, cancel_pending: false, last_cancel_ms: None },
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

        if let moi_core::trade::OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd } = &ev.kind {
            if let Some(it) = self.intents.get_mut(&intent_id) {
                let intended = it.spec.side_on(venue);
                let acc = &mut it.legs[venue.code() as usize];
                if side == intended {
                    acc.open_cost += cost_delta_usd;
                } else {
                    acc.rev_cost += cost_delta_usd;
                }
                acc.fees_usd += fee_delta_usd;
            } else {
                res.push(ExecOut::FillAdjust { intent: intent_id, venue, fee_delta_usd: *fee_delta_usd, cost_delta_usd: *cost_delta_usd });
            }
            return;
        }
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
            // Maker 挂单发生部分成交且尚未终结时，立刻撤掉剩余挂单，尽快进入对冲腿，避免长时间单腿敞口
            if !terminal && leg == 0 {
                let _ = self.cancel_resting_maker(intent_id, now_ms, out);
            }
        }
        if let OrderState::Rejected = self.orders.get(&ev.cid).map(|o| o.state).unwrap_or(OrderState::New) {
            res.push(ExecOut::Rejected { intent: intent_id, venue, reason: reject.clone().unwrap_or_default() });
        }
        if !terminal || leg == 2 {
            // 迟到的 Acked / 对账发现仍在挂单（Open / PartiallyFilled）：
            // 若该 Maker 第一腿已标记待撤（cancel_pending）或意图已进入 Handover，立刻补发撤单（带退避去重），
            // 防止下单 HTTP 晚于首次撤单返回导致孤儿挂单长期留在交易所簿上。
            if !terminal && leg == 0 {
                let order_state = self.orders.get(&ev.cid).map(|o| o.state).unwrap_or(OrderState::Sent);
                if matches!(order_state, OrderState::Open | OrderState::PartiallyFilled) {
                    let need_cancel = self.intents.get(&intent_id).is_some_and(|it| {
                        it.spec.mode == ExecMode::Maker
                            && (it.cancel_pending || it.state == IntentState::Handover)
                            && it.last_cancel_ms.is_none_or(|t| now_ms - t >= CANCEL_RETRY_MS)
                    });
                    if need_cancel {
                        let is_first = {
                            let it = self.intents.get_mut(&intent_id).unwrap();
                            it.cancel_pending = true;
                            it.cancel_sent = true;
                            it.last_cancel_ms = Some(now_ms);
                            it.state == IntentState::First
                        };
                        out.push(Command::Cancel { cid: ev.cid });
                        if is_first {
                            self.timer(now_ms + self.params.t1_ms, intent_id, TimerKind::T1, out);
                        }
                    }
                }
            }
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
        let actual = rec.filled;
        let filled = Qty((actual.0 / step.0.max(1)) * step.0.max(1));
        if actual.0 == 0 {
            let reason = rec.reject_reason.clone().unwrap_or_else(|| {
                if spec.mode == ExecMode::Maker { "挂单超时已撤".into() } else { "第一腿未成交".into() }
            });
            self.intents.get_mut(&id).unwrap().state = IntentState::Aborted;
            res.push(ExecOut::Aborted { intent: id, reason });
            return;
        }
        if filled.0 == 0 {
            self.intents.get_mut(&id).unwrap().state = IntentState::Handover;
            res.push(ExecOut::Handover { intent: id, residual: actual, reason: "真实成交不足对冲步长，保留成交与费用交给守护回滚".into() });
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
        let it = self.intents.get_mut(&id).unwrap();
        // 第一腿向下取整后剩下的真实成交也必须保留，不能只比较下出的对冲数量。
        let residual = Qty::from_f64(it.legs[it.spec.first.code() as usize].net_qty()
            - it.legs[1 - it.spec.first.code() as usize].net_qty());
        if residual.0.abs() <= 1 {
            it.state = IntentState::Completed;
            res.push(ExecOut::Completed { intent: id });
        } else {
            it.state = IntentState::Handover;
            res.push(ExecOut::Handover { intent: id, residual, reason: "对冲腿未完全成交".into() });
        }
    }

    pub fn on_timer(&mut self, token: u64, now_ms: i64, out: &mut Vec<Command>, res: &mut Vec<ExecOut>) {
        let Some((id, kind)) = self.timers.remove(&token) else { return };
        if let TimerKind::GuardWatch(cid) = kind {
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
            (TimerKind::MakerTimeout, IntentState::First) => {
                let _ = self.cancel_resting_maker(id, now_ms, out);
            }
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

    struct StubQuotes;
    impl Quotes for StubQuotes {
        fn vwap(&self, _pair: u16, _venue: Venue, _buy: bool, _q: Qty) -> Option<f64> { Some(100.0) }
        fn best(&self, _pair: u16, _venue: Venue) -> Option<(f64, f64)> { Some((99.9, 100.1)) }
        fn sigma_1s(&self, _pair: u16) -> f64 { 0.0 }
        fn rule(&self, _pair: u16, _venue: Venue) -> PriceRule { PriceRule::Lt { price_decimals: 2 } }
        fn qty_step(&self, _pair: u16) -> Qty { Qty::from_f64(0.01) }
    }

    #[test]
    fn maker_first_places_alo_cancels_on_partial_or_timeout_and_hedges_fill() {
        use moi_core::trade::{DoneReason, OrderEventKind};
        let mut e = Exec::new(ExecParams { maker_tp_ms: 2000, ..ExecParams::default() });
        let spec = IntentSpec {
            lane: LaneId(0), pair: 0, dir: Dir::Plus,
            kind: IntentKind::Close { lot: 7, reason: "take-profit".into() },
            qty: Qty::from_f64(2.0), first: Venue::Hyperliquid, first_limit: Px::from_f64(99.9), mode: ExecMode::Maker,
        };
        // 1) 正常 Acked 后超时撤单
        let mut out = vec![];
        let id1 = e.start(spec.clone(), 1000, &mut out);
        let req1 = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).unwrap();
        assert_eq!(req1.tif, Tif::Alo);
        let tok1 = out.iter().find_map(|c| if let Command::Timer { at_ms, token } = c { assert_eq!(*at_ms, 3000); Some(*token) } else { None }).unwrap();
        let mut out2 = vec![]; let mut res = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 1100, cid: req1.cid, kind: OrderEventKind::Acked }, 1100, &StubQuotes, &mut out2, &mut res);
        e.on_timer(tok1, 3000, &mut out2, &mut res);
        assert!(out2.iter().any(|c| matches!(c, Command::Cancel { cid } if *cid == req1.cid)));
        e.on_order_event(&OrderEvent { ts_ms: 3100, cid: req1.cid, kind: OrderEventKind::Done { reason: DoneReason::Canceled } }, 3100, &StubQuotes, &mut out2, &mut res);
        assert!(res.iter().any(|r| matches!(r, ExecOut::Aborted { intent, reason } if *intent == id1 && reason == "挂单超时已撤")));

        // 2) 部分成交立刻撤剩余挂单，终结后马上发对冲腿 IOC
        let mut out3 = vec![];
        let id2 = e.start(spec, 4000, &mut out3);
        let req2 = out3.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).unwrap();
        let mut out4 = vec![]; let mut res2 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 4200, cid: req2.cid, kind: OrderEventKind::Fill { qty: Qty::from_f64(0.5), px: Px::from_f64(99.9), fee_usd: 0.01 } }, 4200, &StubQuotes, &mut out4, &mut res2);
        assert!(out4.iter().any(|c| matches!(c, Command::Cancel { cid } if *cid == req2.cid)), "部分成交应立刻撤单");
        e.on_order_event(&OrderEvent { ts_ms: 4250, cid: req2.cid, kind: OrderEventKind::Done { reason: DoneReason::Canceled } }, 4250, &StubQuotes, &mut out4, &mut res2);
        let hedge = out4.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).expect("应发第二腿 IOC 对冲");
        assert_eq!((hedge.venue, hedge.tif, hedge.qty), (Venue::Lighter, Tif::Ioc, Qty::from_f64(0.5)));
        assert_eq!(e.intent(id2).unwrap().state, IntentState::Hedge);
    }

    #[test]
    fn maker_timeout_before_ack_defers_cancel_until_ack_and_avoids_orphan_handover() {
        use moi_core::trade::{DoneReason, OrderEventKind};
        // 复现生产事故（intent 6000365）：Place HTTP 耗时 1462ms > MakerTimeout 1250ms，
        // 若在 Sent 态提前发 Cancel 会先于 Place 到达 HL 被拒，随后 Place 返回 resting 成为孤儿挂单。
        let mut e = Exec::new(ExecParams { maker_tp_ms: 1250, t1_ms: 2500, ..ExecParams::default() });
        let spec = IntentSpec {
            lane: LaneId(0), pair: 0, dir: Dir::Minus,
            kind: IntentKind::Close { lot: 1, reason: "take-profit".into() },
            qty: Qty::from_f64(0.835), first: Venue::Hyperliquid, first_limit: Px::from_f64(150.80), mode: ExecMode::Maker,
        };
        let mut out = vec![];
        let id = e.start(spec, 3_319, &mut out);
        let req = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).unwrap();
        let maker_tok = out.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();

        // 1) 4_570ms：MakerTimeout 触发，但 Place 仍未 Acked（OrderState::Sent）→ 不发必败撤单，只记 cancel_pending
        let mut out2 = vec![]; let mut res = vec![];
        e.on_timer(maker_tok, 4_570, &mut out2, &mut res);
        assert!(!out2.iter().any(|c| matches!(c, Command::Cancel { .. })), "未收到 Acked 前不应提前发 Cancel");
        assert!(e.intent(id).unwrap().cancel_pending);
        assert!(!e.intent(id).unwrap().cancel_sent);
        assert!(e.resting_maker_closes().is_empty(), "已标记待撤的挂单不再重复触发撤单");

        // 2) 4_782ms：迟到的 Place HTTP 返回 resting → Acked 到达 → 立刻发出 Command::Cancel
        let mut out3 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 4_782, cid: req.cid, kind: OrderEventKind::Acked }, 4_782, &StubQuotes, &mut out3, &mut res);
        assert!(out3.iter().any(|c| matches!(c, Command::Cancel { cid } if *cid == req.cid)), "收到迟到 Acked 后必须立刻补发 Cancel");
        assert!(e.intent(id).unwrap().cancel_sent);

        // 3) 4_950ms：撤单成功 → 意图干净中止，零 Handover / 零孤儿挂单
        let mut out4 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 4_950, cid: req.cid, kind: OrderEventKind::Done { reason: DoneReason::Canceled } }, 4_950, &StubQuotes, &mut out4, &mut res);
        assert_eq!(e.intent(id).unwrap().state, IntentState::Aborted);
        assert!(!res.iter().any(|r| matches!(r, ExecOut::Handover { .. })));
    }

    #[test]
    fn handover_reconcile_finding_open_maker_order_reissues_cancel_with_dedup() {
        use moi_core::trade::{DoneReason, OrderEventKind};
        let mut e = Exec::new(ExecParams { maker_tp_ms: 1000, t1_ms: 2000, ..ExecParams::default() });
        let spec = IntentSpec {
            lane: LaneId(0), pair: 0, dir: Dir::Minus,
            kind: IntentKind::Close { lot: 2, reason: "take-profit".into() },
            qty: Qty::from_f64(1.0), first: Venue::Hyperliquid, first_limit: Px::from_f64(150.0), mode: ExecMode::Maker,
        };
        let mut out = vec![];
        let id = e.start(spec, 1000, &mut out);
        let req = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).unwrap();
        let maker_tok = out.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();

        // MakerTimeout 在 Sent 态触发，随后 T1 也在 Acked 前触发 → 进入 Handover
        let mut out2 = vec![]; let mut res = vec![];
        e.on_timer(maker_tok, 2000, &mut out2, &mut res);
        let t1_tok = out2.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();
        e.on_timer(t1_tok, 4000, &mut out2, &mut res);
        assert_eq!(e.intent(id).unwrap().state, IntentState::Handover);

        // 对账发现订单在交易所仍是 Open（Acked）→ 立刻发 Cancel；500ms 内重复 Acked 去重不重发；1000ms 后可再发
        let mut out3 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 4200, cid: req.cid, kind: OrderEventKind::Acked }, 4200, &StubQuotes, &mut out3, &mut res);
        assert_eq!(out3.iter().filter(|c| matches!(c, Command::Cancel { cid } if *cid == req.cid)).count(), 1);
        let mut out4 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 4500, cid: req.cid, kind: OrderEventKind::Acked }, 4500, &StubQuotes, &mut out4, &mut res);
        assert!(out4.is_empty(), "退避窗口内不重复发撤单");
        let mut out5 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 5300, cid: req.cid, kind: OrderEventKind::Acked }, 5300, &StubQuotes, &mut out5, &mut res);
        assert_eq!(out5.iter().filter(|c| matches!(c, Command::Cancel { cid } if *cid == req.cid)).count(), 1);

        // 撤单完成 → 订单终结
        let mut out6 = vec![];
        e.on_order_event(&OrderEvent { ts_ms: 5400, cid: req.cid, kind: OrderEventKind::Done { reason: DoneReason::Canceled } }, 5400, &StubQuotes, &mut out6, &mut res);
        assert!(e.order(&req.cid).unwrap().state.is_terminal());
    }
}
