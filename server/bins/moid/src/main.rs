//! moid：Moi 后端守护进程。读配置 → 打开 SQLite → 起 HTTP（保险库、账户管理、连接校验、内嵌前端）。

mod logfile;

use anyhow::{bail, Context, Result};
use moi_api::{ApiState, CatalogCfg, FfiSignerFactory, NoSigner, SignerFactory, VenueRegistry};
use moi_store::Store;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    server: ServerCfg,
    /// 旧版 `[lighter]` 节点（保留兼容）；推荐使用 `[venues.lighter]`
    #[serde(default)]
    lighter: LighterCfg,
    /// 多交易所配置：`[venues.<venue_id>]`
    #[serde(default)]
    venues: HashMap<String, toml::Value>,
    #[serde(default)]
    catalog: CatalogToml,
    #[serde(default)]
    strategy: StrategyToml,
    #[serde(default)]
    alerts: AlertsToml,
    #[serde(default)]
    agent: AgentToml,
}

/// Agent 控制面与定时巡检配置（模型 API Key 在后台界面程序内配置并加密存储，不走环境变量）
#[derive(Deserialize)]
#[serde(default)]
struct AgentToml {
    patrol_enabled: bool,
    patrol_interval_minutes: u64,
    max_steps: usize,
}

impl Default for AgentToml {
    fn default() -> Self {
        Self { patrol_enabled: false, patrol_interval_minutes: 30, max_steps: 8 }
    }
}

/// 对外告警：实盘 Bot 的 P0 / P1 告警、冻结、崩溃会推送到这里（纸面 Bot 不推）。不配就只有界面右上角的铃铛——没人盯着页面就看不到
#[derive(Deserialize, Default)]
#[serde(default)]
struct AlertsToml {
    telegram: TelegramToml,
}

/// Telegram 机器人：在 @BotFather 里建一个机器人拿 token；让它进你的群（或者你先给它发一句话），chat_id 用
/// `https://api.telegram.org/bot<token>/getUpdates` 看。**token 等于这个机器人的密码，这个文件只给运行 moid 的用户读**
/// （`chmod 600`）。两项都留空 = 不启用；只填一项会拒绝启动
#[derive(Deserialize, Default)]
#[serde(default)]
struct TelegramToml {
    bot_token: String,
    chat_id: String,
}

impl TelegramToml {
    fn build(&self) -> Result<Option<moi_runtime::TelegramCfg>> {
        match (self.bot_token.trim().is_empty(), self.chat_id.trim().is_empty()) {
            (true, true) => Ok(None),
            (false, false) => moi_runtime::TelegramCfg::new(&self.bot_token, &self.chat_id).map(Some).map_err(|e| anyhow::anyhow!("[alerts.telegram] {e}")),
            _ => bail!("[alerts.telegram] bot_token 和 chat_id 要么都填、要么都留空"),
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct ServerCfg {
    /// 必须是回环地址
    listen: String,
    /// SQLite 所在目录（相对路径按配置文件所在目录解析）
    data_dir: String,
    /// 额外放行的前端端口（Vite 开发 / 预览），否则经代理访问会被 Host 检查拒绝
    dev_ports: Vec<u16>,
    /// 额外放行的完整 Host（如 `moi.local:8787`）
    extra_allowed_hosts: Vec<String>,
    /// 同时把日志写进 `<data_dir>/logs/moid.log`（按大小轮转）。journald 存在内存里、容易被别的服务刷掉，出事后查不到；默认开
    log_to_file: bool,
    /// 单个日志文件的大小上限（MB），超过就轮转
    log_max_mb: u64,
    /// 保留的旧日志文件个数；磁盘占用上限约 (log_keep + 1) × log_max_mb
    log_keep: usize,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self { listen: "127.0.0.1:8787".into(), data_dir: "../data".into(), dev_ports: vec![5173, 4173], extra_allowed_hosts: vec![], log_to_file: true, log_max_mb: 20, log_keep: 5 }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LighterCfg {
    /// 官方 lighter-go 构建的共享库路径；空 = 只做只读校验
    signer_lib: String,
}

/// 市场目录：后台同步与价差校验参数
#[derive(Deserialize)]
#[serde(default)]
struct CatalogToml {
    /// 每隔多少分钟同步一次全部已启用的数据源；0 = 关闭后台同步（只能手动同步）
    sync_interval_minutes: u64,
    /// 数据源超过多少分钟没同步成功，匹配对会提示「数据过期」
    stale_minutes: u64,
    /// 两边价差阈值（bp）；超过需要二次确认。Top 的启动校验用 300（3%）
    deviation_threshold_bp: f64,
}

impl Default for CatalogToml {
    fn default() -> Self {
        Self { sync_interval_minutes: 30, stale_minutes: 120, deviation_threshold_bp: 300.0 }
    }
}

/// 策略运行时：行情订阅、监控、美股日历
#[derive(Deserialize)]
#[serde(default)]
struct StrategyToml {
    /// 关闭后：策略模板的增删改照常，但不连行情、没有实时信号
    enabled: bool,
    /// 在内置 NYSE 日历（只覆盖 2026–2027）上追加的休市日，`YYYY-MM-DD`
    extra_holidays: Vec<String>,
    /// 追加的提前收盘日（13:00 收盘），`YYYY-MM-DD`
    extra_early_close: Vec<String>,
    /// 核对完休市表之后，声明日历现在覆盖到哪一年。**不填（0）= 保持 2027：此后所有美股时段的交易日一律按休市处理，
    /// 宁可不开仓，也不在没核对过的日历上开仓。**
    holidays_through_year: i32,
    /// 行情录制目录（相对配置文件所在目录）。留空 = 不提供录制 / 回测。录制开关在「全局风控」页，默认关
    rec_dir: String,
    /// 录制保留天数，超过的日期目录每小时清理一次
    rec_retention_days: u32,
    /// 录制目录的总大小上限（GB，0 = 不限）：超了就从最老的日期目录删起（今天的不删）
    rec_max_gb: f64,
    /// **实盘总闸**。false（默认）时，实盘的配置 / 预检 / 武装 / 启动一律 403。只能改这个文件并重启 moid 来打开——
    /// 界面和 API 都改不了。注意：实盘路径从未在真实交易所上跑过
    allow_live: bool,
    /// 实盘 Bot 的总名义额上限（美元），压在界面里设的风控限额之上；0 = 不额外限制
    live_max_total_notional_usd: f64,
    /// “进入实盘”口令的哈希（用 `moid hash-secret` 生成）。配了就必须输入口令——这是唯一能挡住本机其它进程启动实盘的东西
    live_start_secret_hash: String,
    /// 实盘 Bot 被系统自停（Lighter 私有流断开、持仓轮询连续失败）之后，连接恢复并连续稳定这么多秒就自动恢复交易；
    /// 0 = 关闭，一律人工恢复。拒单、全撤失败等造成的自停不受影响，永远要人工恢复
    live_auto_resume_secs: i64,
}

impl Default for StrategyToml {
    fn default() -> Self {
        Self { enabled: true, extra_holidays: vec![], extra_early_close: vec![], holidays_through_year: 0, rec_dir: "../data/rec".into(), rec_retention_days: 7, rec_max_gb: 5.0, allow_live: false, live_max_total_notional_usd: 1000.0, live_start_secret_hash: String::new(), live_auto_resume_secs: moi_runtime::DEFAULT_AUTO_RESUME_SECS }
    }
}

fn build_calendar(c: &StrategyToml) -> Result<moi_strategy::Calendar> {
    let parse = |v: &[String], what: &str| -> Result<Vec<chrono::NaiveDate>> {
        v.iter().map(|s| chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").with_context(|| format!("[strategy] {what} 里的「{s}」不是 YYYY-MM-DD"))).collect()
    };
    let (hols, early) = (parse(&c.extra_holidays, "extra_holidays")?, parse(&c.extra_early_close, "extra_early_close")?);
    let base = moi_strategy::Calendar::nyse_default();
    if c.holidays_through_year == 0 {
        if !hols.is_empty() || !early.is_empty() {
            bail!("[strategy] 追加了休市日，就要同时用 holidays_through_year 声明日历现在覆盖到哪一年");
        }
        return Ok(base);
    }
    if c.holidays_through_year < 2027 || c.holidays_through_year > 2100 {
        bail!("[strategy] holidays_through_year 必须在 2027–2100 之间");
    }
    Ok(base.extended(c.holidays_through_year, hols, early))
}

/// 退出信号之后，HTTP 服务最多再等这么久让在途请求收尾
const HTTP_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// 等一个退出信号，返回它的名字。Ctrl-C（SIGINT）和 **SIGTERM** 都要接：systemd 停止 / 重启服务发的是 SIGTERM，
/// 只接 Ctrl-C 的话 `systemctl restart moi` 就是硬杀——下面“实盘先平仓再停、关键状态落库”那一段根本不会跑。
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => "Ctrl-C",
                    _ = term.recv() => "SIGTERM",
                }
            }
            Err(e) => {
                tracing::warn!("注册 SIGTERM 处理失败（{e}）：只响应 Ctrl-C");
                let _ = tokio::signal::ctrl_c().await;
                "Ctrl-C"
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

fn resolve(base: &Path, p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    {
        use tracing_subscriber::prelude::*;
        // 标准输出（journald / 终端）一份，日志文件一份（没有颜色码；`logfile::enable` 之前文件那份什么也不写）
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
            .with(tracing_subscriber::fmt::layer().with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout())))
            .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(logfile::FileMake))
            .init();
        // 线程里的 panic 默认只打到标准错误、不进日志；这里补一条，崩溃时日志文件里能看到位置和原因
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!("panic: {info}");
            prev(info);
        }));
    }

    // `moid hash-secret`：从标准输入读口令（不走命令行参数，免得留在 shell 历史里），打印哈希
    if std::env::args().nth(1).as_deref() == Some("hash-secret") {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        println!("{}", moi_accounts::secret::hash_secret(line.trim_end_matches(['\r', '\n']))?);
        return Ok(());
    }

    // `moid reset-admin-password [配置文件]`：忘了登录口令时用。新口令从标准输入读，直接改库，然后退出
    // `moid test-alert [配置文件]`：往配置好的对外告警通道发一条测试消息，看通不通，然后退出（不碰数据库）
    let sub = std::env::args().nth(1);
    let reset_admin = sub.as_deref() == Some("reset-admin-password");
    let test_alert = sub.as_deref() == Some("test-alert");
    let mcp_stdio = sub.as_deref() == Some("mcp-stdio");
    let cfg_path = PathBuf::from(std::env::args().nth(if reset_admin || test_alert || mcp_stdio { 2 } else { 1 }).unwrap_or_else(|| "config/moi.toml".into()));
    let cfg: Config = match std::fs::read_to_string(&cfg_path) {
        Ok(t) => toml::from_str(&t).with_context(|| format!("解析配置 {}", cfg_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!("找不到配置 {}，使用默认值", cfg_path.display());
            Config {
                server: ServerCfg::default(),
                lighter: LighterCfg::default(),
                venues: HashMap::new(),
                catalog: CatalogToml::default(),
                strategy: StrategyToml::default(),
                alerts: AlertsToml::default(),
                agent: AgentToml::default(),
            }
        }
        Err(e) => bail!("读取配置 {} 失败: {e}", cfg_path.display()),
    };
    let base = cfg_path.parent().map(Path::to_path_buf).unwrap_or_default();

    if mcp_stdio {
        let db_path = resolve(&base, &cfg.server.data_dir).join("moi.db");
        let store = Arc::new(parking_lot::Mutex::new(Store::open(&db_path).with_context(|| format!("打开数据库 {}", db_path.display()))?));
        let tc = moi_agent::tools::ToolContext { store, runtime: None };
        let caller = moi_agent::policy::CallerContext::mcp("readonly", "stdio");
        use std::io::{BufRead, Write};
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        for line in stdin.lock().lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(req) = serde_json::from_str::<moi_agent::mcp::JsonRpcRequest>(trimmed) {
                if let Some(resp) = moi_agent::mcp::handle_rpc(&tc, &caller, req).await {
                    writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
                    stdout.flush()?;
                }
            }
        }
        return Ok(());
    }
    // 告警配置写错要在启动时就报出来，而不是等到第一条告警发不出去
    let telegram = cfg.alerts.telegram.build()?;

    if test_alert {
        let Some(tg) = telegram else { bail!("配置里没有 [alerts.telegram]（bot_token 和 chat_id）") };
        match moi_runtime::Notifier::send_once(tg, "✅ Moi 告警通道测试：能收到这条，说明 Bot 的 P0 / P1 告警会推送到这里。").await {
            Ok(()) => println!("已发送。去 Telegram 看一眼有没有收到。"),
            Err(e) => bail!("发送失败：{e}"),
        }
        return Ok(());
    }

    let addr: SocketAddr = cfg.server.listen.parse().with_context(|| format!("listen 不是合法地址: {}", cfg.server.listen))?;
    moi_api::require_loopback(&addr)?;

    if cfg.server.log_to_file && !reset_admin {
        if cfg.server.log_max_mb == 0 || cfg.server.log_keep == 0 {
            bail!("[server] log_max_mb 和 log_keep 必须大于 0（不想写日志文件就把 log_to_file 设成 false）");
        }
        let dir = resolve(&base, &cfg.server.data_dir).join("logs");
        match logfile::enable(&dir, cfg.server.log_max_mb, cfg.server.log_keep) {
            Ok(path) => tracing::info!("日志同时写入 {}（单个文件至多 {} MB，保留 {} 个旧文件）", path.display(), cfg.server.log_max_mb, cfg.server.log_keep),
            // 写不了日志文件不该拦着服务起来；只是要说清楚
            Err(e) => tracing::warn!("日志文件 {} 打不开，只输出到标准输出：{e}", dir.display()),
        }
    }
    let db_path = resolve(&base, &cfg.server.data_dir).join("moi.db");
    let store = Store::open(&db_path).with_context(|| format!("打开数据库 {}", db_path.display()))?;
    tracing::info!("数据库 {}", db_path.display());

    if reset_admin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let pw = line.trim_end_matches(['\r', '\n']);
        if pw.chars().count() < 10 {
            bail!("新口令至少 10 个字符");
        }
        store.upsert_admin_password(&moi_accounts::secret::hash_secret(pw)?, moi_core::now_wall_ms())?;
        println!("已重置管理员 {} 的口令。正在运行的 moid 里已经登录的会话不会被踢掉——重启 moid 才会全部退出。", moi_store::ADMIN_USERNAME);
        return Ok(());
    }

    // 优先读 `[venues.lighter] signer_lib`，缺省回退旧版 `[lighter] signer_lib`
    let lighter_signer_lib = cfg
        .venues
        .get("lighter")
        .and_then(|v| v.get("signer_lib"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.lighter.signer_lib.clone());

    let signers: Arc<dyn SignerFactory> = if lighter_signer_lib.is_empty() {
        Arc::new(NoSigner)
    } else {
        // 官方签名库内嵌 Go 运行时，必须在加载前限制它的线程数
        if std::env::var_os("GOMAXPROCS").is_none() {
            std::env::set_var("GOMAXPROCS", "1");
        }
        let path = resolve(&base, &lighter_signer_lib);
        let f = FfiSignerFactory::load(&path.to_string_lossy());
        tracing::info!("Lighter 签名库 {}: {:?}", path.display(), f.status());
        Arc::new(f)
    };

    let mut registry = VenueRegistry::new();
    registry.register(Arc::new(moi_venue_hl::plugin::HyperliquidPlugin::new()));
    registry.register(Arc::new(moi_venue_lighter::plugin::LighterPlugin::new(signers.clone())));
    let registry = Arc::new(registry);
    tracing::info!("已注册 {} 个交易所插件：{}", registry.ids().len(), registry.ids().iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", "));

    let mut ports = vec![addr.port()];
    ports.extend(&cfg.server.dev_ports);
    if !(cfg.catalog.deviation_threshold_bp > 0.0) || cfg.catalog.stale_minutes == 0 {
        bail!("[catalog] deviation_threshold_bp 必须大于 0，stale_minutes 必须大于 0");
    }
    let state = ApiState::new(store, signers, &ports, &cfg.server.extra_allowed_hosts)?
        .with_registry(registry)
        .with_catalog(CatalogCfg { deviation_bp: cfg.catalog.deviation_threshold_bp, stale_ms: cfg.catalog.stale_minutes as i64 * 60_000 });

    // 市场目录：先对已有账户补齐数据源，再起后台同步（启动 5 秒后首次同步）
    if let Err(e) = moi_api::bootstrap_sources(&state).await {
        tracing::warn!("补齐数据源失败: {}", e.message);
    }
    if cfg.catalog.sync_interval_minutes > 0 {
        moi_api::spawn_sync_loop(state.clone(), std::time::Duration::from_secs(cfg.catalog.sync_interval_minutes * 60), std::time::Duration::from_secs(5));
        tracing::info!("市场目录后台同步：每 {} 分钟", cfg.catalog.sync_interval_minutes);
    }

    // 策略运行时：行情 hub + 监控。和 API 共用同一个数据库句柄
    let calendar = build_calendar(&cfg.strategy)?;
    let runtime = cfg.strategy.enabled.then(|| moi_runtime::Runtime::new(state.shared_store(), calendar));
    let state = match &runtime {
        Some(rt) => {
            if !cfg.strategy.rec_dir.trim().is_empty() {
                let dir = resolve(&base, cfg.strategy.rec_dir.trim());
                if cfg.strategy.rec_retention_days == 0 || cfg.strategy.rec_retention_days > 3650 {
                    bail!("[strategy] rec_retention_days 必须在 1–3650 之间");
                }
                if !(0.0..=100_000.0).contains(&cfg.strategy.rec_max_gb) {
                    bail!("[strategy] rec_max_gb 必须在 0–100000 之间（0 = 不限）");
                }
                rt.configure_recorder(dir.clone(), cfg.strategy.rec_retention_days, (cfg.strategy.rec_max_gb * 1e9) as u64);
                tracing::info!("行情录制目录 {}（保留 {} 天、至多 {} GB；开关默认关）", dir.display(), cfg.strategy.rec_retention_days, cfg.strategy.rec_max_gb);
            }
            let hash = cfg.strategy.live_start_secret_hash.trim();
            if !hash.is_empty() && !hash.starts_with("argon2id$") {
                bail!("[strategy] live_start_secret_hash 的格式不对：请用 `moid hash-secret` 生成");
            }
            if cfg.strategy.live_max_total_notional_usd < 0.0 {
                bail!("[strategy] live_max_total_notional_usd 不合法");
            }
            if cfg.strategy.live_auto_resume_secs != 0 && !(10..=3600).contains(&cfg.strategy.live_auto_resume_secs) {
                bail!("[strategy] live_auto_resume_secs 必须是 0（关闭）或 10–3600 之间的秒数");
            }
            rt.configure_live(moi_runtime::LiveCfg {
                allow: cfg.strategy.allow_live,
                max_total_notional_usd: cfg.strategy.live_max_total_notional_usd,
                start_secret_hash: (!hash.is_empty()).then(|| hash.to_string()),
                auto_resume_secs: cfg.strategy.live_auto_resume_secs,
            });
            if let Some(w) = rt.calendar_coverage().warning() {
                tracing::warn!("⚠ {w}");
            }
            if cfg.strategy.allow_live {
                tracing::warn!("⚠ 实盘已开放（allow_live = true）。实盘路径从未在真实交易所上跑过；预检、确认语、kill 都在，请用你输得起的小额");
            }
            // 对外告警要在 `start_all` 之前接上：恢复 Bot 时产生的告警才不会漏
            match telegram.clone() {
                Some(tg) => {
                    rt.configure_alerts(tg, moi_runtime::AlertLimits::default());
                    tracing::info!("对外告警：Telegram（实盘 Bot 的 P0 / P1 告警、冻结、崩溃会推送，纸面 Bot 不推；合并发送，每小时最多 {} 条）", moi_runtime::AlertLimits::default().max_per_hour);
                }
                None => tracing::warn!("没有配置对外告警（[alerts.telegram]）：Bot 的 P0 / P1 告警只出现在界面右上角的铃铛里，没人盯着页面就看不到"),
            }
            rt.start_all().await;
            tracing::info!("策略运行时已启动");
            // 启动通知：让你知道它重启过（重启会让所有人退出登录、Bot 回到暂停）。后台发，不拖慢启动
            if telegram.is_some() {
                let (rt, live_gate) = (rt.clone(), cfg.strategy.allow_live);
                tokio::spawn(async move {
                    let warn = rt.calendar_coverage().warning().map(|w| format!("\n⚠ {w}")).unwrap_or_default();
                    let _ = rt.announce(&format!("✅ Moi 已启动（v{}）\n实盘总闸：{}\nBot 一律以暂停状态启动，需要手动恢复交易。{warn}", env!("CARGO_PKG_VERSION"), if live_gate { "开放" } else { "关闭" })).await;
                });
            }
            state.with_runtime(rt.clone())
        }
        None => {
            tracing::info!("策略运行时未启用（[strategy] enabled = false）");
            state
        }
    };

    let (tx, rx) = tokio::sync::watch::channel(false);
    if cfg.agent.patrol_enabled {
        moi_agent::patrol::spawn_patrol(
            moi_agent::patrol::PatrolConfig {
                enabled: true,
                interval_minutes: cfg.agent.patrol_interval_minutes,
                max_steps: cfg.agent.max_steps,
            },
            state.shared_store(),
            runtime.clone(),
            state.shared_master_key(),
            rx.clone(),
        );
        tracing::info!("Agent 后台巡检已启用：每 {} 分钟一次", cfg.agent.patrol_interval_minutes);
    }
    tokio::spawn(async move {
        let signal = shutdown_signal().await;
        tracing::info!("收到 {signal}，正在退出");
        let _ = tx.send(true);
    });
    // 收到退出信号后 HTTP 最多再收尾这么久：一个挂着不放的连接不能挡住后面的“实盘先平仓再停”和落库
    let mut stop = rx.clone();
    let res = tokio::select! {
        r = moi_api::serve(addr, state, rx) => r,
        _ = async {
            let _ = stop.wait_for(|v| *v).await;
            tokio::time::sleep(HTTP_DRAIN).await;
        } => {
            tracing::warn!("HTTP 在 {} 秒内没有收尾完，不再等它", HTTP_DRAIN.as_secs());
            Ok(())
        }
    };
    if let Some(rt) = runtime {
        // 实盘 Bot 先平仓再停：直接退出会让真实持仓留在交易所上、没人盯着
        let live = rt.running_live_bots();
        let mut notice = vec!["Moi 已退出（收到停止信号）。".to_string()];
        let mut urgent = false;
        if !live.is_empty() {
            tracing::warn!("退出：{} 个实盘 Bot 在运行，先平仓再停（最多等 20 秒）…", live.len());
            for (id, flat) in rt.stop_all_live().await {
                if flat {
                    tracing::info!("实盘 Bot #{id} 已平仓并停止");
                    notice.push(format!("实盘 Bot #{id}：已平仓并停止。"));
                } else {
                    tracing::error!("⚠ 实盘 Bot #{id} 停止了，但仍有未平的 lot：交易所上还有真实持仓，需要你去处理！");
                    notice.push(format!("⚠ 实盘 Bot #{id}：停止了，但没有确认已平仓——交易所上很可能还有真实持仓，需要你去处理！"));
                    urgent = true;
                }
            }
        }
        rt.shutdown();
        // 退出通知：最多等 4 秒（systemd 的 TimeoutStopSec=40 里还留着：HTTP 5 + 平仓 20 + 落库 5 + 这里 4）。
        // 实盘 Bot 没平干净时这条最要紧，所以带上 ⚠
        if telegram.is_some() {
            let text = format!("{}{}", if urgent { "🚨 " } else { "" }, notice.join("\n"));
            if tokio::time::timeout(std::time::Duration::from_secs(4), rt.announce(&text)).await.is_err() {
                tracing::warn!("退出通知没来得及发出去");
            }
        }
    }
    res
}
