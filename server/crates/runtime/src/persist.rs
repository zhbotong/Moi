//! 落库线程：行情线程 / actor 只管 `try_send`，由这个 std 线程批量写 SQLite。
//!
//! 约定：
//! - 入队永远不阻塞、也不 panic：队列满了就丢并计数（`dropped`），行情路径比一根 bar 重要；
//! - 与 API 共用同一个 `Arc<Mutex<Store>>`（不开第二个 SQLite 连接），写的时候短暂持锁；
//! - bar 保留 7 天、Bot 事件保留 14 天，每小时清理一次。

use moi_store::{BarRow, NewBotEvent, Store};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type SharedStore = Arc<Mutex<Store>>;

const QUEUE: usize = 8192;
const FLUSH_EVERY: Duration = Duration::from_secs(1);
const FLUSH_AT: usize = 256;
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
const BAR_KEEP_MS: i64 = 7 * 24 * 3_600_000;
const EVENT_KEEP_MS: i64 = 14 * 24 * 3_600_000;

/// 谁在写价差 bar。
///
/// `spread_bars` 的主键是（匹配对，时间桶），**没有“来源”这一列**：同一个匹配对上如果有两个引擎（策略的监控、Bot 自己的引擎，
/// 甚至两个策略的监控）都在写，它们会互相覆盖同一行，历史曲线就在两套估计器（不同的时段规则、不同的 μ / σ）之间来回跳。
/// 所以每个匹配对同一时刻只让一个来源写，见 [`BarLeases`]。
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BarOwner {
    /// 策略的监控引擎（常驻，只要策略有关注这个对就在）
    Monitor(i64),
    /// Bot 自己的引擎
    Bot(i64),
}

impl BarOwner {
    /// 谁更有资格写：监控压过 Bot（监控常驻，Bot 启停不会让这条曲线的性质变掉；Bot 只在没有监控的对上补位）；
    /// 同类里 id 小的优先，这样两个策略都关注同一个对时，选谁是稳定的，不随重启顺序变
    fn rank(self) -> (u8, i64) {
        match self {
            BarOwner::Monitor(id) => (1, -id),
            BarOwner::Bot(id) => (0, -id),
        }
    }
}

/// 写入权多久没写 bar 就算失效。bar 每 5 秒一根，所以 30 秒没动静 = 持有者停了（Bot 停了、策略被取消关注、行情断了），别人可以接手
const BAR_LEASE_STALE_MS: i64 = 30_000;

struct BarLease {
    owner: BarOwner,
    last_ms: i64,
}

/// 每个匹配对当前的 bar 写入权。持有者每写一根就续期；排名更高的来源随时可以抢；持有者失效后任何人可以接手
#[derive(Default)]
pub(crate) struct BarLeases(HashMap<i64, BarLease>);

impl BarLeases {
    /// `owner` 现在能不能写 `pair` 的 bar（能就顺便占住 / 续期）
    pub(crate) fn allow(&mut self, owner: BarOwner, pair: i64, now_ms: i64) -> bool {
        match self.0.get_mut(&pair) {
            Some(l) if l.owner == owner => {
                l.last_ms = now_ms;
                true
            }
            Some(l) if now_ms - l.last_ms <= BAR_LEASE_STALE_MS && l.owner.rank() >= owner.rank() => false,
            _ => {
                self.0.insert(pair, BarLease { owner, last_ms: now_ms });
                true
            }
        }
    }
}

enum Msg {
    Bar(BarRow),
    Events(Vec<NewBotEvent>),
    Estimator { scope: &'static str, scope_id: i64, pair: i64, ts_ms: i64, json: String, hash: String },
}

type CritFn = Box<dyn FnOnce(&Store) -> Result<(), moi_store::StoreError> + Send>;

/// 关键写入：按入队顺序在专用线程里一个一个执行
enum Crit {
    Job(&'static str, CritFn),
    /// 屏障：前面的都写完之后回一声
    Barrier(SyncSender<()>),
}

#[derive(Clone)]
pub struct Persist {
    tx: SyncSender<Msg>,
    crit: Sender<Crit>,
    dropped: Arc<AtomicU64>,
    store: SharedStore,
    /// 对外告警的出口（配置了才有）。告警级事件落库的同时送一份进去
    alerts: Arc<std::sync::OnceLock<crate::notify::AlertSink>>,
    /// 价差 bar 的写入权：同一个匹配对同一时刻只有一个来源在写
    bar_leases: Arc<Mutex<BarLeases>>,
}

impl Persist {
    pub fn spawn(store: SharedStore) -> Persist {
        let (tx, rx) = sync_channel::<Msg>(QUEUE);
        let st = store.clone();
        std::thread::Builder::new()
            .name("moi-persist".into())
            .spawn(move || {
                let mut bars: Vec<BarRow> = Vec::new();
                let mut events: Vec<NewBotEvent> = Vec::new();
                let mut ests: Vec<Msg> = Vec::new();
                let mut last_flush = Instant::now();
                let mut last_prune = Instant::now();
                loop {
                    let closed = match rx.recv_timeout(FLUSH_EVERY) {
                        Ok(Msg::Bar(b)) => {
                            bars.push(b);
                            false
                        }
                        Ok(Msg::Events(mut e)) => {
                            events.append(&mut e);
                            false
                        }
                        Ok(m) => {
                            ests.push(m);
                            false
                        }
                        Err(RecvTimeoutError::Timeout) => false,
                        Err(RecvTimeoutError::Disconnected) => true,
                    };
                    if closed || bars.len() + ests.len() + events.len() >= FLUSH_AT || last_flush.elapsed() >= FLUSH_EVERY {
                        if !bars.is_empty() || !ests.is_empty() || !events.is_empty() {
                            let mut s = st.lock();
                            if let Err(e) = s.put_spread_bars(&bars) {
                                tracing::warn!("写入价差 bar 失败: {e}");
                            }
                            if let Err(e) = s.insert_bot_events(&events) {
                                tracing::warn!("写入 Bot 事件失败: {e}");
                            }
                            events.clear();
                            for m in ests.drain(..) {
                                if let Msg::Estimator { scope, scope_id, pair, ts_ms, json, hash } = m {
                                    if let Err(e) = s.put_estimator_state(scope, scope_id, pair, ts_ms, &json, &hash) {
                                        tracing::warn!("写入估计器状态失败: {e}");
                                    }
                                }
                            }
                            bars.clear();
                        }
                        last_flush = Instant::now();
                    }
                    if last_prune.elapsed() >= PRUNE_EVERY {
                        last_prune = Instant::now();
                        let now = moi_core::now_wall_ms();
                        let s = st.lock();
                        match s.prune_spread_bars(now - BAR_KEEP_MS) {
                            Ok(n) if n > 0 => tracing::info!("清理了 {n} 条 7 天前的价差 bar"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!("清理价差 bar 失败: {e}"),
                        }
                        match s.prune_bot_events(now - EVENT_KEEP_MS) {
                            Ok(n) if n > 0 => tracing::info!("清理了 {n} 条 14 天前的 Bot 事件"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!("清理 Bot 事件失败: {e}"),
                        }
                    }
                    if closed {
                        break;
                    }
                }
            })
            .expect("启动落库线程");
        // 关键写入的专用线程：无界队列（这类写入很稀少：lot 变了才写）、严格按顺序、绝不丢
        let (crit_tx, crit_rx) = channel::<Crit>();
        let st = store.clone();
        std::thread::Builder::new()
            .name("moi-persist-crit".into())
            .spawn(move || {
                while let Ok(job) = crit_rx.recv() {
                    match job {
                        Crit::Job(what, f) => {
                            if let Err(e) = f(&st.lock()) {
                                tracing::error!("写入{what}失败：{e}");
                            }
                        }
                        Crit::Barrier(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("启动关键写入线程");
        Persist { tx, crit: crit_tx, dropped: Arc::new(AtomicU64::new(0)), store, alerts: Arc::new(std::sync::OnceLock::new()), bar_leases: Arc::new(Mutex::new(BarLeases::default())) }
    }

    /// 落一根价差 bar。`owner` 不是这个匹配对当前的写入者就直接丢掉（见 [`BarOwner`]）
    pub fn bar(&self, owner: BarOwner, b: BarRow) {
        if !self.bar_leases.lock().allow(owner, b.market_pair_id, moi_core::now_wall_ms()) {
            return;
        }
        if self.tx.try_send(Msg::Bar(b)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 接上对外告警（只能接一次；返回是否接上了）
    pub fn set_alert_sink(&self, sink: crate::notify::AlertSink) -> bool {
        self.alerts.set(sink).is_ok()
    }

    pub fn bot_events(&self, events: Vec<NewBotEvent>) {
        // 告警级的同时推给对外告警（不阻塞）。所有 Bot 事件都从这里落库，所以崩溃、冻结、自动暂停、熔断都覆盖到
        if let Some(sink) = self.alerts.get() {
            for e in events.iter().filter(|e| e.level == "alert") {
                sink.offer(e);
            }
        }
        if !events.is_empty() && self.tx.try_send(Msg::Events(events)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn estimator(&self, scope: &'static str, scope_id: i64, pair: i64, ts_ms: i64, json: String, hash: String) {
        if self.tx.try_send(Msg::Estimator { scope, scope_id, pair, ts_ms, json, hash }).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 同步读一个运行时设置（启动时恢复状态用）。读不到 / 读库失败都是 `None`
    pub fn read_setting(&self, key: &str) -> Option<String> {
        self.store.lock().get_setting(key).ok().flatten()
    }

    /// 启动时恢复估计器（同步读库）：过期或估计器参数哈希不符就返回 None
    pub fn load_estimator(&self, scope: &str, scope_id: i64, pair: i64, hash: &str, now_ms: i64) -> Option<String> {
        const MAX_AGE_MS: i64 = 72 * 3_600_000;
        self.store.lock().get_estimator_state(scope, scope_id, pair, hash, now_ms, MAX_AGE_MS).ok().flatten()
    }

    /// 必须写进去的状态（实盘 lot、意图序号高水位、试用期计数）：和 `bar` / `bot_events` 不同，这些**不能丢，也不能乱序**。
    /// 不走会丢弃的队列；也不能每次都 `spawn_blocking` 一个新任务——两次相邻的写（比如 lot 先后两个版本）会落在不同线程上，
    /// 旧的可能比新的晚拿到数据库锁，把旧数据覆盖到新数据上，重启对账就拿到了过期的 lot。所以全部交给一个专用线程按入队顺序写。
    /// 失败会记 error 日志。不依赖 tokio 运行时。
    pub fn write(&self, what: &'static str, f: impl FnOnce(&Store) -> Result<(), moi_store::StoreError> + Send + 'static) {
        if self.crit.send(Crit::Job(what, Box::new(f))).is_err() {
            tracing::error!("关键写入线程已经退出：{what}没有写进去");
        }
    }

    /// 等前面入队的关键写入全部落库（最多等 `timeout`）。进程退出前必须调：Bot 停止时写的最终 lot 和意图序号
    /// 是下次启动对账的依据，退出太快会丢。返回是否在时限内写完。
    pub fn flush_critical(&self, timeout: Duration) -> bool {
        let (done_tx, done_rx) = sync_channel::<()>(1);
        if self.crit.send(Crit::Barrier(done_tx)).is_err() {
            return false;
        }
        done_rx.recv_timeout(timeout).is_ok()
    }

    /// 因队列满被丢掉的条数（健康页展示）
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000;

    #[test]
    fn the_first_writer_keeps_the_pair_and_a_second_equal_writer_is_dropped() {
        let mut l = BarLeases::default();
        assert!(l.allow(BarOwner::Bot(1), 7, T0));
        assert!(l.allow(BarOwner::Bot(1), 7, T0 + 5_000), "持有者续期");
        // 另一个 id 更大的 Bot 想写同一个对：丢（实际上一个对同时只会有一个 Bot，这里只是锁住规则）
        assert!(!l.allow(BarOwner::Bot(2), 7, T0 + 6_000));
        // 别的匹配对互不影响
        assert!(l.allow(BarOwner::Bot(2), 8, T0 + 6_000));
    }

    #[test]
    fn a_monitor_outranks_a_bot_in_both_orders() {
        // Bot 先到：监控来了就接手，Bot 的 bar 从此被丢
        let mut l = BarLeases::default();
        assert!(l.allow(BarOwner::Bot(1), 7, T0));
        assert!(l.allow(BarOwner::Monitor(3), 7, T0 + 1_000), "监控排名更高：抢得过来");
        assert!(!l.allow(BarOwner::Bot(1), 7, T0 + 2_000));
        assert!(l.allow(BarOwner::Monitor(3), 7, T0 + 5_000));
        assert!(!l.allow(BarOwner::Bot(1), 7, T0 + 7_000), "监控一直在写：Bot 一直被挡着");
        // 监控先到：Bot 一开始就被挡
        let mut l = BarLeases::default();
        assert!(l.allow(BarOwner::Monitor(3), 9, T0));
        assert!(!l.allow(BarOwner::Bot(1), 9, T0 + 1_000));
    }

    #[test]
    fn with_two_monitors_the_lower_strategy_id_wins_regardless_of_start_order() {
        let mut l = BarLeases::default();
        assert!(l.allow(BarOwner::Monitor(5), 7, T0));
        assert!(l.allow(BarOwner::Monitor(2), 7, T0 + 1_000), "id 小的抢得过来");
        assert!(!l.allow(BarOwner::Monitor(5), 7, T0 + 2_000));
        assert!(!l.allow(BarOwner::Monitor(9), 7, T0 + 3_000));
    }

    #[test]
    fn a_silent_owner_loses_the_pair_after_the_stale_window_and_gets_it_back_by_rank() {
        let mut l = BarLeases::default();
        assert!(l.allow(BarOwner::Monitor(3), 7, T0));
        // 监控停了（策略不再关注这个对）：窗口之内 Bot 还是被挡
        assert!(!l.allow(BarOwner::Bot(1), 7, T0 + BAR_LEASE_STALE_MS));
        // 窗口过了：Bot 补位，曲线不断
        assert!(l.allow(BarOwner::Bot(1), 7, T0 + BAR_LEASE_STALE_MS + 1));
        assert!(l.allow(BarOwner::Bot(1), 7, T0 + BAR_LEASE_STALE_MS + 6_000));
        // 监控回来了：排名更高，立刻抢回
        assert!(l.allow(BarOwner::Monitor(3), 7, T0 + BAR_LEASE_STALE_MS + 7_000));
        assert!(!l.allow(BarOwner::Bot(1), 7, T0 + BAR_LEASE_STALE_MS + 8_000));
    }
}
