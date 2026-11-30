//! Bot actor：一个策略模板 + 一批匹配对的运行实例。
//!
//! 一个 tokio 任务持有一个 `moi_sim::Runner`（引擎 + 交易核心 + 执行器），`select!` 在
//! “行情事件 / 控制命令 / 200ms tick”之间——和 Top 的 `hot_loop` 同构。这一版的执行器是**模拟交易所**
//! （纸面：吃真实行情、成交在本地按保守模型撮合，不碰任何密钥、不下任何真单）。
//!
//! 约定：
//! - **以暂停启动**（`Risk::new` 就是暂停的）：actor 起来之后不会自己开仓，必须人工恢复；
//! - 持久化的 kill 等级在启动时立刻重新应用——重启不能悄悄解除 kill；
//! - 纸面重启**不恢复 lot**：模拟交易所重启是空仓，恢复 lot 会让对冲守护去“补”根本不存在的腿（Top 的隐患，这里修掉）；
//! - 每一步包在 `catch_unwind` 里：引擎或交易核心 panic 只让这个 Bot 停在 `error` 状态，不会带走别的 Bot；
//! - 全局风控限额由运行时统一推下来（`SetRisk`），模板里不含限额；其它 Bot 的未平名义额由运行时每秒汇总后推进来
//!   （`SetExternal`），所以“总名义额上限”对同一类 Bot（实盘 / 纸面分开）合计生效。

use crate::health::{self, BotHealth};
use crate::hub::{Hub, Subscription};
use crate::live::{clamp_params, clamp_risk, LaneAttach, LiveAttach, LiveLimits, LiveStatus, StreamHealth};
use crate::monitor::{bar_row, estimator_hash, PairSnapshot};
use crate::pairs::BuiltPair;
use crate::persist::Persist;
use moi_accounts::{Algo, FirstLeg, LaneCfg};
use moi_core::trade::{AlertLevel, Command, LaneId};
use moi_core::Venue;
use moi_live::GwHealth;
use moi_core::FeedCmd;
use moi_risk::RiskLimits;
use moi_sim::{Runner, SimConfig, SimExchange};
use moi_store::NewBotEvent;
use moi_strategy::view::EngineHealth;
use moi_strategy::{Calendar, Engine, EngineOut};
use moi_trader::hotparams::{apply_hot, ParamSet};
use moi_trader::{Control, TradeEvent, TradeParams, TradeSnapshot, Trader};
use serde::{Deserialize, Serialize};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const TICK: Duration = Duration::from_millis(200);
const PUBLISH_EVERY_MS: i64 = 1000;
const EVENT_QUEUE: usize = 8192;
/// 平仓停止最多等多久：到点还有未平 lot 就照样停（模拟持仓本来就不跨重启保留），并在结果里如实说明
const FLATTEN_TIMEOUT: Duration = Duration::from_secs(15);
pub const SCOPE_BOT: &str = "bot";

/// 纸面交易所的参数（存在 `bots.paper_cfg_json`）。默认值就是 Top 的 `[paper]` 默认值。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaperCfg {
    /// 模拟账户的初始权益（美元，两边各一份）
    pub init_equity_usd: f64,
    pub hl_latency_ms: i64,
    pub lighter_latency_ms: i64,
    /// 按交易所 id 指定的模拟延迟（毫秒）；存在时优先于旧版字段
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub latencies_ms: std::collections::BTreeMap<String, i64>,
    pub jitter_ms: i64,
    /// 保守成交：只能吃到显示数量的这一比例
    pub depth_haircut: f64,
    pub seed: u64,
}

impl Default for PaperCfg {
    fn default() -> Self {
        let d = SimConfig::default();
        Self { init_equity_usd: d.init_equity_usd, hl_latency_ms: d.hl_latency_ms, lighter_latency_ms: d.lighter_latency_ms, latencies_ms: std::collections::BTreeMap::new(), jitter_ms: d.jitter_ms, depth_haircut: d.depth_haircut, seed: d.seed }
    }
}

impl PaperCfg {
    pub fn validate(&self) -> Result<(), String> {
        let map_ok = self.latencies_ms.values().all(|v| (0..=10_000).contains(v));
        let ok = (100.0..=10_000_000.0).contains(&self.init_equity_usd)
            && (0..=10_000).contains(&self.hl_latency_ms)
            && (0..=10_000).contains(&self.lighter_latency_ms)
            && map_ok
            && (0..=5_000).contains(&self.jitter_ms)
            && (0.05..=1.0).contains(&self.depth_haircut);
        if ok {
            Ok(())
        } else {
            Err("纸面参数超出范围：初始权益 100–10,000,000 美元，延迟 0–10,000 毫秒，抖动 0–5,000 毫秒，吃单比例 0.05–1".into())
        }
    }
    fn sim(&self) -> SimConfig {
        let hl_lat = self.latencies_ms.get("hyperliquid").copied().unwrap_or(self.hl_latency_ms);
        let lt_lat = self.latencies_ms.get("lighter").copied().unwrap_or(self.lighter_latency_ms);
        SimConfig {
            seed: self.seed,
            hl_latency_ms: hl_lat,
            lighter_latency_ms: lt_lat,
            latencies_ms: self.latencies_ms.clone(),
            jitter_ms: self.jitter_ms,
            depth_haircut: self.depth_haircut,
            init_equity_usd: self.init_equity_usd,
            ..SimConfig::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct BotPairSpec {
    pub built: BuiltPair,
    /// 这个 Bot 里是否启用这一对（不启用 = 看信号但不开仓）
    pub enabled: bool,
}

pub struct BotSpec {
    pub sizing: Option<moi_trader::BotSizing>,
    pub bot_id: i64,
    pub name: String,
    pub strategy_id: i64,
    pub template_version: i64,
    pub params: ParamSet,
    pub risk: RiskLimits,
    pub algo: Algo,
    pub first_leg: FirstLeg,
    pub paper: PaperCfg,
    pub pairs: Vec<BotPairSpec>,
    /// 持久化的全局 kill 等级（0 = 没有）：启动时立刻应用
    pub kill_level: u8,
    /// 全局停用的匹配对（`risk_pair_state`）
    pub disabled_pairs: Vec<i64>,
    pub calendar: Calendar,
    /// 实盘接入件（`None` = 纸面）。Bot 启动时被取走
    pub live: Option<LiveAttach>,
    /// 本 Bot 涉及的交易所 id 集合（供按交易所作用域 kill 匹配）
    pub venues: Vec<String>,
    /// 本 Bot 绑定的实盘账户 id 集合（供按账户作用域 kill 匹配）
    pub accounts: Vec<i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BotSnapshot {
    pub bot_id: i64,
    /// 策略类型（`"spread_arb"` / `"directional"` 等）
    pub strategy_kind: &'static str,
    /// `running` / `error` / `stopped`
    pub state: &'static str,
    pub error: Option<String>,
    pub ts_ms: i64,
    pub tick_lag_ms: i64,
    pub dropped_events: u64,
    /// 运行中的参数是模板的哪个版本
    pub version: i64,
    pub pending_restart: Vec<String>,
    pub paused: bool,
    /// `None` / `L1` … `L4`
    pub kill: String,
    /// 这个 Bot 自己当前未平仓位的名义额（美元）
    pub notional_usd: f64,
    pub engine: EngineHealth,
    pub trading: Option<TradeSnapshot>,
    pub pairs: Vec<PairSnapshot>,
    /// 体检：哪些匹配对现在能开仓、不能的原因（Bot 还在“运行”不等于在交易）
    pub health: BotHealth,
    /// 实盘状态（纸面为 None）
    pub live: Option<LiveStatus>,
    /// 非价差套利策略（`BotCore`）的通用快照（含持仓、已实现/未实现盈亏与策略专属 detail）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_snapshot: Option<moi_strategy_api::BotCoreSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StopOutcome {
    /// 停止时是否已经没有未平 lot
    pub flat: bool,
    pub open_lots: usize,
}

pub enum BotCmd {
    Resume { reply: oneshot::Sender<Result<(), String>> },
    Pause,
    Kill(u8),
    ClearKill,
    DisablePair(i64),
    EnablePair(i64),
    Unfreeze(i64),
    /// 模板有了新版本：热更新参数立刻生效，需重启的参数记为待重启
    SetParams { version: i64, params: Box<ParamSet> },
    /// 通用策略（如 `directional` / `agent_signal`）的 JSON 参数热更新
    SetRawParams { version: i64, params: serde_json::Value },
    /// 慢周期 Agent 信号注入（供 `agent_signal` 策略消费）
    InjectSignal(serde_json::Value),
    SetRisk(Box<RiskLimits>),
    SetExternal(f64),
    Stop { flatten: bool, reply: oneshot::Sender<StopOutcome> },
}

pub struct Bot {
    pub(crate) cmd: mpsc::UnboundedSender<BotCmd>,
    snap: watch::Receiver<Arc<BotSnapshot>>,
    task: JoinHandle<()>,
    pub pair_ids: Vec<i64>,
    pub strategy_id: i64,
    /// 实盘 Bot（用真钱）还是纸面 Bot（模拟）
    pub live: bool,
    pub venues: Vec<String>,
    pub accounts: Vec<i64>,
}

impl Bot {
    pub fn spawn(hub: &Hub, mut spec: BotSpec, persist: Persist) -> Bot {
        let live = spec.live.take();
        let is_live = live.is_some();
        let venues = spec.venues.clone();
        let accounts = spec.accounts.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial = Arc::new(BotSnapshot {
            bot_id: spec.bot_id,
            strategy_kind: "spread_arb",
            state: "running",
            error: None,
            ts_ms: moi_core::now_wall_ms(),
            tick_lag_ms: 0,
            dropped_events: 0,
            version: spec.template_version,
            pending_restart: vec![],
            paused: true,
            kill: "None".into(),
            notional_usd: 0.0,
            engine: EngineHealth::default(),
            trading: None,
            pairs: vec![],
            health: BotHealth::default(),
            live: None,
            core_snapshot: None,
        });
        let (snap_tx, snap_rx) = watch::channel(initial);
        // 监督任务要在 actor 崩溃时改写快照，所以发送端是共享的
        let snap_tx = Arc::new(snap_tx);
        let subs: Vec<_> = spec.pairs.iter().enumerate().map(|(i, p)| p.built.sub(i as u16)).collect();
        let pair_ids = spec.pairs.iter().map(|p| p.built.market_pair_id).collect();
        let strategy_id = spec.strategy_id;
        // 订阅在调用方的运行时上下文里同步完成：actor 一启动就已经在收事件
        let sub = hub.subscribe(&subs, EVENT_QUEUE);
        let bot_id = spec.bot_id;
        let inner = tokio::spawn(run(spec, live, sub, persist.clone(), cmd_rx, snap_tx.clone()));
        let task = tokio::spawn(supervise(inner, snap_tx, persist, bot_id, is_live));
        Bot { cmd: cmd_tx, snap: snap_rx, task, pair_ids, strategy_id, live: is_live, venues, accounts }
    }

    /// 启动一个单所方向性（`directional`）纸面 Bot，基于通用 `CoreRunner` + `DirectionalCore`。
    pub fn spawn_directional(hub: &Hub, spec: DirectionalBotSpec, persist: Persist) -> Bot {
        let venues = spec.venues.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial = Arc::new(BotSnapshot {
            bot_id: spec.bot_id,
            strategy_kind: spec.strategy_kind,
            state: "running",
            error: None,
            ts_ms: moi_core::now_wall_ms(),
            tick_lag_ms: 0,
            dropped_events: 0,
            version: spec.template_version,
            pending_restart: vec![],
            paused: true,
            kill: "None".into(),
            notional_usd: 0.0,
            engine: EngineHealth::default(),
            trading: None,
            pairs: vec![],
            health: BotHealth::default(),
            live: None,
            core_snapshot: None,
        });
        let (snap_tx, snap_rx) = watch::channel(initial);
        let snap_tx = Arc::new(snap_tx);
        let sub = hub.subscribe_markets(&spec.subs, EVENT_QUEUE);
        let strategy_id = spec.strategy_id;
        let bot_id = spec.bot_id;
        let inner = tokio::spawn(run_directional(spec, sub, persist.clone(), cmd_rx, snap_tx.clone()));
        let task = tokio::spawn(supervise(inner, snap_tx, persist, bot_id, false));
        Bot { cmd: cmd_tx, snap: snap_rx, task, pair_ids: vec![], strategy_id, live: false, venues, accounts: vec![] }
    }

    pub fn snapshot(&self) -> Arc<BotSnapshot> {
        corrected_snapshot(self.snap.borrow().clone(), self.task.is_finished())
    }

    /// 发一个命令；actor 已经退出（出错停止）时返回 false
    pub fn send(&self, c: BotCmd) -> bool {
        self.cmd.send(c).is_ok()
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    pub fn abort(&self) {
        self.task.abort();
    }
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 实盘 Bot 崩溃时附在告警后面的话：程序不会在一个状态未知的 Bot 上继续发单，所以不会替你平仓或撤单
const LIVE_CRASH_TAIL: &str = "。实盘：交易所上可能还有真实持仓和挂单，程序没有替你平仓 / 撤单——立刻去交易所核对（库里记着的 lot 在 Bot 详情里看得到）";

/// panic 载荷里的文字（`panic!("..")` 给的是 `&str` 或 `String`）
pub(crate) fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "未知 panic".into())
}

/// actor 的任务已经结束、快照却还停在“运行中”：那是它崩溃了（没来得及写下“出错”）。**不能继续显示“运行中”**——
/// 界面会让人以为它还在管着持仓。正常停止时 actor 会先把快照写成 `stopped` 再退出，所以不会被误改。
pub(crate) fn corrected_snapshot(snap: Arc<BotSnapshot>, task_finished: bool) -> Arc<BotSnapshot> {
    if !(task_finished && snap.state == "running") {
        return snap;
    }
    let mut s = (*snap).clone();
    s.state = "error";
    s.error = Some("Bot 的任务意外退出了，没有留下错误信息".into());
    Arc::new(s)
}

/// 看着 actor 的任务：它如果 panic 在“每步一次的保护”（循环里的 `catch_unwind`）**之外**——建 runner、恢复 lot、
/// 启动对账、落库、实盘记账——任务会悄悄消失，快照停在“运行中”，一条事件也没有。这里把它如实记下来：
/// 快照改成“出错”，并落一条 P0 告警（通知铃铛和对外告警都读它）。
/// 监督任务被 abort（停止 Bot）时，守卫会把 actor 一起 abort。
async fn supervise(inner: JoinHandle<()>, snap_tx: Arc<watch::Sender<Arc<BotSnapshot>>>, persist: Persist, bot_id: i64, live: bool) {
    struct AbortOnDrop(tokio::task::AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _guard = AbortOnDrop(inner.abort_handle());
    let Err(e) = inner.await else { return };
    if !e.is_panic() {
        return; // 被取消（正常停止）
    }
    let msg = panic_message(e.into_panic().as_ref());
    tracing::error!("Bot {bot_id} 的任务 panic：{msg}");
    let cur = snap_tx.borrow().clone();
    if cur.state == "error" {
        return; // 循环里的保护已经记过了
    }
    let now = moi_core::now_wall_ms();
    let mut s = (*cur).clone();
    s.state = "error";
    s.error = Some(format!("Bot 任务崩溃：{msg}"));
    s.ts_ms = now;
    snap_tx.send_replace(Arc::new(s));
    persist.bot_events(vec![NewBotEvent { bot_id, ts: now, kind: "Alert".into(), level: "alert".into(), json: serde_json::json!({"Alert": {"level": "P0", "msg": format!("Bot 任务崩溃，已停止：{msg}{}", if live { LIVE_CRASH_TAIL } else { "" })}}).to_string() }]);
}

fn level_of(ev: &TradeEvent) -> &'static str {
    match ev {
        TradeEvent::Alert { level, .. } if *level == "P2" => "warn",
        TradeEvent::Alert { .. } | TradeEvent::GuardFreeze { .. } => "alert",
        TradeEvent::Risk(_) | TradeEvent::IntentAborted { .. } | TradeEvent::Handover { .. } => "warn",
        _ => "info",
    }
}

/// 交易核心的事件 → 落库格式：`kind` 是枚举变体名，`json` 是完整内容
pub(crate) fn to_event(bot_id: i64, ts: i64, ev: &TradeEvent) -> NewBotEvent {
    let v = serde_json::to_value(ev).unwrap_or(serde_json::Value::Null);
    let kind = v.as_object().and_then(|o| o.keys().next().cloned()).unwrap_or_else(|| "Event".into());
    let level = level_of(ev);
    // 界面右上角的通知按“类型”走索引查告警级事件（`Store::recent_alert_events`）：给新的事件类型标成 alert 时，
    // 必须同时把它加进 `moi_store::ALERT_EVENT_KINDS` 和那条查询，否则它不会出现在通知里
    debug_assert!(level != "alert" || moi_store::ALERT_EVENT_KINDS.contains(&kind.as_str()), "告警级事件 {kind} 不在 ALERT_EVENT_KINDS 里");
    NewBotEvent { bot_id, ts, kind, level: level.into(), json: v.to_string() }
}

/// 构造“引擎 + 交易核心 + 模拟交易所”：纸面 Bot 和回测用同一份，所以回测里的行为就是纸面里的行为。
/// 交易核心以暂停状态创建（`Risk::new` 如此），回测会自己恢复。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_runner(params: &ParamSet, risk: &RiskLimits, algo: Algo, first_leg: FirstLeg, paper: &PaperCfg, pairs: &[BotPairSpec], calendar: &Calendar, live_lane: Option<&LaneAttach>) -> Runner {
    let engine = Engine::new(
        pairs
            .iter()
            .map(|p| {
                let mut c = p.built.cfg.clone();
                c.enabled = p.enabled;
                (c, p.built.meta.clone())
            })
            .collect(),
        params.strategy.clone(),
        calendar.clone(),
    );
    let lane = LaneCfg {
        id: LaneId(0),
        name: if live_lane.is_some() { "live" } else { "paper" }.into(),
        group: 0,
        // 实盘用账户自己的费率档（决定成本模型）；纸面用模板里的
        tier: live_lane.map_or(params.strategy.lighter_tier, |l| l.tier),
        algo,
        first_leg,
        enabled: true,
        hl_account: live_lane.map_or("paper".into(), |l| l.hl_account.clone()),
        hl_signer: live_lane.map_or("paper".into(), |l| l.hl_signer.clone()),
        lighter_l1: live_lane.map_or("paper".into(), |l| l.lighter_l1.clone()),
        lighter_account_index: live_lane.map_or(0, |l| l.lighter_account_index),
        bucket_hl: 0,
        bucket_lighter: 1,
    };
    let mut trader = Trader::new(TradeParams { risk: risk.clone(), ..params.trade.clone() }, vec![lane]);
    // 实盘：持仓只取交易所的持仓流（真相），不用成交回报估计
    if live_lane.is_some() {
        trader.set_live_truth_only();
    }
    let mut sim_cfg = paper.sim();
    if let Some(s) = &params.trade.sizing { sim_cfg.leverage = s.leverage as f64; }
    // 实盘没有模拟交易所：命令全部走网关（`Runner::live`），`sim` 不挂任何 lane
    let sim = SimExchange::new(sim_cfg, if live_lane.is_some() { vec![] } else { vec![LaneId(0)] });
    Runner::new(engine, trader, sim)
}

/// 实盘 Bot 在 actor 里的运行状态
struct LiveRun {
    limits: LiveLimits,
    health: Arc<GwHealth>,
    lt_account_id: i64,
    clamps: Vec<String>,
    issues: Vec<String>,
    /// 上次写库时的 lot 集合版本（变了才写）
    lots_key: u64,
    hwm_at: i64,
    /// 最近 `REJECT_WINDOW_MS` 内的拒单：（时刻，是不是交易所的暂时性限制）
    reject_times: VecDeque<(i64, bool)>,
    /// 最近一次拒单的理由（暂停说明里用）
    last_reject: String,
    /// 上次写库的“今天已实现盈亏”（日期, 数值的位表示）：变了才写
    risk_day_written: (i64, u64),
    /// 系统自动暂停的原因（界面显示“暂停·系统自停”）；人工恢复交易后清掉
    auto_pause: Option<String>,
    /// 系统自停之后“连接恢复就自动恢复交易”的状态
    auto_resume: AutoResume,
}

/// 1 小时内最多自动恢复几次：连接在反复抖的时候，让人来看一眼，而不是无限地停了又开
const AUTO_RESUME_MAX_PER_HOUR: usize = 3;
const AUTO_RESUME_WINDOW_MS: i64 = 3_600_000;

/// 交易所的暂时性限制（见 `moi_trader::is_transient_reject`，比如 Hyperliquid 网络升级后几分钟内只收 post-only）造成的自停，
/// 要等的时间是普通连接问题的这么多倍：连接恢复不代表限制解除了——2026-11-12 就是接口刚恢复 30 秒，自动恢复了，
/// 马上又被限制期拒了 3 次，转成只能人工恢复，Bot 一直停到第二天。默认 30 秒 × 10 = 5 分钟
const TRANSIENT_WAIT_FACTOR: i64 = 10;

/// 系统自停之后的自动恢复（只在 `LiveRun::auto_pause` 为 Some 期间有意义）。
///
/// 只有“自停的原因全是连接问题，或交易所的暂时性限制”才可能自动恢复；条件（连接正常、没有冻结 / kill / 守护敞口）要**连续**满足
/// `wait_ms`（连接问题 = `LiveLimits::auto_resume_secs` 秒，暂时性限制 = 它的 `TRANSIENT_WAIT_FACTOR` 倍），中途任何一次破坏都重新计时。
/// 人工的任何控制操作都会让它不再自动恢复——人接手了就由人决定。
#[derive(Default)]
struct AutoResume {
    /// 自停的原因全是“连接类”（`moi_live::is_link_alert`）或“交易所暂时性限制”；有任何别的原因（别的拒单、全撤失败…）就是 false
    eligible: bool,
    /// 条件要连续满足多久（毫秒）才恢复：取所有原因里要求最长的
    wait_ms: i64,
    /// 条件连续满足的起点；条件一破就清掉重来
    healthy_since: Option<i64>,
    /// 最近几次自动恢复的时刻（只留 1 小时内的）
    history: VecDeque<i64>,
    /// 上次看到的 Lighter 私有流断开次数：变了说明又断过（哪怕告警被去重吞掉了、断线时刻又没被采样到），稳定计时要重来
    drops_seen: u64,
}

impl AutoResume {
    /// 一次新的系统自停开始。`wait` = 能自动恢复的话条件要连续满足多少毫秒；`None` = 有不能自动恢复的原因
    fn arm(&mut self, wait: Option<i64>) {
        self.eligible = wait.is_some();
        self.wait_ms = wait.unwrap_or(0);
        self.healthy_since = None;
    }
    /// 已经在系统自停期间，又来了新的原因：不能自动恢复的原因让它从此不再自动恢复，要求更长的把等待时间拉长，稳定计时都重来
    fn more_reasons(&mut self, wait: Option<i64>) {
        self.eligible &= wait.is_some();
        self.wait_ms = self.wait_ms.max(wait.unwrap_or(0));
        self.healthy_since = None;
    }
}

/// 实盘 Bot 当天已实现盈亏的存档：单日亏损熔断是按全天累计算的，进程重启不能把它清零
/// （否则触发熔断之后，停一下再启动就又能满额交易了）。放在 `runtime_settings` 里，键是 `risk_day:<bot id>`。
/// 只有实盘存：纸面的模拟账户重启本来就是全新的，权益和持仓都重来，已实现也该重来。
#[derive(Serialize, Deserialize)]
struct RiskDay {
    /// 美东日期序号（`moi_strategy::et_day_key`）
    day: i64,
    realized_usd: f64,
}

fn risk_day_key(bot_id: i64) -> String {
    format!("risk_day:{bot_id}")
}

/// 读存档：不是今天的、坏掉的、数值不是有限数的都当没有
fn load_risk_day(persist: &Persist, bot_id: i64, today: i64) -> Option<f64> {
    let raw = persist.read_setting(&risk_day_key(bot_id))?;
    let d: RiskDay = serde_json::from_str(&raw).ok()?;
    (d.day == today && d.realized_usd.is_finite()).then_some(d.realized_usd)
}

/// lot 集合的版本号：开仓、平仓、**部分平仓**（数量变了）都会让它加一。
/// 不能只看 lot 的个数：部分平仓之后个数不变、数量变了，库里的数量就是旧的，重启对账会把它当成持仓不一致。
fn lots_key(r: &Runner) -> u64 {
    r.trader.lots_version()
}

fn live_status(l: &Option<LiveRun>) -> Option<LiveStatus> {
    l.as_ref().map(|l| {
        let hl_up = l.health.hl_stream_up.load(std::sync::atomic::Ordering::Relaxed);
        let lt_up = l.health.lighter_stream_up.load(std::sync::atomic::Ordering::Relaxed);
        LiveStatus {
            clamps: l.clamps.clone(),
            lighter_stream_up: lt_up,
            hl_stream_up: hl_up,
            streams: vec![
                StreamHealth { venue: "hyperliquid".into(), required: false, up: hl_up },
                StreamHealth { venue: "lighter".into(), required: true, up: lt_up },
            ],
            startup_issues: l.issues.clone(),
            auto_pause: l.auto_pause.clone(),
        }
    })
}

/// 60 秒内拒单达到这个数就自动暂停（交易所在拒我们的单，继续发只会越发越乱）
const REJECT_PAUSE_COUNT: usize = 3;
const REJECT_WINDOW_MS: i64 = 60_000;

/// 实盘每个循环要做的账：lot 变了就落库、意图序号高水位、网关告警与连续拒单触发自动暂停。
fn live_bookkeeping(l: &mut LiveRun, runner: &mut Runner, persist: &Persist, bot_id: i64, pair_ids: &[i64], now: i64) {
    // 1) lot 状态：变了就写（带稳定 market_pair_id，写库不能丢，见 `Persist::write`）
    let key = lots_key(runner);
    if key != l.lots_key {
        l.lots_key = key;
        let json = runner.trader.lots_json_with_ids(pair_ids);
        persist.write("实盘 lot", move |s| s.put_bot_lots(bot_id, now, &json));
    }
    // 1b) 今天已实现盈亏：变了就写（日期还没 tick 出来时不写）
    let (day, realized) = (runner.trader.risk.day_key(), runner.trader.risk.realized_today_usd);
    if day != 0 && (day, realized.to_bits()) != l.risk_day_written {
        l.risk_day_written = (day, realized.to_bits());
        if let Ok(json) = serde_json::to_string(&RiskDay { day, realized_usd: realized }) {
            let key = risk_day_key(bot_id);
            persist.write("当日已实现盈亏", move |s| s.set_setting(&key, &json));
        }
    }
    // 2) 意图序号高水位：每 5 秒记一次
    if now - l.hwm_at >= 5_000 {
        l.hwm_at = now;
        let (acc, hw) = (l.lt_account_id, runner.trader.intent_high_water());
        persist.write("意图序号", move |s| s.note_intent_high_water(acc, hw, now));
    }
    // 4) 自动暂停：网关告警（私有流断开、持仓轮询连续失败…）和连续拒单
    let gw_reasons: Vec<String> = std::mem::take(&mut runner.gw_alerts).into_iter().filter(|(lv, _)| *lv != AlertLevel::P2).map(|(_, m)| m).collect();
    // 能不能自动恢复、条件要连续满足多久（毫秒）：`None` = 不能。连接问题（连上就好）等 `auto_resume_secs`；交易所的暂时性限制等它的
    // `TRANSIENT_WAIT_FACTOR` 倍；别的原因（别的拒单、全撤失败…）说明“交易所里的状态可能不对”，必须人工
    let link_ms = l.limits.auto_resume_secs.max(0) * 1000;
    let transient_ms = link_ms * TRANSIENT_WAIT_FACTOR;
    let mut wait: Option<i64> = Some(link_ms);
    if !gw_reasons.iter().all(|m| moi_live::is_link_alert(m)) {
        wait = None;
    }
    let mut reasons = gw_reasons;
    let notes = runner.trader.take_reject_notes();
    // 交易所明说“现在不收这种单”：不用攒到 3 次，第一次就停，别再往限制期里送单（那几秒里的单结果还可能是“超时、未知”）
    let new_transient = notes.iter().any(|n| n.transient);
    for n in notes {
        l.reject_times.push_back((now, n.transient));
        l.last_reject = n.reason;
    }
    while l.reject_times.front().is_some_and(|(t, _)| now - t > REJECT_WINDOW_MS) {
        l.reject_times.pop_front();
    }
    if l.reject_times.len() >= REJECT_PAUSE_COUNT || new_transient {
        let (n, all_transient) = (l.reject_times.len(), l.reject_times.iter().all(|(_, tr)| *tr));
        l.reject_times.clear();
        if all_transient {
            reasons.push(format!("交易所暂时性限制导致拒单（{}）", l.last_reject));
            wait = wait.map(|w| w.max(transient_ms));
        } else {
            reasons.push(format!("{} 秒内被拒单 {n} 次", REJECT_WINDOW_MS / 1000));
            wait = None;
        }
    }
    if !reasons.is_empty() && !runner.trader.risk.paused() {
        runner.control(Control::Pause, now);
        l.auto_pause = Some(reasons.join("；"));
        l.auto_resume.arm(wait);
        let tail = match (l.limits.auto_resume_secs, wait) {
            (secs, Some(w)) if secs > 0 && w > link_ms => format!("；约 {} 秒后会自动恢复交易（前提是连接正常、期间没有再被交易所拒）", w / 1000),
            (secs, Some(w)) if secs > 0 => format!("；连接恢复并连续稳定 {} 秒后会自动恢复交易", w / 1000),
            _ => "；需要人工恢复交易".to_string(),
        };
        runner.log.push(TradeEvent::Alert { level: "P1", msg: format!("已自动暂停开仓（已有仓位照常管理）：{}{tail}", reasons.join("；")) });
        flush_events(runner, persist, bot_id, now);
    } else if !reasons.is_empty() && l.auto_pause.is_some() {
        // 已经是系统自停：又来了新的原因。能自动恢复的只让等待重新计时（要求更长的把等待拉长）；别的原因并进说明里，并且从此不再自动恢复
        l.auto_resume.more_reasons(wait);
        if wait.is_none() {
            if let Some(p) = l.auto_pause.as_mut() {
                p.push_str(&format!("；{}", reasons.join("；")));
            }
        }
    }
    // 5) 自动恢复：自停的原因消失并稳定之后，系统自己恢复交易
    try_auto_resume(l, runner, persist, bot_id, now);
}

/// 把 runner 里攒着的事件落库
fn flush_events(runner: &mut Runner, persist: &Persist, bot_id: i64, now: i64) {
    let events: Vec<NewBotEvent> = std::mem::take(&mut runner.log).iter().map(|e| to_event(bot_id, now, e)).collect();
    persist.bot_events(events);
}

/// 系统自停（`auto_pause`）之后的自动恢复。条件全部满足并连续保持 `AutoResume::wait_ms`（连接问题 = `auto_resume_secs` 秒，
/// 交易所暂时性限制 = 它的 `TRANSIENT_WAIT_FACTOR` 倍）才恢复：
/// - 自停的原因全是连接类或交易所的暂时性限制，没有被别的原因（别的拒单、全撤失败）或人工操作取消资格；
/// - Lighter 私有订单流连着、自停以来没再断过，Lighter / Hyperliquid 持仓轮询没有处在连续失败里；
/// - 交易核心没有 kill、没有冻结的 lane、守护没有在处理或冻结敞口、不在平仓停机里（`Trader::auto_resume_blocker`）。
///   持仓和 lot 对不上时交易核心会冻结 lane，所以“对账一致”就是靠这一条：重连后的持仓快照和轮询会先进来，稳定期里有足够的轮询次数；
/// - 1 小时内自动恢复不超过 `AUTO_RESUME_MAX_PER_HOUR` 次，超了就停在暂停等人，并告警一次。
fn try_auto_resume(l: &mut LiveRun, runner: &mut Runner, persist: &Persist, bot_id: i64, now: i64) {
    use std::sync::atomic::Ordering::Relaxed;
    let drops = l.health.lighter_stream_drops.load(Relaxed);
    if drops != l.auto_resume.drops_seen {
        l.auto_resume.drops_seen = drops;
        l.auto_resume.healthy_since = None;
    }
    let Some(why) = l.auto_pause.clone() else {
        l.auto_resume.healthy_since = None;
        return;
    };
    if !runner.trader.risk.paused() {
        // 已经不是暂停了（别的路径恢复的）：自停标记作废
        l.auto_pause = None;
        l.auto_resume.healthy_since = None;
        return;
    }
    let secs = l.limits.auto_resume_secs;
    if secs <= 0 || !l.auto_resume.eligible {
        return;
    }
    let h = &l.health;
    let link_ok = h.lighter_stream_up.load(Relaxed) && !h.lighter_poll_failing.load(Relaxed) && !h.hl_poll_failing.load(Relaxed);
    if !link_ok || !l.issues.is_empty() || runner.trader.auto_resume_blocker().is_some() {
        l.auto_resume.healthy_since = None;
        return;
    }
    let since = *l.auto_resume.healthy_since.get_or_insert(now);
    if now - since < l.auto_resume.wait_ms.max(secs * 1000) {
        return;
    }
    let ar = &mut l.auto_resume;
    while ar.history.front().is_some_and(|t| now - t > AUTO_RESUME_WINDOW_MS) {
        ar.history.pop_front();
    }
    if ar.history.len() >= AUTO_RESUME_MAX_PER_HOUR {
        ar.eligible = false;
        runner.log.push(TradeEvent::Alert {
            level: "P1",
            msg: format!("1 小时内已经自动恢复 {AUTO_RESUME_MAX_PER_HOUR} 次又被系统暂停：连接在反复抖动，这次不再自动恢复，请人工检查后恢复交易（暂停原因：{why}）"),
        });
        flush_events(runner, persist, bot_id, now);
        return;
    }
    runner.control(Control::Resume, now);
    if runner.trader.risk.paused() {
        // 交易核心不让恢复（`Control::Resume` 的理由已经记进事件了）：不要反复试，交给人
        l.auto_resume.eligible = false;
        flush_events(runner, persist, bot_id, now);
        return;
    }
    l.auto_resume.history.push_back(now);
    l.auto_resume.eligible = false;
    l.auto_resume.healthy_since = None;
    l.auto_pause = None;
    let nth = l.auto_resume.history.len();
    runner.log.push(TradeEvent::Control(format!("系统自动恢复交易：连接已恢复并连续稳定 {secs} 秒，没有 kill、冻结或未处理的敞口（1 小时内第 {nth} 次，上限 {AUTO_RESUME_MAX_PER_HOUR} 次）。此前的自停原因：{why}")));
    runner.log.push(TradeEvent::Alert { level: "P2", msg: format!("已自动恢复交易（此前被系统暂停：{why}）") });
    flush_events(runner, persist, bot_id, now);
}

enum Step {
    Live,
    Event(moi_core::Event),
    Cmd(BotCmd),
    Tick,
}

#[allow(clippy::too_many_lines)]
async fn run(spec: BotSpec, live_attach: Option<LiveAttach>, mut sub: Subscription, persist: Persist, mut cmd_rx: mpsc::UnboundedReceiver<BotCmd>, snap_tx: Arc<watch::Sender<Arc<BotSnapshot>>>) {
    let ids: Vec<i64> = spec.pairs.iter().map(|p| p.built.market_pair_id).collect();
    let kinds: Vec<_> = spec.pairs.iter().map(|p| p.built.meta.session_kind).collect();
    let local_of = |pid: i64| ids.iter().position(|x| *x == pid).map(|i| i as u16);

    let mut running = spec.params.clone();
    let mut risk = spec.risk.clone();
    let mut runner = build_runner(&running, &risk, spec.algo, spec.first_leg, &spec.paper, &spec.pairs, &spec.calendar, live_attach.as_ref().map(|a| &a.lane));
    runner.collect_engine_outputs();

    let now0 = moi_core::now_wall_ms();
    // 实盘：先接上网关，再恢复 lot、做启动对账。顺序很重要——对账发现不一致会冻结 lane，而冻结必须在任何交易发生之前
    let mut live: Option<LiveRun> = None;
    let mut live_wakeup: Option<Arc<tokio::sync::Notify>> = None;
    if let Some(att) = live_attach {
        let LiveAttach { sink, wakeup, positions, margins, leverage_errors, intent_base, lt_account_id, limits, health, clamps, restored_lots, .. } = att;
        live_wakeup = wakeup;
        // 序号必须在产生任何意图之前设好：见 `Store::reserve_intent_base`
        runner.trader.set_intent_base(intent_base);
        let today = moi_strategy::et_day_key(now0);
        let risk_day_restored = load_risk_day(&persist, spec.bot_id, today);
        if let Some(usd) = risk_day_restored {
            runner.trader.restore_day_pnl(today, usd);
            runner.log.push(TradeEvent::Control(format!("已恢复今天（美东）已实现盈亏 {usd:+.2} 美元：单日亏损熔断按全天累计算，重启不会把它清零")));
        }
        let mut lot_restore_issues = Vec::new();
        if let Some(json) = restored_lots.as_deref() {
            let (n, restore_issues) = runner.trader.restore_lots_json_with_ids(json, &ids);
            lot_restore_issues = restore_issues;
            if n > 0 {
                runner.log.push(TradeEvent::Control(format!("已恢复 {n} 个 lot：下面的启动对账会核对它们和交易所持仓是否一致")));
            }
        }
        for e in &leverage_errors {
            runner.log.push(TradeEvent::Alert { level: "P1", msg: e.clone() });
        }
        for (lane, venue, view) in margins {
            runner.trader.on_margin(lane, venue, view);
        }
        let mut issues = runner.trader.reconcile_startup(&positions);
        issues.extend(lot_restore_issues);
        for i in &issues {
            runner.log.push(TradeEvent::Alert { level: "P0", msg: format!("启动对账不一致：{i}") });
        }
        if issues.is_empty() {
            runner.log.push(TradeEvent::Control("启动对账通过：交易所持仓和 lot 一致。Bot 处于暂停状态，请人工确认后恢复交易".into()));
        } else {
            runner.log.push(TradeEvent::Alert { level: "P0", msg: "存在来历不明的持仓：相关 lane 已冻结，请人工处理（去交易所平掉或确认）后再解冻".into() });
        }
        runner.live = Some(sink);
        // 启动清理：撤掉这条 lane 在 Hyperliquid 上带本程序前缀、但不在订单表里的残留挂单（上次崩溃留下的）。手工单不碰。
        if let Some(l) = runner.live.as_mut() {
            l.submit(&Command::CancelAll { lane: LaneId(0), venue: Venue::Hyperliquid, pair: None }, now0);
        }
        live = Some(LiveRun { limits, health, lt_account_id, clamps, issues, lots_key: lots_key(&runner), hwm_at: now0, reject_times: VecDeque::new(), last_reject: String::new(), risk_day_written: risk_day_restored.map_or((0, 0), |usd| (moi_strategy::et_day_key(now0), usd.to_bits())), auto_pause: None, auto_resume: AutoResume::default() });
    }
    // 持久化的 kill 和全局停用：重启不能悄悄解除
    if spec.kill_level > 0 {
        runner.control(Control::Kill(spec.kill_level), now0);
    }
    for pid in &spec.disabled_pairs {
        if let Some(i) = local_of(*pid) {
            runner.control(Control::DisablePair(i), now0);
        }
    }
    // 估计器恢复：省掉每次重启后 30 分钟的预热（估计器是行情的函数，和仓位无关，所以纸面重启可以恢复）
    for (i, id) in ids.iter().enumerate() {
        let hash = estimator_hash(&running.strategy, kinds[i]);
        if let Some(j) = persist.load_estimator(SCOPE_BOT, spec.bot_id, *id, &hash, now0) {
            let _ = runner.engine.restore_estimator(i, &j);
        }
    }
    let flush_log = |runner: &mut Runner, persist: &Persist, now: i64| {
        let events: Vec<NewBotEvent> = std::mem::take(&mut runner.log).iter().map(|e| to_event(spec.bot_id, now, e)).collect();
        persist.bot_events(events);
        runner.alerts.clear(); // 已经以 TradeEvent::Alert 的形式进了 log
    };
    flush_log(&mut runner, &persist, now0);

    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_publish = 0i64;
    let mut data_outages = crate::data_outage::DataOutages::default();
    let mut last_tick = now0;
    let mut lag = 0i64;
    let mut pending: Vec<String> = Vec::new();
    let mut version = spec.template_version;
    let mut stopping: Option<(Instant, oneshot::Sender<StopOutcome>)> = None;

    // 体检的“多久没动静”要跨快照记：快照闭包只拿共享引用，所以用原子量
    let ready_since = AtomicI64::new(0);
    let trades_seen = AtomicU64::new(0);
    let last_trade = AtomicI64::new(now0);
    let snapshot = |runner: &Runner, now: i64, lag: i64, version: i64, pending: &[String], dropped: u64, live: Option<LiveStatus>| {
        let trading = runner.trader.snapshot(&runner.engine, now);
        let pairs: Vec<PairSnapshot> = runner.engine.views(now).into_iter().enumerate().map(|(i, view)| PairSnapshot { market_pair_id: ids[i], view }).collect();
        let mut hl = health::assess(&pairs, &trading.disabled);
        // 开 / 平过仓就重新计时；刚进入“可开仓”（恢复交易、休市结束、行情恢复）也从现在起算，不拿很久以前的成交去判断“没动静”
        let trades = runner.trader.stats.lots_opened + runner.trader.stats.lots_closed;
        if trades != trades_seen.swap(trades, Ordering::Relaxed) {
            last_trade.store(now, Ordering::Relaxed);
        }
        if hl.pairs_ready > 0 && runner.trader.risk.allows_open() {
            if ready_since.load(Ordering::Relaxed) == 0 {
                ready_since.store(now, Ordering::Relaxed);
            }
            hl.idle_since_ms = Some(ready_since.load(Ordering::Relaxed).max(last_trade.load(Ordering::Relaxed)));
        } else {
            ready_since.store(0, Ordering::Relaxed);
        }
        BotSnapshot {
            bot_id: spec.bot_id,
            strategy_kind: "spread_arb",
            state: "running",
            error: None,
            ts_ms: now,
            tick_lag_ms: lag,
            dropped_events: dropped,
            version,
            pending_restart: pending.to_vec(),
            paused: runner.trader.risk.paused(),
            kill: format!("{:?}", runner.trader.risk.kill()),
            notional_usd: runner.trader.open_notional_usd(),
            engine: runner.engine.health(),
            trading: Some(trading),
            pairs,
            health: hl,
            live,
            core_snapshot: None,
        }
    };

    loop {
        let step = tokio::select! {
            biased;
            _ = async {
                match live_wakeup.as_ref() {
                    Some(n) => n.notified().await,
                    None => std::future::pending().await,
                }
            } => Step::Live,
            cmd = cmd_rx.recv() => match cmd { Some(c) => Step::Cmd(c), None => break },
            _ = tick.tick() => Step::Tick,
            ev = sub.rx.recv() => match ev { Some(ev) => Step::Event(ev), None => break },
        };
        let now = moi_core::now_wall_ms();
        let dropped = sub.dropped();
        let mut finish: Option<StopOutcome> = None;
        let mut stop_reply: Option<oneshot::Sender<StopOutcome>> = None;
        let result = catch_unwind(AssertUnwindSafe(|| match step {
            Step::Live => {
                runner.poll_live(now);
                None
            }
            Step::Event(ev) => {
                runner.market(&ev);
                None
            }
            Step::Cmd(c) => {
                match c {
                    BotCmd::Resume { reply } if runner.trader.auto_resume_blocker() == Some("正在平仓停机") => {
                        let _ = reply.send(Err("恢复被拒：正在停止前平仓；待平完后重试停止".into()));
                    }
                    BotCmd::Resume { reply } if live.as_ref().is_some_and(|l| !l.health.lighter_stream_up.load(std::sync::atomic::Ordering::Relaxed)) => {
                        // Lighter 下单的结果只来自私有订单流：没连上就看不到成交，不能恢复交易
                        let _ = reply.send(Err("恢复被拒：Lighter 私有订单流还没有连上（下单结果会看不见）。等连上再试".into()));
                    }
                    BotCmd::Resume { reply } => {
                        runner.control(Control::Resume, now);
                        let r = if runner.trader.risk.paused() { Err(format!("恢复被拒：kill 级别是 {:?}，先解除 kill", runner.trader.risk.kill())) } else { Ok(()) };
                        if r.is_ok() {
                            // 人已经接手并恢复了：系统自停的标记作废
                            if let Some(l) = live.as_mut() {
                                l.auto_pause = None;
                            }
                        }
                        let _ = reply.send(r);
                    }
                    BotCmd::Pause => {
                        runner.control(Control::Pause, now);
                        // 人亲手暂停的：不再是“系统自停”，更不能被自动恢复推翻
                        if let Some(l) = live.as_mut() {
                            l.auto_pause = None;
                        }
                    }
                    BotCmd::Kill(n) => {
                        runner.control(Control::Kill(n), now);
                        if let Some(l) = live.as_mut() {
                            l.auto_resume.eligible = false;
                        }
                    }
                    BotCmd::ClearKill => {
                        runner.control(Control::ClearKill, now);
                        if let Some(l) = live.as_mut() {
                            l.auto_resume.eligible = false;
                        }
                    }
                    BotCmd::DisablePair(pid) => {
                        if let Some(i) = local_of(pid) {
                            runner.control(Control::DisablePair(i), now);
                        }
                    }
                    BotCmd::EnablePair(pid) => {
                        if let Some(i) = local_of(pid) {
                            runner.control(Control::EnablePair(i), now);
                        }
                    }
                    BotCmd::Unfreeze(pid) => {
                        if let Some(i) = local_of(pid) {
                            runner.control(Control::Unfreeze { lane: LaneId(0), pair: i }, now);
                        }
                        // 出过要人解冻的事：之后由人决定什么时候恢复，不再自动恢复
                        if let Some(l) = live.as_mut() {
                            l.auto_resume.eligible = false;
                        }
                        // lane 不再冻结了：启动对账留下的问题清单作废，别在界面上一直挂着
                        if let Some(l) = live.as_mut() {
                            if !runner.trader.lane_frozen(LaneId(0)) {
                                l.issues.clear();
                            }
                        }
                    }
                    BotCmd::SetParams { version: v, params } => {
                        let (mut merged, pend) = apply_hot(&running, &params);
                        if let Some(s) = &spec.sizing { s.apply(&mut merged); }
                        // 实盘：模板怎么改，守护间隔下限都不能被绕过
                        if let Some(l) = &live {
                            clamp_params(&mut merged, &l.limits);
                        }
                        runner.engine.set_params(merged.strategy.clone());
                        runner.trader.set_params(TradeParams { risk: risk.clone(), ..merged.trade.clone() });
                        running = merged;
                        version = v;
                        pending = pend;
                    }
                    BotCmd::SetRawParams { .. } | BotCmd::InjectSignal(_) => {}
                    BotCmd::SetRisk(l) => {
                        risk = *l;
                        if let Some(lv) = &live {
                            clamp_risk(&mut risk, &lv.limits);
                        }
                        runner.trader.set_params(TradeParams { risk: risk.clone(), ..runner.trader.p.clone() });
                    }
                    BotCmd::SetExternal(usd) => runner.trader.set_external_notional(usd),
                    BotCmd::Stop { flatten, reply } => {
                        if flatten {
                            // 在途的 E1 第一腿尚未形成 lot，也必须由守护和停机流程接管，直到订单与两所持仓都归零。
                            runner.control(Control::Pause, now);
                            runner.control(Control::Flatten, now);
                            stop_reply = Some(reply);
                        } else {
                            finish = Some(StopOutcome { flat: runner.trader.stop_flat(&runner.engine, now), open_lots: runner.trader.port.lot_count() });
                            stop_reply = Some(reply);
                        }
                    }
                }
                Some(snapshot(&runner, now, lag, version, &pending, dropped, live_status(&live)))
            }
            Step::Tick => {
                lag = (now - last_tick - TICK.as_millis() as i64).max(0);
                last_tick = now;
                if let Some(l) = &live {
                    runner.trader.set_lighter_external_positions(l.health.lighter_external_positions.load(std::sync::atomic::Ordering::Relaxed));
                    runner.trader.set_hl_external_positions(l.health.hl_external_positions.load(std::sync::atomic::Ordering::Relaxed));
                }
                runner.tick(now);
                (now - last_publish >= PUBLISH_EVERY_MS).then(|| {
                    last_publish = now;
                    let s = snapshot(&runner, now, lag, version, &pending, dropped, live_status(&live));
                    for pair in &s.pairs {
                        if !pair.view.enabled { data_outages.clear(pair.market_pair_id); continue; }
                        let failed = pair.view.checks.iter().find(|c| !c.ok && matches!(c.code, "LINK" | "FRESH_A" | "DEPTH_A_FRESH" | "FRESH_B" | "BOOK"));
                        let (issue, alert_after_ms) = match failed {
                            None => (None, 30_000),
                            Some(c) => {
                                // 交易所 WS 仍在活跃收帧、只是单品种清淡无盘口变动时，放宽到 3 分钟再告警；
                                // 真正的断线、整所停流或盘口不同步仍按 30 秒告警。
                                let quiet_only = match c.code {
                                    "FRESH_A" | "DEPTH_A_FRESH" => runner.engine.venue_feed_alive(Venue::Hyperliquid, now),
                                    "FRESH_B" => runner.engine.venue_feed_alive(Venue::Lighter, now),
                                    _ => false,
                                };
                                let threshold = if quiet_only { 180_000 } else { 30_000 };
                                (Some(format!("{} {}", c.code, c.detail)), threshold)
                            }
                        };
                        if let Some(event) = data_outages.observe_after(pair.market_pair_id, &pair.view.symbol, issue.as_deref(), now, alert_after_ms) {
                            runner.log.push(event);
                        }
                    }
                    s
                })
            }
        }));
        match result {
            Ok(Some(s)) => {
                let _ = snap_tx.send(Arc::new(s));
            }
            Ok(None) => {}
            Err(p) => {
                let msg = panic_message(p.as_ref());
                tracing::error!("Bot {} panic：{msg}", spec.name);
                persist.bot_events(vec![NewBotEvent { bot_id: spec.bot_id, ts: now, kind: "Alert".into(), level: "alert".into(), json: serde_json::json!({"Alert": {"level": "P0", "msg": format!("Bot 引擎 panic，已停止：{msg}{}", if live.is_some() { LIVE_CRASH_TAIL } else { "" })}}).to_string() }]);
                let mut s = (**snap_tx.borrow()).clone();
                s.state = "error";
                s.error = Some(format!("引擎异常停止：{msg}"));
                s.ts_ms = now;
                let _ = snap_tx.send(Arc::new(s));
                return;
            }
        }
        flush_log(&mut runner, &persist, now);
        if let Some(l) = live.as_mut() {
            live_bookkeeping(l, &mut runner, &persist, spec.bot_id, &ids, now);
        }
        for o in std::mem::take(&mut runner.outs) {
            match o {
                EngineOut::Feed(FeedCmd::Resync { pair }) => {
                    sub.resync(pair);
                }
                EngineOut::Bar(b) => {
                    if let Some(id) = ids.get(b.pair as usize) {
                        persist.bar(crate::persist::BarOwner::Bot(spec.bot_id), bar_row(*id, &b));
                    }
                }
                EngineOut::State { pair, ts_ms, json } => {
                    if let (Some(id), Some(kind)) = (ids.get(pair as usize), kinds.get(pair as usize)) {
                        persist.estimator(SCOPE_BOT, spec.bot_id, *id, ts_ms, json, estimator_hash(&running.strategy, *kind));
                    }
                }
                EngineOut::Session { .. } => {}
            }
        }
        // 停止流程：flatten 要等到没有未平 lot（或超时）才真正结束
        if let Some(r) = stop_reply {
            stopping = Some((Instant::now(), r));
        }
        if let Some((since, _)) = &stopping {
            let streams_ok = live.as_ref().is_none_or(|l| {
                use std::sync::atomic::Ordering::Relaxed;
                !l.health.lighter_poll_failing.load(Relaxed)
                    && !l.health.hl_poll_failing.load(Relaxed)
            });
            let flat = streams_ok && runner.trader.stop_flat(&runner.engine, now);
            if finish.is_none() && flat {
                finish = Some(StopOutcome { flat: true, open_lots: 0 });
            } else if finish.is_none() && since.elapsed() > FLATTEN_TIMEOUT {
                // 平仓未确认时把结果回给调用方，但 actor 留着继续守护和尝试平仓。
                // 用户可以稍后重试停止；账户占用不能提前释放。
                if let Some((_, reply)) = stopping.take() {
                    let _ = reply.send(StopOutcome { flat: false, open_lots: runner.trader.port.lot_count() });
                }
                runner.log.push(TradeEvent::Alert { level: "P1", msg: "停止前平仓尚未确认；Bot 保持运行并继续尝试，稍后可重试停止".into() });
            }
        }
        if let Some(out) = finish {
            if let Some(l) = live.as_mut() {
                // 停止前把最终的 lot 和意图序号写下来：下次启动要靠它们对账、避免序号复用
                l.lots_key = u64::MAX;
                live_bookkeeping(l, &mut runner, &persist, spec.bot_id, &ids, now);
                let (acc, hw) = (l.lt_account_id, runner.trader.intent_high_water());
                persist.write("意图序号", move |s| s.note_intent_high_water(acc, hw, now));
            }
            if let Some((_, reply)) = stopping.take() {
                let _ = reply.send(out);
            }
            break;
        }
    }
    let mut s = (**snap_tx.borrow()).clone();
    s.state = "stopped";
    s.ts_ms = moi_core::now_wall_ms();
    let _ = snap_tx.send(Arc::new(s));
}

/// 单所方向性纸面 Bot 启动规格。
pub struct DirectionalBotSpec {
    pub bot_id: i64,
    pub strategy_id: i64,
    pub strategy_kind: &'static str,
    pub template_version: i64,
    pub params: moi_trader::DirectionalParams,
    pub raw_params: serde_json::Value,
    pub risk: RiskLimits,
    pub paper: PaperCfg,
    pub subs: Vec<crate::hub::SingleMarketSub>,
    pub targets: Vec<moi_trader::DirectionalTarget>,
    pub metas: Vec<moi_sim::SingleMarketMeta>,
    pub kill_level: u8,
    pub venues: Vec<String>,
}

async fn run_directional(
    spec: DirectionalBotSpec,
    mut sub: Subscription,
    persist: Persist,
    mut cmd_rx: mpsc::UnboundedReceiver<BotCmd>,
    snap_tx: Arc<watch::Sender<Arc<BotSnapshot>>>,
) {
    let kind = spec.strategy_kind;
    let core: Box<dyn moi_strategy_api::BotCore> = if kind == "agent_signal" {
        let p: moi_trader::AgentSignalParams = serde_json::from_value(spec.raw_params.clone()).unwrap_or_default();
        Box::new(moi_trader::AgentSignalCore::new(p, spec.targets.clone(), spec.risk.clone()))
    } else {
        Box::new(moi_trader::DirectionalCore::new(spec.params.clone(), spec.targets.clone(), spec.risk.clone()))
    };
    let books = moi_sim::SingleVenueBooks::new(spec.metas.clone());
    let mut runner = moi_sim::CoreRunner::new(core, books, spec.paper.sim());
    let mut risk = spec.risk.clone();
    let mut external_notional = 0.0_f64;
    let mut version = spec.template_version;
    let mut pending: Vec<String> = Vec::new();
    let now0 = moi_core::now_wall_ms();
    if spec.kill_level > 0 {
        runner.control(moi_strategy_api::CoreControl::Kill(spec.kill_level), now0);
    }

    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_pub = 0i64;
    let mut stopping: Option<(Instant, oneshot::Sender<StopOutcome>)> = None;

    let make_snap = |runner: &moi_sim::CoreRunner, now: i64, lag: i64, dropped: u64, version: i64, pending: &[String]| {
        let cs = runner.snapshot(now);
        BotSnapshot {
            bot_id: spec.bot_id,
            strategy_kind: spec.strategy_kind,
            state: "running",
            error: None,
            ts_ms: now,
            tick_lag_ms: lag,
            dropped_events: dropped,
            version,
            pending_restart: pending.to_vec(),
            paused: cs.paused,
            kill: cs.kill.clone(),
            notional_usd: cs.notional_usd,
            engine: EngineHealth::default(),
            trading: None,
            pairs: vec![],
            health: BotHealth::default(),
            live: None,
            core_snapshot: Some(cs),
        }
    };

    loop {
        let step = tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                let now = moi_core::now_wall_ms();
                catch_unwind(AssertUnwindSafe(|| {
                    match cmd {
                        BotCmd::Resume { reply } => {
                            let cs = runner.snapshot(now);
                            if cs.kill != "None" {
                                let _ = reply.send(Err(format!("kill 级别为 {}，先解除 kill", cs.kill)));
                            } else {
                                runner.control(moi_strategy_api::CoreControl::Resume, now);
                                let _ = reply.send(Ok(()));
                            }
                        }
                        BotCmd::Pause => runner.control(moi_strategy_api::CoreControl::Pause, now),
                        BotCmd::Kill(lv) => runner.control(moi_strategy_api::CoreControl::Kill(lv), now),
                        BotCmd::ClearKill => runner.control(moi_strategy_api::CoreControl::ClearKill, now),
                        BotCmd::DisablePair(p) => runner.control(moi_strategy_api::CoreControl::DisableTarget(p as u16), now),
                        BotCmd::EnablePair(p) => runner.control(moi_strategy_api::CoreControl::EnableTarget(p as u16), now),
                        BotCmd::Unfreeze(_) | BotCmd::SetParams { .. } => {}
                        BotCmd::SetRawParams { version: v, params } => {
                            if let Ok(pend) = runner.apply_hot_params(&params) {
                                version = v;
                                pending = pend;
                            }
                        }
                        BotCmd::InjectSignal(v) => {
                            runner.control(moi_strategy_api::CoreControl::InjectSignal(v), now);
                        }
                        BotCmd::SetRisk(l) => {
                            risk = *l;
                            runner.set_global_risk(risk.clone(), external_notional);
                        }
                        BotCmd::SetExternal(usd) => {
                            external_notional = usd;
                            runner.set_global_risk(risk.clone(), external_notional);
                        }
                        BotCmd::Stop { flatten, reply } => {
                            if flatten {
                                runner.control(moi_strategy_api::CoreControl::Flatten, now);
                                if runner.stop_flat(now) {
                                    let _ = reply.send(StopOutcome { flat: true, open_lots: 0 });
                                    return true;
                                }
                                stopping = Some((Instant::now(), reply));
                            } else {
                                let open = runner.snapshot(now).open_positions;
                                let _ = reply.send(StopOutcome { flat: open == 0, open_lots: open });
                                return true;
                            }
                        }
                    }
                    false
                }))
            }
            ev = sub.rx.recv() => {
                let Some(ev) = ev else { break };
                catch_unwind(AssertUnwindSafe(|| {
                    runner.market(&ev);
                    false
                }))
            }
            _ = tick.tick() => {
                let t0 = Instant::now();
                let now = moi_core::now_wall_ms();
                catch_unwind(AssertUnwindSafe(|| {
                    runner.tick(now);
                    let lag = t0.elapsed().as_millis() as i64;
                    let evs = runner.drain_events();
                    if !evs.is_empty() {
                        let rows: Vec<NewBotEvent> = evs
                            .into_iter()
                            .map(|v| {
                                let kind = v.as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_else(|| "Event".into());
                                let level = if kind == "Alert" { "alert" } else if kind == "Risk" { "warn" } else { "info" };
                                NewBotEvent { bot_id: spec.bot_id, ts: now, kind, level: level.into(), json: v.to_string() }
                            })
                            .collect();
                        persist.bot_events(rows);
                    }
                    if now - last_pub >= PUBLISH_EVERY_MS {
                        last_pub = now;
                        let _ = snap_tx.send(Arc::new(make_snap(&runner, now, lag, sub.dropped(), version, &pending)));
                    }
                    if let Some((since, _)) = &stopping {
                        if runner.stop_flat(now) || since.elapsed() >= FLATTEN_TIMEOUT {
                            if let Some((_, reply)) = stopping.take() {
                                let open = runner.snapshot(now).open_positions;
                                let _ = reply.send(StopOutcome { flat: open == 0, open_lots: open });
                            }
                            return true;
                        }
                    }
                    false
                }))
            }
        };
        match step {
            Ok(true) => break,
            Ok(false) => {}
            Err(p) => {
                let msg = format!("Bot 内部异常：{}", panic_message(&*p));
                tracing::error!("bot {} panic: {msg}", spec.bot_id);
                let _ = snap_tx.send(Arc::new(BotSnapshot {
                    bot_id: spec.bot_id,
                    strategy_kind: spec.strategy_kind,
                    state: "error",
                    error: Some(msg),
                    ts_ms: moi_core::now_wall_ms(),
                    tick_lag_ms: 0,
                    dropped_events: sub.dropped(),
                    version,
                    pending_restart: pending,
                    paused: true,
                    kill: "None".into(),
                    notional_usd: 0.0,
                    engine: EngineHealth::default(),
                    trading: None,
                    pairs: vec![],
                    health: BotHealth::default(),
                    live: None,
                    core_snapshot: None,
                }));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(state: &'static str) -> Arc<BotSnapshot> {
        Arc::new(BotSnapshot { bot_id: 1, strategy_kind: "spread_arb", state, error: None, ts_ms: 1, tick_lag_ms: 0, dropped_events: 0, version: 1, pending_restart: vec![], paused: true, kill: "None".into(), notional_usd: 0.0, engine: EngineHealth::default(), trading: None, pairs: vec![], health: BotHealth::default(), live: None, core_snapshot: None })
    }

    #[test]
    fn a_finished_task_never_shows_as_running() {
        // 任务还在：原样
        assert_eq!(corrected_snapshot(snap("running"), false).state, "running");
        // 任务没了、快照还写着运行中：它崩溃了
        let c = corrected_snapshot(snap("running"), true);
        assert_eq!(c.state, "error");
        assert!(c.error.is_some());
        // 正常停止（先写 stopped 再退出）和已经记过错的：不改
        assert_eq!(corrected_snapshot(snap("stopped"), true).state, "stopped");
        let mut e = (*snap("error")).clone();
        e.error = Some("引擎异常停止".into());
        assert_eq!(corrected_snapshot(Arc::new(e), true).error.as_deref(), Some("引擎异常停止"));
    }

    /// 当天已实现盈亏的存档：只认今天的、有限的、解析得了的
    #[test]
    fn the_saved_daily_pnl_is_only_trusted_for_today() {
        let (store, bot, persist) = supervised_store();
        let put = |v: &str| store.lock().set_setting(&risk_day_key(bot), v).unwrap();
        assert_eq!(load_risk_day(&persist, bot, 20_000), None, "没存过");
        put(&serde_json::to_string(&RiskDay { day: 20_000, realized_usd: -123.45 }).unwrap());
        assert_eq!(load_risk_day(&persist, bot, 20_000), Some(-123.45));
        assert_eq!(load_risk_day(&persist, bot, 20_001), None, "昨天的不算");
        assert_eq!(load_risk_day(&persist, bot + 1, 20_000), None, "别的 Bot 的不算");
        for bad in ["", "not json", "{}", r#"{"day":20000}"#, r#"{"day":20000,"realized_usd":null}"#] {
            put(bad);
            assert_eq!(load_risk_day(&persist, bot, 20_000), None, "{bad}");
        }
    }

    fn supervised_store() -> (crate::SharedStore, i64, Persist) {
        let store: crate::SharedStore = Arc::new(parking_lot::Mutex::new(moi_store::Store::open_memory().unwrap()));
        let bot = {
            let mut s = store.lock();
            let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
            s.create_bot(&moi_store::NewBot { name: "b".into(), note: String::new(), strategy_id: st.id, mode: "live".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into() }, &[], 1).unwrap().id
        };
        let persist = Persist::spawn(store.clone());
        (store, bot, persist)
    }

    /// actor 在循环里那层 `catch_unwind` 保护**之外** panic（建 runner / 恢复 lot / 启动对账 / 落库 / 实盘记账）：
    /// 以前任务悄悄消失，快照永远是“运行中”，一条事件也没有。现在监督任务把它记成“出错”并落一条 P0 告警
    #[tokio::test]
    async fn a_panic_outside_the_per_step_guard_is_recorded_as_a_failure_with_a_p0_alert() {
        let (store, bot, persist) = supervised_store();
        let snap_tx = Arc::new(watch::channel(snap("running")).0);
        let rx = snap_tx.subscribe();
        let inner = tokio::spawn(async { panic!("启动对账里出了岔子") });
        supervise(inner, snap_tx, persist.clone(), bot, true).await;
        let s = rx.borrow().clone();
        assert_eq!(s.state, "error");
        assert!(s.error.as_deref().unwrap().contains("启动对账里出了岔子"), "{:?}", s.error);
        // 落库线程是批量写的：等它刷出来
        let mut alerts = vec![];
        for _ in 0..40 {
            alerts = store.lock().recent_alert_events(10).unwrap();
            if !alerts.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        let j = &alerts[0].event.json;
        assert!(j.contains("P0") && j.contains("启动对账里出了岔子") && j.contains("真实持仓"), "实盘 Bot 的告警要提醒去核对持仓：{j}");
        assert!(alerts[0].live);
    }

    /// 循环里的保护已经记过错（快照是 error）：监督任务不重复记
    #[tokio::test]
    async fn a_panic_already_recorded_by_the_step_guard_is_not_recorded_twice() {
        let (store, bot, persist) = supervised_store();
        let mut already = (*snap("error")).clone();
        already.error = Some("引擎异常停止：x".into());
        let snap_tx = Arc::new(watch::channel(Arc::new(already)).0);
        let inner = tokio::spawn(async { panic!("x") });
        supervise(inner, snap_tx.clone(), persist, bot, false).await;
        assert_eq!(snap_tx.borrow().error.as_deref(), Some("引擎异常停止：x"));
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        assert!(store.lock().recent_alert_events(10).unwrap().is_empty());
    }

    /// 停止 Bot = abort 监督任务：它必须把 actor 一起带走，否则 actor 会成为没人管的孤儿继续发单
    #[tokio::test]
    async fn aborting_the_supervisor_takes_the_actor_with_it() {
        let (_store, bot, persist) = supervised_store();
        let snap_tx = Arc::new(watch::channel(snap("running")).0);
        let (alive_tx, alive_rx) = oneshot::channel::<()>();
        let inner = tokio::spawn(async move {
            let _alive = alive_tx; // actor 被丢弃时这个发送端随之释放
            std::future::pending::<()>().await;
        });
        let sup = tokio::spawn(supervise(inner, snap_tx, persist, bot, false));
        tokio::task::yield_now().await;
        sup.abort();
        tokio::time::timeout(std::time::Duration::from_secs(2), alive_rx).await.expect("actor 应当随监督任务一起被 abort").unwrap_err();
    }

    /// 告警级事件的类型必须都在 `ALERT_EVENT_KINDS` 里（通知靠它查），P2 和普通事件不算告警
    #[test]
    fn alert_level_events_are_exactly_the_kinds_the_notification_query_looks_for() {
        let of = |ev: TradeEvent| {
            let e = to_event(1, 1, &ev);
            (e.kind, e.level)
        };
        assert_eq!(of(TradeEvent::Alert { level: "P0", msg: "x".into() }), ("Alert".into(), "alert".into()));
        assert_eq!(of(TradeEvent::Alert { level: "P1", msg: "x".into() }), ("Alert".into(), "alert".into()));
        assert_eq!(of(TradeEvent::GuardFreeze { lane: 0, pair: 0, reason: "x".into() }), ("GuardFreeze".into(), "alert".into()));
        assert_eq!(of(TradeEvent::Alert { level: "P2", msg: "x".into() }).1, "warn");
        assert_eq!(of(TradeEvent::Risk("x".into())).1, "warn");
        assert_eq!(of(TradeEvent::Control("x".into())).1, "info");
        assert_eq!(of(TradeEvent::GuardResolved { lane: 0, pair: 0 }).1, "info");
        for k in ["Alert", "GuardFreeze"] {
            assert!(moi_store::ALERT_EVENT_KINDS.contains(&k));
        }
    }
}
