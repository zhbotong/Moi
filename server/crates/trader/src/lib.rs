//! moi-trader：把引擎的行情视图、决策、风控、执行与守护串成一个事件驱动的交易核心。
//! 纯逻辑：输入是行情引擎（只读引用）、订单回报、持仓/保证金更新、定时器与人工控制；输出是 `Command`。
//! 实盘网关、模拟交易所、回放都在它之外——同一份代码，三种环境。

mod adapters;
mod decide;
pub mod hedge;
pub mod hotparams;
mod params;

pub use hedge::{HedgeCfg, HedgeParams, HedgeView, RoundRecord};
pub use params::TradeParams;

use adapters::{EngQuotes, GView};
use moi_accounts::{rank_lanes, Algo, Bucket, LaneCfg, LaneStats};
use moi_core::trade::{AlertLevel, Class, Command, Dir, LaneId, LiqUpdate, MarginView, OrderEvent, PositionUpdate, Side};
use moi_core::{Qty, Venue};
use moi_execution::exec::{first_leg_close_limit, first_leg_limit, GuardOrder, IntentKind, IntentSpec};
use moi_execution::{Exec, ExecMode, ExecOut, Guard, GuardAction, IntentState, Plan, Quotes};
use moi_portfolio::{ClosedLot, Lot, OpenFill, Portfolio};
use moi_risk::{Kill, OpenCtx, Risk, RiskEvent};
use moi_strategy::Engine;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug)]
pub enum Control {
    Pause,
    Resume,
    Kill(u8),
    ClearKill,
    /// 停止 Bot 时平掉全部 lot：只暂停开仓并平仓，**不动 kill 等级**（全局 kill 调高 / 调低都不会打断它）
    Flatten,
    DisablePair(u16),
    EnablePair(u16),
    Unfreeze { lane: LaneId, pair: u16 },
    SetLaneEnabled { lane: LaneId, enabled: bool },
}

#[derive(Clone, Debug, Serialize)]
pub enum TradeEvent {
    IntentStarted { intent: u64, lane: u16, pair: u16, dir: &'static str, kind: String, qty: f64, first: &'static str, first_limit: f64, margin_bp: Option<f64>, threshold_bp: Option<f64> },
    Fill { intent: u64, lane: u16, pair: u16, venue: &'static str, side: &'static str, qty: f64, px: f64, fee_usd: f64, guard: bool },
    LotOpened { lot: u64, lane: u16, pair: u16, dir: &'static str, qty: f64, entry_edge_bp: f64, expected_margin_bp: f64, px_a: f64, px_b: f64 },
    LotClosed { closed: ClosedLot },
    IntentAborted { intent: u64, reason: String },
    Handover { intent: u64, reason: String },
    GuardOrder { lane: u16, pair: u16, venue: &'static str, side: &'static str, qty: f64, plan: &'static str, attempt: u8, slip_bp: f64 },
    GuardFreeze { lane: u16, pair: u16, reason: String },
    GuardResolved { lane: u16, pair: u16 },
    Risk(String),
    Alert { level: &'static str, msg: String },
    Control(String),
    /// E3 挂单的生命周期：挂出、改价、撤单（含原因）、markout
    Maker { intent: u64, what: String, px: Option<f64> },
    /// 跨所对冲的过程说明（选标的、建仓、推迟、减仓……）。`level` 是 `info` / `warn`；P0 / P1 走 `Alert`
    Hedge { round: u64, level: &'static str, msg: String },
    /// 跨所对冲的一轮结束（运行时把它写进 `hedge_rounds`）
    RoundEnded { record: RoundRecord },
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TradeStats {
    pub intents_started: u64,
    pub completed: u64,
    pub aborted: u64,
    pub handovers: u64,
    pub rejects: u64,
    pub guard_orders: u64,
    pub freezes: u64,
    pub lots_opened: u64,
    pub lots_closed: u64,
    pub token_denied: u64,
    pub makers_posted: u64,
    pub maker_requotes: u64,
    pub maker_cancels: u64,
    pub toxic_cancels: u64,
}

/// 交易所报“暂时性限制”的拒单理由里的关键字（小写）：这类拒单不是我们的单有问题，而是交易所在一段时间内只收特定的单，
/// 过一会儿自己就好。**只收确认过的**：Hyperliquid 网络升级之后会有几分钟只允许 post-only，非 post-only（我们的 E1 吃单）全被拒，
/// 报错是 "Only post-only orders allowed immediately after network upgrade"。保证金不足、没权限、参数错这类不能列进来——自动恢复只会反复撞墙。
const TRANSIENT_REJECTS: &[&str] = &["after network upgrade"];

/// 这条拒单理由是不是交易所的暂时性限制（见 `TRANSIENT_REJECTS`）
pub fn is_transient_reject(reason: &str) -> bool {
    let r = reason.to_lowercase();
    TRANSIENT_REJECTS.iter().any(|k| r.contains(k))
}

/// 一次拒单的摘要：运行时的自动暂停 / 自动恢复据此区分“交易所暂时限制”和“别的原因”
#[derive(Clone, Debug)]
pub struct RejectNote {
    pub reason: String,
    pub transient: bool,
}

/// 没人取走时最多攒多少条（纸面 / 回测不取；实盘每个循环取走）
const REJECT_NOTES_CAP: usize = 64;

#[derive(Clone, Debug, Default)]
struct LaneRt {
    margin_a: MarginView,
    margin_b: MarginView,
    frozen: bool,
    recent_fail: f64,
}

pub struct Trader {
    pub p: TradeParams,
    pub lanes: Vec<LaneCfg>,
    rt: HashMap<LaneId, LaneRt>,
    buckets: HashMap<u16, Bucket>,
    pub exec: Exec,
    pub guard: Guard,
    pub port: Portfolio,
    pub risk: Risk,
    last_intent: HashMap<(LaneId, u16), i64>,
    events: Vec<TradeEvent>,
    /// 还没被取走的拒单摘要，见 `take_reject_notes`
    reject_notes: Vec<RejectNote>,
    pub stats: TradeStats,
    flattening: bool,
    /// 停止 Bot 时的平仓（`Control::Flatten`）；独立于 kill，调整全局 kill 不会取消它
    stop_flatten: bool,
    /// 实盘模式下，密钥库解锁并完成启动对账之前为 false：不允许恢复交易
    trading_enabled: bool,
    /// 持仓与 lot 不一致的起始时间（(lane, 品种) → ms），持续太久就冻结
    mismatch_since: HashMap<(LaneId, u16), i64>,
    /// E3 挂单意图的运行时状态
    makers: HashMap<u64, MakerRt>,
    /// 在线估计的逆向选择成本 A_sel（bp，按品种）：成交后 markout 的 EWMA
    a_sel: HashMap<u16, f64>,
    markouts: Vec<Markout>,
    /// 跨所对冲的轮次状态机（`None` = 价差套利）。tick 期间会被临时取出，所以“是不是对冲模式”另记在 `hedge_mode`
    hedge: Option<Box<hedge::HedgePlanner>>,
    hedge_mode: bool,
    /// 交易所（或模拟交易所）给的爆仓价：(lane, 交易所, 品种) → 价格（没有持仓 = None）
    liq: HashMap<(LaneId, Venue, u16), Option<f64>>,
    leverage_ready: HashMap<(Venue, u16), (u32, u64)>,
    lighter_external_positions: bool,
    hl_external_positions: bool,
}

#[derive(Clone, Debug)]
struct MakerRt {
    lane: LaneId,
    pair: u16,
    dir: Dir,
    layer: usize,
    qty: Qty,
    /// 挂单时（或上次改价时）Lighter 对冲侧的深度
    post_depth_usd: f64,
    requote_ts: VecDeque<i64>,
}

#[derive(Clone, Debug)]
struct Markout {
    due_ms: i64,
    pair: u16,
    dir: Dir,
    /// 成交时 Lighter 的中间价
    m0: f64,
}

fn venue_str(v: Venue) -> &'static str {
    v.as_str()
}
fn side_str(s: Side) -> &'static str {
    match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

impl Trader {
    pub fn new(p: TradeParams, lanes: Vec<LaneCfg>) -> Self {
        let mut rt = HashMap::new();
        let mut buckets: HashMap<u16, Bucket> = HashMap::new();
        for l in &lanes {
            rt.insert(l.id, LaneRt::default());
            // 桶按归属者建立，同一归属者下的 lane 共享一个桶（Lighter 按 L1 地址，Hyperliquid 按签名者）
            buckets.entry(l.bucket_lighter).or_insert_with(|| Bucket::for_tier(l.tier));
            buckets.entry(l.bucket_hl).or_insert_with(Bucket::hyperliquid_address);
        }
        Self {
            exec: Exec::new(p.exec.clone()),
            guard: Guard::new(p.guard.clone()),
            port: Portfolio::new(),
            risk: Risk::new(p.risk.clone()),
            p,
            lanes,
            rt,
            buckets,
            last_intent: HashMap::new(),
            events: Vec::new(),
            reject_notes: Vec::new(),
            stats: TradeStats::default(),
            flattening: false,
            stop_flatten: false,
            trading_enabled: true,
            mismatch_since: HashMap::new(),
            makers: HashMap::new(),
            a_sel: HashMap::new(),
            markouts: Vec::new(),
            hedge: None,
            hedge_mode: false,
            liq: HashMap::new(),
            leverage_ready: HashMap::new(),
            lighter_external_positions: false,
            hl_external_positions: false,
        }
    }

    /// 当前生效的交易参数
    pub fn params(&self) -> &TradeParams {
        &self.p
    }

    /// 热更新交易参数（调用方已用 `hotparams::preview` 校验过）：同步到执行、守护、风控各部件
    pub fn set_params(&mut self, p: TradeParams) {
        self.exec.params = p.exec.clone();
        self.guard.params = p.guard.clone();
        self.risk.limits = p.risk.clone();
        self.p = p;
    }

    /// 其它 Bot 的未平名义额（全局总名义额上限要把它算进去）。运行时每秒写一次
    pub fn set_external_notional(&mut self, usd: f64) {
        self.risk.set_external_notional(usd);
    }
    pub fn set_lighter_external_positions(&mut self, present: bool) {
        self.lighter_external_positions = present;
    }
    pub fn set_hl_external_positions(&mut self, present: bool) {
        self.hl_external_positions = present;
    }
    pub fn on_leverage(&mut self, venue: Venue, pair: u16, leverage: u32, round: u64, ok: bool, reason: &str) {
        if !self.hedge.as_ref().is_some_and(|h| h.accepts_leverage(round, pair)) { return; }
        if ok { self.leverage_ready.insert((venue, pair), (leverage, round)); }
        else {
            self.leverage_ready.remove(&(venue, pair));
            self.events.push(TradeEvent::Alert { level: "P1", msg: format!("{} 品种 {pair} 设置 {leverage}x 杠杆失败：{reason}", venue.as_str()) });
        }
    }
    /// 这个交易器自己当前未平 lot 的开仓名义额合计（美元）
    pub fn open_notional_usd(&self) -> f64 {
        // `+ 0.0`：空集合求和得到的是 -0.0（序列化成 JSON 的 `-0.0`，界面会显示成“$-0”），加上 0.0 把它规整成 +0.0
        self.port.lots().map(|l| l.notional_open_usd).sum::<f64>() + 0.0
    }

    /// 见 `Exec::set_intent_base`：每次启动必须在产生任何意图之前调用
    pub fn set_intent_base(&mut self, base: u64) {
        self.exec.set_intent_base(base);
    }
    /// 意图序号高水位（运行时持久化它，下次启动的起点必须比它大）
    pub fn intent_high_water(&self) -> u64 {
        self.exec.next_intent_id()
    }

    pub fn set_trading_enabled(&mut self, on: bool) {
        self.trading_enabled = on;
        if !on {
            self.risk.pause();
        }
    }
    pub fn trading_enabled(&self) -> bool {
        self.trading_enabled
    }
    pub fn lots_version(&self) -> u64 {
        self.port.version()
    }
    pub fn lots_json(&self) -> String {
        serde_json::to_string(&self.port.lots_snapshot()).unwrap_or_else(|_| "[]".into())
    }
    pub fn restore_lots_json(&mut self, json: &str) -> usize {
        match serde_json::from_str::<Vec<moi_portfolio::Lot>>(json) {
            Ok(l) => {
                let n = l.len();
                self.port.restore_lots(l);
                n
            }
            Err(_) => 0,
        }
    }

    /// 启动对账（C.7）：把交易所持仓当作真相写入账本，并与恢复出的 lot 比对。
    /// 不一致的 (lane, 品种) 会被冻结并给出说明；全部一致时返回空。
    pub fn reconcile_startup(&mut self, positions: &[PositionUpdate]) -> Vec<String> {
        for u in positions {
            self.port.set_position(u);
        }
        let mut issues = Vec::new();
        let mut keys: Vec<(LaneId, u16)> = positions.iter().map(|u| (u.lane, u.pair)).collect();
        keys.sort();
        keys.dedup();
        for (lane, pair) in keys {
            for v in [Venue::Hyperliquid, Venue::Lighter] {
                let have = self.port.pos(lane, v, pair).0;
                let want = self.port.expected_pos_from_lots(lane, v, pair);
                // 容忍一个最小步长以内的零头
                if (have - want).abs() > 1 {
                    issues.push(format!("lane {} 品种 {} {}：交易所持仓 {} ≠ lot 推算 {}", lane.0, pair, v.as_str(), Qty(have), Qty(want)));
                    if let Some(r) = self.rt.get_mut(&lane) {
                        r.frozen = true;
                    }
                    // 守护也必须冻结这个 (lane, 品种)：否则守护会把“来历不明的持仓”当成未对冲的敞口，替它在另一所补一张反向单——
                    // 比如用户手工开的仓位会被 Bot 擅自“对冲”。冻结之后守护不再碰它，交给人处理。（Top 只冻结了 lane，漏了这一步）
                    self.guard.force_freeze(lane, pair);
                }
            }
        }
        issues
    }

    /// 进程重启后恢复“今天已经实现了多少”（风控的单日亏损统计 + 界面上的“今日已实现”）。
    /// 调用方负责确认 `day_key` 就是今天；风控在同一天内不会把它清零。
    pub fn restore_day_pnl(&mut self, day_key: i64, realized_today_usd: f64) {
        self.risk.restore_day(day_key, realized_today_usd);
        self.port.realized_usd_today = self.risk.realized_today_usd;
    }

    /// 实盘模式：持仓只取交易所持仓流，不用成交回报估计（见 `Portfolio::estimate_from_fills`）
    pub fn set_live_truth_only(&mut self) {
        self.port.estimate_from_fills = false;
    }

    pub fn drain_events(&mut self) -> Vec<TradeEvent> {
        std::mem::take(&mut self.events)
    }
    /// 取走自上次以来的拒单摘要（每次拒单一条，按发生顺序）
    pub fn take_reject_notes(&mut self) -> Vec<RejectNote> {
        std::mem::take(&mut self.reject_notes)
    }
    pub fn lane(&self, id: LaneId) -> Option<&LaneCfg> {
        self.lanes.iter().find(|l| l.id == id)
    }
    pub fn lane_frozen(&self, id: LaneId) -> bool {
        self.rt.get(&id).map_or(false, |r| r.frozen)
    }
    pub fn bucket_level(&self, owner: u16) -> Option<f64> {
        self.buckets.get(&owner).map(|b| b.level())
    }

    // ---------------------------------------------------------------- 外部输入

    pub fn on_position(&mut self, u: &PositionUpdate) {
        self.port.set_position(u);
    }

    pub fn on_liq(&mut self, u: &LiqUpdate) {
        self.liq.insert((u.lane, u.venue, u.pair), u.liq_px);
    }

    pub fn on_margin(&mut self, lane: LaneId, venue: Venue, m: MarginView) {
        if let Some(r) = self.rt.get_mut(&lane) {
            match venue {
                Venue::Hyperliquid => r.margin_a = m,
                Venue::Lighter => r.margin_b = m,
            }
        }
    }

    /// 系统要“自动恢复交易”（不是人点的恢复）之前，交易核心这边必须满足的条件。返回不满足的原因，`None` = 都满足。
    /// 只看交易核心自己知道的事：交易通道已解锁、没有 kill、不在平仓停机流程里、没有冻结的 lane、守护没有在处理或冻结敞口。
    /// 网关连接是否正常由运行时另外判断。
    pub fn auto_resume_blocker(&self) -> Option<&'static str> {
        if !self.trading_enabled {
            return Some("交易通道未解锁");
        }
        if self.risk.kill() != Kill::None {
            return Some("kill 未解除");
        }
        if self.flatten_now() {
            return Some("正在平仓停机");
        }
        if self.rt.values().any(|r| r.frozen) {
            return Some("有 lane 被冻结");
        }
        if self.guard.has_exposure() {
            return Some("守护正在处理敞口或有冻结的品种");
        }
        None
    }

    pub fn control(&mut self, c: Control, now_ms: i64, out: &mut Vec<Command>) {
        let _ = now_ms;
        let msg = match &c {
            Control::Pause => {
                self.risk.pause();
                "暂停".to_string()
            }
            Control::Resume if !self.trading_enabled => "恢复被拒：交易通道未解锁（密钥库未解锁或启动对账未通过）".to_string(),
            Control::Resume if self.flatten_now() => "恢复被拒：正在停止前平仓；请等平完后重试停止".to_string(),
            Control::Resume => match self.risk.resume() {
                Ok(()) => "恢复".to_string(),
                Err(e) => format!("恢复被拒：{e}"),
            },
            Control::Kill(n) => {
                let k = Kill::from_level(*n);
                // 人工等级精确设定：调高就调高，调低就调低（以前只升不降，页面和库里显示低了，运行中的 Bot 还停在高等级）。
                // 自动 kill（单日亏损、保证金）不受影响，生效等级取两者较高的
                self.risk.set_kill(k);
                self.flattening = self.risk.must_flatten();
                if k >= Kill::L4 {
                    for l in &self.lanes {
                        for v in [Venue::Hyperliquid, Venue::Lighter] {
                            out.push(Command::CancelAll { lane: l.id, venue: v, pair: None });
                        }
                    }
                    out.push(Command::Alert { level: AlertLevel::P0, msg: "kill L4：全撤并停机".into() });
                }
                format!("kill {k:?}")
            }
            Control::ClearKill => {
                self.risk.clear_kill();
                self.flattening = false;
                "解除 kill".to_string()
            }
            Control::Flatten => {
                self.risk.pause();
                self.stop_flatten = true;
                "停止：暂停开仓并平掉全部 lot".to_string()
            }
            Control::DisablePair(p) => {
                self.risk.disable_pair(*p);
                format!("停用品种 {p}")
            }
            Control::EnablePair(p) => {
                self.risk.enable_pair(*p);
                format!("启用品种 {p}")
            }
            Control::Unfreeze { lane, pair } => {
                self.guard.unfreeze(*lane, *pair);
                if let Some(r) = self.rt.get_mut(lane) {
                    r.frozen = false;
                }
                format!("解除冻结 lane {} 品种 {}", lane.0, pair)
            }
            Control::SetLaneEnabled { lane, enabled } => {
                if let Some(l) = self.lanes.iter_mut().find(|l| l.id == *lane) {
                    l.enabled = *enabled;
                }
                format!("lane {} enabled={}", lane.0, enabled)
            }
        };
        self.events.push(TradeEvent::Control(msg));
    }

    pub fn on_timer(&mut self, token: u64, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let mut cmds = Vec::new();
        let mut res = Vec::new();
        self.exec.on_timer(token, now_ms, &mut cmds, &mut res);
        self.route(cmds, now_ms, out);
        self.handle_exec(res, now_ms, eng, out);
    }

    pub fn on_order_event(&mut self, ev: &OrderEvent, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let mut cmds = Vec::new();
        let mut res = Vec::new();
        self.exec.on_order_event(ev, now_ms, &EngQuotes(eng), &mut cmds, &mut res);
        self.route(cmds, now_ms, out);
        self.handle_exec(res, now_ms, eng, out);
    }

    /// 命令出口：对冲/守护的订单占用 Guard 级令牌（可用到底；耗尽也照发，由网关兜底限速）。
    fn route(&mut self, cmds: Vec<Command>, now_ms: i64, out: &mut Vec<Command>) {
        for c in cmds {
            if let Command::Place(r) = &c {
                if r.class == Class::Guard {
                    let owner = self.owner_of(r.cid.lane, r.venue);
                    if let Some(b) = self.buckets.get_mut(&owner) {
                        let _ = b.try_take(Class::Guard, 1.0, now_ms);
                    }
                }
            }
            out.push(c);
        }
    }
    fn owner_of(&self, lane: u16, venue: Venue) -> u16 {
        let l = self.lanes.iter().find(|l| l.id.0 == lane);
        match (l, venue) {
            (Some(l), Venue::Hyperliquid) => l.bucket_hl,
            (Some(l), Venue::Lighter) => l.bucket_lighter,
            (None, _) => u16::MAX,
        }
    }

    fn handle_exec(&mut self, res: Vec<ExecOut>, now_ms: i64, eng: &Engine, _out: &mut Vec<Command>) {
        for r in res {
            match r {
                ExecOut::Fill { intent, lane, pair, venue, side, qty, px, fee_usd, guard, ts_ms } => {
                    self.port.apply_fill(lane, venue, pair, side, qty, ts_ms);
                    // E3：挂单成交后记下 Lighter 中间价，稍后用 markout 估计逆向选择成本
                    if let (Some(mk), Venue::Hyperliquid, false) = (self.makers.get(&intent), venue, guard) {
                        if let Some(m0) = eng.mid(pair as usize, Venue::Lighter) {
                            self.markouts.push(Markout { due_ms: now_ms + self.p.markout_ms, pair, dir: mk.dir, m0 });
                        }
                    }
                    self.hedge_on_fill(pair, qty.to_f64(), px.to_f64(), fee_usd);
                    self.events.push(TradeEvent::Fill { intent, lane: lane.0, pair, venue: venue_str(venue), side: side_str(side), qty: qty.to_f64(), px: px.to_f64(), fee_usd, guard });
                }
                ExecOut::Completed { intent } => {
                    self.stats.completed += 1;
                    self.makers.remove(&intent);
                    self.apply_settlement(intent, now_ms, eng);
                }
                ExecOut::Aborted { intent, reason } => {
                    self.stats.aborted += 1;
                    self.makers.remove(&intent);
                    if let Some(it) = self.exec.intent(intent) {
                        let (lane, pair) = (it.spec.lane, it.spec.pair);
                        if let IntentKind::Close { lot, .. } = it.spec.kind {
                            if let Some(l) = self.port.lot_mut(lot) {
                                l.closing = false;
                            }
                        }
                        self.last_intent.insert((lane, pair), now_ms);
                    }
                    self.exec.settle(intent);
                    self.events.push(TradeEvent::IntentAborted { intent, reason });
                }
                ExecOut::Handover { intent, reason, .. } => {
                    self.stats.handovers += 1;
                    self.makers.remove(&intent);
                    self.events.push(TradeEvent::Handover { intent, reason });
                }
                ExecOut::Rejected { intent, venue, reason } => {
                    self.stats.rejects += 1;
                    if self.reject_notes.len() >= REJECT_NOTES_CAP {
                        self.reject_notes.remove(0);
                    }
                    self.reject_notes.push(RejectNote { transient: is_transient_reject(&reason), reason: reason.clone() });
                    // post-only 被拒（会立即成交）是挂单的正常结果，不算 lane 的故障
                    let benign = reason.contains("Post only");
                    if let (false, Some(it)) = (benign, self.exec.intent(intent)) {
                        let lane = it.spec.lane;
                        if let Some(r) = self.rt.get_mut(&lane) {
                            r.recent_fail = (r.recent_fail + 0.25).min(1.0);
                        }
                    }
                    if !benign {
                        self.events.push(TradeEvent::Alert { level: "P1", msg: format!("{} 拒单：{reason}", venue_str(venue)) });
                    }
                }
            }
        }
    }

    /// 意图结算：建 lot（开仓）或结算 lot（平仓）；全部回滚时把回滚盈亏记入当日。
    fn apply_settlement(&mut self, intent: u64, now_ms: i64, eng: &Engine) {
        let Some(s) = self.exec.settle(intent) else { return };
        let (lane, pair, dir) = (s.spec.lane, s.spec.pair, s.spec.dir);
        self.last_intent.insert((lane, pair), now_ms);
        // 回滚的已实现盈亏与手续费：即使没有形成 lot 也要计入当日
        let extra = s.rollback_pnl_usd;
        if extra != 0.0 {
            self.port.realized_usd_today += extra;
            self.port.realized_usd_total += extra;
            self.risk.realized_today_usd += extra;
            self.hedge_on_closed(pair, extra, 0.0, 0.0);
        }
        let (Some(px_a), Some(px_b)) = (s.px_a, s.px_b) else {
            if let IntentKind::Close { lot, .. } = &s.spec.kind {
                if let Some(l) = self.port.lot_mut(*lot) {
                    l.closing = false;
                }
            }
            return;
        };
        if s.matched_qty.0 <= 0 {
            if let IntentKind::Close { lot, .. } = &s.spec.kind {
                if let Some(l) = self.port.lot_mut(*lot) {
                    l.closing = false;
                }
            }
            return;
        }
        match &s.spec.kind {
            IntentKind::Open { layer, expected_margin_bp, mu_bp } => {
                let id = self.port.open_lot(OpenFill { lane, pair, dir, layer: *layer, qty: s.matched_qty, px_a, px_b, fees_usd: s.fees_usd, ts: now_ms, expected_margin_bp: *expected_margin_bp, mu_bp: *mu_bp });
                self.stats.lots_opened += 1;
                let l = self.port.lot(id).unwrap();
                self.events.push(TradeEvent::LotOpened { lot: id, lane: lane.0, pair, dir: dir.as_str(), qty: l.qty.to_f64(), entry_edge_bp: l.entry_edge_bp, expected_margin_bp: *expected_margin_bp, px_a, px_b });
            }
            IntentKind::Close { lot, reason } => {
                // 平仓后剩下的零头（不足一个步长，或名义额不超过 dust_usd，如 E3 挂单被部分对冲、两腿成交量差一个步长）
                // 交易所不会接这么小的单，永远无法再平：视为已平完，避免留下“幽灵 lot”再被对账兜底平账并告警。口径与守护的“零头”一致
                let lot_qty = self.port.lot(*lot).map_or(0, |l| l.qty.0);
                let left = lot_qty - s.matched_qty.0;
                let q = if left > 0 && self.is_dust(eng, pair, left) { Qty(lot_qty) } else { s.matched_qty };
                let notional = self.port.lot(*lot).map_or(0.0, |l| l.notional_open_usd);
                let closed = self.port.close_fill(*lot, q, px_a, px_b, s.fees_usd, now_ms, reason);
                if reason == "hedge-reduce" && lot_qty > 0 {
                    self.hedge_on_reduce_fill(pair, Qty(q.0.min(lot_qty)), now_ms);
                }
                if let Some(l) = self.port.lot_mut(*lot) {
                    l.closing = false; // 部分平仓后可再次尝试
                }
                if let Some(c) = closed {
                    self.stats.lots_closed += 1;
                    self.hedge_on_closed(pair, c.net_usd, c.funding_bp, notional);
                    let ev = self.risk.on_closed(&c, eng.sigma_x(pair as usize));
                    self.push_risk_events(ev);
                    if c.reason.starts_with("stop") {
                        self.port.set_cooldown(pair, c.dir, now_ms + self.p.risk.stop_cooldown_ms);
                    }
                    self.events.push(TradeEvent::LotClosed { closed: c });
                }
            }
        }
    }

    fn push_risk_events(&mut self, evs: Vec<RiskEvent>) {
        for e in evs {
            match e {
                RiskEvent::Alert(l, m) => self.events.push(TradeEvent::Alert { level: level_str(l), msg: m }),
                RiskEvent::KillRaised(k, m) => {
                    if k >= Kill::L3 {
                        self.flattening = true;
                    }
                    self.events.push(TradeEvent::Risk(format!("kill {k:?}：{m}")));
                }
                RiskEvent::PairDisabled(p, m) => self.events.push(TradeEvent::Risk(format!("品种 {p} 停用：{m}"))),
            }
        }
    }

    // ---------------------------------------------------------------- 周期驱动

    pub fn on_tick(&mut self, now_ms: i64, day_key: i64, eng: &Engine, out: &mut Vec<Command>) {
        // 1) 资金费累计与风控周期检查
        self.port.accrue_funding(now_ms, |p| eng.funding_bp_h(p as usize));
        let margins: Vec<(LaneId, MarginView, MarginView)> = self.lanes.iter().map(|l| {
            let r = &self.rt[&l.id];
            (l.id, r.margin_a.clone(), r.margin_b.clone())
        }).collect();
        let equity: f64 = margins.iter().map(|(_, a, b)| a.equity_usd + b.equity_usd).sum();
        let unreal = self.unrealized_usd(eng);
        let ev = self.risk.tick(day_key, equity, unreal, &margins);
        self.push_risk_events(ev);

        // 2) 守护（独立于策略暂停：暂停时守护照常运行）
        self.run_guard(now_ms, eng, out);

        if self.risk.must_halt() {
            return;
        }
        // 2b) 没有敞口、订单也都终结的交接意图：自动结算（否则 lot 会一直挂着）
        self.settle_quiescent(now_ms, eng);
        self.reconcile_lots(now_ms, eng);
        self.check_consistency(now_ms, eng);
        // 2c) 跨所对冲：开平仓由轮次状态机决定，价差套利的逻辑不跑
        if self.hedge_mode {
            if self.flatten_now() || self.risk.must_flatten() {
                self.hedge_flatten(now_ms, eng, out);
            } else {
                self.hedge_tick(now_ms, eng, out);
            }
            self.exec.gc(2000);
            return;
        }
        // 2d) E3 挂单管理与成交后 markout
        self.manage_makers(now_ms, eng, out);
        self.process_markouts(now_ms, eng);
        // 3) 平仓（优先于开仓）
        self.decide_closes(now_ms, eng, out);
        // 4) 开仓
        if self.risk.allows_open() && !self.flatten_now() {
            self.decide_opens(now_ms, eng, out);
        }
        self.exec.gc(2000);
    }

    fn run_guard(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let acts = {
            let view = GView { eng, port: &self.port, exec: &self.exec, lanes: &self.lanes, p: &self.p, now_ms };
            self.guard.tick(now_ms, &view)
        };
        for a in acts {
            match a {
                GuardAction::Order { lane, pair, venue, side, qty, slip_bp, reduce_only, plan, attempt } => {
                    let q = EngQuotes(eng);
                    let buy = side == Side::Buy;
                    let base = q.vwap(pair, venue, buy, qty).or_else(|| q.best(pair, venue).map(|(b, a)| if buy { a } else { b }));
                    let Some(base) = base else { continue };
                    let lim = if buy { base * (1.0 + slip_bp / 1e4) } else { base * (1.0 - slip_bp / 1e4) };
                    let limit_px = q.rule(pair, venue).round(lim, side);
                    let intent = self.exec.guard_intent(lane, pair).unwrap_or(0);
                    let mut cmds = Vec::new();
                    self.exec.place_guard(GuardOrder { lane, pair, venue, side, qty, limit_px, reduce_only, attempt, intent }, now_ms, &mut cmds);
                    self.stats.guard_orders += 1;
                    self.events.push(TradeEvent::GuardOrder { lane: lane.0, pair, venue: venue_str(venue), side: side_str(side), qty: qty.to_f64(), plan: if plan == Plan::Complete { "complete" } else { "rollback" }, attempt, slip_bp });
                    self.route(cmds, now_ms, out);
                }
                GuardAction::Freeze { lane, pair, reason, .. } => {
                    self.stats.freezes += 1;
                    if let Some(r) = self.rt.get_mut(&lane) {
                        r.frozen = true;
                    }
                    self.events.push(TradeEvent::GuardFreeze { lane: lane.0, pair, reason: reason.clone() });
                    out.push(Command::Alert { level: AlertLevel::P0, msg: format!("UNHEDGED：lane {} 品种 {} 冻结：{reason}", lane.0, pair) });
                }
                GuardAction::Resolved { lane, pair } => {
                    // 敞口已消除。结算交给 settle_quiescent：要等守护订单的结果（可能经对账才到）都落地后再结算，
                    // 否则会按不完整的成交建账
                    self.events.push(TradeEvent::GuardResolved { lane: lane.0, pair });
                }
            }
        }
    }

    /// 与守护同口径的“灰尘”判断：小于一个最小步长，或名义额不超过 `dust_usd`
    fn is_dust(&self, eng: &Engine, pair: u16, qty: i64) -> bool {
        let q = qty.abs();
        if q < eng.qty_step(pair as usize).0.max(1) {
            return true;
        }
        let mid = eng.mid(pair as usize, Venue::Hyperliquid).or_else(|| eng.mid(pair as usize, Venue::Lighter)).unwrap_or(0.0);
        q as f64 / moi_core::SCALE as f64 * mid <= self.p.guard.dust_usd
    }

    /// 交接给守护的意图，如果没有出现（或已消除）敞口，守护不会发 `Resolved`，这里负责结算：
    /// 订单全部终结且无敞口即结算；订单仍未终结（回报一直没到）则等满 60 秒后按已知成交结算。
    fn settle_quiescent(&mut self, now_ms: i64, eng: &Engine) {
        let mut seen = std::collections::HashSet::new();
        for (lane, pair, created) in self.exec.handover_keys() {
            if !seen.insert((lane, pair)) {
                continue;
            }
            if self.guard.exposed(lane, pair) || self.exec.guard_inflight(lane, pair) {
                continue;
            }
            if !self.is_dust(eng, pair, self.port.net(lane, pair).0) {
                continue; // 还有敞口：交给守护，等它 Resolved
            }
            let pending = self.exec.has_pending_orders(lane, pair, now_ms);
            let oldest_ok = now_ms - created >= 60_000;
            if pending && !oldest_ok {
                continue;
            }
            for id in self.exec.handover_intents(lane, pair) {
                self.apply_settlement(id, now_ms, eng);
            }
        }
    }

    /// 持续的持仓一致性检查：在没有任何在途意图/订单/守护动作的“安静期”，两所的持仓必须与未平 lot 推算的一致。
    /// 不一致持续超过 `mismatch_freeze_ms` 就冻结该 (lane, 品种) 并发 P0——宁可停下来，也不在账与仓对不上时继续自动交易。
    fn check_consistency(&mut self, now_ms: i64, eng: &Engine) {
        let handovers = self.exec.handover_keys();
        for (lane, pair) in self.port.tracked() {
            let quiet = !self.exec.busy(lane, pair)
                && !self.exec.has_pending_orders(lane, pair, now_ms)
                && !self.guard.exposed(lane, pair)
                && handovers.iter().all(|(l, p, _)| !(*l == lane && *p == pair))
                && self.port.has_truth(lane, Venue::Hyperliquid, pair)
                && self.port.has_truth(lane, Venue::Lighter, pair);
            let mut bad = None;
            if quiet {
                for v in [Venue::Hyperliquid, Venue::Lighter] {
                    let have = self.port.pos(lane, v, pair).0;
                    let want = self.port.expected_pos_from_lots(lane, v, pair);
                    if !self.is_dust(eng, pair, have - want) {
                        bad = Some(format!("{}：交易所持仓 {} ≠ lot 推算 {}", v.as_str(), Qty(have), Qty(want)));
                        break;
                    }
                }
            }
            match bad {
                None => {
                    self.mismatch_since.remove(&(lane, pair));
                }
                Some(msg) => {
                    let since = *self.mismatch_since.entry((lane, pair)).or_insert(now_ms);
                    if now_ms - since >= self.p.mismatch_freeze_ms {
                        self.mismatch_since.remove(&(lane, pair));
                        self.guard.force_freeze(lane, pair);
                        if let Some(r) = self.rt.get_mut(&lane) {
                            r.frozen = true;
                        }
                        self.stats.freezes += 1;
                        self.events.push(TradeEvent::GuardFreeze { lane: lane.0, pair, reason: format!("持仓与 lot 持续不一致：{msg}") });
                        self.events.push(TradeEvent::Alert { level: "P0", msg: format!("lane {} 品种 {} 持仓与 lot 不一致（{msg}），已冻结，需要人工核对", lane.0, pair) });
                    }
                }
            }
        }
    }

    /// 兜底对账：两所持仓都已收到快照且都为零，但还有“幽灵 lot”（没有任何在途意图/订单）——
    /// 说明平仓其实已完成而账没记上。按当前中间价平账，记为 `reconcile-flat` 并告警，盈亏只是估计。
    fn reconcile_lots(&mut self, now_ms: i64, eng: &Engine) {
        let ghosts: Vec<(u64, LaneId, u16)> = self
            .port
            .lots()
            .filter(|l| !l.closing && now_ms - l.open_ts > 30_000)
            .filter(|l| {
                self.port.has_truth(l.lane, Venue::Hyperliquid, l.pair)
                    && self.port.has_truth(l.lane, Venue::Lighter, l.pair)
                    && self.is_dust(eng, l.pair, self.port.pos(l.lane, Venue::Hyperliquid, l.pair).0)
                    && self.is_dust(eng, l.pair, self.port.pos(l.lane, Venue::Lighter, l.pair).0)
                    && !self.exec.busy(l.lane, l.pair)
                    && !self.exec.has_pending_orders(l.lane, l.pair, now_ms)
                    && self.exec.handover_keys().iter().all(|(la, p, _)| !(*la == l.lane && *p == l.pair))
            })
            .map(|l| (l.id, l.lane, l.pair))
            .collect();
        for (id, lane, pair) in ghosts {
            let (Some(ma), Some(mb)) = (eng.mid(pair as usize, Venue::Hyperliquid), eng.mid(pair as usize, Venue::Lighter)) else { continue };
            let qty = self.port.lot(id).map(|l| l.qty).unwrap_or(Qty::ZERO);
            let notional = self.port.lot(id).map_or(0.0, |l| l.notional_open_usd);
            if let Some(c) = self.port.close_fill(id, qty, ma, mb, 0.0, now_ms, "reconcile-flat") {
                self.stats.lots_closed += 1;
                self.hedge_on_closed(pair, c.net_usd, c.funding_bp, notional);
                let ev = self.risk.on_closed(&c, eng.sigma_x(pair as usize));
                self.push_risk_events(ev);
                self.events.push(TradeEvent::Alert { level: "P1", msg: format!("lot {id}（lane {} 品种 {pair}）与交易所持仓不一致：两边持仓均已为零，已按中间价平账（盈亏为估计值）", lane.0) });
                self.events.push(TradeEvent::LotClosed { closed: c });
            }
        }
    }

    fn unrealized_usd(&self, eng: &Engine) -> f64 {
        self.port.lots().map(|l| marked_lot_usd(l, eng.close_cost_bp(l.pair as usize, l.dir, l.qty))).sum()
    }

    // ---------------------------------------------------------------- 平仓

    fn decide_closes(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let ids: Vec<u64> = self.port.lots().filter(|l| !l.closing).map(|l| l.id).collect();
        let mut stop_dirs: Vec<(u16, Dir)> = Vec::new();
        let mut closes: Vec<(u64, &'static str)> = Vec::new();
        for id in ids {
            let l = self.port.lot(id).unwrap().clone();
            let reason = if self.flatten_now() || self.risk.must_flatten() {
                Some("kill-flatten")
            } else {
                decide::decide_close(&self.p, &self.risk.limits, &l, eng, now_ms, eng.session_info_of(l.pair as usize, now_ms))
            };
            if let Some(r) = reason {
                if r == "stop" {
                    stop_dirs.push((l.pair, l.dir));
                }
                closes.push((id, r));
            }
        }
        // 基差止损：平掉该方向全部 lot（2.4）
        for (pair, dir) in stop_dirs {
            for l in self.port.lots_of(pair, dir).filter(|l| !l.closing).map(|l| l.id).collect::<Vec<_>>() {
                if !closes.iter().any(|(i, _)| *i == l) {
                    closes.push((l, "stop"));
                }
            }
        }
        for (id, reason) in closes {
            self.start_close(id, reason, now_ms, eng, out);
        }
    }

    fn start_close(&mut self, lot_id: u64, reason: &'static str, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        // 止损/强平要把单子打出去：容忍度放宽；正常止盈只允许比当前成本略差
        let tol = if matches!(reason, "stop" | "kill-flatten" | "time-stop") { self.p.close_tol_urgent_bp } else { self.p.close_tol_bp };
        self.start_close_qty(lot_id, reason, None, tol, now_ms, eng, out);
    }

    /// 平掉一个 lot 的 `qty`（None = 全部），第一腿限价允许比当前平仓成本差 `tol_bp`。发出去了返回 true
    #[allow(clippy::too_many_arguments)]
    fn start_close_qty(&mut self, lot_id: u64, reason: &'static str, qty: Option<Qty>, tol_bp: f64, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) -> bool {
        let Some(l) = self.port.lot(lot_id).cloned() else { return false };
        if self.exec.busy(l.lane, l.pair) || self.guard.exposed(l.lane, l.pair) {
            return false;
        }
        if now_ms - self.last_intent.get(&(l.lane, l.pair)).copied().unwrap_or(0) < self.p.min_intent_gap_ms {
            return false;
        }
        let Some(lane) = self.lane(l.lane).cloned() else { return false };
        let first = decide::pick_first(&lane, eng, l.pair);
        let second = other(first);
        let step = eng.qty_step(l.pair as usize);
        let want = qty.map_or(l.qty.0, |q| q.0.min(l.qty.0));
        let qty = Qty((want / step.0.max(1)) * step.0.max(1));
        if qty.0 <= 0 {
            return false;
        }
        let Some(eps) = eng.close_cost_bp(l.pair as usize, l.dir, qty) else { return false };
        let (sf, ss) = {
            let (a, b) = l.dir.close_sides();
            if first == Venue::Hyperliquid { (a, b) } else { (b, a) }
        };
        let Some(other_vwap) = eng.vwap(l.pair as usize, second, ss == Side::Buy, qty) else { return false };
        let lim = first_leg_close_limit(l.dir, first, other_vwap, eps + tol_bp);
        let first_limit = EngQuotes(eng).rule(l.pair, first).round(lim, sf);
        let spec = IntentSpec { lane: l.lane, pair: l.pair, dir: l.dir, kind: IntentKind::Close { lot: lot_id, reason: reason.to_string() }, qty, first, first_limit, mode: ExecMode::Taker };
        if self.start_intent(spec, now_ms, None, None, out) {
            if let Some(m) = self.port.lot_mut(lot_id) {
                m.closing = true;
            }
            return true;
        }
        false
    }

    // ---------------------------------------------------------------- 开仓

    /// 正在平掉全部 lot：kill L3 以上，或停止 Bot 时的平仓
    fn flatten_now(&self) -> bool {
        self.flattening || self.stop_flatten
    }

    fn lane_stats(&self, now_ms: i64, pair: u16) -> HashMap<LaneId, LaneStats> {
        let mut m = HashMap::new();
        for l in &self.lanes {
            let r = &self.rt[&l.id];
            let util = r.margin_a.utilization().max(r.margin_b.utilization());
            let ba = self.buckets.get(&l.bucket_hl).map_or(0.0, |b| b.fill_ratio());
            let bb = self.buckets.get(&l.bucket_lighter).map_or(0.0, |b| b.fill_ratio());
            let _ = now_ms;
            m.insert(
                l.id,
                LaneStats {
                    frozen: r.frozen || self.guard.exposed(l.id, pair),
                    margin_headroom: (1.0 - util).clamp(0.0, 1.0),
                    token_ratio: ba.min(bb),
                    concentration: (self.port.notional_usd(Some(l.id), Some(pair)) / self.p.risk.max_pair_notional_usd.max(1.0)).clamp(0.0, 1.0),
                    recent_fail: r.recent_fail,
                    margin_ok: r.margin_a.equity_usd > 0.0 && r.margin_b.equity_usd > 0.0 && util < self.p.risk.margin_no_open,
                },
            );
        }
        m
    }

    fn decide_opens(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        for pair in 0..eng.pair_count() as u16 {
            if !eng.pair_enabled(pair as usize) || self.risk.pair_disabled(pair) {
                continue;
            }
            // 时段是每一对自己的：美股对在周末不能开，同一个 bot 里的全天候对照常可以开
            let info = eng.session_info_of(pair as usize, now_ms);
            if !info.opens_allowed() {
                continue;
            }
            let size_mult = info.state.size_mult();
            if size_mult <= 0.0 {
                continue;
            }
            if !eng.pair_gates(pair as usize, now_ms).iter().all(|c| c.ok) {
                continue;
            }
            let stats = self.lane_stats(now_ms, pair);
            let ranked = rank_lanes(&self.lanes, &stats, Algo::E1);
            let mut cand: Vec<(Dir, decide::OpenChoice)> = Vec::new();
            for dir in Dir::ALL {
                let layer = self.port.layer_count(pair, dir);
                if layer >= self.p.layers_max(eng) || self.port.in_cooldown(pair, dir, now_ms) {
                    continue;
                }
                for (lane_id, _score) in &ranked {
                    let lane = self.lane(*lane_id).unwrap().clone();
                    if self.exec.busy(lane.id, pair)
                        || now_ms - self.last_intent.get(&(lane.id, pair)).copied().unwrap_or(0) < self.p.min_intent_gap_ms
                    {
                        continue;
                    }
                    let rt = &self.rt[lane_id];
                    let ctx_base = |add: f64| OpenCtx {
                        lane: lane.id,
                        pair,
                        dir,
                        add_notional_usd: add,
                        pair_notional_usd: self.port.notional_usd(Some(lane.id), Some(pair)),
                        total_notional_usd: self.port.notional_usd(None, None),
                        net_delta_after_usd: self.global_net_delta_usd(eng),
                        lane_notional_after_usd: self.port.notional_usd(Some(lane.id), None) + add,
                        margin_a: rt.margin_a.clone(),
                        margin_b: rt.margin_b.clone(),
                    };
                    let risk = &self.risk;
                    let edge_mult = risk.threshold_mult(pair);
                    let found = if lane.algo == Algo::E3 {
                        decide::best_open_e3(&self.p, eng, pair, dir, layer, size_mult, edge_mult, self.a_sel_of(pair, eng), now_ms, |add| risk.can_open(&ctx_base(add)))
                    } else {
                        decide::best_open(&self.p, eng, pair, dir, layer, size_mult, edge_mult, now_ms, |add| risk.can_open(&ctx_base(add)))
                    };
                    if let Some(choice) = found {
                        cand.push((dir, choice.with_lane(lane.id)));
                        break; // 该方向已选出最高分 lane
                    }
                }
            }
            // 两个方向都满足时，取分数高者（同一品种一次只发一个意图）
            cand.sort_by(|a, b| b.1.score.partial_cmp(&a.1.score).unwrap_or(std::cmp::Ordering::Equal));
            if let Some((dir, ch)) = cand.into_iter().next() {
                self.open_from_choice(pair, dir, ch, now_ms, eng, out);
            }
        }
    }

    fn open_from_choice(&mut self, pair: u16, dir: Dir, ch: decide::OpenChoice, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        if let Some(mpx) = ch.maker_px {
            self.open_maker(pair, dir, ch, mpx, now_ms, eng, out);
            return;
        }
        let lane_id = ch.lane.unwrap();
        let Some(lane) = self.lane(lane_id).cloned() else { return };
        let first = decide::pick_first(&lane, eng, pair);
        let second = other(first);
        let (sa, sb) = dir.open_sides();
        let (sf, ss) = if first == Venue::Hyperliquid { (sa, sb) } else { (sb, sa) };
        let Some(other_vwap) = eng.vwap(pair as usize, second, ss == Side::Buy, ch.qty) else { return };
        let mu = eng.mu(pair as usize);
        let lim = first_leg_limit(dir, first, other_vwap, mu, ch.threshold_bp, self.p.first_leg_tol_bp);
        let first_limit = EngQuotes(eng).rule(pair, first).round(lim, sf);
        let spec = IntentSpec { lane: lane_id, pair, dir, kind: IntentKind::Open { layer: ch.layer, expected_margin_bp: ch.margin_bp, mu_bp: mu }, qty: ch.qty, first, first_limit, mode: ExecMode::Taker };
        self.start_intent(spec, now_ms, Some(ch.margin_bp), Some(ch.threshold_bp), out);
    }

    /// 开始一个意图：先检查第一腿的令牌（失败则不发），再交给 Exec。
    fn start_intent(&mut self, spec: IntentSpec, now_ms: i64, margin: Option<f64>, thr: Option<f64>, out: &mut Vec<Command>) -> bool {
        let class = if spec.is_close() { Class::Close } else { Class::Open };
        let owner = self.owner_of(spec.lane.0, spec.first);
        let second = other(spec.first);
        let owner2 = self.owner_of(spec.lane.0, second);
        // 第二腿（对冲）要用 Guard 级令牌：开仓前确认它能发出去，否则宁可不开
        let ok2 = self.buckets.get_mut(&owner2).map_or(true, |b| b.can_take(Class::Guard, 1.0, now_ms));
        let ok1 = self.buckets.get_mut(&owner).map_or(true, |b| b.try_take(class, 1.0, now_ms));
        if !(ok1 && ok2) {
            if ok1 {
                if let Some(b) = self.buckets.get_mut(&owner) {
                    b.give_back(1.0);
                }
            }
            self.stats.token_denied += 1;
            return false;
        }
        let (lane, pair, dir, qty, first, first_limit) = (spec.lane, spec.pair, spec.dir, spec.qty, spec.first, spec.first_limit);
        let kind = match &spec.kind {
            IntentKind::Open { layer, .. } => format!("open#{layer}"),
            IntentKind::Close { reason, .. } => format!("close:{reason}"),
        };
        let mut cmds = Vec::new();
        let id = self.exec.start(spec, now_ms, &mut cmds);
        self.last_intent.insert((lane, pair), now_ms);
        self.stats.intents_started += 1;
        self.events.push(TradeEvent::IntentStarted { intent: id, lane: lane.0, pair, dir: dir.as_str(), kind, qty: qty.to_f64(), first: venue_str(first), first_limit: first_limit.to_f64(), margin_bp: margin, threshold_bp: thr });
        self.route(cmds, now_ms, out);
        true
    }

    /// 当前使用的逆向选择成本 A_sel（bp）：有成交后的 markout 估计就用它，否则用起步值
    fn a_sel_of(&self, pair: u16, eng: &Engine) -> f64 {
        self.a_sel.get(&pair).copied().unwrap_or(eng.params().a_sel_bp)
    }

    /// E3：在 Hyperliquid 挂 post-only 单，成交后立即在 Lighter 吃单对冲
    #[allow(clippy::too_many_arguments)]
    fn open_maker(&mut self, pair: u16, dir: Dir, ch: decide::OpenChoice, mpx: moi_core::Px, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let lane_id = ch.lane.unwrap();
        let (oa, ob) = (self.owner_of(lane_id.0, Venue::Hyperliquid), self.owner_of(lane_id.0, Venue::Lighter));
        // 对冲腿要用 Guard 级令牌：开仓前确认它能发出去，否则宁可不挂
        let ok_hedge = self.buckets.get_mut(&ob).map_or(true, |b| b.can_take(Class::Guard, 1.0, now_ms));
        let ok_place = self.buckets.get_mut(&oa).map_or(true, |b| b.try_take(Class::Open, 1.0, now_ms));
        if !(ok_place && ok_hedge) {
            if ok_place {
                if let Some(b) = self.buckets.get_mut(&oa) {
                    b.give_back(1.0);
                }
            }
            self.stats.token_denied += 1;
            return;
        }
        let mu = eng.mu(pair as usize);
        let spec = IntentSpec { lane: lane_id, pair, dir, kind: IntentKind::Open { layer: ch.layer, expected_margin_bp: ch.margin_bp, mu_bp: mu }, qty: ch.qty, first: Venue::Hyperliquid, first_limit: mpx, mode: ExecMode::Maker };
        let mut cmds = Vec::new();
        let id = self.exec.start_maker(spec, eng.qty_step(pair as usize), now_ms, &mut cmds);
        self.makers.insert(id, MakerRt { lane: lane_id, pair, dir, layer: ch.layer, qty: ch.qty, post_depth_usd: ch.hedge_depth_usd, requote_ts: VecDeque::new() });
        self.last_intent.insert((lane_id, pair), now_ms);
        self.stats.intents_started += 1;
        self.stats.makers_posted += 1;
        self.events.push(TradeEvent::IntentStarted { intent: id, lane: lane_id.0, pair, dir: dir.as_str(), kind: format!("open#{}(maker)", ch.layer), qty: ch.qty.to_f64(), first: venue_str(Venue::Hyperliquid), first_limit: mpx.to_f64(), margin_bp: Some(ch.margin_bp), threshold_bp: Some(ch.threshold_bp) });
        self.route(cmds, now_ms, out);
    }

    /// 每个 tick 管理在簿上的挂单：风控/时段/检查不通过就撤；对冲价往不利方向走（毒性）或深度骤减立即撤；
    /// 目标价偏离挂价超过阈值且改价额度允许时改价；超时撤单；硬超时交给守护。
    fn manage_makers(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        if self.makers.is_empty() {
            return;
        }
        let ids: Vec<u64> = self.makers.keys().copied().collect();
        for id in ids {
            let Some(it) = self.exec.intent(id) else {
                self.makers.remove(&id);
                continue;
            };
            let (state, created, rest_px, rest_since, acked) = (it.state, it.created_ms, it.maker_px, it.rest_since, it.maker_acked);
            if !matches!(state, IntentState::Resting | IntentState::Canceling) {
                self.makers.remove(&id);
                continue;
            }
            if now_ms - created > self.p.e3_hard_timeout_ms {
                let mut res = Vec::new();
                self.exec.force_handover(id, "挂单意图硬超时，订单状态不明", &mut res);
                self.handle_exec(res, now_ms, eng, out);
                continue;
            }
            if state != IntentState::Resting {
                continue;
            }
            let mk = self.makers[&id].clone();
            let reason: Option<String> = if !self.risk.allows_open() || self.flatten_now() {
                Some("暂停/kill：不再开仓".into())
            } else if self.risk.pair_disabled(mk.pair) {
                Some("品种已停用".into())
            } else if !eng.session_info_of(mk.pair as usize, now_ms).opens_allowed() {
                Some("当前时段不允许开仓".into())
            } else if self.guard.exposed(mk.lane, mk.pair) || self.lane_frozen(mk.lane) {
                Some("守护介入或 lane 冻结".into())
            } else if !eng.pair_gates(mk.pair as usize, now_ms).iter().all(|c| c.ok) {
                Some("行情或估计器检查未通过".into())
            } else if now_ms - rest_since > self.p.e3_max_rest_ms {
                Some("挂单超时".into())
            } else {
                None
            };
            let mut cmds = Vec::new();
            if let Some(r) = reason {
                self.exec.cancel_maker(id, &r, now_ms, &mut cmds);
                self.after_cancel(id, &r, false, now_ms, cmds, out);
                continue;
            }
            let a_sel = self.a_sel_of(mk.pair, eng);
            match decide::maker_quote(&self.p, eng, mk.pair, mk.dir, mk.layer, mk.qty, self.risk.threshold_mult(mk.pair), a_sel, now_ms) {
                // 目标价穿过了 Hyperliquid 盘口：对手方正在打我们的挂单（或已经打完），成交与对冲在路上，不要撤
                Err(decide::MakerNo::Crosses) => {}
                Err(decide::MakerNo::Why(why)) => {
                    let r = format!("边际消失或不可挂：{why}");
                    self.exec.cancel_maker(id, &r, now_ms, &mut cmds);
                    self.after_cancel(id, &r, false, now_ms, cmds, out);
                }
                Ok(q) => {
                    let (rp, tp) = (rest_px.to_f64(), q.px.to_f64());
                    // 正数 = 现在要求的价格比挂价更差（挂价偏便宜，成交了就是被“捡漏”）
                    let adverse_bp = match mk.dir {
                        Dir::Plus => 1e4 * (tp / rp).ln(),
                        Dir::Minus => 1e4 * (rp / tp).ln(),
                    };
                    let depth_drop = mk.post_depth_usd > 0.0 && q.hedge_depth_usd < (1.0 - self.p.e3_depth_drop_frac) * mk.post_depth_usd;
                    if adverse_bp > self.p.e3_toxic_delta_bp || depth_drop {
                        let r = if depth_drop { "毒性：Lighter 对冲侧深度骤减".to_string() } else { format!("毒性：对冲价不利移动 {adverse_bp:.1}bp") };
                        self.exec.cancel_maker(id, &r, now_ms, &mut cmds);
                        self.after_cancel(id, &r, true, now_ms, cmds, out);
                    } else if acked && adverse_bp.abs() > self.p.e3_requote_eps_bp && q.px != rest_px {
                        // 改价：每分钟限次 + 占 Requote 级令牌（撤单 + 重新挂出共 2 次请求）
                        let oa = self.owner_of(mk.lane.0, Venue::Hyperliquid);
                        let m = self.makers.get_mut(&id).unwrap();
                        while m.requote_ts.front().map_or(false, |t| now_ms - *t > 60_000) {
                            m.requote_ts.pop_front();
                        }
                        let budget_ok = m.requote_ts.len() < self.p.e3_requote_per_min;
                        let token_ok = budget_ok && self.buckets.get_mut(&oa).map_or(true, |b| b.try_take(Class::Requote, 2.0, now_ms));
                        if token_ok {
                            let m = self.makers.get_mut(&id).unwrap();
                            m.requote_ts.push_back(now_ms);
                            m.post_depth_usd = q.hedge_depth_usd;
                            self.exec.requote_maker(id, q.px, now_ms, &mut cmds);
                            self.stats.maker_requotes += 1;
                            self.events.push(TradeEvent::Maker { intent: id, what: format!("改价 {adverse_bp:+.1}bp"), px: Some(tp) });
                            self.route(cmds, now_ms, out);
                        }
                    }
                }
            }
        }
    }

    fn after_cancel(&mut self, id: u64, reason: &str, toxic: bool, now_ms: i64, cmds: Vec<Command>, out: &mut Vec<Command>) {
        self.stats.maker_cancels += 1;
        if toxic {
            self.stats.toxic_cancels += 1;
        }
        self.events.push(TradeEvent::Maker { intent: id, what: format!("撤单：{reason}"), px: None });
        self.route(cmds, now_ms, out);
    }

    /// 成交后 markout：Lighter 中间价相对成交时的不利变动，更新该品种的 A_sel（EWMA，限制在 0–25bp）
    fn process_markouts(&mut self, now_ms: i64, eng: &Engine) {
        if self.markouts.is_empty() {
            return;
        }
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.markouts).into_iter().partition(|m| m.due_ms <= now_ms);
        self.markouts = rest;
        for m in due {
            let Some(m1) = eng.mid(m.pair as usize, Venue::Lighter) else { continue };
            let adverse = match m.dir {
                Dir::Plus => 1e4 * (m1 / m.m0).ln(),
                Dir::Minus => -1e4 * (m1 / m.m0).ln(),
            };
            let cur = self.a_sel_of(m.pair, eng);
            let next = ((1.0 - self.p.a_sel_alpha) * cur + self.p.a_sel_alpha * adverse).clamp(0.0, 25.0);
            self.a_sel.insert(m.pair, next);
            self.events.push(TradeEvent::Maker { intent: 0, what: format!("markout {adverse:+.2}bp → A_sel {next:.2}bp（品种 {}）", m.pair), px: None });
        }
    }

    fn global_net_delta_usd(&self, eng: &Engine) -> f64 {
        self.port
            .tracked()
            .into_iter()
            .map(|(lane, pair)| self.port.net(lane, pair).to_f64() * eng.mid(pair as usize, Venue::Hyperliquid).unwrap_or(0.0))
            .sum()
    }

    /// 给 UI / 分析用的快照
    pub fn snapshot(&self, eng: &Engine, now_ms: i64) -> TradeSnapshot {
        let lots = self
            .port
            .lots()
            .map(|l| {
                let eps = eng.close_cost_bp(l.pair as usize, l.dir, l.qty);
                let pnl_bp = eps.map(|e| l.entry_edge_bp - e + l.funding_bp - l.fees_usd / l.notional_open_usd.max(1e-9) * 1e4);
                LotView {
                    id: l.id, lane: l.lane.0, pair: l.pair, symbol: eng.symbol(l.pair as usize).to_string(), dir: l.dir.as_str(), layer: l.layer,
                    qty: l.qty.to_f64(), age_s: (now_ms - l.open_ts) / 1000, entry_edge_bp: l.entry_edge_bp, pnl_bp, funding_bp: l.funding_bp,
                    stop_bp: -self.p.risk.s_stop(eng.sigma_x(l.pair as usize)), closing: l.closing,
                }
            })
            .collect();
        let positions = self
            .port
            .tracked()
            .into_iter()
            .map(|(lane, pair)| PositionView {
                lane: lane.0, pair, symbol: eng.symbol(pair as usize).to_string(),
                hl: self.port.pos(lane, Venue::Hyperliquid, pair).to_f64(), lighter: self.port.pos(lane, Venue::Lighter, pair).to_f64(),
                net: self.port.net(lane, pair).to_f64(), frozen: self.guard.is_frozen(lane, pair),
            })
            .collect();
        let lanes = self
            .lanes
            .iter()
            .map(|l| {
                let r = &self.rt[&l.id];
                LaneView {
                    id: l.id.0, name: l.name.clone(), enabled: l.enabled, frozen: r.frozen, tier: format!("{:?}", l.tier).to_lowercase(),
                    margin_a: r.margin_a.clone(), margin_b: r.margin_b.clone(),
                    tokens_hl: self.buckets.get(&l.bucket_hl).map(|b| b.level()), tokens_lighter: self.buckets.get(&l.bucket_lighter).map(|b| b.level()),
                }
            })
            .collect();
        let makers = self
            .makers
            .iter()
            .filter_map(|(id, m)| {
                let it = self.exec.intent(*id)?;
                Some(MakerView {
                    intent: *id,
                    lane: m.lane.0,
                    symbol: eng.symbol(m.pair as usize).to_string(),
                    dir: m.dir.as_str(),
                    px: it.maker_px.to_f64(),
                    qty: m.qty.to_f64(),
                    filled: it.legs[Venue::Hyperliquid.code() as usize].open_qty,
                    age_s: (now_ms - it.rest_since) / 1000,
                    requotes: it.requotes,
                    canceling: it.state == IntentState::Canceling,
                })
            })
            .collect();
        let mut a_sel: Vec<(String, f64)> = self.a_sel.iter().map(|(p, v)| (eng.symbol(*p as usize).to_string(), *v)).collect();
        a_sel.sort_by(|a, b| a.0.cmp(&b.0));
        TradeSnapshot {
            hedge: self.hedge_view(eng, now_ms),
            makers,
            a_sel,
            paused: self.risk.paused(),
            kill: format!("{:?}", self.risk.kill()),
            disabled: self.risk.disabled_pairs(),
            realized_today_usd: self.port.realized_usd_today,
            realized_total_usd: self.port.realized_usd_total,
            unrealized_usd: self.unrealized_usd(eng),
            stats: self.stats.clone(),
            lots,
            positions,
            lanes,
            frozen: self.guard.frozen().into_iter().map(|(l, p)| (l.0, p)).collect(),
        }
    }
}

/// 部分平仓的成交仍暂存在 lot 里，直到整个 lot 结束才写 ClosedLot；风控估值要立刻算入已平的部分。
fn marked_lot_usd(l: &Lot, close_cost_bp: Option<f64>) -> f64 {
    let closed_gross = match l.dir {
        Dir::Plus => l.px_a_open * l.close_qty - l.close_a_cost + l.close_b_cost - l.px_b_open * l.close_qty,
        Dir::Minus => l.close_a_cost - l.px_a_open * l.close_qty + l.px_b_open * l.close_qty - l.close_b_cost,
    };
    let remaining_notional = l.notional_open_usd * l.qty.0 as f64 / l.qty_open.0.max(1) as f64;
    let remaining_gross = close_cost_bp.map_or(0.0, |eps| (l.entry_edge_bp - eps) / 1e4 * remaining_notional);
    let funding = l.funding_bp / 1e4 * l.notional_open_usd;
    closed_gross + remaining_gross + funding - l.fees_usd - l.close_fees_usd
}

fn level_str(l: AlertLevel) -> &'static str {
    match l {
        AlertLevel::P0 => "P0",
        AlertLevel::P1 => "P1",
        AlertLevel::P2 => "P2",
    }
}
fn other(v: Venue) -> Venue {
    if v == Venue::Hyperliquid { Venue::Lighter } else { Venue::Hyperliquid }
}

#[derive(Clone, Debug, Serialize)]
pub struct LotView {
    pub id: u64,
    pub lane: u16,
    pub pair: u16,
    pub symbol: String,
    pub dir: &'static str,
    pub layer: usize,
    pub qty: f64,
    pub age_s: i64,
    pub entry_edge_bp: f64,
    pub pnl_bp: Option<f64>,
    pub funding_bp: f64,
    pub stop_bp: f64,
    pub closing: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct PositionView {
    pub lane: u16,
    pub pair: u16,
    pub symbol: String,
    pub hl: f64,
    pub lighter: f64,
    pub net: f64,
    pub frozen: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct LaneView {
    pub id: u16,
    pub name: String,
    pub enabled: bool,
    pub frozen: bool,
    pub tier: String,
    pub margin_a: MarginView,
    pub margin_b: MarginView,
    pub tokens_hl: Option<f64>,
    pub tokens_lighter: Option<f64>,
}
#[derive(Clone, Debug, Serialize)]
pub struct MakerView {
    pub intent: u64,
    pub lane: u16,
    pub symbol: String,
    pub dir: &'static str,
    pub px: f64,
    pub qty: f64,
    pub filled: f64,
    pub age_s: i64,
    pub requotes: u32,
    pub canceling: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct TradeSnapshot {
    /// 跨所对冲的状态（价差套利 Bot 为 None）
    pub hedge: Option<HedgeView>,
    pub makers: Vec<MakerView>,
    /// 在线估计的逆向选择成本（bp）
    pub a_sel: Vec<(String, f64)>,
    pub paused: bool,
    pub kill: String,
    /// 被风控停用的品种（本地序号）：Bot 仍在运行，但这些品种不会再开仓
    pub disabled: Vec<u16>,
    pub realized_today_usd: f64,
    pub realized_total_usd: f64,
    pub unrealized_usd: f64,
    pub stats: TradeStats,
    pub lots: Vec<LotView>,
    pub positions: Vec<PositionView>,
    pub lanes: Vec<LaneView>,
    pub frozen: Vec<(u16, u16)>,
}


#[cfg(test)]
mod auto_resume_tests {
    use super::*;
    use moi_accounts::FirstLeg;
    use moi_strategy::LighterTier;

    #[test]
    fn marked_pnl_includes_a_partial_close_and_only_the_remaining_exposure() {
        let mut p = Portfolio::new();
        let id = p.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(2.0), px_a: 100.0, px_b: 100.0, fees_usd: 0.0, ts: 0, expected_margin_bp: 0.0, mu_bp: 0.0 });
        assert!(p.close_fill(id, Qty::from_f64(1.0), 101.0, 100.0, 0.0, 1, "hedge-reduce").is_none());
        assert!((marked_lot_usd(p.lot(id).unwrap(), Some(0.0)) + 1.0).abs() < 1e-9);
        assert!((marked_lot_usd(p.lot(id).unwrap(), None) + 1.0).abs() < 1e-9, "行情丢失时已平亏损也不能消失");
    }

    fn trader() -> Trader {
        let lane = LaneCfg {
            id: LaneId(0), name: "lane0".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
            hl_account: "0xA".into(), hl_signer: "0xAgent".into(), lighter_l1: "0xL1".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
        };
        Trader::new(TradeParams { layers: 1, ..Default::default() }, vec![lane])
    }

    /// 系统自动恢复交易的前提：交易通道已解锁、没有 kill、不在平仓停机里、没有冻结的 lane、守护没有在处理或冻结敞口。
    /// 每一条单独成立时都要拦得住，这样运行时才能放心地只问这一个问题。
    #[test]
    fn auto_resume_is_blocked_by_each_unsafe_state_on_its_own() {
        let mut out = Vec::new();
        let mut t = trader();
        assert_eq!(t.auto_resume_blocker(), None, "干净的状态：可以");

        t.set_trading_enabled(false);
        assert_eq!(t.auto_resume_blocker(), Some("交易通道未解锁"));
        t.set_trading_enabled(true);
        assert_eq!(t.auto_resume_blocker(), None);

        t.control(Control::Kill(1), 0, &mut out);
        assert_eq!(t.auto_resume_blocker(), Some("kill 未解除"));
        t.control(Control::ClearKill, 0, &mut out);
        assert_eq!(t.auto_resume_blocker(), None);

        t.rt.get_mut(&LaneId(0)).unwrap().frozen = true;
        assert_eq!(t.auto_resume_blocker(), Some("有 lane 被冻结"));
        t.rt.get_mut(&LaneId(0)).unwrap().frozen = false;
        assert_eq!(t.auto_resume_blocker(), None);

        t.guard.force_freeze(LaneId(0), 0);
        assert_eq!(t.auto_resume_blocker(), Some("守护正在处理敞口或有冻结的品种"));
        t.guard.unfreeze(LaneId(0), 0);
        assert_eq!(t.auto_resume_blocker(), None);

        t.control(Control::Flatten, 0, &mut out);
        assert_eq!(t.auto_resume_blocker(), Some("正在平仓停机"), "停止中的 Bot 不能被自动恢复");
        t.control(Control::Resume, 1, &mut out);
        assert!(t.risk.paused(), "停止前平仓尚未完成时，人工恢复也不能取消停机流程");
    }

    #[test]
    fn only_confirmed_exchange_restrictions_count_as_transient_rejects() {
        // 线上 2026-11-12 的原文
        assert!(is_transient_reject("Only post-only orders allowed immediately after network upgrade"));
        assert!(is_transient_reject("ONLY POST-ONLY ORDERS ALLOWED IMMEDIATELY AFTER NETWORK UPGRADE"), "不分大小写");
        // 我们自己的问题 / 要人处理的问题：不能自动恢复
        for r in ["Insufficient margin to place order", "Order has invalid price", "User or API Wallet does not exist", "mock: 交易所拒单", "Post only order would have immediately matched", ""] {
            assert!(!is_transient_reject(r), "{r}");
        }
    }
}
