//! moi-trader：把引擎的行情视图、决策、风控、执行与守护串成一个事件驱动的交易核心。
//! 纯逻辑：输入是行情引擎（只读引用）、订单回报、持仓/保证金更新、定时器与人工控制；输出是 `Command`。
//! 实盘网关、模拟交易所、回放都在它之外——同一份代码，三种环境。

mod adapters;
pub mod agent_signal_core;
mod decide;
pub mod directional_core;
pub mod edge;
mod execution_policy;
pub mod hotparams;
mod params;
pub mod spread_core;
#[cfg(test)]
mod incident_tests;

pub use agent_signal_core::{AgentSignalCfg, AgentSignalCore, AgentSignalParams, InjectedSignal};
pub use directional_core::{DirectionalCore, DirectionalExitParams, DirectionalParams, DirectionalSignalParams, DirectionalTarget};
pub use params::{BotSizing, SpreadExitParams, TradeParams};
pub use spread_core::{default_strategy_registry, SpreadArbCore};

use adapters::{EngQuotes, GView};
use edge::EdgeTracker;
use moi_accounts::{rank_lanes, Algo, Bucket, LaneCfg, LaneStats};
use moi_core::trade::{AlertLevel, Class, Command, Dir, LaneId, MarginView, OrderEvent, PositionUpdate, Side};
use moi_core::{Qty, Venue};
use moi_execution::exec::{first_leg_close_limit, first_leg_limit, GuardOrder, IntentKind, IntentSpec};
use moi_execution::{Exec, ExecMode, ExecOut, Guard, GuardAction, IntentState, Plan, Quotes};
use moi_portfolio::{ClosedLot, Lot, OpenFill, Portfolio};
use moi_risk::{DeltaNeutralCtx, Kill, OrderCheckCtx, Risk, RiskEvent};
use moi_strategy::Engine;
use serde::Serialize;
use std::collections::HashMap;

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
    /// 实盘执行诊断：以 intent/lane/leg/attempt 关联决策、发送与原始订单回报。
    Execution(serde_json::Value),
    IntentStarted { intent: u64, lane: u16, pair: u16, dir: &'static str, kind: String, qty: f64, first: &'static str, first_limit: f64, margin_bp: Option<f64>, threshold_bp: Option<f64>, limit_tolerance_bp: Option<f64> },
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
    pub toxic_cancels: u64,
}

/// 交易所报“暂时性限制”的拒单理由里的关键字（小写）：这类拒单不是我们的单有问题，而是交易所在一段时间内只收特定的单，
/// 过一会儿自己就好。**只收确认过的**：Hyperliquid 网络升级之后会有几分钟只允许 post-only，非 post-only（我们的 E1 吃单）全被拒，
/// 报错是 "Only post-only orders allowed immediately after network upgrade"。保证金不足、没权限、参数错这类不能列进来——自动恢复只会反复撞墙。
const TRANSIENT_REJECTS: &[&str] = &["after network upgrade"];

/// 这条拒单是否属于“低于交易所最小下单额/最小数量”的确定性拒单（放宽滑点重试必败）。
fn is_min_order_reject(reason: &str) -> bool {
    let r = reason.to_lowercase();
    r.contains("minimum value") || r.contains("min notional") || r.contains("minimum order")
}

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
    pub edge: EdgeTracker,
    last_intent: HashMap<(LaneId, u16), i64>,
    no_fill_retry: HashMap<(LaneId, u16, u8), execution_policy::NoFillRetry>,
    close_budget_notice: HashMap<(LaneId, u16), i64>,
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
    lighter_external_positions: bool,
    hl_external_positions: bool,
    /// 最近结算的开仓意图 → lot id，用于异步成交明细到达后精确校正手续费与入场均价
    recent_open_lots: std::collections::VecDeque<(u64, u64)>,
    /// 本轮敞口中已明确触发“最小下单额/最小数量”拒单的 (lane, pair, venue)，守护不再反复撞墙
    min_order_rejected: std::collections::HashSet<(LaneId, u16, Venue)>,
    /// 止损防插针确认：记录每个 lot 连续触及止损线的起始时间
    stop_breach_since: HashMap<u64, i64>,
    /// Maker 止盈挂单超时或 Post-Only 被拒后的短期回退冷却（lot_id -> 截止时间），期间改用 IOC 止盈
    maker_fallback_until: HashMap<u64, i64>,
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
            edge: EdgeTracker::new(),
            p,
            lanes,
            rt,
            buckets,
            last_intent: HashMap::new(),
            no_fill_retry: HashMap::new(),
            close_budget_notice: HashMap::new(),
            events: Vec::new(),
            reject_notes: Vec::new(),
            stats: TradeStats::default(),
            flattening: false,
            stop_flatten: false,
            trading_enabled: true,
            mismatch_since: HashMap::new(),
            lighter_external_positions: false,
            hl_external_positions: false,
            recent_open_lots: std::collections::VecDeque::new(),
            min_order_rejected: std::collections::HashSet::new(),
            stop_breach_since: HashMap::new(),
            maker_fallback_until: HashMap::new(),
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
    /// 这个交易器自己当前未平 lot 的开仓名义额合计（美元）
    pub fn open_notional_usd(&self) -> f64 {
        // `+ 0.0`：空集合求和得到的是 -0.0（序列化成 JSON 的 `-0.0`，界面会显示成“$-0”），加上 0.0 把它规整成 +0.0
        self.port.lots().map(|l| l.notional_open_usd).sum::<f64>() + 0.0
    }

    pub fn stop_flat(&self, eng: &Engine, now_ms: i64) -> bool {
        if self.port.lot_count() > 0 || !self.exec.handover_keys().is_empty() {
            return false;
        }
        for lane in &self.lanes {
            for pair in 0..eng.pair_count() as u16 {
                if self.exec.busy(lane.id, pair)
                    || self.exec.has_pending_orders(lane.id, pair, now_ms)
                    || (self.guard.exposed(lane.id, pair) && !self.guard.is_frozen(lane.id, pair))
                    || self.port.pos(lane.id, Venue::Hyperliquid, pair).0 != 0
                    || self.port.pos(lane.id, Venue::Lighter, pair).0 != 0
                {
                    return false;
                }
            }
        }
        true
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
    /// 带稳定 `market_pair_id` 的 lot 快照：重启时即使 Bot 匹配对列表重排也能精准还原到原标的。
    pub fn lots_json_with_ids(&self, pair_ids: &[i64]) -> String {
        let mut lots = self.port.lots_snapshot();
        for l in &mut lots {
            if let Some(pid) = pair_ids.get(l.pair as usize).copied() {
                l.market_pair_id = Some(pid);
            }
        }
        serde_json::to_string(&lots).unwrap_or_else(|_| "[]".into())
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
    /// 按稳定 `market_pair_id` 还原 lot 到当前 Bot 的局部下标；兼容没有 `market_pair_id` 的旧存档。
    /// 若某个未平 lot 对应的匹配对已从 Bot 移除或下标越界，返回告警列表并冻结对应 lane，绝不张冠李戴。
    pub fn restore_lots_json_with_ids(&mut self, json: &str, pair_ids: &[i64]) -> (usize, Vec<String>) {
        let parsed = match serde_json::from_str::<Vec<moi_portfolio::Lot>>(json) {
            Ok(l) => l,
            Err(e) => {
                if json.trim().is_empty() || json.trim() == "[]" {
                    return (0, vec![]);
                }
                for r in self.rt.values_mut() {
                    r.frozen = true;
                }
                return (0, vec![format!("历史实盘 lot JSON 解析失败，已冻结 lane：{e}")]);
            }
        };
        let mut ok_lots = Vec::with_capacity(parsed.len());
        let mut issues = Vec::new();
        for mut l in parsed {
            if let Some(pid) = l.market_pair_id {
                if let Some(idx) = pair_ids.iter().position(|x| *x == pid) {
                    l.pair = idx as u16;
                    ok_lots.push(l);
                } else {
                    if let Some(r) = self.rt.get_mut(&l.lane) {
                        r.frozen = true;
                    }
                    issues.push(format!("未平 lot #{} 对应的匹配对 market_pair_id={pid} 已不在当前 Bot 配置中，已冻结 lane {}", l.id, l.lane.0));
                }
            } else if let Some(&pid) = pair_ids.get(l.pair as usize) {
                // 兼容升级前的旧存档（只含局部 pair 下标），恢复时自动补上 market_pair_id
                l.market_pair_id = Some(pid);
                ok_lots.push(l);
            } else {
                if let Some(r) = self.rt.get_mut(&l.lane) {
                    r.frozen = true;
                }
                issues.push(format!("旧存档未平 lot #{} 的品种下标 {} 超出当前 Bot 匹配对范围（共 {} 个），已冻结 lane {}", l.id, l.pair, pair_ids.len(), l.lane.0));
            }
        }
        let n = ok_lots.len();
        if n > 0 {
            self.port.restore_lots(ok_lots);
        }
        (n, issues)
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
                self.edge.clear_pair(*p);
                format!("启用品种 {p}")
            }
            Control::Unfreeze { lane, pair } => {
                self.guard.unfreeze(*lane, *pair);
                self.min_order_rejected.retain(|(l, p, _)| !(*l == *lane && *p == *pair));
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
                    if let Some(key) = self.exec.intent(intent).and_then(|it| execution_policy::retry_key(&it.spec)) {
                        self.no_fill_retry.remove(&key);
                    }
                    self.events.push(TradeEvent::Fill { intent, lane: lane.0, pair, venue: venue_str(venue), side: side_str(side), qty: qty.to_f64(), px: px.to_f64(), fee_usd, guard });
                }
                ExecOut::FillAdjust { intent, venue, fee_delta_usd, cost_delta_usd } => {
                    let adjusted = self.recent_open_lots.iter().rev().find(|(iid, _)| *iid == intent).map(|(_, lid)| *lid)
                        .is_some_and(|lid| self.port.adjust_open_lot_fill(lid, venue, fee_delta_usd, cost_delta_usd));
                    if !adjusted && fee_delta_usd != 0.0 {
                        self.port.realized_usd_today -= fee_delta_usd;
                        self.port.realized_usd_total -= fee_delta_usd;
                        self.risk.realized_today_usd -= fee_delta_usd;
                    }
                }
                ExecOut::Completed { intent } => {
                    self.stats.completed += 1;
                    self.apply_settlement(intent, now_ms, eng);
                }
                ExecOut::Aborted { intent, reason } => {
                    self.stats.aborted += 1;
                    if let Some(it) = self.exec.intent(intent) {
                        let (lane, pair) = (it.spec.lane, it.spec.pair);
                        if reason == "第一腿未成交" {
                            if let Some(key) = execution_policy::retry_key(&it.spec) {
                                self.no_fill_retry.entry(key).or_default().record(now_ms, &it.spec);
                            }
                        }
                        if let IntentKind::Close { lot, .. } = it.spec.kind {
                            if it.spec.mode == ExecMode::Maker {
                                // Maker 止盈挂单超时或 Post-Only 穿盘被拒：短期切回 IOC，避免止盈一直空转
                                self.maker_fallback_until.insert(lot, now_ms + 15_000);
                            }
                            if let Some(l) = self.port.lot_mut(lot) {
                                l.closing = false;
                            }
                        }
                        self.last_intent.insert((lane, pair), now_ms);
                    }
                    // 即使是取消/未成交路径也统一结算，不能丢弃已收取的费用。
                    self.apply_settlement(intent, now_ms, eng);
                    self.events.push(TradeEvent::IntentAborted { intent, reason });
                }
                ExecOut::Handover { intent, reason, .. } => {
                    self.stats.handovers += 1;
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
                        let pair = it.spec.pair;
                        if is_min_order_reject(&reason) {
                            self.min_order_rejected.insert((lane, pair, venue));
                        }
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
        self.min_order_rejected.retain(|(l, p, _)| !(*l == lane && *p == pair));
        self.last_intent.insert((lane, pair), now_ms);
        // 回滚的已实现盈亏与手续费：即使没有形成 lot 也要计入当日
        let extra = s.rollback_pnl_usd - if s.matched_qty.0 == 0 { s.fees_usd } else { 0.0 };
        if extra != 0.0 {
            self.port.realized_usd_today += extra;
            self.port.realized_usd_total += extra;
            self.risk.realized_today_usd += extra;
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
                self.recent_open_lots.push_back((intent, id));
                while self.recent_open_lots.len() > 256 {
                    self.recent_open_lots.pop_front();
                }
                self.stats.lots_opened += 1;
                let l = self.port.lot(id).unwrap();
                self.events.push(TradeEvent::LotOpened { lot: id, lane: lane.0, pair, dir: dir.as_str(), qty: l.qty.to_f64(), entry_edge_bp: l.entry_edge_bp, expected_margin_bp: *expected_margin_bp, px_a, px_b });
            }
            IntentKind::Close { lot, reason } => {
                // 只结算实际成交量。dust 是守护的敞口容忍度，不代表交易所已平仓；
                // 小额尾仓仍保留在 lot 中，后续以 reduce-only 继续平，停止也不能虚报成功。
                let q = s.matched_qty;
                let closed = self.port.close_fill(*lot, q, px_a, px_b, s.fees_usd, now_ms, reason);
                if let Some(l) = self.port.lot_mut(*lot) {
                    l.closing = false; // 部分平仓后可再次尝试
                }
                if let Some(c) = closed {
                    self.stats.lots_closed += 1;
                    self.risk.on_realized_pnl(c.net_usd);
                    let (disable, ev) = self.edge.on_closed(&c, eng.sigma_x(pair as usize), &self.p.stop_edge, self.risk.pair_disabled(pair));
                    if disable {
                        self.risk.disable_pair(pair);
                    }
                    self.push_risk_events(ev);
                    if c.reason.starts_with("stop") {
                        self.port.set_cooldown(pair, c.dir, now_ms + self.p.stop_edge.stop_cooldown_ms);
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

        // 2) 真实成交记账独立于冻结/kill；先结算已平衡的意图，再决定是否还有敞口。
        self.settle_quiescent(now_ms, eng);
        self.check_consistency(now_ms, eng);
        // 守护独立于策略暂停，但仅能处理归属明确、没有未决订单的成交。
        self.run_guard(now_ms, eng, out);

        if self.risk.must_halt() {
            return;
        }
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
            let view = GView { eng, port: &self.port, exec: &self.exec, lanes: &self.lanes, p: &self.p, now_ms, min_order_rejected: &self.min_order_rejected };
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
                    let Some(intent) = self.exec.handover_intent(lane, pair) else { continue };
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
                    self.min_order_rejected.retain(|(l, p, _)| !(*l == lane && *p == pair));
                    // 敞口已消除。结算交给 settle_quiescent：要等守护订单的结果（可能经对账才到）都落地后再结算，
                    // 否则会按不完整的成交建账
                    self.events.push(TradeEvent::GuardResolved { lane: lane.0, pair });
                }
            }
        }
    }

    /// 交接给守护的意图，如果没有出现（或已消除）敞口，守护不会发 `Resolved`，这里负责结算：
    /// 订单全部终结且无敞口即结算；回报缺失超过 60 秒则冻结，不能把未知成交当成零成交销账。
    fn settle_quiescent(&mut self, now_ms: i64, eng: &Engine) {
        let mut seen = std::collections::HashSet::new();
        for (lane, pair, created) in self.exec.handover_keys() {
            if !seen.insert((lane, pair)) {
                continue;
            }
            if self.exec.has_unresolved_orders(lane, pair) {
                if now_ms - created >= 60_000 && !self.guard.is_frozen(lane, pair) {
                    self.guard.force_freeze(lane, pair);
                    if let Some(r) = self.rt.get_mut(&lane) { r.frozen = true; }
                    self.stats.freezes += 1;
                    self.events.push(TradeEvent::GuardFreeze { lane: lane.0, pair, reason: "订单结果超过 60 秒仍未确认，保留意图等待真实成交，禁止按零成交结算".into() });
                    self.events.push(TradeEvent::Alert { level: "P0", msg: format!("lane {} 品种 {pair} 订单结果未确认，已冻结，需要人工核对成交与持仓", lane.0) });
                }
                continue;
            }
            for id in self.exec.handover_intents(lane, pair) {
                let balanced = self.exec.intent(id).is_some_and(|i|
                    (Qty::from_f64(i.legs[0].net_qty()).0 - Qty::from_f64(i.legs[1].net_qty()).0).abs() <= 1);
                if balanced { self.apply_settlement(id, now_ms, eng); }
            }
        }
    }

    /// 无未决订单时，账户持仓必须与 lot 加上未结算意图的真实成交一致；守护期间也要隔离外部交易。
    /// 不一致持续超过 `mismatch_freeze_ms` 就冻结该 (lane, 品种) 并发 P0——宁可停下来，也不在账与仓对不上时继续自动交易。
    fn check_consistency(&mut self, now_ms: i64, _eng: &Engine) {
        for (lane, pair) in self.port.tracked() {
            let quiet = !self.exec.has_unresolved_orders(lane, pair)
                && !self.guard.is_frozen(lane, pair)
                && self.port.has_truth(lane, Venue::Hyperliquid, pair)
                && self.port.has_truth(lane, Venue::Lighter, pair);
            let mut bad = None;
            if quiet {
                for v in [Venue::Hyperliquid, Venue::Lighter] {
                    let have = self.port.pos(lane, v, pair).0;
                    let want = self.port.expected_pos_from_lots(lane, v, pair) + self.exec.position_delta(lane, v, pair).0;
                    if (have - want).abs() > 1 {
                        bad = Some(format!("{}：交易所持仓 {} ≠ lot + 本 Bot 未结算成交 {}", v.as_str(), Qty(have), Qty(want)));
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

    /// 实盘的成交与持仓快照分开到达。两所尚未追上已结算的 lot 时，既不新开仓，
    /// 也不重复平仓；超出一致性等待窗口由 check_consistency 冻结。
    fn positions_ready(&self, lane: LaneId, pair: u16) -> bool {
        self.port.estimate_from_fills || [Venue::Hyperliquid, Venue::Lighter].into_iter().all(|v| {
            self.port.has_truth(lane, v, pair)
                && (self.port.pos(lane, v, pair).0 - self.port.expected_pos_from_lots(lane, v, pair)).abs() <= 1
        })
    }

    fn unrealized_usd(&self, eng: &Engine) -> f64 {
        self.port.lots().map(|l| marked_lot_usd(l, eng.close_cost_bp(l.pair as usize, l.dir, l.qty))).sum()
    }

    // ---------------------------------------------------------------- 平仓

    fn decide_closes(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        // 监控仍在挂单中的 Maker 止盈：一旦进入强平、触及止损/时间止损、不再满足止盈条件，
        // 或 Lighter 盘口移动导致该固定挂单价已不满足净利底线（防逆向选择亏损平仓），立刻撤单
        for (intent_id, lot_id) in self.exec.resting_maker_closes() {
            let should_cancel = if self.flatten_now() || self.risk.must_flatten() {
                true
            } else if let Some(l) = self.port.lot(lot_id) {
                let same_dir = self.port.lots().filter(|x| x.lane == l.lane && x.pair == l.pair && x.dir == l.dir).count();
                let r = decide::decide_close_with_inventory(&self.p, l, eng, now_ms, eng.session_info_of(l.pair as usize, now_ms), same_dir);
                let resting_ok = self.exec.intent(intent_id).is_some_and(|it| {
                    execution_policy::maker_resting_net_ok(&self.p, l, eng, it.spec.first_limit, it.spec.qty)
                });
                !matches!(r, Some("take-profit")) || !resting_ok
            } else {
                true
            };
            if should_cancel {
                let mut cmds = Vec::new();
                if self.exec.cancel_resting_maker(intent_id, now_ms, &mut cmds) {
                    self.route(cmds, now_ms, out);
                }
            }
        }
        // 清理已结算 lot 的状态
        self.stop_breach_since.retain(|id, _| self.port.lot(*id).is_some());
        self.maker_fallback_until.retain(|id, until| *until > now_ms && self.port.lot(*id).is_some());

        let ids: Vec<u64> = self.port.lots().filter(|l| !l.closing).map(|l| l.id).collect();
        let mut closes: Vec<(u64, &'static str)> = Vec::new();
        for id in ids {
            let l = self.port.lot(id).unwrap().clone();
            let reason = if self.flatten_now() || self.risk.must_flatten() {
                Some("kill-flatten")
            } else {
                let same_dir = self.port.lots().filter(|x| x.lane == l.lane && x.pair == l.pair && x.dir == l.dir).count();
                decide::decide_close_with_inventory(&self.p, &l, eng, now_ms, eng.session_info_of(l.pair as usize, now_ms), same_dir)
            };
            let confirmed = match reason {
                Some("take-profit") => {
                    // 避免在“表观 pnl >= p_floor_bp 但尚未覆盖 tp_hedge_reserve_bp + 延迟波动缓冲”的区间里
                    // 每个 tick 反复触发 take-profit 并刷出大量 close_budget_blocked：
                    // 仅当 Maker 被动挂单满足预算，或 Taker 表观 pnl 已足以覆盖底线 + 执行预留时才进入平仓执行。
                    let maker_ready = self.p.exec.maker_tp_ms > 0
                        && self.maker_fallback_until.get(&id).is_none_or(|&until| now_ms >= until)
                        && execution_policy::profit_limit_maker(&self.p, &l, eng, l.qty, now_ms).is_some();
                    if maker_ready {
                        Some("take-profit")
                    } else if let Some(lane) = self.lane(l.lane) {
                        let first = decide::pick_first(lane, eng, l.pair, l.dir, true, &self.p);
                        let reserve = execution_policy::taker_close_reserve_bp(&self.p, eng, l.pair, other(first));
                        let p_floor = eng.pair_meta(l.pair as usize).overrides.p_floor_bp.unwrap_or(self.p.p_floor_bp);
                        let pnl_ok = decide::lot_pnl_and_stop(&l, eng, &self.p.stop_edge)
                            .is_some_and(|(pnl, _)| pnl + 1e-6 >= p_floor + reserve);
                        if pnl_ok { Some("take-profit") } else { None }
                    } else {
                        Some("take-profit")
                    }
                }
                Some("stop") if self.p.stop_edge.stop_confirm_ms > 0 => {
                    let severe = decide::lot_pnl_and_stop(&l, eng, &self.p.stop_edge)
                        .is_some_and(|(pnl, stop)| pnl <= -2.0 * stop);
                    if severe {
                        Some("stop")
                    } else {
                        let since = *self.stop_breach_since.entry(id).or_insert(now_ms);
                        if now_ms - since >= self.p.stop_edge.stop_confirm_ms {
                            Some("stop")
                        } else {
                            None
                        }
                    }
                }
                other => {
                    self.stop_breach_since.remove(&id);
                    other
                }
            };
            if let Some(r) = confirmed {
                closes.push((id, r));
            }
        }
        // 单 lot 独立止损：不再因为早开的低层 lot 触发止损而强平同方向刚在更优位置加仓的健康 lot（冷却期仍会阻止继续加仓）
        // 优先平较大 lot，避免小额尾仓在同方向仍有其他大仓位时因非全平被 HL $10 最小下单额拒绝。
        closes.sort_by(|a, b| {
            let qa = self.port.lot(a.0).map_or(0, |l| l.qty.0);
            let qb = self.port.lot(b.0).map_or(0, |l| l.qty.0);
            qb.cmp(&qa)
        });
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
        if ![Venue::Hyperliquid, Venue::Lighter].into_iter().all(|v| eng.venue_ok(l.pair as usize, v, now_ms)) {
            return false;
        }
        if self.exec.busy(l.lane, l.pair) || self.guard.exposed(l.lane, l.pair) {
            return false;
        }
        if now_ms - self.last_intent.get(&(l.lane, l.pair)).copied().unwrap_or(0) < self.p.min_intent_gap_ms {
            return false;
        }
        let Some(lane) = self.lane(l.lane).cloned() else { return false };
        let first = decide::pick_first(&lane, eng, l.pair, l.dir, true, &self.p);
        let second = other(first);
        let step = eng.qty_step(l.pair as usize);
        let step_raw = step.0.max(1);
        let want = qty.map_or(l.qty.0, |q| q.0.min(l.qty.0));
        let full_qty = Qty((want / step_raw) * step_raw);
        let mid_ref = eng.mid(l.pair as usize, Venue::Hyperliquid)
            .or_else(|| eng.mid(l.pair as usize, Venue::Lighter))
            .unwrap_or(0.0);
        let min_hl_usd = eng.params().min_notional_usd.max(10.0);
        let min_tail_usd = min_hl_usd * 1.2;
        let min_lt_base = eng.pair_meta(l.pair as usize).lighter_min_base;
        let max_ask = [Venue::Hyperliquid, Venue::Lighter]
            .into_iter()
            .filter_map(|v| eng.best_bid_ask(l.pair as usize, v).map(|(_, ask)| ask))
            .fold(0.0, f64::max)
            .max(mid_ref);
        let pair_max_order = eng.pair_meta(l.pair as usize).overrides.max_order_usd;
        let eff_max_order = match (self.p.sizing.as_ref().map(|s| s.max_order_usd), pair_max_order) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let qty = if let Some(max_order_usd) = eff_max_order {
            let mut p = self.p.clone();
            p.first_leg_tol_bp = p.first_leg_tol_bp.max(tol_bp);
            let capped = decide::capped_qty(&p, eng, l.pair, full_qty, max_order_usd);
            // 防止平仓被 max_order_usd 的滑点余量切出不可平的碎渣尾仓（< $10 或 < lighter_min_base）：
            // 1) 若按实时盘口卖一全平本身不超过 max_order_usd（例：3.409×145.84=$497.17 ≤ $500），直接全平，不切碎渣；
            // 2) 若全平确实超过 max_order_usd（如人为下调了单笔上限），则把本片略微缩减，保证两片都 ≥ $12 且都不超上限。
            let rem = Qty((full_qty.0 - capped.0).max(0));
            if rem.0 > 0 && mid_ref > 0.0 {
                let rem_usd = rem.to_f64() * mid_ref;
                let rem_too_small = rem_usd < min_tail_usd || rem.to_f64() < min_lt_base;
                if rem_too_small {
                    if qty.is_none() && full_qty.to_f64() * max_ask <= max_order_usd {
                        full_qty
                    } else {
                        let min_tail_q = ((Qty::from_f64((min_tail_usd / mid_ref).max(min_lt_base)).0 + step_raw - 1) / step_raw) * step_raw;
                        let trimmed = Qty((full_qty.0 - min_tail_q).max(0)).min(capped);
                        if trimmed.0 >= step_raw && trimmed.to_f64() * mid_ref >= min_hl_usd {
                            trimmed
                        } else {
                            capped
                        }
                    }
                } else {
                    capped
                }
            } else {
                capped
            }
        } else {
            full_qty
        };
        if qty.0 <= 0 {
            return false;
        }
        // Hyperliquid 对非全平仓单强制要求名义额 ≥ $10：
        // 若该 lot 剩余量 < $10 且账户里还有同品种其他 lot（因此这笔平仓不会把 HL 总持仓清零），
        // 绝不能先打 Lighter 第一腿，否则 HL 第二腿必被 $10 规则拒单并制造单边敞口。
        if mid_ref > 0.0 {
            let hl_pos_abs = self.port.pos(l.lane, Venue::Hyperliquid, l.pair).0.abs()
                .max(self.port.expected_pos_from_lots(l.lane, Venue::Hyperliquid, l.pair).abs());
            let closes_full_hl_pos = hl_pos_abs > 0 && qty.0 >= hl_pos_abs;
            if !closes_full_hl_pos && qty.to_f64() * mid_ref < min_hl_usd {
                return false;
            }
        }
        let Some(eps) = eng.close_cost_bp(l.pair as usize, l.dir, qty) else { return false };
        // 非紧急止盈且启用了 Maker-First（maker_tp_ms > 0）时，优先在 Hyperliquid 挂 Post-Only 顶档单省掉半点差与 Taker 费，
        // 成交后 Lighter 立刻 IOC 对冲；若挂单超时或被拒则短期回退为普通 IOC 止盈，绝不卡死。
        let try_maker = reason == "take-profit"
            && self.p.exec.maker_tp_ms > 0
            && self.maker_fallback_until.get(&lot_id).is_none_or(|&until| now_ms >= until);
        let (first, first_limit, mode, budget) = if let Some((price, trace)) = try_maker
            .then(|| execution_policy::profit_limit_maker(&self.p, &l, eng, qty, now_ms))
            .flatten()
        {
            (Venue::Hyperliquid, price, ExecMode::Maker, Some(trace))
        } else {
            let (sf, ss) = {
                let (a, b) = l.dir.close_sides();
                if first == Venue::Hyperliquid { (a, b) } else { (b, a) }
            };
            let Some(other_vwap) = eng.vwap(l.pair as usize, second, ss == Side::Buy, qty) else { return false };
            let lim = first_leg_close_limit(l.dir, first, other_vwap, eps + tol_bp);
            let (first_limit, budget) = if reason == "take-profit" {
                let Some((price, trace)) = execution_policy::profit_limit(&self.p, &l, eng, first, qty, lim, now_ms) else {
                    let key = (l.lane, l.pair);
                    if self.close_budget_notice.get(&key).map_or(true, |last| now_ms - last >= 30_000) {
                        self.close_budget_notice.insert(key, now_ms);
                        let reserve_bp = execution_policy::taker_close_reserve_bp(&self.p, eng, l.pair, second);
                        let raw_pnl_bp = decide::lot_pnl_and_stop(&l, eng, &self.p.stop_edge).map(|(p, _)| p);
                        let p_floor = eng.pair_meta(l.pair as usize).overrides.p_floor_bp.unwrap_or(self.p.p_floor_bp);
                        self.events.push(TradeEvent::Execution(serde_json::json!({"stage":"close_budget_blocked", "stage_ms":now_ms,
                            "lane":l.lane.0, "pair":l.pair, "lot":lot_id, "qty":qty.to_f64(),
                            "reason":"cannot_validate_executable_net_floor", "target_bp":p_floor,
                            "reserve_bp":reserve_bp, "raw_pnl_bp":raw_pnl_bp})));
                    }
                    return false;
                };
                (price, Some(trace))
            } else {
                (EngQuotes(eng).rule(l.pair, first).round(lim, sf), None)
            };
            (first, first_limit, ExecMode::Taker, budget)
        };
        let spec = IntentSpec { lane: l.lane, pair: l.pair, dir: l.dir, kind: IntentKind::Close { lot: lot_id, reason: reason.to_string() }, qty, first, first_limit, mode };
        if self.start_intent(spec, now_ms, None, None, out) {
            if let Some(mut trace) = budget {
                if let Some(TradeEvent::IntentStarted { intent, .. }) = self.events.last() { trace["intent"] = serde_json::json!(intent); }
                trace["lane"] = serde_json::json!(l.lane.0);
                trace["configured_tolerance_bp"] = serde_json::json!(tol_bp);
                self.events.push(TradeEvent::Execution(trace));
            }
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
                    concentration: (self.port.notional_usd(Some(l.id), Some(pair)) / self.p.delta_neutral.max_pair_notional_usd.max(1.0)).clamp(0.0, 1.0),
                    recent_fail: r.recent_fail,
                    margin_ok: r.margin_a.equity_usd > 0.0 && r.margin_b.equity_usd > 0.0 && util < self.p.risk.margin_no_open,
                },
            );
        }
        m
    }

    /// 每侧按当前市值合计；开仓意图预留完整数量，直到完成或撤销后才释放。
    /// 取交易所持仓与 lot 的较大值，覆盖成交回报和持仓流的先后差异。
    fn bot_position_used(&self, eng: &Engine) -> f64 {
        [Venue::Hyperliquid, Venue::Lighter].into_iter().map(|venue| {
            (0..eng.pair_count() as u16).map(|pair| {
                let lots: f64 = self.port.lots().filter(|l| l.pair == pair).map(|l| l.qty.to_f64().abs()).sum();
                let positions: f64 = self.lanes.iter().map(|l| self.port.pos(l.id, venue, pair).to_f64().abs()).sum();
                let pending: f64 = self.exec.intents().filter(|i| i.spec.pair == pair && !i.spec.is_close()
                    && matches!(i.state, IntentState::First | IntentState::Hedge | IntentState::Handover))
                    .map(|i| i.spec.qty.to_f64()).sum();
                let qty = lots.max(positions) + pending;
                if qty == 0.0 { 0.0 } else { qty * eng.mid(pair as usize, venue).unwrap_or(f64::INFINITY) }
            }).sum::<f64>()
        }).fold(0.0, f64::max)
    }

    /// 当前尚未结算的在途开仓意图名义额（按中间价折算），防止同 tick 或跨 tick 并发开仓打穿全局/单品种限额。
    pub(crate) fn inflight_open_notional_usd(&self, eng: &Engine, lane: Option<LaneId>, pair: Option<u16>) -> f64 {
        self.exec
            .intents()
            .filter(|i| {
                !i.spec.is_close()
                    && matches!(i.state, IntentState::First | IntentState::Hedge | IntentState::Handover)
                    && lane.map_or(true, |l| l == i.spec.lane)
                    && pair.map_or(true, |p| p == i.spec.pair)
            })
            .map(|i| {
                let px = eng
                    .mid(i.spec.pair as usize, Venue::Hyperliquid)
                    .or_else(|| eng.mid(i.spec.pair as usize, Venue::Lighter))
                    .unwrap_or_else(|| i.spec.first_limit.to_f64());
                i.spec.qty.to_f64() * px
            })
            .sum()
    }

    fn bot_order_room(&self, eng: &Engine) -> f64 {
        self.p.sizing.as_ref().map_or(f64::INFINITY, |s| s.max_order_usd.min((s.max_position_usd - self.bot_position_used(eng)).max(0.0)))
    }

    fn decide_opens(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        // 第一轮：跨品种收集所有满足条件的最优开仓候选
        let mut all_cands: Vec<(u16, Dir, decide::OpenChoice, f64)> = Vec::new();
        for pair in 0..eng.pair_count() as u16 {
            if !eng.pair_enabled(pair as usize) || self.risk.pair_disabled(pair) {
                continue;
            }
            // 时段是每一对自己的：美股对保留 NYSE 日历与 LULD 保护，周末是否允许开仓由策略参数控制
            let info = eng.session_info_of(pair as usize, now_ms);
            if !eng.session_opens_allowed(info) {
                continue;
            }
            let size_mult = eng.session_size_mult(info);
            if size_mult <= 0.0 {
                continue;
            }
            if !eng.pair_gates(pair as usize, now_ms).iter().all(|c| c.ok) {
                continue;
            }
            let stats = self.lane_stats(now_ms, pair);
            let pair_ov = eng.pair_meta(pair as usize).overrides.clone();
            let pair_pos_used = self.port.notional_usd(None, Some(pair)) + self.inflight_open_notional_usd(eng, None, Some(pair));
            let pair_pos_room = pair_ov.max_position_usd.map_or(f64::INFINITY, |cap| (cap - pair_pos_used).max(0.0));
            let mut sizing_params = self.p.clone();
            let room = self.bot_order_room(eng).min(pair_pos_room);
            if let Some(s) = &mut sizing_params.sizing { s.max_order_usd = room; }
            let ranked = rank_lanes(&self.lanes, &stats, Algo::E1);
            let mut cand: Vec<(Dir, decide::OpenChoice)> = Vec::new();
            for dir in Dir::ALL {
                // 同品种防对锁：存在反向未平 lot 时不开相反方向新仓，先平旧仓再反手
                if self.port.layer_count(pair, dir.opposite()) > 0 {
                    continue;
                }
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
                    let pair_now = self.port.notional_usd(Some(lane.id), Some(pair)) + self.inflight_open_notional_usd(eng, Some(lane.id), Some(pair));
                    let total_now = self.port.notional_usd(None, None) + self.inflight_open_notional_usd(eng, None, None);
                    let lane_now = self.port.notional_usd(Some(lane.id), None) + self.inflight_open_notional_usd(eng, Some(lane.id), None);
                    let eff_lev = self.p.sizing.as_ref().map(|s| s.leverage as f64).unwrap_or(self.p.delta_neutral.max_leg_leverage).min(self.p.delta_neutral.max_leg_leverage);
                    let margins = [rt.margin_a.clone(), rt.margin_b.clone()];
                    let net_delta = self.global_net_delta_usd(eng);
                    let risk = &self.risk;
                    let dn = &self.p.delta_neutral;
                    let edge_mult = self.edge.threshold_mult(pair, &self.p.stop_edge);
                    let found = decide::best_open(&sizing_params, eng, pair, dir, layer, size_mult, edge_mult, now_ms, |add| {
                        if let Some(cap) = pair_ov.max_position_usd {
                            if pair_pos_used + add > cap + 1e-6 {
                                return Err(moi_risk::Reject::PairNotional { now: pair_pos_used, add, limit: cap });
                            }
                        }
                        risk.can_open(&OrderCheckCtx {
                            target: pair,
                            add_notional_usd: add,
                            total_notional_usd: total_now,
                            margins: &margins,
                            margin_leverage: eff_lev,
                        })?;
                        dn.check(&DeltaNeutralCtx {
                            add_notional_usd: add,
                            pair_notional_usd: pair_now,
                            total_notional_usd: total_now,
                            net_delta_after_usd: net_delta,
                            lane_notional_after_usd: lane_now + add,
                            equity_a_usd: margins[0].equity_usd,
                            equity_b_usd: margins[1].equity_usd,
                        })
                    });
                    if let Some(choice) = found {
                        cand.push((dir, choice.with_lane(lane.id)));
                        break; // 该方向已选出最高分 lane
                    }
                }
            }
            // 同一品种最多保留一个最优方向
            cand.sort_by(|a, b| b.1.score.partial_cmp(&a.1.score).unwrap_or(std::cmp::Ordering::Equal));
            if let Some((dir, ch)) = cand.into_iter().next() {
                all_cands.push((pair, dir, ch, size_mult));
            }
        }
        // 第二轮：跨品种按单位名义额超额净利 `(margin_bp - threshold_bp)` 降序优先分配仓位与保证金
        all_cands.sort_by(|a, b| {
            let ea = a.2.margin_bp - a.2.threshold_bp;
            let eb = b.2.margin_bp - b.2.threshold_bp;
            eb.partial_cmp(&ea)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.2.score.partial_cmp(&a.2.score).unwrap_or(std::cmp::Ordering::Equal))
        });
        let multi = all_cands.len() > 1;
        for (idx, (pair, dir, mut ch, size_mult)) in all_cands.into_iter().enumerate() {
            if multi && idx > 0 {
                // 前面高边际品种可能已经占用了全局名义额/保证金/单边总仓位：按最新剩余空间复检（允许自动缩量）
                let lane_id = ch.lane.unwrap();
                let pair_ov = eng.pair_meta(pair as usize).overrides.clone();
                let pair_pos_used = self.port.notional_usd(None, Some(pair)) + self.inflight_open_notional_usd(eng, None, Some(pair));
                let pair_pos_room = pair_ov.max_position_usd.map_or(f64::INFINITY, |cap| (cap - pair_pos_used).max(0.0));
                let room = self.bot_order_room(eng).min(pair_pos_room);
                let mut sizing_params = self.p.clone();
                if let Some(s) = &mut sizing_params.sizing { s.max_order_usd = room; }
                let rt = &self.rt[&lane_id];
                let pair_now = self.port.notional_usd(Some(lane_id), Some(pair)) + self.inflight_open_notional_usd(eng, Some(lane_id), Some(pair));
                let total_now = self.port.notional_usd(None, None) + self.inflight_open_notional_usd(eng, None, None);
                let lane_now = self.port.notional_usd(Some(lane_id), None) + self.inflight_open_notional_usd(eng, Some(lane_id), None);
                let eff_lev = self.p.sizing.as_ref().map(|s| s.leverage as f64).unwrap_or(self.p.delta_neutral.max_leg_leverage).min(self.p.delta_neutral.max_leg_leverage);
                let margins = [rt.margin_a.clone(), rt.margin_b.clone()];
                let net_delta = self.global_net_delta_usd(eng);
                let risk = &self.risk;
                let dn = &self.p.delta_neutral;
                let edge_mult = self.edge.threshold_mult(pair, &self.p.stop_edge);
                let Some(rechecked) = decide::best_open(&sizing_params, eng, pair, dir, ch.layer, size_mult, edge_mult, now_ms, |add| {
                    if let Some(cap) = pair_ov.max_position_usd {
                        if pair_pos_used + add > cap + 1e-6 {
                            return Err(moi_risk::Reject::PairNotional { now: pair_pos_used, add, limit: cap });
                        }
                    }
                    risk.can_open(&OrderCheckCtx {
                        target: pair,
                        add_notional_usd: add,
                        total_notional_usd: total_now,
                        margins: &margins,
                        margin_leverage: eff_lev,
                    })?;
                    dn.check(&DeltaNeutralCtx {
                        add_notional_usd: add,
                        pair_notional_usd: pair_now,
                        total_notional_usd: total_now,
                        net_delta_after_usd: net_delta,
                        lane_notional_after_usd: lane_now + add,
                        equity_a_usd: margins[0].equity_usd,
                        equity_b_usd: margins[1].equity_usd,
                    })
                }) else {
                    continue;
                };
                ch = rechecked.with_lane(lane_id);
            }
            self.open_from_choice(pair, dir, ch, now_ms, eng, out);
        }
    }

    fn open_from_choice(&mut self, pair: u16, dir: Dir, ch: decide::OpenChoice, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let lane_id = ch.lane.unwrap();
        let Some(lane) = self.lane(lane_id).cloned() else { return };
        let first = decide::pick_first(&lane, eng, pair, dir, false, &self.p);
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
        if !self.positions_ready(spec.lane, spec.pair) || self.lane_frozen(spec.lane) || self.guard.is_frozen(spec.lane, spec.pair) {
            return false;
        }
        if self.exec.busy(spec.lane, spec.pair) { return false; }
        if let Some(key) = execution_policy::retry_key(&spec) {
            if self.no_fill_retry.get(&key).is_some_and(|retry| !retry.permits(now_ms, &spec)) { return false; }
        }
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
        let close_meta = match &spec.kind { IntentKind::Close { lot, reason } => Some((*lot, reason.clone())), _ => None };
        let mut cmds = Vec::new();
        let id = self.exec.start(spec, now_ms, &mut cmds);
        if let Some((lot, reason)) = close_meta {
            self.events.push(TradeEvent::Execution(serde_json::json!({"stage":"close_decision", "intent":id, "lane":lane.0, "pair":pair, "lot":lot, "reason":reason, "first_limit":first_limit.to_f64()})));
        }
        self.last_intent.insert((lane, pair), now_ms);
        self.stats.intents_started += 1;
        self.events.push(TradeEvent::IntentStarted { intent: id, lane: lane.0, pair, dir: dir.as_str(), kind, qty: qty.to_f64(), first: venue_str(first), first_limit: first_limit.to_f64(), margin_bp: margin, threshold_bp: thr, limit_tolerance_bp: thr.map(|_| self.p.first_leg_tol_bp) });
        self.route(cmds, now_ms, out);
        true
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
                    stop_bp: -self.p.stop_edge.s_stop(eng.sigma_x(l.pair as usize)), closing: l.closing,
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
        TradeSnapshot {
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
pub struct TradeSnapshot {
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

#[cfg(test)]
mod sizing_tests {
    use super::*;
    use moi_core::{Event, Level, PairCfg, Payload, Px};
    use moi_strategy::{Calendar, PairMeta, Params};

    fn engine() -> Engine {
        let pairs = (0..2).map(|i| (PairCfg { symbol: format!("P{i}"), hl_coin: format!("P{i}"), lighter_market_id: i, enabled: true, qty_step: "0.001".into() }, PairMeta { qty_step: 0.001, ..Default::default() })).collect();
        let mut e = Engine::new(pairs, Params::default(), Calendar::nyse_default());
        for pair in 0..2 {
            for venue in [Venue::Hyperliquid, Venue::Lighter] {
                e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: 1000, ts_exch_ms: Some(1000), pair, venue, payload: Payload::BookSnapshot {
                    bids: vec![Level { px: Px::from_f64(99.99), qty: Qty::from_f64(100.0) }],
                    asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(100.0) }], nonce: Some(1),
                }}, &mut vec![]);
            }
        }
        e
    }

    #[test]
    fn sizing_reserves_pending_opens_across_symbols_and_counts_both_sides() {
        let e = engine();
        let mut t = Trader::new(TradeParams { sizing: Some(BotSizing { leverage: 3, max_order_usd: 100.0, max_position_usd: 150.0 }), ..Default::default() }, vec![]);
        assert_eq!(t.bot_order_room(&e), 100.0);
        t.exec.start(IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Plus, kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0), first: Venue::Hyperliquid, first_limit: Px::from_f64(99.0), mode: ExecMode::Taker }, 1000, &mut vec![]);
        assert!((t.bot_order_room(&e) - 50.0).abs() < 1e-6, "未成交的第一品种已占用额度");
        let q = decide::capped_qty(&t.p, &e, 1, Qty::from_f64(10.0), t.bot_order_room(&e));
        assert!(q.to_f64() > 0.4 && q.to_f64() * 100.01 <= 50.0);
        // 第二品种有另一方向的 lot，也要占用额度，不能和第一品种抵消。
        t.port.open_lot(OpenFill { lane: LaneId(0), pair: 1, dir: Dir::Minus, layer: 0, qty: Qty::from_f64(0.6), px_a: 100.0, px_b: 100.0, fees_usd: 0.0, ts: 1000, expected_margin_bp: 0.0, mu_bp: 0.0 });
        assert_eq!(t.bot_order_room(&e), 0.0);
        // 在途开仓名义额同样被计入全局/单品种风控口径
        assert!((t.inflight_open_notional_usd(&e, None, None) - 100.0).abs() < 1e-6);
        assert!((t.inflight_open_notional_usd(&e, Some(LaneId(0)), Some(0)) - 100.0).abs() < 1e-6);
        assert_eq!(t.inflight_open_notional_usd(&e, Some(LaneId(0)), Some(1)), 0.0);
    }

    #[test]
    fn lots_persist_with_market_pair_id_and_remap_on_reorder() {
        let lane = LaneCfg {
            id: LaneId(0), name: "l0".into(), group: 0, tier: moi_strategy::LighterTier::Standard, algo: Algo::E1, first_leg: moi_accounts::FirstLeg::Hyperliquid, enabled: true,
            hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
        };
        let mut t1 = Trader::new(TradeParams::default(), vec![lane.clone()]);
        t1.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.0), px_a: 100.1, px_b: 100.0, fees_usd: 0.0, ts: 1, expected_margin_bp: 5.0, mu_bp: 0.0 });
        t1.port.open_lot(OpenFill { lane: LaneId(0), pair: 1, dir: Dir::Minus, layer: 0, qty: Qty::from_f64(2.0), px_a: 50.0, px_b: 50.1, fees_usd: 0.0, ts: 2, expected_margin_bp: 5.0, mu_bp: 0.0 });
        // 原始顺序：pair 0 = id 101，pair 1 = id 202
        let json = t1.lots_json_with_ids(&[101, 202]);
        assert!(json.contains("\"market_pair_id\":101") && json.contains("\"market_pair_id\":202"));

        // 重启后列表重排：[303, 202, 101] → id 101 应还原到 pair=2，id 202 应还原到 pair=1
        let mut t2 = Trader::new(TradeParams::default(), vec![lane.clone()]);
        let (n, issues) = t2.restore_lots_json_with_ids(&json, &[303, 202, 101]);
        assert_eq!(n, 2);
        assert!(issues.is_empty(), "{issues:?}");
        let restored: Vec<_> = t2.port.lots().collect();
        assert_eq!(restored[0].pair, 2);
        assert_eq!(restored[1].pair, 1);

        // 若删掉了仍有持仓的 id 101，必须报告异常并冻结 lane，不能静默错配
        let mut t3 = Trader::new(TradeParams::default(), vec![lane.clone()]);
        let (n3, issues3) = t3.restore_lots_json_with_ids(&json, &[202]);
        assert_eq!(n3, 1);
        assert_eq!(issues3.len(), 1);
        assert!(t3.lane_frozen(LaneId(0)));

        // 兼容升级前的旧存档（没有 market_pair_id）
        let legacy = t1.lots_json();
        assert!(!legacy.contains("market_pair_id"));
        let mut t4 = Trader::new(TradeParams::default(), vec![lane]);
        let (n4, issues4) = t4.restore_lots_json_with_ids(&legacy, &[101, 202]);
        assert_eq!(n4, 2);
        assert!(issues4.is_empty());
        assert_eq!(t4.port.lots().next().unwrap().market_pair_id, Some(101));
    }
}
