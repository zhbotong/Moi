//! 行情 hub：每个交易所实例（venue + REST 地址）一条 WebSocket 连接，被所有观察者 / bot 共享。
//!
//! 为什么需要它：Top 是一个进程一份固定的币种列表，Moi 里模板和 bot 随时增减，而且同一个市场
//! （比如 Lighter 的 NVDA）会被好几个观察者同时用。所以：
//! - 每个 feed 给它的市场分配**稳定的 slot 编号**（只增不减），feed 发出的事件里 `pair` 就是 slot；
//! - 每个订阅者有自己的**本地 pair 编号**（就是它引擎里的下标），hub 在分发时把 slot 翻译成本地编号；
//! - 订阅者的集合变化时，**防抖后重建该 feed 的连接**（订阅集合变了才重建；重建时给该 feed 的订阅者发一个
//!   合成的 `Link Down`，新连接上来后 feed 自己会发 `Link Up`）。这比在线增删订阅简单得多，代价是增减
//!   市场的瞬间同一个 feed 上的所有订阅者会短暂断线一次——引擎对断线的处理本来就是“停止开仓、平仓照常”。
//! - 订阅者的队列是有界的，满了就丢事件并计数：HL 的每条 `l2Book` 都是整本快照、Lighter 有 nonce 校验会自己
//!   要求重订，所以丢事件是自愈的，不会让一个慢订阅者把整条行情拖住。

use moi_core::{Event, FeedCmd, LinkState, Payload, Venue, PAIR_NONE};
use moi_venue_api::{FeedCtl, FeedStats, FeedStatsView, RawFrame};
use moi_venue_hl::HlFeedCfg;
use moi_venue_lighter::LtFeedCfg;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// 订阅集合变化后等多久再重建连接（把启动时一连串订阅合并成一次）
const RECONCILE_DELAY: Duration = Duration::from_millis(400);
/// feed → hub 的缓冲：满了会反压到 WebSocket 读循环（行情不丢，宁可慢）
const FEED_QUEUE: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FeedKey {
    pub venue: Venue,
    pub rest_url: String,
}

impl FeedKey {
    pub fn new(venue: Venue, rest_url: &str) -> Self {
        Self { venue, rest_url: rest_url.trim().trim_end_matches('/').to_string() }
    }
}

/// 订阅者要的一个匹配对：本地编号 + 两边的市场
#[derive(Clone, Debug)]
pub struct PairSub {
    pub local: u16,
    pub hl_rest: String,
    /// Hyperliquid 的币名，例如 `io:NVDA`
    pub hl_coin: String,
    pub lt_rest: String,
    pub lt_market: u32,
}

/// 订阅者要的单个市场（供 `directional`、`market_making` 等单腿策略使用）
#[derive(Clone, Debug)]
pub struct SingleMarketSub {
    pub local: u16,
    pub venue: Venue,
    pub rest_url: String,
    /// 交易所侧市场标识（Hyperliquid 为币名如 `BTC` / `io:NVDA`，Lighter 为数字 market_id 字符串）
    pub ext: String,
}

struct SubEntry {
    tx: mpsc::Sender<Event>,
    /// 每个 feed：slot → 本地 pair
    routes: HashMap<FeedKey, HashMap<u16, u16>>,
    /// 每个 feed：这个订阅者要的市场（ext）
    wants: HashMap<FeedKey, BTreeSet<String>>,
    /// 本地 pair → (Lighter feed, slot)：引擎的 resync 请求要发回对应的 feed
    lt_of_local: HashMap<u16, (FeedKey, u16)>,
    dropped: Arc<AtomicU64>,
}

struct Running {
    task: JoinHandle<()>,
    pump: JoinHandle<()>,
    /// 只有 Lighter 的 feed 有（重订订单簿）
    cmds: Option<mpsc::UnboundedSender<FeedCmd>>,
    stats: Arc<FeedStats>,
}

#[derive(Default)]
struct FeedState {
    /// ext → slot。稳定、只增不减：slot 一旦分配，同一进程内不会换给别的市场
    slots: HashMap<String, u16>,
    next_slot: u16,
    running: Option<Running>,
    running_set: BTreeSet<String>,
    reconcile_pending: bool,
}

/// 按 feed 给出原始帧出口（录制用）：每个 feed 录到自己的目录，回放时才知道哪些帧属于哪个交易所实例
pub type RawFactory = Arc<dyn Fn(&FeedKey) -> Option<mpsc::Sender<RawFrame>> + Send + Sync>;

#[derive(Default)]
struct HubInner {
    feeds: HashMap<FeedKey, FeedState>,
    subs: HashMap<u64, SubEntry>,
    next_sub: u64,
    /// 原始帧出口工厂（录制用）。`None` = 不录
    raw: Option<RawFactory>,
}

#[derive(Clone, Default)]
pub struct Hub {
    inner: Arc<Mutex<HubInner>>,
}

/// 订阅句柄：`rx` 里是已经翻译成本地 pair 编号的事件；丢弃它就取消订阅。
pub struct Subscription {
    pub rx: mpsc::Receiver<Event>,
    id: u64,
    hub: Hub,
    dropped: Arc<AtomicU64>,
}

impl Subscription {
    /// 因为队列满而丢掉的事件数
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// 引擎发现 Lighter 订单簿 nonce 断档，要求重订：把本地 pair 翻译成 slot，发给对应的 feed。
    pub fn resync(&self, local_pair: u16) -> bool {
        let g = self.hub.inner.lock();
        let Some(sub) = g.subs.get(&self.id) else { return false };
        let Some((key, slot)) = sub.lt_of_local.get(&local_pair) else { return false };
        let Some(cmds) = g.feeds.get(key).and_then(|f| f.running.as_ref()).and_then(|r| r.cmds.as_ref()) else { return false };
        cmds.send(FeedCmd::Resync { pair: *slot }).is_ok()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let keys: Vec<FeedKey> = {
            let mut g = self.hub.inner.lock();
            g.subs.remove(&self.id).map(|s| s.wants.into_keys().collect()).unwrap_or_default()
        };
        for k in keys {
            self.hub.schedule_reconcile(k);
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FeedHealth {
    pub venue: &'static str,
    pub rest_url: String,
    pub markets: usize,
    pub subscribers: usize,
    pub connected: bool,
    pub stats: FeedStatsView,
}

fn link_event(venue: Venue, state: LinkState) -> Event {
    Event { ts_mono_ns: 0, ts_wall_ms: moi_core::now_wall_ms(), ts_exch_ms: None, venue, pair: PAIR_NONE, payload: Payload::Link(state) }
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置原始帧出口工厂（录制）。只影响之后新建的连接：要让正在跑的 feed 立刻带上它，再调一次 `rebuild_all`。
    pub fn set_raw_factory(&self, raw: Option<RawFactory>) {
        self.inner.lock().raw = raw;
    }

    /// 让所有正在跑的 feed 重建连接（订阅者会收到一次 Link Down / Up，和订阅集合变化时一样）。
    /// 开关行情录制时用：录制出口在连接建立时才绑定。
    pub fn rebuild_all(&self) {
        let keys: Vec<FeedKey> = {
            let mut g = self.inner.lock();
            g.feeds
                .iter_mut()
                .filter(|(_, f)| f.running.is_some())
                .map(|(k, f)| {
                    // 清空“已订阅集合”，下次对账时它和期望集合不等，就会重建
                    f.running_set.clear();
                    k.clone()
                })
                .collect()
        };
        for k in keys {
            self.schedule_reconcile(k);
        }
    }

    /// 订阅一批匹配对。必须在 tokio 运行时里调用（要启动 feed 任务）。
    pub fn subscribe(&self, pairs: &[PairSub], queue: usize) -> Subscription {
        let (tx, rx) = mpsc::channel(queue.max(64));
        let dropped = Arc::new(AtomicU64::new(0));
        let mut routes: HashMap<FeedKey, HashMap<u16, u16>> = HashMap::new();
        let mut wants: HashMap<FeedKey, BTreeSet<String>> = HashMap::new();
        let mut lt_of_local = HashMap::new();
        let mut late_up: Vec<Event> = Vec::new();
        let id;
        {
            let mut g = self.inner.lock();
            id = g.next_sub;
            g.next_sub += 1;
            for p in pairs {
                let sides = [
                    (FeedKey::new(Venue::Hyperliquid, &p.hl_rest), p.hl_coin.clone()),
                    (FeedKey::new(Venue::Lighter, &p.lt_rest), p.lt_market.to_string()),
                ];
                for (key, ext) in sides {
                    let feed = g.feeds.entry(key.clone()).or_default();
                    let slot = match feed.slots.get(&ext) {
                        Some(s) => *s,
                        None => {
                            // PAIR_NONE 是保留值；65534 个市场不可能用完，到了就明确拒绝而不是回绕
                            assert!(feed.next_slot < PAIR_NONE - 1, "同一个 feed 的 slot 用完了");
                            let s = feed.next_slot;
                            feed.next_slot += 1;
                            feed.slots.insert(ext.clone(), s);
                            s
                        }
                    };
                    routes.entry(key.clone()).or_default().insert(slot, p.local);
                    wants.entry(key.clone()).or_default().insert(ext);
                    if key.venue == Venue::Lighter {
                        lt_of_local.insert(p.local, (key.clone(), slot));
                    }
                }
            }
            // 晚加入的订阅者没赶上 Link Up：feed 已经连着就补发一个
            for key in wants.keys() {
                if g.feeds.get(key).and_then(|f| f.running.as_ref()).is_some_and(|r| r.stats.connected.load(Ordering::Relaxed)) {
                    late_up.push(link_event(key.venue, LinkState::Up));
                }
            }
            for ev in late_up {
                let _ = tx.try_send(ev);
            }
            // Lighter 的整本快照只在“订阅那一刻”发一次，增量没有快照就用不了（引擎在未同步时只会等）。
            // 晚加入一个已经在跑的 feed 的订阅者永远等不到它，所以这里让该市场重订一次：
            // 全体订阅者都会收到新快照，对已经同步的订阅者是幂等的。
            for p in pairs {
                let key = FeedKey::new(Venue::Lighter, &p.lt_rest);
                let ext = p.lt_market.to_string();
                let Some(feed) = g.feeds.get(&key) else { continue };
                if feed.running_set.contains(&ext) {
                    if let (Some(cmds), Some(slot)) = (feed.running.as_ref().and_then(|r| r.cmds.as_ref()), feed.slots.get(&ext)) {
                        let _ = cmds.send(FeedCmd::Resync { pair: *slot });
                    }
                }
            }
            let keys: Vec<FeedKey> = wants.keys().cloned().collect();
            g.subs.insert(id, SubEntry { tx, routes, wants, lt_of_local, dropped: dropped.clone() });
            drop(g);
            for k in keys {
                self.schedule_reconcile(k);
            }
        }
        Subscription { rx, id, hub: self.clone(), dropped }
    }

    /// 订阅一批单交易所市场（供单腿策略使用）。必须在 tokio 运行时里调用。
    pub fn subscribe_markets(&self, markets: &[SingleMarketSub], queue: usize) -> Subscription {
        let (tx, rx) = mpsc::channel(queue.max(64));
        let dropped = Arc::new(AtomicU64::new(0));
        let mut routes: HashMap<FeedKey, HashMap<u16, u16>> = HashMap::new();
        let mut wants: HashMap<FeedKey, BTreeSet<String>> = HashMap::new();
        let mut lt_of_local = HashMap::new();
        let mut late_up: Vec<Event> = Vec::new();
        let id;
        {
            let mut g = self.inner.lock();
            id = g.next_sub;
            g.next_sub += 1;
            for m in markets {
                let key = FeedKey::new(m.venue, &m.rest_url);
                let feed = g.feeds.entry(key.clone()).or_default();
                let slot = match feed.slots.get(&m.ext) {
                    Some(s) => *s,
                    None => {
                        assert!(feed.next_slot < PAIR_NONE - 1, "同一个 feed 的 slot 用完了");
                        let s = feed.next_slot;
                        feed.next_slot += 1;
                        feed.slots.insert(m.ext.clone(), s);
                        s
                    }
                };
                routes.entry(key.clone()).or_default().insert(slot, m.local);
                wants.entry(key.clone()).or_default().insert(m.ext.clone());
                if key.venue == Venue::Lighter {
                    lt_of_local.insert(m.local, (key.clone(), slot));
                }
            }
            for key in wants.keys() {
                if g.feeds.get(key).and_then(|f| f.running.as_ref()).is_some_and(|r| r.stats.connected.load(Ordering::Relaxed)) {
                    late_up.push(link_event(key.venue, LinkState::Up));
                }
            }
            for ev in late_up {
                let _ = tx.try_send(ev);
            }
            for m in markets {
                if m.venue != Venue::Lighter {
                    continue;
                }
                let key = FeedKey::new(Venue::Lighter, &m.rest_url);
                let Some(feed) = g.feeds.get(&key) else { continue };
                if feed.running_set.contains(&m.ext) {
                    if let (Some(cmds), Some(slot)) = (feed.running.as_ref().and_then(|r| r.cmds.as_ref()), feed.slots.get(&m.ext)) {
                        let _ = cmds.send(FeedCmd::Resync { pair: *slot });
                    }
                }
            }
            let keys: Vec<FeedKey> = wants.keys().cloned().collect();
            g.subs.insert(id, SubEntry { tx, routes, wants, lt_of_local, dropped: dropped.clone() });
            drop(g);
            for k in keys {
                self.schedule_reconcile(k);
            }
        }
        Subscription { rx, id, hub: self.clone(), dropped }
    }

    /// 各 feed 的健康状态
    pub fn feeds(&self) -> Vec<FeedHealth> {
        let g = self.inner.lock();
        let mut v: Vec<FeedHealth> = g
            .feeds
            .iter()
            .filter(|(k, f)| f.running.is_some() || g.subs.values().any(|s| s.wants.contains_key(*k)))
            .map(|(k, f)| {
                let stats = f.running.as_ref().map(|r| r.stats.snapshot()).unwrap_or_default();
                FeedHealth {
                    venue: k.venue.as_str(),
                    rest_url: k.rest_url.clone(),
                    markets: f.running_set.len(),
                    subscribers: g.subs.values().filter(|s| s.wants.contains_key(k)).count(),
                    connected: stats.connected,
                    stats,
                }
            })
            .collect();
        v.sort_by(|a, b| (a.venue, &a.rest_url).cmp(&(b.venue, &b.rest_url)));
        v
    }

    /// 看门狗：feed 任务（或把事件分发给订阅者的 pump）意外结束了——panic、异常返回——就让它重建。
    /// 没有它的话，这样的 feed 会永远停在“最后一次的状态”：订阅者收不到任何行情，也收不到断线通知，
    /// 引擎只能靠陈旧度挡住开仓，而界面上看起来还是“已连接”。返回重建的 feed 数。
    pub fn revive_dead(&self) -> usize {
        let keys: Vec<FeedKey> = {
            let mut g = self.inner.lock();
            g.feeds
                .iter_mut()
                .filter(|(_, f)| f.running.as_ref().is_some_and(|r| r.task.is_finished() || r.pump.is_finished()))
                .map(|(k, f)| {
                    // 清空“已订阅集合”，对账时它和期望集合不等，就会重建（并给订阅者一个 Link Down）
                    f.running_set.clear();
                    k.clone()
                })
                .collect()
        };
        for k in &keys {
            tracing::error!("行情 feed {}@{} 的任务意外结束，重建", k.venue.as_str(), k.rest_url);
            self.schedule_reconcile(k.clone());
        }
        keys.len()
    }

    /// 仅供测试：把所有 feed 的任务强行中止，模拟它们意外死掉
    #[doc(hidden)]
    pub fn debug_abort_feeds(&self) {
        for f in self.inner.lock().feeds.values() {
            if let Some(r) = &f.running {
                r.task.abort();
            }
        }
    }

    /// 停掉所有 feed（进程退出 / 测试收尾）
    pub fn shutdown(&self) {
        let mut g = self.inner.lock();
        for f in g.feeds.values_mut() {
            if let Some(r) = f.running.take() {
                r.task.abort();
                r.pump.abort();
            }
            f.running_set.clear();
        }
    }

    fn schedule_reconcile(&self, key: FeedKey) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        {
            let mut g = self.inner.lock();
            let feed = g.feeds.entry(key.clone()).or_default();
            if feed.reconcile_pending {
                return;
            }
            feed.reconcile_pending = true;
        }
        let hub = self.clone();
        rt.spawn(async move {
            tokio::time::sleep(RECONCILE_DELAY).await;
            hub.reconcile(&key);
        });
    }

    /// 让 feed 的连接和“现在所有订阅者要的市场”一致：一致就不动，不一致就重建。
    fn reconcile(&self, key: &FeedKey) {
        let mut g = self.inner.lock();
        let desired: BTreeSet<String> = g.subs.values().filter_map(|s| s.wants.get(key)).flatten().cloned().collect();
        let raw = g.raw.as_ref().and_then(|f| f(key));
        let HubInner { feeds, subs, .. } = &mut *g;
        let Some(feed) = feeds.get_mut(key) else { return };
        feed.reconcile_pending = false;
        if feed.running.is_some() && feed.running_set == desired {
            return;
        }
        if let Some(r) = feed.running.take() {
            r.task.abort();
            r.pump.abort();
            // 旧连接没了：订阅者要知道，引擎才会停止开仓
            for s in subs.values().filter(|s| s.routes.contains_key(key)) {
                let _ = s.tx.try_send(link_event(key.venue, LinkState::Down));
            }
        }
        feed.running_set = desired.clone();
        if desired.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel(FEED_QUEUE);
        let ctl = FeedCtl::new(key.venue, tx, raw, Instant::now());
        let stats = ctl.stats.clone();
        let slots: Vec<(String, u16)> = desired.iter().map(|e| (e.clone(), feed.slots[e])).collect();
        let ws_url_of = |rest: &str, f: fn(&str) -> String| f(rest);
        let (task, cmds) = match key.venue {
            Venue::Hyperliquid => {
                let cfg = HlFeedCfg { ws_url: ws_url_of(&key.rest_url, moi_venue_hl::ws_url_from_rest), coins: slots };
                (tokio::spawn(moi_venue_hl::run_feed(cfg, ctl)), None)
            }
            Venue::Lighter => {
                let markets: Vec<(u32, u16)> = slots.iter().filter_map(|(e, s)| Some((e.parse().ok()?, *s))).collect();
                let cfg = LtFeedCfg { ws_url: ws_url_of(&key.rest_url, moi_venue_lighter::ws_url_from_rest), markets };
                let (ctx, crx) = mpsc::unbounded_channel();
                (tokio::spawn(moi_venue_lighter::run_feed(cfg, ctl, crx)), Some(ctx))
            }
        };
        let pump = tokio::spawn(pump_loop(self.clone(), key.clone(), rx));
        tracing::info!("行情 feed {}@{}：订阅 {} 个市场", key.venue.as_str(), key.rest_url, feed.running_set.len());
        feed.running = Some(Running { task, pump, cmds, stats });
    }
}

/// 把 feed 发出的事件（`pair` = slot）翻译成各订阅者的本地编号并分发。
async fn pump_loop(hub: Hub, key: FeedKey, mut rx: mpsc::Receiver<Event>) {
    while let Some(ev) = rx.recv().await {
        let g = hub.inner.lock();
        for sub in g.subs.values() {
            let Some(routes) = sub.routes.get(&key) else { continue };
            let out = if ev.pair == PAIR_NONE {
                Some(ev.clone())
            } else {
                routes.get(&ev.pair).map(|local| Event { pair: *local, ..ev.clone() })
            };
            if let Some(o) = out {
                if sub.tx.try_send(o).is_err() {
                    sub.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
