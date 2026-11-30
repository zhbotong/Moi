//! moi-runtime：把 Top 的纯逻辑（引擎、交易核心）放进 Moi 的进程里跑起来。
//!
//! - `hub`：共享的行情连接（按交易所实例一条 WebSocket，多个观察者 / bot 共用）；
//! - `monitor`：只出信号的监控 actor（一个策略模板观察的所有匹配对共用一个引擎）；
//! - `bot`：Bot actor（策略模板 + 匹配对的运行实例；纸面 = 模拟交易所，吃真实行情、不碰密钥、不下真单）；
//! - `pairs`：从「市场目录」里已确认的匹配对构造引擎入参（白名单，永不按名字自动匹配）；
//! - `persist`：落库线程（价差 bar、估计器状态、Bot 事件）。
//!
//! `Runtime` 是给 API 用的门面：它从数据库读模板、观察对、Bot，启动 / 重启 / 停止，并把参数、风控限额、
//! kill、匹配对停用推给运行中的 actor。

pub mod backtest;
pub mod bot;
pub mod health;
mod data_outage;
pub mod hub;
pub mod live;
pub mod monitor;
pub mod notify;
pub mod pairs;
pub mod persist;
pub mod recording;

pub use backtest::{BacktestConfig, BacktestRequest, BtPair};
pub use bot::{Bot, BotCmd, BotSnapshot, DirectionalBotSpec, PaperCfg, StopOutcome};
pub use health::{BotHealth, PairIssue};
pub use live::{LaneAttach, LiveAttach, LiveLimits, LiveStatus, StreamHealth};
pub use hub::{FeedHealth, FeedKey, Hub, PairSub, RawFactory, SingleMarketSub, Subscription};
pub use monitor::{Monitor, MonitorSnapshot, MonitorSpec, PairSnapshot};
pub use pairs::{build_pair, default_session_kind, BuiltPair};
pub use notify::{AlertStatus, Limits as AlertLimits, Notifier, TelegramCfg};
pub use persist::{BarOwner, Persist, SharedStore};

use bot::{BotPairSpec, BotSpec};
use moi_accounts::{Algo, FirstLeg};
use moi_risk::RiskLimits;
use moi_store::NewBotEvent;
use moi_strategy::{Calendar, SessionKind};
use moi_trader::hotparams::ParamSet;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// 全局风控的运行时副本（数据库是权威，这里是给 Bot 启动时用的缓存）
#[derive(Clone, Debug)]
pub struct RiskState {
    pub limits: RiskLimits,
    pub version: i64,
    /// 0 = 没有 kill；1–4 = 全局 kill 等级
    pub kill_level: u8,
    /// 按交易所作用域的 kill 等级（仅存 > 0 的）
    pub venue_kills: BTreeMap<String, u8>,
    /// 按账户作用域的 kill 等级（仅存 > 0 的）
    pub account_kills: BTreeMap<i64, u8>,
}

impl RiskState {
    pub fn effective_kill(&self, venues: &[String], accounts: &[i64]) -> u8 {
        let mut eff = self.kill_level;
        for v in venues {
            if let Some(&k) = self.venue_kills.get(v) {
                eff = eff.max(k);
            }
        }
        for a in accounts {
            if let Some(&k) = self.account_kills.get(a) {
                eff = eff.max(k);
            }
        }
        eff
    }
}

/// 自动恢复交易的默认稳定时间（秒）：连接恢复后要连续这么久都正常
pub const DEFAULT_AUTO_RESUME_SECS: i64 = 30;

/// 实盘的全局配置（来自配置文件，界面改不了）
#[derive(Clone, Debug)]
pub struct LiveCfg {
    /// 总闸：false（默认）时，实盘的预检 / 武装 / 启动一律 403 `live_disabled`。要改只能改配置文件并重启
    pub allow: bool,
    /// 实盘 Bot 的总名义额上限（美元），压在界面里设的风控限额之上；0 = 不额外限制
    pub max_total_notional_usd: f64,
    /// “进入实盘”口令的 argon2 哈希（可选）。配了就必须输入口令——这是唯一能挡住本机其它进程启动实盘的东西
    pub start_secret_hash: Option<String>,
    /// 系统自停（私有流断开、轮询连续失败）之后，连接恢复并连续稳定这么多秒就自动恢复交易；0 = 关闭，一律人工恢复
    pub auto_resume_secs: i64,
}

impl Default for LiveCfg {
    fn default() -> Self {
        Self { allow: false, max_total_notional_usd: 1000.0, start_secret_hash: None, auto_resume_secs: DEFAULT_AUTO_RESUME_SECS }
    }
}

/// Bot 生命周期操作的失败原因。API 层把它们翻译成 HTTP 状态码和错误码。
#[derive(Debug)]
pub enum BotError {
    NotFound,
    AlreadyRunning,
    NotRunning,
    /// 匹配对已经被别的运行中的 Bot 占用：`(匹配对 id, 占用者的名称)`
    PairClaimed(Vec<(i64, String)>),
    /// 实盘账户已被另一个运行中的 Bot 占用
    AccountClaimed { account_id: i64, bot_id: i64 },
    /// 实盘还没有开放
    LiveNotAllowed,
    /// Bot 正在停止（先平仓再停，最多 20 秒）：等它停完
    Stopping,
    /// 配置不合法（说明里是给人看的原因）
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for BotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BotError::NotFound => write!(f, "Bot 不存在"),
            BotError::AlreadyRunning => write!(f, "Bot 已经在运行"),
            BotError::NotRunning => write!(f, "Bot 没有在运行"),
            BotError::PairClaimed(v) => write!(f, "匹配对已被别的运行中的 Bot 占用：{}", v.iter().map(|(p, b)| format!("#{p}（{b}）")).collect::<Vec<_>>().join("、")),
            BotError::AccountClaimed { account_id, bot_id } => write!(f, "交易所账户 #{account_id} 正被运行中的实盘 Bot #{bot_id} 使用：同一个账户同时只能有一个实盘 Bot"),
            BotError::LiveNotAllowed => write!(f, "实盘还没有开放"),
            BotError::Stopping => write!(f, "Bot 正在停止（先平仓再停，最多 20 秒），等它停完"),
            BotError::Invalid(m) | BotError::Internal(m) => write!(f, "{m}"),
        }
    }
}

pub struct Runtime {
    hub: Hub,
    persist: Persist,
    store: SharedStore,
    calendar: Calendar,
    monitors: Mutex<HashMap<i64, Monitor>>,
    bots: Mutex<HashMap<i64, Bot>>,
    /// 正在启动的 Bot（防止同一个 Bot 被并发启动两次）
    starting: Mutex<std::collections::HashSet<i64>>,
    /// 正在停止的 Bot：先平仓再停要等最长 20 秒，这段时间里它**仍然留在 `bots` 里**（`bot_running` 为真、
    /// 占着账户和匹配对），不能被改配置、重启、悄悄上锁保险库；同一个 Bot 也不会被并发停两次
    stopping: Mutex<std::collections::HashSet<i64>>,
    risk: Mutex<RiskState>,
    /// 行情录制（`configure_recorder` 之后才有）
    recorder: Mutex<Option<Arc<recording::Recorder>>>,
    /// 录制开关当前是不是开着（真实状态，设置本身存在 `runtime_settings`）
    recording_on: std::sync::atomic::AtomicBool,
    /// 排队 / 运行中的回测作业
    bt_jobs: Mutex<HashMap<i64, backtest::JobCtl>>,
    /// 同一时间只跑一个回测
    bt_sem: Arc<tokio::sync::Semaphore>,
    live_cfg: Mutex<LiveCfg>,
    /// 对外告警（Telegram）。没配置就是 `None`：告警只在界面里
    notifier: Mutex<Option<Notifier>>,
    /// 正在用的实盘账户 → 用它的 Bot。同一个账户同时只能被一个实盘 Bot 用（否则两个 Bot 共用一条 nonce 流和限速桶）
    live_accounts: Mutex<HashMap<i64, i64>>,
}

/// `runtime_settings` 里记录“行情录制是否打开”的键
const SETTING_RECORD: &str = "record_enabled";

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecorderStatus {
    /// 是否配置了录制目录（没配置时开关不可用）
    pub available: bool,
    /// 开关（持久化；重启后按它恢复）
    pub enabled: bool,
    pub dir: Option<String>,
    pub retention_days: u32,
    pub stats: Option<moi_recorder::RecorderView>,
}

impl Runtime {
    /// 创建运行时（会启动落库线程和跨 Bot 敞口汇总任务）。还没有订阅任何行情：`start_all` 才会按数据库里的状态启动。
    pub fn new(store: SharedStore, calendar: Calendar) -> Arc<Runtime> {
        let persist = Persist::spawn(store.clone());
        let rt = Arc::new(Runtime {
            hub: Hub::new(),
            persist,
            store,
            calendar,
            monitors: Mutex::new(HashMap::new()),
            bots: Mutex::new(HashMap::new()),
            starting: Mutex::new(Default::default()),
            stopping: Mutex::new(Default::default()),
            risk: Mutex::new(RiskState { limits: RiskLimits::default(), version: 0, kill_level: 0, venue_kills: BTreeMap::new(), account_kills: BTreeMap::new() }),
            recorder: Mutex::new(None),
            recording_on: std::sync::atomic::AtomicBool::new(false),
            bt_jobs: Mutex::new(HashMap::new()),
            bt_sem: Arc::new(tokio::sync::Semaphore::new(1)),
            live_cfg: Mutex::new(LiveCfg::default()),
            notifier: Mutex::new(None),
            live_accounts: Mutex::new(HashMap::new()),
        });
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(exposure_loop(Arc::downgrade(&rt)));
            tokio::spawn(feed_watchdog(Arc::downgrade(&rt)));
            tokio::spawn(pair_watchdog(Arc::downgrade(&rt)));
        }
        rt
    }

    pub fn hub(&self) -> &Hub {
        &self.hub
    }

    async fn db<T: Send + 'static>(&self, f: impl FnOnce(&mut moi_store::Store) -> Result<T, moi_store::StoreError> + Send + 'static) -> Result<T, String> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(&mut store.lock())).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    /// 启动时调用：清掉上次留下的占用、读出全局风控、恢复监控和上次在运行的 Bot（Bot 一律以暂停状态恢复）
    pub async fn start_all(&self) {
        if let Err(e) = self.db(|s| s.clear_claims()).await {
            tracing::warn!("清理旧的占用失败：{e}");
        }
        if let Err(e) = self.init_risk().await {
            tracing::warn!("读取全局风控失败（Bot 启动前必须先能读到限额）：{e}");
        }
        match self.db(|s| s.fail_interrupted_backtests(moi_core::now_wall_ms())).await {
            Ok(n) if n > 0 => tracing::warn!("上次退出时有 {n} 个回测作业没跑完，已标记为失败"),
            Ok(_) => {}
            Err(e) => tracing::warn!("清理中断的回测作业失败：{e}"),
        }
        // 行情录制开关按上次的设置恢复（要在订阅任何行情之前绑定好出口，否则开头一段不会被录到）
        let rec = self.recorder.lock().clone();
        if let Some(rec) = rec {
            match self.db(|s| s.get_setting(SETTING_RECORD)).await {
                Ok(Some(v)) if v == "1" => {
                    self.apply_recording(&rec, true);
                    tracing::info!("行情录制：按上次的设置恢复为开启（{}）", rec.dir().display());
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("读取行情录制设置失败：{e}"),
            }
        }
        let store = self.store.clone();
        let (strategy_ids, bot_ids) = match tokio::task::spawn_blocking(move || {
            let s = store.lock();
            Ok::<_, moi_store::StoreError>((s.list_strategies(false)?.into_iter().map(|r| r.id).collect::<Vec<_>>(), s.list_bots()?.into_iter().filter(|b| b.desired_running).map(|b| (b.id, b.name, b.mode)).collect::<Vec<_>>()))
        })
        .await
        {
            Ok(Ok(v)) => v,
            _ => return,
        };
        for id in strategy_ids {
            if let Err(e) = self.refresh_strategy(id).await {
                tracing::warn!("策略 {id} 的监控启动失败：{e}");
            }
        }
        for (id, name, mode) in bot_ids {
            // 实盘 Bot 重启后**不会**自动恢复：启动实盘必须重新走预检 → 确认 → 武装（需要保险库解锁，密钥也只在那时取用）。
            // 它上次留下的 lot 在库里，下次启动时会和交易所持仓对账；如果交易所上还有真实持仓，别忘了它们没人看着。
            if mode == "live" {
                tracing::warn!("实盘 Bot「{name}」上次在运行，但实盘不会自动恢复：重新预检并启动前，它的真实持仓没有人管理");
                let _ = self.db(move |s| s.set_bot_desired(id, false)).await;
                continue;
            }
            match self.start_bot(id).await {
                Ok(()) => tracing::info!("Bot {id}：已恢复运行（暂停中，需要手动恢复交易）"),
                Err(e) => tracing::warn!("Bot {id} 恢复失败：{e}"),
            }
        }
    }

    // ------------------------------------------------------------ 策略模板的监控

    /// 按数据库里的最新状态（参数、观察对）重新启动一个模板的监控；没有观察对就停掉它。返回观察的对数。
    /// 观察对变了、模板被改了时间类型之类需要重建引擎的变化走这里；只改了热更新参数用 `on_params_applied`。
    pub async fn refresh_strategy(&self, id: i64) -> Result<usize, String> {
        let store = self.store.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let s = store.lock();
            let row = s.get_strategy(id).map_err(|e| e.to_string())?;
            let watch = s.strategy_watch(id).map_err(|e| e.to_string())?;
            let pairs = s.list_pairs().map_err(|e| e.to_string())?;
            Ok::<_, String>((row, watch, pairs))
        })
        .await
        .map_err(|e| e.to_string())??;
        let (Some(row), watch, pairs) = loaded else {
            self.stop_strategy(id);
            return Ok(0);
        };
        let params: ParamSet = serde_json::from_str(&row.params_json).map_err(|e| format!("模板参数损坏：{e}"))?;
        let mut built = Vec::new();
        for w in &watch {
            let Some(view) = pairs.iter().find(|p| p.pair.id == w.market_pair_id) else { continue };
            let kind = SessionKind::parse(&w.session_kind).unwrap_or_else(|| default_session_kind(view));
            match build_pair(view, kind) {
                Ok(b) => built.push(b),
                Err(e) => tracing::warn!("策略 {id}：匹配对 {} 无法监控：{e}", w.market_pair_id),
            }
        }
        // 先停旧的（释放订阅），再起新的
        self.stop_strategy(id);
        if built.is_empty() || row.archived {
            return Ok(0);
        }
        let n = built.len();
        let monitor = Monitor::spawn(&self.hub, MonitorSpec { strategy_id: id, version: row.version, params, pairs: built }, self.persist.clone(), self.calendar.clone());
        self.monitors.lock().insert(id, monitor);
        Ok(n)
    }

    /// 模板应用了新版本参数：热更新参数立刻推给正在跑的监控和用这个模板的 Bot，需重启的参数记为待重启
    pub fn on_params_applied(&self, id: i64, version: i64, params: ParamSet) {
        if let Some(m) = self.monitors.lock().get(&id) {
            m.set_params(version, params.clone());
        }
        for b in self.bots.lock().values().filter(|b| b.strategy_id == id) {
            b.send(BotCmd::SetParams { version, params: Box::new(params.clone()) });
        }
    }

    pub fn stop_strategy(&self, id: i64) {
        if let Some(m) = self.monitors.lock().remove(&id) {
            m.stop();
        }
    }

    pub fn snapshot(&self, id: i64) -> Option<Arc<MonitorSnapshot>> {
        self.monitors.lock().get(&id).map(|m| m.snapshot())
    }

    // ------------------------------------------------------------ 全局风控

    /// 读出全局风控；第一次用时写入默认限额
    pub async fn init_risk(&self) -> Result<RiskState, String> {
        let default_json = serde_json::to_string(&RiskLimits::default()).map_err(|e| e.to_string())?;
        let (s, scopes) = self.db(move |s| Ok((s.init_risk_settings(&default_json, moi_core::now_wall_ms())?, s.list_kill_scopes()?))).await?;
        let limits: RiskLimits = serde_json::from_str(&s.limits_json).map_err(|e| format!("全局风控数据损坏：{e}"))?;
        let mut venue_kills = BTreeMap::new();
        let mut account_kills = BTreeMap::new();
        for sc in scopes {
            let lvl = sc.kill_level.clamp(0, 4) as u8;
            if lvl == 0 {
                continue;
            }
            match sc.scope_type.as_str() {
                "venue" => {
                    venue_kills.insert(sc.scope_id, lvl);
                }
                "account" => {
                    if let Ok(id) = sc.scope_id.parse::<i64>() {
                        account_kills.insert(id, lvl);
                    }
                }
                _ => {}
            }
        }
        let st = RiskState { limits, version: s.version, kill_level: s.kill_level.clamp(0, 4) as u8, venue_kills, account_kills };
        *self.risk.lock() = st.clone();
        Ok(st)
    }

    pub fn risk_state(&self) -> RiskState {
        self.risk.lock().clone()
    }

    fn fanout_effective_kills(&self) {
        let rs = self.risk.lock().clone();
        for b in self.bots.lock().values() {
            let eff = rs.effective_kill(&b.venues, &b.accounts);
            if eff == 0 {
                b.send(BotCmd::ClearKill);
            } else {
                b.send(BotCmd::Kill(eff));
            }
        }
    }

    /// 限额应用成功后（数据库已写入）：更新缓存并推给所有运行中的 Bot
    pub fn on_risk_applied(&self, limits: RiskLimits, version: i64) {
        {
            let mut r = self.risk.lock();
            r.limits = limits.clone();
            r.version = version;
        }
        for b in self.bots.lock().values() {
            b.send(BotCmd::SetRisk(Box::new(limits.clone())));
        }
    }

    /// 通用策略（非 `spread_arb`）模板参数应用成功后，推送给运行中的同模板 Bot。
    pub fn on_raw_params_applied(&self, strategy_id: i64, version: i64, params: serde_json::Value) {
        for b in self.bots.lock().values() {
            if b.strategy_id == strategy_id {
                b.send(BotCmd::SetRawParams { version, params: params.clone() });
            }
        }
    }

    /// kill：先落库（重启后保持），再扇出到所有运行中的 Bot。没有任何确认步骤——kill 必须随时一键生效。
    pub async fn set_kill(&self, level: u8) -> Result<(), String> {
        let level = level.clamp(1, 4);
        self.db(move |s| s.set_kill_level(level as i64, moi_core::now_wall_ms())).await?;
        self.risk.lock().kill_level = level;
        self.fanout_effective_kills();
        Ok(())
    }

    /// 按作用域设置 kill：`scope` 为 `"venue"` 或 `"account"`，`target_id` 为交易所 id 或账户 id。
    pub async fn set_kill_scope(&self, scope: &str, target_id: &str, level: u8, reason: &str) -> Result<(), String> {
        let level = level.clamp(1, 4);
        let (sc, tid, rsn) = (scope.to_string(), target_id.to_string(), reason.to_string());
        self.db(move |s| s.set_kill_scope(&sc, &tid, level as i64, &rsn, moi_core::now_wall_ms())).await?;
        {
            let mut r = self.risk.lock();
            match scope {
                "venue" => {
                    r.venue_kills.insert(target_id.to_string(), level);
                }
                "account" => {
                    if let Ok(id) = target_id.parse::<i64>() {
                        r.account_kills.insert(id, level);
                    }
                }
                _ => {}
            }
        }
        self.fanout_effective_kills();
        Ok(())
    }

    pub async fn clear_kill(&self) -> Result<(), String> {
        self.db(|s| {
            s.set_kill_level(0, moi_core::now_wall_ms())?;
            s.clear_all_kill_scopes()
        })
        .await?;
        {
            let mut r = self.risk.lock();
            r.kill_level = 0;
            r.venue_kills.clear();
            r.account_kills.clear();
        }
        self.fanout_effective_kills();
        Ok(())
    }

    pub async fn clear_kill_scope(&self, scope: &str, target_id: &str) -> Result<(), String> {
        let (sc, tid) = (scope.to_string(), target_id.to_string());
        self.db(move |s| s.clear_kill_scope(&sc, &tid)).await?;
        {
            let mut r = self.risk.lock();
            match scope {
                "venue" => {
                    r.venue_kills.remove(target_id);
                }
                "account" => {
                    if let Ok(id) = target_id.parse::<i64>() {
                        r.account_kills.remove(&id);
                    }
                }
                _ => {}
            }
        }
        self.fanout_effective_kills();
        Ok(())
    }

    /// 所有运行中的 Bot 暂停开仓（已有仓位不动）
    pub fn pause_all(&self) -> usize {
        self.bots.lock().values().filter(|b| b.send(BotCmd::Pause)).count()
    }

    /// 全局停用 / 启用一个匹配对：落库并推给用到它的 Bot
    pub async fn set_pair_disabled(&self, market_pair_id: i64, disabled: bool, reason: String) -> Result<(), String> {
        self.db(move |s| s.set_pair_disabled(market_pair_id, disabled, &reason, moi_core::now_wall_ms())).await?;
        for b in self.bots.lock().values().filter(|b| b.pair_ids.contains(&market_pair_id)) {
            b.send(if disabled { BotCmd::DisablePair(market_pair_id) } else { BotCmd::EnablePair(market_pair_id) });
        }
        Ok(())
    }

    // ------------------------------------------------------------ Bot

    fn note(&self, bot_id: i64, level: &str, text: &str) {
        self.persist.bot_events(vec![NewBotEvent { bot_id, ts: moi_core::now_wall_ms(), kind: "Control".into(), level: level.into(), json: serde_json::json!({ "Control": text }).to_string() }]);
    }

    /// 运行中的 Bot 用着的匹配对，如果在「市场目录」里被标成了暂缓 / 黑名单，或者两边任何一个市场下架 / 消失 / 冻结了，
    /// 就**全局停用**它（落库、扇出给所有用它的 Bot：不再开仓，已有仓位照常管理和平仓）。
    /// 引擎的 `mapping_ok` 只在 Bot 启动时算一次；没有这一步，目录里把一个匹配对标成黑名单对正在跑的 Bot 毫无作用。
    /// 只停不启：恢复要在「全局风控」里手动重新启用。返回这次新停用的 `(匹配对 id, 原因)`。
    pub async fn disable_unhealthy_pairs(&self) -> Vec<(i64, String)> {
        let used: HashMap<i64, Vec<i64>> = {
            let bots = self.bots.lock();
            let mut m: HashMap<i64, Vec<i64>> = HashMap::new();
            for (bid, b) in bots.iter().filter(|(_, b)| !b.is_finished()) {
                for pid in &b.pair_ids {
                    m.entry(*pid).or_default().push(*bid);
                }
            }
            m
        };
        if used.is_empty() {
            return vec![];
        }
        let Ok((views, disabled)) = self.db(|s| Ok((s.list_pairs()?, s.list_pair_states()?))).await else { return vec![] };
        let mut out = Vec::new();
        for v in views.iter().filter(|v| used.contains_key(&v.pair.id) && !disabled.iter().any(|d| d.market_pair_id == v.pair.id)) {
            let mut why = Vec::new();
            if v.pair.state != "active" {
                why.push(format!("匹配对被标成「{}」", match v.pair.state.as_str() { "paused" => "暂缓", "blacklisted" => "黑名单", o => o }));
            }
            if !v.hl.tradable() {
                why.push("Hyperliquid 市场已下架 / 消失 / 冻结".into());
            }
            if !v.lt.tradable() {
                why.push("Lighter 市场已下架 / 消失 / 冻结".into());
            }
            if why.is_empty() {
                continue;
            }
            let reason = format!("目录检查：{}", why.join("；"));
            let pid = v.pair.id;
            if self.set_pair_disabled(pid, true, reason.clone()).await.is_err() {
                continue;
            }
            for bid in &used[&pid] {
                self.note(*bid, "warn", &format!("{}（{}）已自动全局停用：{reason}。不再开仓，已有仓位照常管理；恢复要去「全局风控」手动重新启用", v.pair.symbol, pid));
            }
            tracing::warn!("匹配对 {}（#{pid}）已自动全局停用：{reason}", v.pair.symbol);
            out.push((pid, reason));
        }
        out
    }

    /// 这个 Bot 现在有没有 actor 在跑（出错停下的不算）
    pub fn bot_running(&self, id: i64) -> bool {
        self.bots.lock().get(&id).is_some_and(|b| !b.is_finished())
    }

    pub fn bot_snapshot(&self, id: i64) -> Option<Arc<BotSnapshot>> {
        self.bots.lock().get(&id).map(|b| b.snapshot())
    }

    /// 启动一个纸面 Bot（以暂停状态）：模拟交易所，不碰密钥。实盘 Bot 必须走 `start_bot_live`。
    pub async fn start_bot(&self, id: i64) -> Result<(), BotError> {
        self.start_bot_with(id, None).await
    }

    /// 启动一个实盘 Bot（以暂停状态）。`attach` 是 API 层用保险库的密钥建好的网关；运行时拿不到任何密钥。
    pub async fn start_bot_live(&self, id: i64, attach: LiveAttach) -> Result<(), BotError> {
        self.start_bot_with(id, Some(attach)).await
    }

    async fn start_bot_with(&self, id: i64, live: Option<LiveAttach>) -> Result<(), BotError> {
        if !self.starting.lock().insert(id) {
            return Err(BotError::AlreadyRunning);
        }
        let r = self.start_bot_inner(id, live, None).await;
        self.starting.lock().remove(&id);
        r
    }

    /// 启动实盘 Bot 之前的**只读**预检：把启动本身会做的所有检查（实盘总闸、模板、匹配对、已恢复的 lot、账户独占、匹配对被占）
    /// 先跑一遍，什么都不占、不起。API 在碰交易所（设置杠杆、读快照）和消耗意图序号**之前**先调它——
    /// 否则启动在最后一步才因为冲突失败时，交易所上的杠杆设置已经被改了，序号也白白消耗了一段。
    /// 真正启动时仍会原子地再检查一遍（两次之间可能有别的启动抢先）。
    pub async fn precheck_live_start(&self, id: i64, hl_account_id: i64, lt_account_id: i64) -> Result<(), BotError> {
        if self.starting.lock().contains(&id) {
            return Err(BotError::AlreadyRunning);
        }
        self.start_bot_inner(id, None, Some((hl_account_id, lt_account_id))).await
    }

    pub fn live_cfg(&self) -> LiveCfg {
        self.live_cfg.lock().clone()
    }

    pub fn configure_live(&self, cfg: LiveCfg) {
        *self.live_cfg.lock() = cfg;
    }

    /// 美股休市日历还能用多久（到期后 nyse 时段的对一律不开仓）
    pub fn calendar_coverage(&self) -> moi_strategy::CalendarCoverage {
        self.calendar.coverage(moi_core::now_wall_ms())
    }

    /// 打开对外告警（必须在 tokio 运行时里调用；要在 `start_all` 之前，恢复 Bot 时的告警才不会漏）。只能配一次
    pub fn configure_alerts(&self, cfg: TelegramCfg, limits: AlertLimits) {
        let mut n = self.notifier.lock();
        if n.is_some() {
            return;
        }
        let notifier = Notifier::spawn(cfg, self.store.clone(), limits);
        self.persist.set_alert_sink(notifier.sink());
        *n = Some(notifier);
    }

    /// 对外告警通道的状态（界面的“运行时”卡片读它）
    pub fn alert_status(&self) -> AlertStatus {
        self.notifier.lock().as_ref().map_or_else(AlertStatus::none, Notifier::status)
    }

    /// 立刻往对外告警通道发一条文字（不合并、不限流）。没配置通道返回 `Err`。启动 / 退出通知和 `moid test-alert` 用
    pub async fn announce(&self, text: &str) -> Result<(), String> {
        let n = self.notifier.lock().clone();
        match n {
            Some(n) => n.announce(text).await,
            None => Err("没有配置对外告警（配置文件 [alerts.telegram]）".into()),
        }
    }

    /// 正在运行的实盘 Bot（出错停下的不算）
    pub fn running_live_bots(&self) -> Vec<i64> {
        let bots = self.bots.lock();
        let mut ids: Vec<i64> = self.live_accounts.lock().values().copied().filter(|b| bots.get(b).is_some_and(|x| !x.is_finished())).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// 启动单所方向性（`directional`）或 Agent 信号驱动（`agent_signal`）纸面 Bot：从 `bot_targets` 读取单市场并接入 `CoreRunner`。
    async fn start_directional_bot_inner(&self, bot: moi_store::BotRow, strategy: moi_store::StrategyRow, is_live: bool) -> Result<(), BotError> {
        if is_live || bot.mode == "live" {
            return Err(BotError::Invalid("单所方向性 / Agent 信号策略目前仅支持纸面运行，实盘接入将在下一阶段开放".into()));
        }
        let strategy_kind: &'static str = if strategy.kind == "agent_signal" { "agent_signal" } else { "directional" };
        let raw_params: serde_json::Value =
            serde_json::from_str(&strategy.params_json).map_err(|e| BotError::Invalid(format!("策略参数已损坏：{e}")))?;
        let params: moi_trader::DirectionalParams = if strategy_kind == "directional" {
            serde_json::from_value(raw_params.clone()).map_err(|e| BotError::Invalid(format!("方向性策略参数已损坏：{e}")))?
        } else {
            moi_trader::DirectionalParams::default()
        };
        let paper: PaperCfg = serde_json::from_str(&bot.paper_cfg_json).map_err(|_| BotError::Invalid("纸面参数的数据已损坏".into()))?;
        paper.validate().map_err(BotError::Invalid)?;

        let id = bot.id;
        let targets_and_markets = self
            .db(move |s| {
                let targets = s.list_bot_targets(id)?;
                let mut rows = Vec::new();
                for t in targets {
                    if t.target_type == "market" {
                        rows.push((t.enabled, t.target_id, s.get_market(t.target_id)?));
                    }
                }
                Ok(rows)
            })
            .await
            .map_err(BotError::Internal)?;

        let mut subs = Vec::new();
        let mut targets = Vec::new();
        let mut metas = Vec::new();
        let mut venues = Vec::new();
        for (enabled, market_id, m_opt) in targets_and_markets {
            let m = m_opt.ok_or_else(|| BotError::Invalid(format!("市场 #{market_id} 已不存在")))?;
            let venue = match m.exchange.as_str() {
                "hyperliquid" => moi_core::Venue::Hyperliquid,
                "lighter" => moi_core::Venue::Lighter,
                other => return Err(BotError::Invalid(format!("单所方向性行情暂不支持交易所「{other}」"))),
            };
            let ext = if venue == moi_core::Venue::Hyperliquid { m.symbol.clone() } else { m.ext_id.clone() };
            let local = subs.len() as u16;
            subs.push(SingleMarketSub { local, venue, rest_url: m.rest_url.clone(), ext });
            let qty_step = 10_f64.powi(-(m.size_decimals as i32));
            targets.push(moi_trader::DirectionalTarget { symbol: m.symbol.clone(), venue, qty_step, enabled });
            metas.push(moi_sim::SingleMarketMeta { venue, qty_step, ..Default::default() });
            if !venues.contains(&m.exchange) {
                venues.push(m.exchange.clone());
            }
        }
        if !targets.iter().any(|t| t.enabled) {
            return Err(BotError::Invalid("没有启用的市场标的：至少选择一个并启用才能运行".into()));
        }

        let risk = self.risk_state();
        let effective_kill = risk.effective_kill(&venues, &[]);
        let spec = DirectionalBotSpec {
            bot_id: id,
            strategy_id: bot.strategy_id,
            strategy_kind,
            template_version: strategy.version,
            params,
            raw_params,
            risk: risk.limits,
            paper,
            subs,
            targets,
            metas,
            kill_level: effective_kill,
            venues,
        };
        let handle = Bot::spawn_directional(&self.hub, spec, self.persist.clone());
        self.bots.lock().insert(id, handle);
        let _ = self.db(move |s| s.set_bot_desired(id, true)).await;
        Ok(())
    }

    /// `dry_live = Some((HL 账户 id, Lighter 账户 id))`：只读预检（按实盘 Bot 检查，但不占账户、不占匹配对、不启动）
    async fn start_bot_inner(&self, id: i64, mut live: Option<LiveAttach>, dry_live: Option<(i64, i64)>) -> Result<(), BotError> {
        let dry = dry_live.is_some();
        {
            let mut bots = self.bots.lock();
            match bots.get(&id) {
                Some(b) if !b.is_finished() => return Err(BotError::AlreadyRunning),
                // 上一次 panic 停下的：清掉旧句柄，允许重新启动
                Some(_) => {
                    bots.remove(&id);
                }
                None => {}
            }
        }
        let store = self.store.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let s = store.lock();
            let Some(bot) = s.get_bot(id)? else { return Ok(None) };
            let strategy = s.get_strategy(bot.strategy_id)?;
            Ok::<_, moi_store::StoreError>(Some((bot.clone(), strategy, s.bot_pairs(id)?, s.list_pairs()?, s.list_pair_states()?)))
        })
        .await
        .map_err(|e| BotError::Internal(e.to_string()))?
        .map_err(|e| BotError::Internal(e.to_string()))?;
        let Some((bot, strategy, bot_pairs, pairs, disabled)) = loaded else { return Err(BotError::NotFound) };
        if bot.algo != "e1" {
            return Err(BotError::Invalid("该 Bot 的算法已停用，仅支持 E1 吃单对冲".into()));
        }
        match (bot.mode.as_str(), live.is_some() || dry) {
            ("paper", false) => {}
            ("live", true) => {
                if !self.live_cfg().allow {
                    return Err(BotError::LiveNotAllowed);
                }
            }
            ("paper", true) => return Err(BotError::Invalid("这个 Bot 是纸面模式，不能接实盘网关".into())),
            _ => return Err(BotError::Invalid("实盘 Bot 必须经过实盘启动流程（预检 → 确认 → 启动）".into())),
        }
        let strategy = strategy.ok_or_else(|| BotError::Invalid("这个 Bot 用的策略模板已经不存在".into()))?;
        if strategy.archived {
            return Err(BotError::Invalid(format!("策略模板「{}」已归档，先取消归档", strategy.name)));
        }
        if strategy.kind == "directional" || strategy.kind == "agent_signal" {
            return self.start_directional_bot_inner(bot, strategy, live.is_some() || dry).await;
        }
        let mut params: ParamSet = serde_json::from_str(&strategy.params_json).map_err(|_| BotError::Internal("策略模板的参数数据已损坏".into()))?;
        let sizing: Option<moi_trader::BotSizing> = if bot.sizing_json.is_empty() { None } else {
            let s: moi_trader::BotSizing = serde_json::from_str(&bot.sizing_json).map_err(|_| BotError::Invalid("Bot 仓位配置已损坏".into()))?;
            s.validate().map_err(BotError::Invalid)?;
            s.apply(&mut params);
            Some(s)
        };
        let paper: PaperCfg = serde_json::from_str(&bot.paper_cfg_json).map_err(|_| BotError::Invalid("纸面参数的数据已损坏".into()))?;
        paper.validate().map_err(BotError::Invalid)?;

        let mut specs = Vec::new();
        let mut bot_venues: Vec<String> = Vec::new();
        for bp in &bot_pairs {
            let view = pairs.iter().find(|p| p.pair.id == bp.market_pair_id).ok_or_else(|| BotError::Invalid(format!("匹配对 {} 已经不存在", bp.market_pair_id)))?;
            let kind = SessionKind::parse(&bp.session_kind).unwrap_or_else(|| default_session_kind(view));
            let mut built = build_pair(view, kind).map_err(BotError::Invalid)?;
            built.meta.overrides = serde_json::from_str(&bp.overrides_json).unwrap_or_default();
            for ex in [&view.hl.exchange, &view.lt.exchange] {
                if !bot_venues.contains(ex) {
                    bot_venues.push(ex.clone());
                }
            }
            specs.push((BotPairSpec { built, enabled: bp.enabled }, view.hl.dex.clone(), view.hl.source_id, view.lt.source_id));
        }
        if !specs.iter().any(|(s, ..)| s.enabled) {
            return Err(BotError::Invalid("没有启用的匹配对：至少启用一个才能运行".into()));
        }
        if (live.is_some() || dry_live.is_some()) && specs.iter().any(|(s, dex, ..)| s.enabled && !dex.is_empty() && !s.built.meta.hl_cross_supported) {
            return Err(BotError::Invalid("启用的 Hyperliquid HIP-3 标的里有未确认支持全仓的市场；不会退回逐仓。先同步市场目录或停用这些标的".into()));
        }
        // 一个 Bot 只能来自同一个 Hyperliquid 数据源和同一个 Lighter 数据源（账户保证金是按 dex 的，混着跑会算错）
        let (hl_src, lt_src) = (specs[0].2, specs[0].3);
        if specs.iter().any(|(_, _, h, l)| *h != hl_src || *l != lt_src) {
            return Err(BotError::Invalid("一个 Bot 的所有匹配对必须来自同一个 Hyperliquid 数据源（同一网络、同一个 dex）和同一个 Lighter 数据源".into()));
        }
        let first_leg = match bot.first_leg.as_str() {
            "lighter" | "leg_b" => FirstLeg::Lighter,
            "auto" => FirstLeg::Auto,
            _ => FirstLeg::Hyperliquid,
        };
        let risk = self.risk_state();
        // 实盘：把参数和限额钳进安全范围（守护间隔下限 / 配置里的总名义额上限）
        let mut risk_limits = risk.limits.clone();
        let mut restored_lots = None;
        let accounts = live.as_ref().map(|a| (a.hl_account_id, a.lt_account_id)).or(dry_live);
        if let Some((hl_account_id, lt_account_id)) = accounts {
            if let Some(att) = live.as_mut() {
                if let Some(f) = &att.fees {
                    params.strategy.fees = f.clone();
                }
                let mut clamps = live::clamp_params(&mut params, &att.limits);
                clamps.extend(live::clamp_risk(&mut risk_limits, &att.limits));
                att.clamps = clamps;
            }
            restored_lots = self.db(move |s| s.get_bot_lots(id)).await.map_err(BotError::Internal)?.map(|(_, j)| j);
            // 恢复出来的 lot 必须对得上这个 Bot 现在的匹配对：lot 里存的是匹配对在这个 Bot 里的**下标**，
            // 匹配对被改过 / 重排过就会张冠李戴（或者越界 panic）。数据损坏也要明说，不能当成“没有 lot”悄悄放过去——
            // 那样启动对账会把交易所上的真实持仓当成来历不明的而冻结，却没人知道为什么。
            if let Some(json) = restored_lots.as_deref() {
                validate_restored_lots(json, specs.len())?;
            }
            if let Some(att) = live.as_mut() {
                att.restored_lots = restored_lots.clone();
            }
            // 账户独占：同一个 Hyperliquid / Lighter 账户同时只能被一个实盘 Bot 用
            // 加锁顺序固定为 bots → live_accounts（`running_live_bots` 也是这个顺序），反过来会在并发时死锁
            let bots = self.bots.lock();
            let mut accts = self.live_accounts.lock();
            accts.retain(|_, b| bots.get(b).is_some_and(|x| !x.is_finished()));
            for acc in [hl_account_id, lt_account_id] {
                if let Some(other) = accts.get(&acc).filter(|o| **o != id) {
                    return Err(BotError::AccountClaimed { account_id: acc, bot_id: *other });
                }
            }
            if !dry {
                accts.insert(hl_account_id, id);
                accts.insert(lt_account_id, id);
            }
        }
        let _ = restored_lots;
        let bot_accounts: Vec<i64> = accounts.map(|(a, b)| vec![a, b]).unwrap_or_default();
        let eff_kill = risk.effective_kill(&bot_venues, &bot_accounts);
        let spec = BotSpec {
            bot_id: id,
            name: bot.name.clone(),
            strategy_id: strategy.id,
            template_version: strategy.version,
            params,
            risk: risk_limits,
            sizing,
            algo: Algo::E1,
            first_leg,
            paper,
            pairs: specs.into_iter().map(|(s, ..)| s).collect(),
            kill_level: eff_kill,
            disabled_pairs: disabled.iter().map(|d| d.market_pair_id).collect(),
            calendar: self.calendar.clone(),
            live,
            venues: bot_venues,
            accounts: bot_accounts,
        };
        // 认领：全有或全无
        let claim_ids: Vec<i64> = spec.pairs.iter().filter(|p| p.enabled).map(|p| p.built.market_pair_id).collect();
        let conflicts = if dry {
            // 只读：看有没有被别的 Bot 占着，不占
            let held = self.db(|s| s.pair_claims()).await.map_err(BotError::Internal)?;
            held.into_iter().filter(|(pair, owner)| *owner != id && claim_ids.contains(pair)).collect()
        } else {
            self.db(move |s| s.claim_pairs(id, &claim_ids)).await.map_err(BotError::Internal)?
        };
        if !conflicts.is_empty() {
            let mut named = Vec::new();
            for (pair, other) in conflicts {
                let name = self.db(move |s| s.get_bot(other)).await.ok().flatten().map_or_else(|| format!("Bot {other}"), |b| b.name);
                named.push((pair, name));
            }
            return Err(BotError::PairClaimed(named));
        }
        if dry {
            return Ok(());
        }
        let handle = Bot::spawn(&self.hub, spec, self.persist.clone());
        self.bots.lock().insert(id, handle);
        let _ = self.db(move |s| s.set_bot_desired(id, true)).await;
        let mode = if bot.mode == "live" { "实盘" } else { "纸面" };
        let note = if risk.kill_level > 0 { format!("Bot 已启动（{mode}）：全局 kill L{} 仍然生效，解除后才能恢复交易", risk.kill_level) } else { format!("Bot 已启动（{mode}）：暂停中，需要手动恢复交易") };
        self.note(id, "info", &note);
        Ok(())
    }

    /// 测试专用：直接掐掉一个 Bot 的 actor 任务，模拟它崩溃退出——不做任何清理，快照也停在“运行中”
    #[cfg(feature = "test-util")]
    pub fn abort_actor_for_test(&self, id: i64) {
        if let Some(b) = self.bots.lock().get(&id) {
            b.abort();
        }
    }

    /// 这个 Bot 是不是正在停止（先平仓再停，最多 20 秒）。这段时间里它的状态仍是“运行中”，界面据此显示“停止中”
    pub fn bot_stopping(&self, id: i64) -> bool {
        self.stopping.lock().contains(&id)
    }

    /// 停止一个 Bot。`flatten`：先平掉未平 lot（最多等 20 秒）再停；否则立刻停。
    ///
    /// - 平仓的这段时间里 Bot **一直留在表里**：`bot_running` 为真、占着账户和匹配对、`running_live_bots` 里有它——
    ///   所以它不能被改配置、再次启动，保险库也不会在它还握着真实仓位时悄悄上锁。同一个 Bot 并发停第二次返回 `Stopping`。
    /// - 真正的停止工作放进独立任务里跑：调用方（比如 HTTP 请求被客户端断开）取消了也会做完，
    ///   不会留下“actor 已经停了、匹配对认领还没释放”的半截状态。
    pub async fn stop_bot(self: &Arc<Self>, id: i64, flatten: bool) -> Result<StopOutcome, BotError> {
        if !self.bots.lock().contains_key(&id) {
            return Err(BotError::NotRunning);
        }
        if !self.stopping.lock().insert(id) {
            return Err(BotError::Stopping);
        }
        // 守卫跟着任务走：不管怎么结束（含 panic），“正在停止”的标记都会清掉
        struct Stopping(Arc<Runtime>, i64);
        impl Drop for Stopping {
            fn drop(&mut self) {
                self.0.stopping.lock().remove(&self.1);
            }
        }
        let guard = Stopping(self.clone(), id);
        let rt = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            rt.stop_bot_inner(id, flatten).await
        })
        .await
        .map_err(|e| BotError::Internal(format!("停止任务异常退出：{e}")))?
    }

    /// 库里记着这个实盘 Bot 还有几个未平 lot（`None` = 读库失败，不知道）
    async fn recorded_open_lots(&self, id: i64) -> Option<usize> {
        self.db(move |s| Ok(s.bot_lot_counts()?.into_iter().find(|(b, _)| *b == id).map_or(0, |(_, n)| n))).await.ok()
    }

    async fn stop_bot_inner(&self, id: i64, flatten: bool) -> Result<StopOutcome, BotError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (live, asked) = {
            let bots = self.bots.lock();
            let b = bots.get(&id).ok_or(BotError::NotRunning)?;
            (b.live, !b.is_finished() && b.send(BotCmd::Stop { flatten, reply: tx }))
        };
        let mut dead = false;
        let outcome = if asked {
            let wait = if flatten { Duration::from_secs(20) } else { Duration::from_secs(3) };
            match tokio::time::timeout(wait, rx).await {
                Ok(Ok(o)) => o,
                // 没等到回复（超时，或者 actor 在回复前就没了）：不能说“已平”。数一数还剩几个 lot：
                // 运行中的快照是最新的；实盘再和库里记的取较大者（库是重启后对账的依据）
                _ => {
                    let snap = self.bots.lock().get(&id).and_then(|b| b.snapshot().trading.as_ref().map(|t| t.lots.len())).unwrap_or(0);
                    let recorded = if live { self.recorded_open_lots(id).await.unwrap_or(0) } else { 0 };
                    let n = snap.max(recorded);
                    StopOutcome { flat: n == 0 && !live, open_lots: n }
                }
            }
        } else {
            // actor 早就没了（崩溃退出过）。**不能说“已平”**：实盘的真实持仓还在交易所上。
            // 以库里记的 lot 为准；读不了库就当作不知道（flat = false）。纸面持仓本来就不跨重启保留
            dead = true;
            if live {
                match self.recorded_open_lots(id).await {
                    Some(n) => StopOutcome { flat: n == 0, open_lots: n },
                    None => StopOutcome { flat: false, open_lots: 0 },
                }
            } else {
                StopOutcome { flat: true, open_lots: 0 }
            }
        };
        let actor_alive = self.bots.lock().get(&id).is_some_and(|b| !b.is_finished());
        if flatten && !outcome.flat && !dead && actor_alive {
            self.note(id, "warn", "停止前平仓尚未确认：Bot 保持运行、继续守护和尝试平仓，账户仍由它占用；稍后重试停止");
            return Ok(outcome);
        }
        // 到这里才真正摘掉：先摘 Bot，再释放账户占用（加锁顺序固定为 bots → live_accounts）
        if let Some(bot) = self.bots.lock().remove(&id) {
            bot.abort();
        }
        self.live_accounts.lock().retain(|_, b| *b != id);
        let _ = self
            .db(move |s| {
                s.release_claims(id)?;
                s.set_bot_desired(id, false)
            })
            .await;
        let text = match (outcome.flat, live, dead) {
            (true, _, false) => "Bot 已停止".to_string(),
            (true, _, true) => "Bot 的任务早已退出（出过故障），现在清理完毕".to_string(),
            (false, true, _) if outcome.open_lots == 0 => "Bot 已停止，但没有等到它的停止回复，无法确认真实持仓是否已平：请去交易所核对".to_string(),
            (false, true, _) => format!(
                "Bot 已停止，但库里还记着 {} 个未平的实盘 lot：交易所上很可能还有对应的真实持仓，没有人在管，需要你去处理{}",
                outcome.open_lots,
                if dead { "（这个 Bot 的任务之前就崩溃退出了）" } else { "" }
            ),
            (false, false, _) => format!("Bot 已停止，但仍有 {} 个未平的模拟 lot（纸面持仓不会跨重启保留）", outcome.open_lots),
        };
        self.note(id, if outcome.flat { "info" } else { "warn" }, &text);
        Ok(outcome)
    }

    /// 恢复交易（被 kill 挡住时返回原因）
    pub async fn resume_bot(&self, id: i64) -> Result<(), BotError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let bots = self.bots.lock();
            let b = bots.get(&id).filter(|b| !b.is_finished()).ok_or(BotError::NotRunning)?;
            if !b.send(BotCmd::Resume { reply: tx }) {
                return Err(BotError::NotRunning);
            }
        }
        match tokio::time::timeout(Duration::from_secs(5), rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(m))) => Err(BotError::Invalid(m)),
            _ => Err(BotError::Internal("Bot 没有响应".into())),
        }
    }

    /// 给一个运行中的 Bot 发控制命令（暂停、解冻、…）
    pub fn bot_cmd(&self, id: i64, c: BotCmd) -> Result<(), BotError> {
        let bots = self.bots.lock();
        let b = bots.get(&id).filter(|b| !b.is_finished()).ok_or(BotError::NotRunning)?;
        if b.send(c) {
            Ok(())
        } else {
            Err(BotError::NotRunning)
        }
    }

    // ------------------------------------------------------------ 行情录制

    /// 指定录制目录和保留天数（启动时调用一次）。只是“可用”，是否在录由 `set_recording` 的开关决定。
    pub fn configure_recorder(self: &Arc<Self>, dir: std::path::PathBuf, retention_days: u32, max_bytes: u64) {
        let rec = recording::Recorder::new(dir, retention_days, max_bytes);
        *self.recorder.lock() = Some(rec.clone());
        // 每小时清一次过期的日期目录（首次在一分钟后，避开启动高峰）
        if tokio::runtime::Handle::try_current().is_ok() {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let mut tick = tokio::time::interval(Duration::from_secs(3600));
                loop {
                    tick.tick().await;
                    let Some(rt) = weak.upgrade() else { return };
                    let Some(rec) = rt.recorder.lock().clone() else { continue };
                    let (n, trimmed) = tokio::task::spawn_blocking(move || {
                        let now = moi_core::now_wall_ms();
                        (rec.prune(now), rec.trim_to_size(now))
                    })
                    .await
                    .unwrap_or((0, 0));
                    if n > 0 {
                        tracing::info!("行情录制：清理了 {n} 个过期的日期目录");
                    }
                    if trimmed > 0 {
                        tracing::warn!("行情录制：目录超过大小上限，从最老的开始删了 {trimmed} 个日期目录");
                    }
                }
            });
        }
    }

    pub fn recorder_status(&self) -> RecorderStatus {
        let rec = self.recorder.lock().clone();
        RecorderStatus {
            available: rec.is_some(),
            enabled: self.recording_on.load(std::sync::atomic::Ordering::Relaxed),
            dir: rec.as_ref().map(|r| r.dir().to_string_lossy().to_string()),
            retention_days: rec.as_ref().map_or(0, |r| r.retention_days()),
            stats: rec.as_ref().map(|r| r.view()),
        }
    }

    /// 打开 / 关闭行情录制：设置先落库（重启后保持），再让正在跑的 feed 重建连接以绑定（或解除）录制出口。
    /// 重建连接会让订阅者看到一次 Link Down/Up——引擎本来就会因此重新预热对应的状态，和一次断线重连等价。
    pub async fn set_recording(&self, on: bool) -> Result<(), String> {
        let rec = self.recorder.lock().clone().ok_or("没有配置行情录制目录")?;
        self.db(move |s| s.set_setting(SETTING_RECORD, if on { "1" } else { "0" })).await?;
        self.apply_recording(&rec, on);
        Ok(())
    }

    fn apply_recording(&self, rec: &Arc<recording::Recorder>, on: bool) {
        let was = self.recording_on.swap(on, std::sync::atomic::Ordering::Relaxed);
        if on {
            self.hub.set_raw_factory(Some(rec.factory()));
        } else {
            self.hub.set_raw_factory(None);
            rec.stop();
        }
        if was != on {
            self.hub.rebuild_all();
        }
    }

    /// 已录制的数据（每个 feed 一条）
    pub async fn recordings(&self) -> Vec<recording::RecordingInfo> {
        let Some(rec) = self.recorder.lock().clone() else { return vec![] };
        tokio::task::spawn_blocking(move || rec.list()).await.unwrap_or_default()
    }

    // ------------------------------------------------------------ 其它

    pub fn feeds(&self) -> Vec<FeedHealth> {
        self.hub.feeds()
    }

    pub fn persist_dropped(&self) -> u64 {
        self.persist.dropped()
    }

    /// 进程退出前：把正在运行的实盘 Bot 全部**先平仓再停**（和界面上“停止”的默认行为一致，最多等 20 秒）。
    /// 不这么做的话，Ctrl-C 会让它们被直接 abort——真实持仓留在交易所上，下次启动实盘还要重新走预检和确认，
    /// 这段时间里没有任何东西盯着它们。返回 `(Bot id, 是否已经没有未平 lot)`。
    pub async fn stop_all_live(self: &Arc<Self>) -> Vec<(i64, bool)> {
        let ids = self.running_live_bots();
        let stops = ids.iter().map(|id| async move {
            let flat = match self.stop_bot(*id, true).await {
                Ok(out) => out.flat,
                Err(BotError::NotRunning) => true, // 已经不在运行了
                // 已经有人在停它了（比如界面上刚点了停止）：等它停完，再看库里还记着几个 lot
                Err(BotError::Stopping) => {
                    while self.bot_stopping(*id) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    self.recorded_open_lots(*id).await == Some(0)
                }
                Err(_) => false,
            };
            (*id, flat)
        });
        let r = futures_util::future::join_all(stops).await;
        // 每个 Bot 停止时写的最终 lot / 意图序号是下次启动对账的依据：等它们落库再返回
        let p = self.persist.clone();
        let _ = tokio::task::spawn_blocking(move || p.flush_critical(Duration::from_secs(5))).await;
        r
    }

    pub fn shutdown(&self) {
        let ids: Vec<i64> = self.monitors.lock().keys().copied().collect();
        for id in ids {
            self.stop_strategy(id);
        }
        // 进程退出时 Bot 直接停：纸面持仓本来就不跨重启保留；desired_running 保持不变，下次启动按它恢复（暂停状态）
        for (_, b) in self.bots.lock().drain() {
            b.abort();
        }
        self.hub.shutdown();
        self.persist.flush_critical(Duration::from_secs(5));
    }
}

/// 每 30 秒检查一次运行中的 Bot 用着的匹配对在目录里还健不健康（见 `Runtime::disable_unhealthy_pairs`）
async fn pair_watchdog(rt: Weak<Runtime>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await; // 第一次立刻返回，跳过：刚启动时让 Bot 先稳定下来
    loop {
        tick.tick().await;
        let Some(rt) = rt.upgrade() else { return };
        rt.disable_unhealthy_pairs().await;
    }
}

/// 每 10 秒看一眼行情 feed 的任务还活着没有，死了就重建（见 `Hub::revive_dead`）
async fn feed_watchdog(rt: Weak<Runtime>) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let Some(rt) = rt.upgrade() else { return };
        rt.hub.revive_dead();
    }
}

/// 校验库里保存的实盘 lot：能解析，且每个 lot 引用的匹配对下标和 lane 都在这个 Bot 里
pub(crate) fn validate_restored_lots(json: &str, n_pairs: usize) -> Result<(), BotError> {
    let lots: Vec<moi_portfolio::Lot> = serde_json::from_str(json).map_err(|e| BotError::Invalid(format!("库里保存的实盘 lot 数据损坏（{e}）：不能启动。先去交易所核对真实持仓，再在 Bot 详情里「清除已保存的 lot」")))?;
    for l in &lots {
        if usize::from(l.pair) >= n_pairs || l.lane.0 != 0 {
            return Err(BotError::Invalid(format!(
                "库里保存的实盘 lot（#{}）引用了不存在的匹配对 / lane：这个 Bot 的匹配对在 lot 开出来之后被改过。不能启动——还原匹配对，或者先去交易所处理掉对应的真实持仓，再「清除已保存的 lot」",
                l.id
            )));
        }
    }
    Ok(())
}

/// 每秒汇总各 Bot 的未平名义额，把“同类（实盘 / 纸面分开）其它 Bot 的合计”推给每个 Bot：总名义额上限对同一类 Bot 合计生效。
async fn exposure_loop(rt: Weak<Runtime>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let Some(rt) = rt.upgrade() else { return };
        let bots = rt.bots.lock();
        let each: Vec<(i64, bool, f64)> = bots.iter().filter(|(_, b)| !b.is_finished()).map(|(id, b)| (*id, b.live, b.snapshot().notional_usd)).collect();
        for (id, external) in external_notionals(&each) {
            if let Some(b) = bots.get(&id) {
                b.send(BotCmd::SetExternal(external));
            }
        }
    }
}

/// 每个 Bot 看到的“其它 Bot 的未平名义额”。**实盘和纸面分开算**：总名义额上限对“同一类”Bot 合计生效——
/// 纸面的模拟敞口不是真钱，不该占实盘的额度（实盘上限还被配置文件压得很低）；反过来实盘的敞口也不该拖纸面的后腿。
/// 输入 `(Bot id, 是否实盘, 自己的名义额)`。
fn external_notionals(bots: &[(i64, bool, f64)]) -> Vec<(i64, f64)> {
    let total = |live: bool| -> f64 { bots.iter().filter(|b| b.1 == live).map(|b| b.2).sum::<f64>() + 0.0 };
    let (live_total, paper_total) = (total(true), total(false));
    bots.iter().map(|(id, live, own)| (*id, ((if *live { live_total } else { paper_total }) - own).max(0.0))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::{Dir, LaneId};
    use moi_core::Qty;
    use moi_portfolio::{OpenFill, Portfolio};

    fn lots_json(pair: u16, lane: u16) -> String {
        let mut p = Portfolio::new();
        p.open_lot(OpenFill { lane: LaneId(lane), pair, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.0), px_a: 100.1, px_b: 100.0, fees_usd: 0.0, ts: 1, expected_margin_bp: 10.0, mu_bp: 0.0 });
        serde_json::to_string(&p.lots_snapshot()).unwrap()
    }

    /// 关键写入必须严格按入队顺序：连着写 500 个版本的 lot，最后落在库里的一定是最后一个
    #[test]
    fn critical_writes_land_in_order_and_flush_waits_for_them() {
        let store = Arc::new(Mutex::new(moi_store::Store::open_memory().unwrap()));
        let bot = {
            let mut s = store.lock();
            let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
            s.create_bot(&moi_store::NewBot { name: "b".into(), note: String::new(), strategy_id: st.id, mode: "live".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into() }, &[], 1).unwrap().id
        };
        let p = Persist::spawn(store.clone());
        for v in 0..500i64 {
            p.write("测试", move |s| s.put_bot_lots(bot, v, &format!("[{v}]")));
        }
        assert!(p.flush_critical(Duration::from_secs(10)));
        assert_eq!(store.lock().get_bot_lots(bot).unwrap(), Some((499, "[499]".to_string())), "最后写的必须是最后落库的");
        // 失败的写入只记日志，不挡后面的；屏障照样返回
        p.write("必然失败", |_| Err(moi_store::StoreError::NotFound));
        p.write("测试", move |s| s.put_bot_lots(bot, 500, "[500]"));
        assert!(p.flush_critical(Duration::from_secs(10)));
        assert_eq!(store.lock().get_bot_lots(bot).unwrap().unwrap().0, 500);
    }

    #[test]
    fn paper_and_live_exposure_do_not_count_against_each_other() {
        // 实盘 A 占 300、实盘 B 占 200、纸面 C 占 5000、纸面 D 占 1000
        let bots = [(1, true, 300.0), (2, true, 200.0), (3, false, 5000.0), (4, false, 1000.0)];
        let ext: std::collections::HashMap<i64, f64> = external_notionals(&bots).into_iter().collect();
        assert_eq!(ext[&1], 200.0, "实盘只看其它实盘");
        assert_eq!(ext[&2], 300.0);
        assert_eq!(ext[&3], 1000.0, "纸面只看其它纸面：纸面的 5000 不占实盘的额度");
        assert_eq!(ext[&4], 5000.0);
        // 一个 Bot 单独跑：没有“其它”；浮点误差不会变成负数
        assert_eq!(external_notionals(&[(9, true, 123.4)]), vec![(9, 0.0)]);
        assert!(external_notionals(&[]).is_empty());
    }

    #[test]
    fn restored_live_lots_must_match_the_bots_pairs_and_must_parse() {
        // 对得上：通过（空数组也通过）
        assert!(validate_restored_lots(&lots_json(0, 0), 1).is_ok());
        assert!(validate_restored_lots(&lots_json(1, 0), 2).is_ok());
        assert!(validate_restored_lots("[]", 0).is_ok());
        // 匹配对被删 / 改过：lot 引用的下标越界 → 不能启动，并且说清楚怎么办
        match validate_restored_lots(&lots_json(1, 0), 1) {
            Err(BotError::Invalid(m)) => assert!(m.contains("匹配对") && m.contains("清除已保存的 lot"), "{m}"),
            o => panic!("{o:?}"),
        }
        // lane 不是 0（一个实盘 Bot 只有一条 lane）
        assert!(matches!(validate_restored_lots(&lots_json(0, 3), 5), Err(BotError::Invalid(_))));
        // 数据损坏：明说，不当成“没有 lot”
        for bad in ["not json", "{}", "[{\"id\":1}]"] {
            match validate_restored_lots(bad, 1) {
                Err(BotError::Invalid(m)) => assert!(m.contains("损坏"), "{bad}: {m}"),
                o => panic!("{bad}: {o:?}"),
            }
        }
    }
}
