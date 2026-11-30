//! moi-api：axum HTTP 接口——登录、保险库（口令解锁）、交易所账户管理、连接校验、审计，以及内嵌前端。
//!
//! 安全模型：只监听回环地址；除了 `health` 和 `auth/*` 之外的接口都要登录（见 `auth.rs`）；
//! 再加 `guard.rs` 挡住浏览器里别的网页对本机接口的攻击。

mod agent;
mod assets;
mod auth;
mod backtests;
mod bots;
mod catalog;
pub mod error;
pub mod exchanges;
pub mod guard;
mod handlers;
mod live;
pub mod model;
pub mod signers;
mod strategies;
pub mod verify;

use axum::routing::{get, post};
use axum::Router;
use moi_accounts::vault::MasterKey;
use moi_store::Store;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub use auth::DEFAULT_ADMIN_HASH;
pub use catalog::{bootstrap_sources, spawn_sync_loop, CatalogCfg};
pub use guard::{require_loopback, Guard};
pub use moi_venue_api::VenueRegistry;
pub use signers::{FfiSignerFactory, MockSignerFactory, NoSigner, SignerFactory, SignerStatus};

/// 构造默认交易所注册表（Hyperliquid + Lighter）。
pub fn default_registry(signers: Arc<dyn SignerFactory>) -> Arc<VenueRegistry> {
    let mut reg = VenueRegistry::new();
    reg.register(Arc::new(moi_venue_hl::plugin::HyperliquidPlugin::new()));
    reg.register(Arc::new(moi_venue_lighter::plugin::LighterPlugin::new(signers)));
    Arc::new(reg)
}

/// 口令类操作（登录、改口令、解锁保险库、进入实盘口令）的限速：窗口内**同一个来源**最多这么多次尝试
const MAX_ATTEMPTS: usize = 5;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
/// 限速表最多记这么多个来源。满了先清掉过期的，还满就挤掉最久没动静的那个——宁可让它多试几次
/// （总速度有 `kdf` 的并发上限兜底），也不能因为表满了把正常用户挡在外面
const MAX_TRACKED_CLIENTS: usize = 4096;

/// argon2（一次 64 MiB）同时最多跑这么多个。没有这个上限，十几个并发的登录请求就能把进程内存顶过
/// systemd 的 `MemoryMax` 而被杀掉——不用登录就能让所有会话掉线、所有 Bot 回到暂停
const KDF_PARALLEL: usize = 2;
/// 正在算的加上排队等的请求一共最多这么多个，再多的直接回 503（不排队、不占内存）
const KDF_MAX_WAITING: usize = 16;

/// 限速的分桶键：IPv4 按单个地址；IPv6 按 /64（一个用户手里通常就是一整个 /64，按单个地址分桶等于没限）
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

/// 按来源分桶的尝试限速。
///
/// - **按来源**：以前是全局计数，任何人每分钟发 5 个错口令，管理员自己就登录不上了（而 moid 一重启所有会话都丢，
///   正是最需要登录的时候）。现在别人的失败只占别人的名额。
/// - **先占名额再校验**（`begin`）：以前是“先看有没有超、校验完再记失败”，并发的请求全都能通过检查。
/// - 成功就清掉这个来源的记录（`succeeded`）；所有时间都由调用方传进来，方便测试。
#[derive(Default)]
pub(crate) struct Limiter {
    attempts: HashMap<IpAddr, VecDeque<Instant>>,
}

impl Limiter {
    /// 占一个尝试名额。超了就返回还要等多久
    pub(crate) fn begin(&mut self, who: IpAddr, now: Instant) -> Result<(), Duration> {
        let key = client_key(who);
        let fresh = |t: &Instant| now.saturating_duration_since(*t) <= ATTEMPT_WINDOW;
        if let Some(q) = self.attempts.get_mut(&key) {
            while q.front().is_some_and(|t| !fresh(t)) {
                q.pop_front();
            }
            if q.len() >= MAX_ATTEMPTS {
                return Err(q.front().map_or(ATTEMPT_WINDOW, |t| ATTEMPT_WINDOW.saturating_sub(now.saturating_duration_since(*t))));
            }
        } else if self.attempts.len() >= MAX_TRACKED_CLIENTS {
            self.attempts.retain(|_, q| q.back().is_some_and(fresh));
            if self.attempts.len() >= MAX_TRACKED_CLIENTS {
                if let Some(oldest) = self.attempts.iter().min_by_key(|(_, q)| q.back().copied()).map(|(k, _)| *k) {
                    self.attempts.remove(&oldest);
                }
            }
        }
        self.attempts.entry(key).or_default().push_back(now);
        Ok(())
    }

    /// 退回刚占的那个名额（校验根本没跑成，比如 argon2 排队满了）：不是这个来源的错，不该算它一次
    pub(crate) fn refund(&mut self, who: IpAddr) {
        let key = client_key(who);
        if let Some(q) = self.attempts.get_mut(&key) {
            q.pop_back();
            if q.is_empty() {
                self.attempts.remove(&key);
            }
        }
    }

    /// 校验通过：这个来源之前的尝试一笔勾销
    pub(crate) fn succeeded(&mut self, who: IpAddr) {
        self.attempts.remove(&client_key(who));
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.attempts.len()
    }
}

/// 已经用 `Limiter::begin` 占过名额的一次口令校验：过 `kdf` 闸门去跑；闸门没让跑成就把名额退回去。
/// 校验结果对不对由调用方判断，通过了记得调 `Limiter::succeeded`。
pub(crate) async fn kdf_attempt<T: Send + 'static>(st: &ApiState, limiter: &Mutex<Limiter>, who: IpAddr, f: impl FnOnce() -> T + Send + 'static) -> error::ApiResult<T> {
    let out = kdf(st, f).await;
    if out.is_err() {
        limiter.lock().refund(who);
    }
    out
}

/// 排队计数的守卫：请求被取消（客户端断开）时也要把名额还回去
struct Waiting(Arc<AtomicUsize>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 在阻塞线程里跑一次 argon2（口令校验 / 口令哈希 / 保险库密钥派生），全进程同时最多 `KDF_PARALLEL` 个。
/// 许可跟着阻塞任务走：请求被取消了，正在算的那一次也要算完才释放，内存上限才是真的。
pub(crate) async fn kdf<T: Send + 'static>(st: &ApiState, f: impl FnOnce() -> T + Send + 'static) -> error::ApiResult<T> {
    use axum::http::StatusCode;
    let ahead = st.kdf_waiting.fetch_add(1, Ordering::SeqCst);
    let _waiting = Waiting(st.kdf_waiting.clone());
    if ahead >= KDF_MAX_WAITING {
        return Err(error::ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "口令校验排队已满，请稍后再试"));
    }
    let permit = st.kdf.clone().acquire_owned().await.map_err(|_| error::ApiError::internal("口令校验通道已关闭"))?;
    tokio::task::spawn_blocking(move || {
        let out = f();
        drop(permit);
        out
    })
    .await
    .map_err(|_| error::ApiError::internal("口令校验任务异常退出"))
}

#[derive(Clone)]
pub struct ApiState {
    pub(crate) store: Arc<Mutex<Store>>,
    /// 主密钥：`None` = 已锁定。放进 `Arc`，请求处理中途被 `lock` 也不会读到半截数据。
    pub(crate) key: Arc<RwLock<Option<Arc<MasterKey>>>>,
    pub(crate) signers: Arc<dyn SignerFactory>,
    pub(crate) registry: Arc<VenueRegistry>,
    pub(crate) http: reqwest::Client,
    /// 保险库解锁 / 进入实盘口令的尝试限速（按来源分桶）
    pub(crate) limiter: Arc<Mutex<Limiter>>,
    /// 登录 / 改口令的尝试限速（和上面那个分开计数）
    pub(crate) login_limiter: Arc<Mutex<Limiter>>,
    /// argon2 的并发闸门（见 `kdf`）
    pub(crate) kdf: Arc<tokio::sync::Semaphore>,
    pub(crate) kdf_waiting: Arc<AtomicUsize>,
    /// 登录会话（只在内存里，重启后要重新登录）
    pub(crate) sessions: Arc<Mutex<auth::Sessions>>,
    pub(crate) guard: Guard,
    pub(crate) catalog: CatalogCfg,
    /// 正在同步的数据源 id（同一个数据源同时只允许一个同步）
    pub(crate) syncing: Arc<Mutex<HashSet<i64>>>,
    /// 策略运行时（行情 hub + 监控）。`None` = 没启用：模板的增删改照常，实时信号相关的接口返回 503
    pub(crate) runtime: Option<Arc<moi_runtime::Runtime>>,
    /// 武装之后发出的 `live_token`：单次、60 秒有效，绑定 Bot 与它当时的配置
    pub(crate) live_tokens: Arc<Mutex<std::collections::HashMap<String, live::LiveToken>>>,
}

impl ApiState {
    /// `ports`：允许出现在 Host / Origin 里的端口（后端自己的端口、Vite 开发与预览端口）
    pub fn new(store: Store, signers: Arc<dyn SignerFactory>, ports: &[u16], extra_hosts: &[String]) -> anyhow::Result<Self> {
        // 用户表是空的就建出内置管理员（用默认口令的哈希）；已经有用户了不动，改过的口令不会被换回去
        if store.ensure_admin(DEFAULT_ADMIN_HASH, moi_core::now_wall_ms())? {
            tracing::info!("已创建管理员 {}（用内置的默认口令）。登录后请在右上角账户菜单里修改口令", moi_store::ADMIN_USERNAME);
        }
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).user_agent("moid/0.1").build()?;
        let registry = default_registry(signers.clone());
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            key: Arc::new(RwLock::new(None)),
            signers,
            registry,
            http,
            limiter: Arc::new(Mutex::new(Limiter::default())),
            login_limiter: Arc::new(Mutex::new(Limiter::default())),
            kdf: Arc::new(tokio::sync::Semaphore::new(KDF_PARALLEL)),
            kdf_waiting: Arc::new(AtomicUsize::new(0)),
            sessions: Arc::new(Mutex::new(auth::Sessions::default())),
            guard: Guard::new(ports, extra_hosts),
            catalog: CatalogCfg::default(),
            syncing: Arc::new(Mutex::new(HashSet::new())),
            runtime: None,
            live_tokens: Arc::new(Mutex::new(std::collections::HashMap::new())),
        })
    }

    pub fn with_catalog(mut self, cfg: CatalogCfg) -> Self {
        self.catalog = cfg;
        self
    }

    pub fn with_registry(mut self, registry: Arc<VenueRegistry>) -> Self {
        self.registry = registry;
        self
    }

    /// 和 API 共用的数据库句柄：运行时（落库线程、监控）必须用同一个，不能另开连接
    pub fn shared_store(&self) -> Arc<Mutex<Store>> {
        self.store.clone()
    }

    /// 与后台 Agent 巡检共享的主密钥槽位（锁定时为 `None`）
    pub fn shared_master_key(&self) -> Arc<RwLock<Option<Arc<MasterKey>>>> {
        self.key.clone()
    }

    /// 测试用：直接发一个管理员的有效会话令牌，免得每个用例都跑一遍 64 MiB 的 argon2 登录。
    /// 只在 `test-util` 特性下存在，正式构建里没有这个入口。
    #[cfg(feature = "test-util")]
    pub fn test_session(&self) -> String {
        let u = self.store.lock().get_user_by_name(moi_store::ADMIN_USERNAME).unwrap().expect("管理员存在");
        self.sessions.lock().create(u.id, &u.username, Instant::now())
    }

    pub fn with_runtime(mut self, rt: Arc<moi_runtime::Runtime>) -> Self {
        self.runtime = Some(rt);
        self
    }
}

pub fn router(state: ApiState) -> Router {
    use handlers::*;
    let guard = state.guard.clone();
    // 不需要登录的：健康检查和登录相关。其余接口都在下面这一组，`route_layer` 给它们统一加上登录检查——
    // 新加的接口只要写进这一组就默认受保护；静态文件（登录页本身）走 fallback，不经过它
    let public = Router::new()
        .route("/api/health", get(health))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/me", get(auth::me))
        .route("/api/auth/logout", post(auth::logout))
        // 外部 MCP 客户端入口：使用独立作用域 Bearer Token 鉴权（`agent_tokens`），不走登录 cookie
        .route("/api/mcp", post(agent::mcp_rpc));
    let protected = Router::new()
        .route("/api/auth/password", post(auth::change_password))
        .route("/api/venues", get(venues_list))
        .route("/api/venues/{id}/scopes", get(catalog::venue_scopes))
        .route("/api/exchanges", get(exchanges_list))
        .route("/api/vault", get(vault_status))
        .route("/api/vault/init", post(vault_init))
        .route("/api/vault/unlock", post(vault_unlock))
        .route("/api/vault/lock", post(vault_lock))
        .route("/api/accounts", get(accounts_list).post(accounts_create))
        .route("/api/accounts/{id}", get(accounts_get).patch(accounts_patch).delete(accounts_delete))
        .route("/api/accounts/{id}/verify", post(accounts_verify))
        .route("/api/accounts/{id}/overview", get(accounts_overview))
        .route("/api/audit", get(audit_list))
        .route("/api/market-sources", get(catalog::sources_list).post(catalog::sources_create))
        .route("/api/market-sources/hl-dexes", get(catalog::hl_dexes))
        .route("/api/market-sources/{id}", axum::routing::patch(catalog::sources_patch).delete(catalog::sources_delete))
        .route("/api/market-sources/{id}/sync", post(catalog::source_sync))
        .route("/api/markets", get(catalog::markets_list))
        .route("/api/markets/sync", post(catalog::markets_sync_all))
        .route("/api/market-pairs", get(catalog::pairs_list).post(catalog::pairs_create))
        .route("/api/market-pairs/suggestions", get(catalog::pairs_suggestions))
        .route("/api/market-pairs/{id}", axum::routing::patch(catalog::pairs_patch).delete(catalog::pairs_delete))
        .route("/api/market-pairs/{id}/recheck", post(catalog::pairs_recheck))
        .route("/api/strategy-kinds", get(strategies::kinds))
        .route("/api/strategies", get(strategies::list).post(strategies::create))
        .route("/api/strategies/schema", get(strategies::schema))
        .route("/api/strategies/{id}", get(strategies::get_one).patch(strategies::patch).delete(strategies::delete))
        .route("/api/strategies/{id}/params/preview", post(strategies::params_preview))
        .route("/api/strategies/{id}/params/apply", post(strategies::params_apply))
        .route("/api/strategies/{id}/params/rollback", post(strategies::params_rollback))
        .route("/api/strategies/{id}/history", get(strategies::history))
        .route("/api/strategies/{id}/watch", axum::routing::put(strategies::watch_put))
        .route("/api/strategies/{id}/signals", get(strategies::signals))
        .route("/api/strategies/{id}/pairs/{pair_id}/bars", get(strategies::bars))
        .route("/api/runtime", get(strategies::runtime_status))
        .route("/api/backtests", get(backtests::list).post(backtests::create))
        .route("/api/backtests/{id}", get(backtests::get_one).delete(backtests::delete))
        .route("/api/backtests/{id}/cancel", post(backtests::cancel))
        .route("/api/recordings", get(backtests::recordings))
        .route("/api/recorder", get(backtests::recorder_get).put(backtests::recorder_put))
        .route("/api/bots", get(bots::list).post(bots::create))
        .route("/api/bots/{id}", get(bots::get_one).patch(bots::patch).delete(bots::delete))
        .route("/api/bots/{id}/live", axum::routing::put(live::put_config).delete(live::delete_config))
        .route("/api/bots/{id}/live/preflight", post(live::preflight))
        .route("/api/bots/{id}/live/arm", post(live::arm))
        .route("/api/bots/{id}/live/forget-lots", post(live::forget_lots))
        .route("/api/bots/{id}/start", post(bots::start))
        .route("/api/bots/{id}/stop", post(bots::stop))
        .route("/api/bots/{id}/resume", post(bots::resume))
        .route("/api/bots/{id}/pause", post(bots::pause))
        .route("/api/bots/{id}/unfreeze", post(bots::unfreeze))
        .route("/api/bots/{id}/snapshot", get(bots::snapshot))
        .route("/api/bots/{id}/events", get(bots::events))
        .route("/api/bots/{id}/pnl", get(bots::pnl))
        .route("/api/alerts", get(bots::alerts))
        .route("/api/risk", get(bots::risk_get))
        .route("/api/risk/preview", post(bots::risk_preview))
        .route("/api/risk/apply", post(bots::risk_apply))
        .route("/api/risk/rollback", post(bots::risk_rollback))
        .route("/api/risk/history", get(bots::risk_history))
        .route("/api/risk/kill", post(bots::kill))
        .route("/api/risk/clear-kill", post(bots::clear_kill))
        .route("/api/risk/pause-all", post(bots::pause_all))
        .route("/api/risk/pairs/{pair_id}/disable", post(bots::pair_disable))
        .route("/api/risk/pairs/{pair_id}/enable", post(bots::pair_enable))
        .route("/api/bots/{id}/agent-signal", post(agent::bot_inject_signal))
        .route("/api/agent/providers", get(agent::providers_list).post(agent::providers_create))
        .route("/api/agent/providers/{id}", axum::routing::patch(agent::providers_patch).delete(agent::providers_delete))
        .route("/api/agent/providers/{id}/test", post(agent::providers_test))
        .route("/api/agent/tokens", get(agent::tokens_list).post(agent::tokens_create))
        .route("/api/agent/tokens/{id}/revoke", post(agent::tokens_revoke))
        .route("/api/agent/sessions", get(agent::sessions_list).post(agent::sessions_create))
        .route("/api/agent/sessions/{id}", get(agent::sessions_get).delete(agent::sessions_delete))
        .route("/api/agent/sessions/{id}/messages", post(agent::sessions_post_message))
        .route("/api/agent/proposals", get(agent::proposals_list))
        .route("/api/agent/proposals/{id}/approve", post(agent::proposals_approve))
        .route("/api/agent/proposals/{id}/reject", post(agent::proposals_reject))
        .route("/api/agent/signals", get(agent::signals_list))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth));
    public
        .merge(protected)
        .fallback(assets::static_files)
        .layer(axum::middleware::from_fn_with_state(guard, guard::guard))
        // 最外层：把反代转发过来的真实客户端地址换进 `ConnectInfo`，后面的限速、审计拿到的就都是它
        .layer(axum::middleware::from_fn(guard::client_addr))
        .with_state(state)
}

/// 启动 HTTP 服务，直到 `shutdown` 变为 true。`addr` 必须是回环地址。
pub async fn serve(addr: SocketAddr, state: ApiState, mut shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
    require_loopback(&addr)?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_on(listener, state, async move {
        let _ = shutdown.wait_for(|v| *v).await;
    })
    .await
}

/// 在已绑定的 listener 上运行（测试用端口 0）
pub async fn serve_on(listener: tokio::net::TcpListener, state: ApiState, shutdown: impl std::future::Future<Output = ()> + Send + 'static) -> anyhow::Result<()> {
    tracing::info!("HTTP 监听 {}", listener.local_addr()?);
    axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(shutdown).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn attempts_are_limited_per_source_so_one_source_cannot_lock_out_another() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        let (attacker, admin) = (ip("203.0.113.9"), ip("198.51.100.7"));
        for i in 0..MAX_ATTEMPTS as u64 {
            assert!(l.begin(attacker, t0 + Duration::from_secs(i)).is_ok());
        }
        // 第 6 次：被挡，并告诉它要等到最早那一次滑出窗口
        let wait = l.begin(attacker, t0 + Duration::from_secs(10)).unwrap_err();
        assert_eq!(wait, Duration::from_secs(50));
        // 被挡的那一次不占名额，也不会把窗口往后推
        assert_eq!(l.begin(attacker, t0 + Duration::from_secs(20)).unwrap_err(), Duration::from_secs(40));
        // 另一个来源完全不受影响：这就是“别人试错不占你的名额”
        assert!(l.begin(admin, t0 + Duration::from_secs(10)).is_ok());
        // 窗口滑过去之后又可以试
        assert!(l.begin(attacker, t0 + ATTEMPT_WINDOW + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn success_clears_and_refund_returns_exactly_one_slot() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        let who = ip("192.0.2.1");
        for _ in 0..MAX_ATTEMPTS {
            l.begin(who, t0).unwrap();
        }
        assert!(l.begin(who, t0).is_err());
        // 退回一个（校验没跑成）：正好能再试一次
        l.refund(who);
        assert!(l.begin(who, t0).is_ok());
        assert!(l.begin(who, t0).is_err());
        // 成功：一笔勾销
        l.succeeded(who);
        assert_eq!(l.tracked(), 0);
        assert!(l.begin(who, t0).is_ok());
        // 退到空就把这个来源从表里拿掉，不留空桶
        l.refund(who);
        assert_eq!(l.tracked(), 0);
        l.refund(who); // 没有可退的：不 panic
    }

    #[test]
    fn ipv6_is_bucketed_by_slash_64_and_mapped_v4_is_the_same_bucket_as_v4() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        // 同一个 /64 里换地址：还是同一个桶
        for i in 0..MAX_ATTEMPTS {
            l.begin(ip(&format!("2001:db8:1:2::{:x}", i + 1)), t0).unwrap();
        }
        assert!(l.begin(ip("2001:db8:1:2:ffff:ffff:ffff:ffff"), t0).is_err());
        // 另一个 /64：另一个桶
        assert!(l.begin(ip("2001:db8:1:3::1"), t0).is_ok());
        // ::ffff:a.b.c.d 和 a.b.c.d 是同一个来源
        for _ in 0..MAX_ATTEMPTS {
            l.begin(ip("::ffff:192.0.2.55"), t0).unwrap();
        }
        assert!(l.begin(ip("192.0.2.55"), t0).is_err());
    }

    #[test]
    fn a_full_table_evicts_instead_of_refusing_newcomers() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for i in 0..MAX_TRACKED_CLIENTS as u32 {
            l.begin(IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i)), t0 + Duration::from_millis(u64::from(i))).unwrap();
        }
        assert_eq!(l.tracked(), MAX_TRACKED_CLIENTS);
        // 表满了，新来源照样能试：挤掉最久没动静的那个，表不再长大
        assert!(l.begin(ip("198.51.100.1"), t0 + Duration::from_secs(30)).is_ok());
        assert_eq!(l.tracked(), MAX_TRACKED_CLIENTS);
        // 过期的桶在下一次满的时候一次清掉
        assert!(l.begin(ip("198.51.100.2"), t0 + ATTEMPT_WINDOW + Duration::from_secs(31)).is_ok());
        assert_eq!(l.tracked(), 1);
    }

    /// 并发的口令校验同时最多跑 `KDF_PARALLEL` 个（内存上限的依据），排队太长的直接 503
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn kdf_runs_at_most_two_at_a_time_and_sheds_load_when_the_queue_is_full() {
        let st = ApiState::new(Store::open_memory().unwrap(), Arc::new(NoSigner), &[1], &[]).unwrap();
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let (st, running, peak) = (st.clone(), running.clone(), peak.clone());
            tasks.push(tokio::spawn(async move {
                kdf(&st, move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    running.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .is_ok()
            }));
        }
        let mut ok = 0;
        for t in tasks {
            ok += usize::from(t.await.unwrap());
        }
        assert_eq!(ok, 12, "12 个都在排队上限之内，全部跑完");
        assert_eq!(peak.load(Ordering::SeqCst), KDF_PARALLEL, "同时在跑的不超过上限");
        assert_eq!(st.kdf_waiting.load(Ordering::SeqCst), 0, "名额全部还回来了");

        // 排队满了：多出来的立刻 503 `busy`，不占内存也不占线程
        let gate = Arc::new(std::sync::Barrier::new(KDF_PARALLEL + 1));
        let mut held = Vec::new();
        for _ in 0..KDF_MAX_WAITING {
            let (st, gate) = (st.clone(), gate.clone());
            held.push(tokio::spawn(async move { kdf(&st, move || {
                    gate.wait();
                })
                .await
                .is_ok() }));
        }
        while st.kdf_waiting.load(Ordering::SeqCst) < KDF_MAX_WAITING {
            tokio::task::yield_now().await;
        }
        let e = kdf(&st, || ()).await.unwrap_err();
        assert_eq!((e.status, e.code), (axum::http::StatusCode::SERVICE_UNAVAILABLE, "busy"));
        // 放行：每放一批正好是 KDF_PARALLEL 个在跑的
        for _ in 0..KDF_MAX_WAITING / KDF_PARALLEL {
            let g = gate.clone();
            tokio::task::spawn_blocking(move || {
                g.wait();
            })
            .await
            .unwrap();
        }
        for t in held {
            assert!(t.await.unwrap());
        }
        assert_eq!(st.kdf_waiting.load(Ordering::SeqCst), 0);
    }

    /// 请求被取消（客户端断开）时，排队名额要还回去；已经在跑的那一次仍然占着许可直到算完
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancelled_request_returns_its_queue_slot_but_the_running_job_keeps_its_permit() {
        let st = ApiState::new(Store::open_memory().unwrap(), Arc::new(NoSigner), &[1], &[]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let st2 = st.clone();
        let req = tokio::spawn(async move { kdf(&st2, move || {
                let _ = rx.recv();
            })
            .await });
        while st.kdf.available_permits() == KDF_PARALLEL {
            tokio::task::yield_now().await;
        }
        req.abort();
        let _ = req.await;
        assert_eq!(st.kdf_waiting.load(Ordering::SeqCst), 0, "排队名额还了");
        assert_eq!(st.kdf.available_permits(), KDF_PARALLEL - 1, "还在算的那一次仍占着许可");
        drop(tx);
        while st.kdf.available_permits() < KDF_PARALLEL {
            tokio::task::yield_now().await;
        }
    }
}
