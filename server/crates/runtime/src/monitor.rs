//! 监控 actor：一个策略模板观察的所有匹配对共用一个引擎，只出信号、不下单（Top 的 `Kind::Monitor`）。
//!
//! 一个 tokio 任务持有 `Engine`，`select!` 在“行情事件 / 控制命令 / 200ms tick”之间：
//! - 引擎的 `Bar`（5 秒价差聚合）和 `State`（估计器状态）交给落库线程；
//! - 引擎要求重订 Lighter 订单簿（nonce 断档）时，经订阅句柄路由回对应的 feed；
//! - 每秒发布一份快照（`watch`），API 只读它，永远不会阻塞引擎；
//! - 每一步都包在 `catch_unwind` 里：引擎 panic 只会让这个 actor 停下并报告错误，不会带走进程里的其它任务。

use crate::hub::{Hub, Subscription};
use crate::pairs::BuiltPair;
use crate::persist::Persist;
use moi_core::FeedCmd;
use moi_store::BarRow;
use moi_strategy::view::EngineHealth;
use moi_strategy::{Bar, Calendar, Engine, EngineOut, PairView, Params, SessionKind};
use moi_trader::hotparams::{apply_hot, ParamSet};
use serde::Serialize;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

const TICK: Duration = Duration::from_millis(200);
const PUBLISH_EVERY_MS: i64 = 1000;
const EVENT_QUEUE: usize = 8192;
/// 估计器状态落库的最小间隔由引擎自己控制（每分钟一次）；这里的作用域名用来区分“模板”和以后的“bot”
pub const SCOPE_STRATEGY: &str = "strategy";

pub struct MonitorSpec {
    pub strategy_id: i64,
    pub version: i64,
    pub params: ParamSet,
    pub pairs: Vec<BuiltPair>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PairSnapshot {
    pub market_pair_id: i64,
    #[serde(flatten)]
    pub view: PairView,
}

#[derive(Clone, Debug, Serialize)]
pub struct MonitorSnapshot {
    pub strategy_id: i64,
    /// 当前跑着的参数是模板的哪个版本
    pub version: i64,
    /// `running` / `error` / `stopped`
    pub state: &'static str,
    pub error: Option<String>,
    pub ts_ms: i64,
    /// 最近一次 tick 比预期晚了多少毫秒（线程饿死 / 机器卡顿的信号）
    pub tick_lag_ms: i64,
    /// 因为订阅队列满而丢掉的行情事件数（健康时应该是 0）
    pub dropped_events: u64,
    pub engine: EngineHealth,
    /// 模板里已经改了、但需要重启才生效的参数
    pub pending_restart: Vec<String>,
    pub pairs: Vec<PairSnapshot>,
}

enum Cmd {
    /// 模板有了新版本：热更新参数立刻生效，需重启的参数记为待重启
    SetParams { version: i64, params: Box<ParamSet> },
}

pub struct Monitor {
    cmd: mpsc::UnboundedSender<Cmd>,
    snap: watch::Receiver<Arc<MonitorSnapshot>>,
    task: JoinHandle<()>,
}

impl Monitor {
    pub fn spawn(hub: &Hub, spec: MonitorSpec, persist: Persist, calendar: Calendar) -> Monitor {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let initial = Arc::new(MonitorSnapshot {
            strategy_id: spec.strategy_id,
            version: spec.version,
            state: "running",
            error: None,
            ts_ms: moi_core::now_wall_ms(),
            tick_lag_ms: 0,
            dropped_events: 0,
            engine: EngineHealth::default(),
            pending_restart: vec![],
            pairs: vec![],
        });
        let (snap_tx, snap_rx) = watch::channel(initial);
        let subs: Vec<_> = spec.pairs.iter().enumerate().map(|(i, p)| p.sub(i as u16)).collect();
        // 订阅在这里（调用方的运行时上下文里）同步完成：actor 一启动就已经在收事件
        let sub = hub.subscribe(&subs, EVENT_QUEUE);
        let task = tokio::spawn(run(spec, sub, persist, calendar, cmd_rx, snap_tx));
        Monitor { cmd: cmd_tx, snap: snap_rx, task }
    }

    pub fn snapshot(&self) -> Arc<MonitorSnapshot> {
        self.snap.borrow().clone()
    }

    pub fn set_params(&self, version: i64, params: ParamSet) {
        let _ = self.cmd.send(Cmd::SetParams { version, params: Box::new(params) });
    }

    /// 停止并释放订阅（actor 被丢弃时它持有的订阅句柄跟着释放，hub 随后会收缩 feed）
    pub fn stop(self) {
        self.task.abort();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 估计器状态能不能沿用，取决于影响估计器的参数和这一对的时段类型——它们变了，旧状态就不能用。
pub(crate) fn estimator_hash(p: &Params, kind: SessionKind) -> String {
    let canon = format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{}",
        p.hl_a_s, p.hl_pi_fast_s, p.hl_pi_slow_s, p.hl_off_s, p.hl_sigma_s, p.hl_phi_s, p.rho, p.w_close, p.clip_sigma, p.sigma_floor_bp, p.warmup_samples, p.warmup_rth_secs, kind.as_str()
    );
    // FNV-1a 64：稳定、无依赖（不能用 DefaultHasher：它的算法不保证跨 Rust 版本不变）
    let mut h: u64 = 0xcbf29ce484222325;
    for b in canon.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

pub(crate) fn bar_row(market_pair_id: i64, b: &Bar) -> BarRow {
    BarRow {
        market_pair_id,
        // 引擎的 Bar.ts_bucket 是 Unix **秒**（5 秒一格，沿用 Top）；Moi 的存储、清理、接口一律用毫秒，在这里换算。
        // 弄错单位的后果很隐蔽：按时间范围查不到任何 bar，而且保留期清理会把所有 bar 当成过期删掉。
        ts_bucket: b.ts_bucket * 1000,
        x_mid_bp: b.x_mid_bp,
        mu_bp: b.mu_bp,
        sigma_bp: b.sigma_bp,
        e_plus_bp: b.e_plus_bp,
        e_minus_bp: b.e_minus_bp,
        m_plus_bp: b.m_plus_bp,
        m_minus_bp: b.m_minus_bp,
        thr_plus_bp: b.thr_plus_bp,
        thr_minus_bp: b.thr_minus_bp,
        a_spread_bp: b.a_spread_bp,
        b_spread_bp: b.b_spread_bp,
        fund_a_bp_h: b.fund_a_bp_h,
        fund_b_bp_h: b.fund_b_bp_h,
        session: b.session.clone(),
    }
}

enum Step {
    Event(moi_core::Event),
    Cmd(Cmd),
    Tick,
}

async fn run(spec: MonitorSpec, mut sub: Subscription, persist: Persist, calendar: Calendar, mut cmd_rx: mpsc::UnboundedReceiver<Cmd>, snap_tx: watch::Sender<Arc<MonitorSnapshot>>) {
    let ids: Vec<i64> = spec.pairs.iter().map(|p| p.market_pair_id).collect();
    let kinds: Vec<SessionKind> = spec.pairs.iter().map(|p| p.meta.session_kind).collect();
    let mut running = spec.params.clone();
    let mut version = spec.version;
    let mut engine = Engine::new(spec.pairs.iter().map(|p| (p.cfg.clone(), p.meta.clone())).collect(), running.strategy.clone(), calendar);
    // 恢复估计器：省掉每次重启后 30 分钟的预热
    let now0 = moi_core::now_wall_ms();
    for (i, id) in ids.iter().enumerate() {
        let hash = estimator_hash(&running.strategy, kinds[i]);
        if let Some(j) = persist.load_estimator(SCOPE_STRATEGY, spec.strategy_id, *id, &hash, now0) {
            if engine.restore_estimator(i, &j) {
                tracing::info!("策略 {} 的对 {id}：已恢复估计器状态", spec.strategy_id);
            }
        }
    }

    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut out: Vec<EngineOut> = Vec::new();
    let mut last_publish = 0i64;
    let mut last_tick = moi_core::now_wall_ms();
    let mut lag = 0i64;
    let mut pending: Vec<String> = Vec::new();

    let snapshot = |engine: &Engine, now: i64, lag: i64, version: i64, pending: &[String], dropped: u64, state: &'static str, error: Option<String>| MonitorSnapshot {
        strategy_id: spec.strategy_id,
        version,
        state,
        error,
        ts_ms: now,
        tick_lag_ms: lag,
        dropped_events: dropped,
        engine: engine.health(),
        pending_restart: pending.to_vec(),
        pairs: engine.views(now).into_iter().enumerate().map(|(i, view)| PairSnapshot { market_pair_id: ids[i], view }).collect(),
    };

    loop {
        let step = tokio::select! {
            ev = sub.rx.recv() => match ev { Some(ev) => Step::Event(ev), None => break },
            cmd = cmd_rx.recv() => match cmd { Some(c) => Step::Cmd(c), None => break },
            _ = tick.tick() => Step::Tick,
        };
        let now = moi_core::now_wall_ms();
        let dropped = sub.dropped();
        let result = catch_unwind(AssertUnwindSafe(|| {
            match step {
                Step::Event(ev) => {
                    engine.on_event(&ev, &mut out);
                    None
                }
                Step::Cmd(Cmd::SetParams { version: v, params }) => {
                    let (merged, pend) = apply_hot(&running, &params);
                    engine.set_params(merged.strategy.clone());
                    running = merged;
                    version = v;
                    pending = pend;
                    Some(snapshot(&engine, now, lag, version, &pending, dropped, "running", None))
                }
                Step::Tick => {
                    lag = (now - last_tick - TICK.as_millis() as i64).max(0);
                    last_tick = now;
                    engine.on_tick(now, &mut out);
                    (now - last_publish >= PUBLISH_EVERY_MS).then(|| {
                        last_publish = now;
                        snapshot(&engine, now, lag, version, &pending, dropped, "running", None)
                    })
                }
            }
        }));
        match result {
            Ok(Some(s)) => {
                let _ = snap_tx.send(Arc::new(s));
            }
            Ok(None) => {}
            Err(p) => {
                let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "未知 panic".into());
                tracing::error!("策略 {} 的监控引擎 panic：{msg}", spec.strategy_id);
                let mut s = (**snap_tx.borrow()).clone();
                s.state = "error";
                s.error = Some(format!("引擎异常停止：{msg}"));
                s.ts_ms = now;
                let _ = snap_tx.send(Arc::new(s));
                return;
            }
        }
        for o in out.drain(..) {
            match o {
                EngineOut::Feed(FeedCmd::Resync { pair }) => {
                    sub.resync(pair);
                }
                EngineOut::Bar(b) => {
                    if let Some(id) = ids.get(b.pair as usize) {
                        persist.bar(crate::persist::BarOwner::Monitor(spec.strategy_id), bar_row(*id, &b));
                    }
                }
                EngineOut::State { pair, ts_ms, json } => {
                    if let (Some(id), Some(kind)) = (ids.get(pair as usize), kinds.get(pair as usize)) {
                        persist.estimator(SCOPE_STRATEGY, spec.strategy_id, *id, ts_ms, json, estimator_hash(&running.strategy, *kind));
                    }
                }
                EngineOut::Session { .. } => {}
            }
        }
    }
    let mut s = (**snap_tx.borrow()).clone();
    s.state = "stopped";
    s.ts_ms = moi_core::now_wall_ms();
    let _ = snap_tx.send(Arc::new(s));
}
