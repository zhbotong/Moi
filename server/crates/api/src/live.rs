//! 实盘：配置、预检、武装、启动。
//!
//! **这条路径从未在真实交易所上跑过。** 所有测试都用本地 mock 交易所；Lighter 是否接受我们的签名、Hyperliquid
//! `extraAgents` 响应格式、UNKNOWN 订单状态的对账……都需要用真实账户小额验证。登录之后（或拿到会话 / 登录口令的）
//! 任何调用方都能调这个 API，所以实盘做了层层门槛：
//!
//! 1. **配置闸门**：`[strategy] allow_live = false`（默认）时，配置 / 预检 / 武装 / 启动一律 403 `live_disabled`。
//!    要开只能改配置文件并重启——本机 HTTP 调用改不了；
//! 2. **预检**：服务端逐项检查（签名器、账户、匹配对、价差、权益、已有持仓、时钟、签名演练、纸面履历……），任何一项 `fail` 都不能继续；
//! 3. **武装**：必须逐字输入 `LIVE <Bot 名称>`，配了 `live_start_secret_hash` 还要口令；预检重新跑一遍，全过才发
//!    **单次、60 秒有效、绑定这个 Bot 与它当前配置**的 `live_token`；
//! 4. **启动**：必须带 `live_token`，配置在武装之后变过就作废；以暂停状态启动，必须人工恢复交易；
//! 5. **试用期**：实盘完成 20 个来回（或 72 小时）之前，层数钳到 1、单笔额钳到小额；解除是显式、带审计的动作；
//! 6. 只允许 E1；同一个账户同时只能有一个实盘 Bot；保险库上锁时有实盘 Bot 在跑要先停（见 `vault_lock`）。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::exchanges::{self, Exchange};
use crate::handlers::{audit, db, now, require_key, Remote};
use crate::model::{HlParams, LtParams};
use crate::verify::{self, passed, Check, Status};
use crate::ApiState;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::Json;
use moi_catalog::{choose_prices, hl_asset_id, hl_cross_supported, health, live_mids, pair_limits, HealthCfg};
use moi_core::trade::{Class, ClientId, OrderReq, Side, Tif};
use moi_core::{Px, Qty, Venue};
use moi_live::{build, GatewayBuild, LaneBuild, PairSpec};
use moi_runtime::{LaneAttach, LiveAttach, LiveLimits, Runtime, PROBATION_HOURS, PROBATION_ROUND_TRIPS};
use moi_store::{AccountRow, BotLiveInput, BotLiveRow, BotPairRow, BotRow, PairView, StrategyRow};
use moi_strategy::LighterTier;
use moi_trader::hotparams::ParamSet;
use moi_trader::HedgeCfg;
use moi_venue_hl::exchange::{AccountMode, HlExchange, HlInfo};
use moi_venue_hl::sign::HlSigner;
use moi_venue_lighter::signer::{CreateOrder, KeyRef};
use moi_venue_lighter::trade::{LighterRest, MarketSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// 武装之后多久内必须启动
const TOKEN_TTL: Duration = Duration::from_secs(60);
/// 时钟偏差：Date 头只有 1 秒精度，所以阈值要放宽到真实偏差 ≳ 2 秒才算失败
const SKEW_FAIL_MS: i64 = 2500;
const SKEW_WARN_MS: i64 = 1500;
/// 权益至少要是“总名义额 ÷ 杠杆”的这么多倍
const EQUITY_SAFETY: f64 = 1.5;

pub(crate) struct LiveToken {
    pub bot_id: i64,
    pub hash: String,
    pub expires: Instant,
}

fn runtime(st: &ApiState) -> ApiResult<&Arc<Runtime>> {
    st.runtime.as_ref().ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "runtime_disabled", "策略运行时没有启用（配置里 [strategy] enabled = false）"))
}

/// 预检 / 武装最多等这么久：十来个交易所请求串行，每个最长 10 秒，交易所不通或代理很慢时不能让界面一直转
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(90);

async fn run_preflight_bounded(st: &ApiState, rt: &Arc<Runtime>, id: i64) -> ApiResult<Preflight> {
    match tokio::time::timeout(PREFLIGHT_TIMEOUT, run_preflight(st, rt, id)).await {
        Ok(r) => r,
        Err(_) => Err(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "preflight_timeout", format!("预检超过 {} 秒还没跑完：交易所响应很慢或者不通（代理？网络？）。没有发生任何交易", PREFLIGHT_TIMEOUT.as_secs()))),
    }
}

/// 配置闸门：没开就是 403，说清楚怎么开
fn gate(st: &ApiState) -> ApiResult<&Arc<Runtime>> {
    let rt = runtime(st)?;
    if !rt.live_cfg().allow {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "live_disabled",
            "实盘没有开放：配置文件 [strategy] 里的 allow_live 是 false（默认）。这个开关只能改配置文件并重启 moid，界面和 API 都改不了。\
             注意：实盘路径从未在真实交易所上跑过。",
        ));
    }
    Ok(rt)
}

fn check(name: impl Into<String>, status: Status, detail: impl Into<String>) -> Check {
    Check { name: name.into(), status, detail: detail.into() }
}

/// 参数 / 限额的改动会**立刻**推给运行中的 Bot。如果其中有实盘 Bot，必须显式确认（`confirm_live: true`）。
/// `strategy_id = None` 表示全局风控限额（影响所有实盘 Bot）。
pub(crate) async fn require_live_confirm(st: &ApiState, strategy_id: Option<i64>, confirm_live: bool) -> ApiResult<()> {
    let Some(rt) = st.runtime.as_ref() else { return Ok(()) };
    let running = rt.running_live_bots();
    if running.is_empty() || confirm_live {
        return Ok(());
    }
    let bots = db(st, |s| s.list_bots()).await?;
    let names: Vec<String> = bots.iter().filter(|b| running.contains(&b.id) && strategy_id.is_none_or(|sid| b.strategy_id == sid)).map(|b| b.name.clone()).collect();
    if names.is_empty() {
        return Ok(());
    }
    Err(ApiError::conflict("live_bots_affected", format!("这个改动会立刻推给正在运行的实盘 Bot：{}。需要显式确认（confirm_live: true）", names.iter().map(|n| format!("「{n}」")).collect::<Vec<_>>().join("、"))).with_details(json!({ "bots": names })))
}

// ---------------------------------------------------------------- 配置

#[derive(Deserialize)]
pub struct LiveConfigReq {
    hl_account_id: i64,
    lt_account_id: i64,
    #[serde(default = "default_tier")]
    lt_tier: String,
    key_open: i64,
    key_guard: i64,
    #[serde(default = "default_leverage")]
    leverage: i64,
    #[serde(default)]
    set_leverage: bool,
}

fn default_tier() -> String {
    "standard".into()
}
fn default_leverage() -> i64 {
    3
}

fn parse_tier(t: &str) -> Option<LighterTier> {
    match t {
        "standard" => Some(LighterTier::Standard),
        "plus" => Some(LighterTier::Plus),
        "premium" => Some(LighterTier::Premium),
        _ => None,
    }
}

/// 设置一个 Bot 的实盘配置（Bot 必须停止）。只存账户 id 和 key 编号——密钥始终留在保险库里。
pub async fn put_config(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<LiveConfigReq>) -> ApiResult<Json<BotLiveRow>> {
    let rt = gate(&st)?;
    let bot = load_bot(&st, id).await?;
    if rt.bot_running(id) {
        return Err(ApiError::conflict("bot_running", "Bot 正在运行，先停止再改实盘配置"));
    }
    if parse_tier(&req.lt_tier).is_none() {
        return Err(ApiError::unprocessable("invalid_tier", "Lighter 费率档只能是 standard / plus / premium"));
    }
    for (name, k) in [("开仓", req.key_open), ("守护", req.key_guard)] {
        if !(0..=254).contains(&k) {
            return Err(ApiError::unprocessable("invalid_key_index", format!("{name} key 的编号要在 0–254 之间")));
        }
    }
    if !(1..=20).contains(&req.leverage) {
        return Err(ApiError::unprocessable("invalid_leverage", "杠杆要在 1–20 之间"));
    }
    let (hl_id, lt_id) = (req.hl_account_id, req.lt_account_id);
    let (hl, lt) = db(&st, move |s| Ok((s.get_account(hl_id)?, s.get_account(lt_id)?))).await?;
    let hl = hl.ok_or_else(|| ApiError::unprocessable("unknown_account", "Hyperliquid 账户不存在"))?;
    let lt = lt.ok_or_else(|| ApiError::unprocessable("unknown_account", "Lighter 账户不存在"))?;
    if hl.exchange != "hyperliquid" || lt.exchange != "lighter" {
        return Err(ApiError::unprocessable("wrong_exchange", "第一个账户必须是 Hyperliquid，第二个必须是 Lighter"));
    }
    let input = BotLiveInput { hl_account_id: hl_id, lt_account_id: lt_id, lt_tier: req.lt_tier, key_open: req.key_open, key_guard: req.key_guard, leverage: req.leverage, set_leverage: req.set_leverage };
    let row = db(&st, move |s| s.put_bot_live(id, &input, now())).await?;
    audit(&st, remote, "bot.live.config", &bot.name, &format!("HL「{}」· Lighter「{}」· key {}/{} · 杠杆 {}{}", hl.label, lt.label, row.key_open, row.key_guard, row.leverage, if row.set_leverage { "（启动时设置）" } else { "" })).await;
    Ok(Json(row))
}

#[derive(Deserialize)]
pub struct ForgetReq {
    /// 必须显式确认：“我已经在交易所上手工处理掉了这些持仓”
    confirm: bool,
}

/// 忘掉库里保存的未平 lot。**只在你已经在交易所上手工处理掉对应的真实持仓之后用**：
/// 忘掉之后这个 Bot 就不再知道它们存在了。Bot 必须停止。
pub async fn forget_lots(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<ForgetReq>) -> ApiResult<Json<Value>> {
    let bot = load_bot(&st, id).await?;
    if st.runtime.as_ref().is_some_and(|rt| rt.bot_running(id)) {
        return Err(ApiError::conflict("bot_running", "Bot 正在运行，先停止"));
    }
    if !req.confirm {
        return Err(ApiError::bad_request("confirm_required", "需要显式确认（confirm: true）：确认交易所上对应的真实持仓已经手工处理掉了"));
    }
    let n = db(&st, move |s| Ok(s.bot_lot_counts()?.into_iter().find(|(b, _)| *b == id).map_or(0, |(_, n)| n))).await?;
    db(&st, move |s| s.delete_bot_lots(id)).await?;
    audit(&st, remote, "bot.live.forget_lots", &bot.name, &format!("清除了 {n} 个已保存的 lot")).await;
    Ok(Json(json!({ "ok": true, "forgotten": n })))
}

pub async fn delete_config(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let bot = load_bot(&st, id).await?;
    if st.runtime.as_ref().is_some_and(|rt| rt.bot_running(id)) {
        return Err(ApiError::conflict("bot_running", "Bot 正在运行，先停止"));
    }
    if bot.mode == "live" {
        return Err(ApiError::conflict("bot_is_live", "这个 Bot 是实盘模式：先切回纸面，再删除实盘配置"));
    }
    db(&st, move |s| s.delete_bot_live(id)).await?;
    audit(&st, remote, "bot.live.config.delete", &bot.name, "").await;
    Ok(Json(json!({ "ok": true })))
}

async fn load_bot(st: &ApiState, id: i64) -> ApiResult<BotRow> {
    db(st, move |s| s.get_bot(id)).await?.ok_or_else(|| ApiError::not_found("Bot 不存在"))
}

// ---------------------------------------------------------------- 试用期

#[derive(Serialize)]
pub struct Probation {
    /// 配置里是否启用试用期（`require_probation`）；false 时 `active` 恒为 false
    pub required: bool,
    pub active: bool,
    pub round_trips: i64,
    pub need_round_trips: i64,
    pub hours_live: Option<f64>,
    pub need_hours: i64,
    /// 已经满足“20 个来回或 72 小时”：可以解除
    pub can_clear: bool,
}

/// 这个 Bot 现在是否处在试用期：配置启用了试用期，并且它还没被显式解除
fn probation_on(cfg: &moi_runtime::LiveCfg, l: &BotLiveRow) -> bool {
    cfg.require_probation && l.probation_cleared_at.is_none()
}

pub(crate) fn probation_of(cfg: &moi_runtime::LiveCfg, l: &BotLiveRow, now_ms: i64) -> Probation {
    let hours = l.live_since.map(|t| ((now_ms - t).max(0) as f64) / 3_600_000.0);
    let active = probation_on(cfg, l);
    Probation {
        required: cfg.require_probation,
        active,
        round_trips: l.round_trips,
        need_round_trips: PROBATION_ROUND_TRIPS,
        hours_live: hours,
        need_hours: PROBATION_HOURS,
        can_clear: active && (l.round_trips >= PROBATION_ROUND_TRIPS || hours.is_some_and(|h| h >= PROBATION_HOURS as f64)),
    }
}

#[derive(Deserialize)]
pub struct ClearReq {
    /// 必须显式确认
    confirm: bool,
}

/// 显式解除试用期：之后层数和单笔额由模板决定。满足“20 个来回或 72 小时”才允许。
pub async fn clear_probation(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<ClearReq>) -> ApiResult<Json<Value>> {
    let rt = gate(&st)?;
    let bot = load_bot(&st, id).await?;
    let live = db(&st, move |s| s.get_bot_live(id)).await?.ok_or_else(|| ApiError::conflict("no_live_config", "这个 Bot 没有实盘配置"))?;
    let p = probation_of(&rt.live_cfg(), &live, now());
    if !req.confirm {
        return Err(ApiError::bad_request("confirm_required", "解除试用期需要显式确认（confirm: true）"));
    }
    if !p.required {
        return Err(ApiError::conflict("probation_disabled", "配置里 require_probation = false，没有启用试用期，不需要解除"));
    }
    if !p.active {
        return Err(ApiError::conflict("probation_over", "试用期已经解除了"));
    }
    if !p.can_clear {
        return Err(ApiError::conflict("probation_not_met", format!("还不能解除：需要完成 {PROBATION_ROUND_TRIPS} 个实盘来回（现在 {}）或实盘运行满 {PROBATION_HOURS} 小时", p.round_trips)));
    }
    db(&st, move |s| s.clear_probation(id, now())).await?;
    audit(&st, remote, "bot.live.probation.clear", &bot.name, &format!("{} 个来回", p.round_trips)).await;
    Ok(Json(json!({ "ok": true, "note": "下次启动生效" })))
}

// ---------------------------------------------------------------- 预检

pub(crate) struct Preflight {
    pub checks: Vec<Check>,
    pub ok: bool,
    /// 这次预检所依据的配置的摘要：武装发出的 token 绑定它，配置变了 token 就作废
    pub hash: String,
}

struct Ctx {
    bot: BotRow,
    strategy: StrategyRow,
    bot_pairs: Vec<BotPairRow>,
    pairs: Vec<PairView>,
    live: BotLiveRow,
    hl: AccountRow,
    lt: AccountRow,
    restored_lots: bool,
    paper_first: Option<i64>,
}

async fn load_ctx(st: &ApiState, id: i64) -> ApiResult<Ctx> {
    let bot = load_bot(st, id).await?;
    let ctx = db(st, move |s| {
        let Some(live) = s.get_bot_live(id)? else { return Ok(None) };
        let strategy = s.get_strategy(s.get_bot(id)?.map_or(0, |b| b.strategy_id))?;
        let lots = s.get_bot_lots(id)?.is_some_and(|(_, j)| j.trim() != "[]" && !j.trim().is_empty());
        let paper_first = s.get_setting(&format!("paper_first_start:{id}"))?.and_then(|v| v.parse::<i64>().ok());
        Ok(Some((live.clone(), strategy, s.bot_pairs(id)?, s.list_pairs()?, s.get_account(live.hl_account_id)?, s.get_account(live.lt_account_id)?, lots, paper_first)))
    })
    .await?;
    let Some((live, strategy, bot_pairs, pairs, hl, lt, restored_lots, paper_first)) = ctx else {
        return Err(ApiError::conflict("no_live_config", "这个 Bot 还没有实盘配置：先选好 Hyperliquid 账户、Lighter 账户和两把 Lighter API key"));
    };
    let strategy = strategy.ok_or_else(|| ApiError::conflict("no_strategy", "这个 Bot 用的策略模板已经不存在"))?;
    let hl = hl.ok_or_else(|| ApiError::conflict("account_missing", "实盘配置里的 Hyperliquid 账户不存在了"))?;
    let lt = lt.ok_or_else(|| ApiError::conflict("account_missing", "实盘配置里的 Lighter 账户不存在了"))?;
    Ok(Ctx { bot, strategy, bot_pairs, pairs, live, hl, lt, restored_lots, paper_first })
}

/// 配置摘要：Bot、模板版本、匹配对与时段、实盘配置、两个账户的参数。任何一项变了都会变。
fn config_hash(c: &Ctx) -> String {
    let mut h = DefaultHasher::new();
    (c.bot.id, &c.bot.name, &c.bot.mode, &c.bot.algo, &c.bot.first_leg, c.strategy.id, c.strategy.version).hash(&mut h);
    for p in &c.bot_pairs {
        (p.market_pair_id, &p.session_kind, p.enabled).hash(&mut h);
    }
    (c.live.hl_account_id, c.live.lt_account_id, &c.live.lt_tier, c.live.key_open, c.live.key_guard, c.live.leverage, c.live.set_leverage, c.live.probation_cleared_at.is_some()).hash(&mut h);
    (&c.hl.params_json, &c.lt.params_json, &c.hl.network, &c.lt.network, &c.hl.rest_url, &c.lt.rest_url).hash(&mut h);
    format!("{:016x}", h.finish())
}

fn find_secret<'a>(secrets: &'a [(String, Zeroizing<String>)], slot: &str) -> Option<&'a Zeroizing<String>> {
    secrets.iter().find(|(s, _)| s == slot).map(|(_, k)| k)
}

/// HTTP `Date` 头 → 毫秒（失败 None）
fn parse_date(h: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(h).ok().map(|d| d.timestamp_millis())
}

/// 本机时钟相对交易所 REST 的偏差（毫秒，本机 − 交易所）。`Date` 头只有秒精度，所以只做粗判。
async fn clock_skew_ms(http: &reqwest::Client, url: &str) -> Result<i64, String> {
    let before = moi_core::now_wall_ms();
    let resp = verify::step(async { Ok(http.get(url).send().await?) }).await?;
    let after = moi_core::now_wall_ms();
    let date = resp.headers().get(reqwest::header::DATE).and_then(|v| v.to_str().ok()).and_then(parse_date).ok_or_else(|| "响应里没有可解析的 Date 头".to_string())?;
    // Date 是秒精度、取的是发送时刻：和请求的中点比
    Ok((before + after) / 2 - date)
}

pub(crate) async fn run_preflight(st: &ApiState, rt: &Arc<Runtime>, id: i64) -> ApiResult<Preflight> {
    let key = require_key(st)?;
    let c = load_ctx(st, id).await?;
    let cfg = rt.live_cfg();
    let hedge = if c.strategy.kind == "hedge" { serde_json::from_str::<HedgeCfg>(&c.bot.hedge_cfg_json).ok() } else { None };
    let requested_lev = hedge.as_ref().map_or(c.live.leverage, |h| h.leverage.floor() as i64).max(1);
    let hash = config_hash(&c);
    let mut out: Vec<Check> = Vec::new();
    if c.strategy.kind == "hedge" && hedge.is_none() { out.push(check("对冲配置", Status::Fail, "对冲配置无法解析")); }
    if let Some(h) = &hedge {
        let global = rt.risk_state().limits.max_leg_leverage;
        if h.leverage > global { out.push(check("全局杠杆上限", Status::Warn, format!("Bot 设置 {:.1}x，高于全局风控 {:.1}x；实际名义额会被全局风控钳住", h.leverage, global))); }
    }
    out.push(check("实盘开关", Status::Ok, "配置文件 allow_live = true"));
    out.push(check("保险库", Status::Ok, "已解锁"));

    // 模式与算法
    if c.bot.mode != "live" {
        out.push(check("运行模式", Status::Fail, "这个 Bot 还是纸面模式：先把模式切到实盘"));
    } else {
        out.push(check("运行模式", Status::Ok, "实盘"));
    }
    if c.bot.algo != "e1" {
        out.push(check("算法", Status::Fail, "实盘只允许 E1（吃单）：E3（做市）依赖私有流和 dead-man 撤单，只能在纸面和回测里用"));
    } else {
        out.push(check("算法", Status::Ok, "E1（吃单 / 吃单）"));
    }
    if rt.bot_running(id) {
        out.push(check("Bot 状态", Status::Fail, "Bot 正在运行：先停止"));
    }

    // 签名库
    match st.signers.status() {
        _ if st.signers.is_mock() => out.push(check("Lighter 签名库", Status::Fail, "当前是假签名器：它签出来的东西交易所不会认。实盘必须加载官方 lighter-go 签名库（配置 lighter_signer_lib）")),
        crate::SignerStatus::Loaded => out.push(check("Lighter 签名库", Status::Ok, "官方签名库已加载")),
        crate::SignerStatus::NotConfigured => out.push(check("Lighter 签名库", Status::Fail, "没有配置 lighter_signer_lib：实盘需要官方签名库")),
        crate::SignerStatus::Missing(e) => out.push(check("Lighter 签名库", Status::Fail, format!("签名库加载失败：{e}"))),
    }

    // 账户与密钥
    let (hl_id, lt_id) = (c.hl.id, c.lt.id);
    let key2 = key.clone();
    let (hl_secrets, lt_secrets) = db(st, move |s| Ok((s.load_secrets(&key, hl_id)?, s.load_secrets(&key2, lt_id)?))).await?;
    let (hl_p, lt_p) = (serde_json::from_str::<HlParams>(&c.hl.params_json).ok(), serde_json::from_str::<LtParams>(&c.lt.params_json).ok());
    let (Some(hl_p), Some(lt_p)) = (hl_p, lt_p) else {
        out.push(check("账户参数", Status::Fail, "账户的参数无法解析"));
        return Ok(Preflight { ok: false, checks: out, hash });
    };
    let hl_rest = exchanges::resolve_rest(Exchange::Hyperliquid, &c.hl.network, c.hl.rest_url.as_deref());
    let lt_rest = exchanges::resolve_rest(Exchange::Lighter, &c.lt.network, c.lt.rest_url.as_deref());
    let (hl_rest, lt_rest) = match (hl_rest, lt_rest) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            for e in [a.err(), b.err()].into_iter().flatten() {
                out.push(check("REST 地址", Status::Fail, e));
            }
            return Ok(Preflight { ok: false, checks: out, hash });
        }
    };
    if !c.hl.enabled || !c.lt.enabled {
        out.push(check("账户", Status::Fail, "账户已停用"));
    }
    let agent = find_secret(&hl_secrets, "agent");
    out.push(match agent {
        Some(_) => check("Hyperliquid agent 私钥", Status::Ok, "已保存"),
        None => check("Hyperliquid agent 私钥", Status::Fail, "没有保存 agent 私钥，不能交易"),
    });
    let (ko, kg) = (c.live.key_open, c.live.key_guard);
    for (name, k) in [("开仓", ko), ("守护", kg)] {
        out.push(match find_secret(&lt_secrets, &format!("api:{k}")) {
            Some(_) => check(format!("Lighter API key #{k}（{name}）"), Status::Ok, "已保存"),
            None => check(format!("Lighter API key #{k}（{name}）"), Status::Fail, "没有保存这把 key 的私钥"),
        });
    }
    if ko == kg {
        out.push(check("开仓 / 守护共用同一把 key", Status::Warn, "守护补单和开仓共用一条 nonce 流：并发下单时可能互相抢 nonce。建议给守护单独配一把 key"));
    }

    // 账户连接校验（沿用「账户管理」里的校验，结果带上账户名）
    {
        let ctx = verify::Ctx { http: &st.http, signers: &*st.signers };
        for (row, secrets) in [(&c.hl, &hl_secrets), (&c.lt, &lt_secrets)] {
            for ck in verify::run(&ctx, row, secrets).await {
                // `skip` 是“无法确认”，不算失败；这里只把 warn / fail 摆出来，ok 的不重复刷屏
                if ck.status != Status::Ok {
                    out.push(check(format!("{} · {}", row.label, ck.name), ck.status, ck.detail));
                }
            }
        }
    }

    // 匹配对
    let hc = HealthCfg { deviation_bp: st.catalog.deviation_bp, stale_ms: st.catalog.stale_ms };
    let (u_usd, notes) = effective_u(&c, rt);
    let mut cross_eligible = 0usize;
    for bp in c.bot_pairs.iter().filter(|p| p.enabled) {
        let Some(view) = c.pairs.iter().find(|p| p.pair.id == bp.market_pair_id) else {
            out.push(check(format!("匹配对 #{}", bp.market_pair_id), Status::Fail, "匹配对已经不存在"));
            continue;
        };
        let sym = &view.pair.symbol;
        if !view.hl.dex.is_empty() && !hl_cross_supported(&view.hl) {
            out.push(check(format!("Hyperliquid 全仓 {sym}"), if hedge.is_some() { Status::Warn } else { Status::Fail }, "该标的仍为逐仓专用，或目录尚未确认全仓；不会用逐仓开仓。先同步市场目录"));
            continue;
        }
        cross_eligible += 1;
        if view.pair.state != "active" {
            out.push(check(format!("匹配对 {sym}"), Status::Fail, format!("状态是「{}」，不是启用", view.pair.state)));
            continue;
        }
        let h = health(view, now(), &hc);
        match h.level {
            "bad" => out.push(check(format!("匹配对 {sym}"), Status::Fail, h.reasons.join("；"))),
            "warn" => out.push(check(format!("匹配对 {sym}"), Status::Warn, h.reasons.join("；"))),
            _ => out.push(check(format!("匹配对 {sym}"), Status::Ok, "两边市场可交易，数据源新鲜")),
        }
        // 重新校验价差：用实时中间价，不用上次同步的标记价
        let (lh, ll) = live_mids(&st.http, &view.hl, &view.lt).await;
        match choose_prices(lh, ll, &view.hl, &view.lt) {
            Some(d) if d.dev_bp.abs() > st.catalog.deviation_bp => out.push(check(format!("价差复检 {sym}"), Status::Fail, format!("两边相差 {:.0}bp（{}），超过 {:.0}bp 阈值：很可能不是同一标的", d.dev_bp.abs(), d.basis, st.catalog.deviation_bp))),
            Some(d) => out.push(check(format!("价差复检 {sym}"), Status::Ok, format!("{:+.1}bp（{}）", d.dev_bp, d.basis))),
            None => out.push(check(format!("价差复检 {sym}"), Status::Fail, "拿不到两边的价格，无法复检")),
        }
        // 单笔名义额不能低于两边的最小下单额
        let lim = pair_limits(&view.hl, &view.lt, ll.or(lh));
        if u_usd < lim.min_notional_usd {
            out.push(check(format!("最小下单额 {sym}"), Status::Fail, format!("单笔名义额 ${u_usd:.0} 低于两边的最小下单额 ${:.0}", lim.min_notional_usd)));
        }
    }
    if hedge.is_some() && cross_eligible == 0 {
        out.push(check("Hyperliquid 全仓", Status::Fail, "没有启用且已确认支持全仓的标的，无法开启对冲轮次"));
    }
    for n in notes {
        out.push(check("实盘钳制", Status::Ok, n));
    }

    // 权益与已有持仓（同一次拉取）
    let eff_total = {
        let r = rt.risk_state().limits.max_total_notional_usd;
        if cfg.max_total_notional_usd > 0.0 { r.min(cfg.max_total_notional_usd) } else { r }
    };
    let need_equity = eff_total / requested_lev as f64 * EQUITY_SAFETY;
    let dex = hl_p.dex.clone().unwrap_or_default();
    let coins: HashSet<String> = c.bot_pairs.iter().filter(|p| p.enabled).filter_map(|p| c.pairs.iter().find(|v| v.pair.id == p.market_pair_id)).map(|v| v.hl.symbol.clone()).collect();
    let markets: HashSet<u32> = c.bot_pairs.iter().filter(|p| p.enabled).filter_map(|p| c.pairs.iter().find(|v| v.pair.id == p.market_pair_id)).filter_map(|v| v.lt.ext_id.parse().ok()).collect();
    let mut stray: Vec<String> = Vec::new();
    match verify::step(HlInfo::new(st.http.clone(), &hl_rest, &hl_p.address).account(&dex)).await {
        Ok(s) => {
            if let AccountMode::Other(m) = &s.mode {
                out.push(check("Hyperliquid 账户模式", Status::Fail, format!("账户模式 `{m}` 还没有适配：权益读数会偏低甚至为 0，风控会把它当成保证金占满。目前只支持标准账户和统一账户，这个模式下先不要实盘")));
            }
            out.push(equity_check("Hyperliquid 权益", s.equity_usd, need_equity, eff_total, requested_lev));
            stray.extend(s.positions.iter().filter(|p| coins.contains(&p.coin) && p.size.0 != 0).map(|p| format!("Hyperliquid {} {}", p.coin, p.size)));
        }
        Err(e) => out.push(check("Hyperliquid 权益", Status::Fail, format!("读取账户失败：{e}"))),
    }
    match verify::step(LighterRest::new(st.http.clone(), &lt_rest).account(lt_p.account_index)).await {
        Ok(s) => {
            out.push(equity_check("Lighter 权益", s.margin.equity_usd, need_equity, eff_total, requested_lev));
            if hedge.is_some() {
                let outside: Vec<_> = s.positions.iter().filter(|p| p.size.0 != 0 && !markets.contains(&p.market_id)).map(|p| format!("市场 {} {}", p.market_id, p.size)).collect();
                if !outside.is_empty() { out.push(check("Lighter 全仓其他持仓", Status::Warn, format!("{}；运行时会阻止开启新轮次", outside.join("、")))); }
            }
            stray.extend(s.positions.iter().filter(|p| markets.contains(&p.market_id) && p.size.0 != 0).map(|p| format!("Lighter 市场 {} {}", p.market_id, p.size)));
        }
        Err(e) => out.push(check("Lighter 权益", Status::Fail, format!("读取账户失败：{e}"))),
    }
    if stray.is_empty() {
        out.push(check("已有持仓", Status::Ok, "这些市场上两所都没有持仓"));
    } else if c.restored_lots {
        out.push(check("已有持仓", Status::Warn, format!("{}。库里有上次留下的 lot，启动时会和它们对账；对不上的会冻结", stray.join("、"))));
    } else {
        out.push(check("已有持仓", Status::Fail, format!("{}。这个 Bot 没有对应的 lot，启动后会被当成来历不明的持仓而冻结。先去交易所处理（平掉或确认），再启动", stray.join("、"))));
    }

    // 时钟
    for (name, url) in [("Hyperliquid", &hl_rest), ("Lighter", &lt_rest)] {
        out.push(match clock_skew_ms(&st.http, url).await {
            Ok(s) if s.abs() > SKEW_FAIL_MS => check(format!("本机时钟 · {name}"), Status::Fail, format!("本机比 {name} {} {:.1} 秒：下单的时间戳 / nonce 会被拒。先校准系统时间", if s > 0 { "快" } else { "慢" }, s.abs() as f64 / 1000.0)),
            Ok(s) if s.abs() > SKEW_WARN_MS => check(format!("本机时钟 · {name}"), Status::Warn, format!("偏差约 {:.1} 秒（Date 头只有秒精度，这是粗判）", s as f64 / 1000.0)),
            Ok(s) => check(format!("本机时钟 · {name}"), Status::Ok, format!("偏差约 {:+.1} 秒（Date 头只有秒精度，这是粗判）", s as f64 / 1000.0)),
            Err(e) => check(format!("本机时钟 · {name}"), Status::Warn, format!("无法检查：{e}")),
        });
    }

    // 签名演练：构造并签名（不发送）一张代表性的订单
    out.extend(signing_rehearsal(st, &c, &hl_p, &lt_p, &hl_rest, &lt_rest, &hl_secrets, &lt_secrets).await);

    // 纸面履历
    out.push(paper_check(&c, &cfg));

    if cfg.start_secret_hash.is_some() {
        out.push(check("进入实盘口令", Status::Ok, "配置里设置了口令：武装时要输入"));
    }
    let ok = passed(&out);
    Ok(Preflight { ok, checks: out, hash })
}

fn equity_check(name: &str, equity: f64, need: f64, total: f64, lev: i64) -> Check {
    if equity >= need {
        check(name, Status::Ok, format!("${equity:.0}（总名义额上限 ${total:.0} ÷ {lev}× 杠杆 × {EQUITY_SAFETY} = 至少 ${need:.0}）"))
    } else {
        check(name, Status::Fail, format!("${equity:.0} 低于要求的 ${need:.0}（总名义额上限 ${total:.0} ÷ {lev}× 杠杆 × {EQUITY_SAFETY}）：充值，或调低风控里的总名义额上限"))
    }
}

/// 钳制之后实际生效的单笔名义额，以及做了哪些钳制（给预检显示）
fn effective_u(c: &Ctx, rt: &Runtime) -> (f64, Vec<String>) {
    let Ok(mut params) = serde_json::from_str::<ParamSet>(&c.strategy.params_json) else { return (0.0, vec!["模板的参数无法解析".into()]) };
    let cfg = rt.live_cfg();
    let limits = LiveLimits { probation: probation_on(&cfg, &c.live), probation_u_usd: cfg.probation_u_usd, total_notional_ceiling_usd: cfg.max_total_notional_usd, auto_resume_secs: cfg.auto_resume_secs };
    let mut notes = moi_runtime::live::clamp_params(&mut params, &limits);
    let mut risk = rt.risk_state().limits;
    notes.extend(moi_runtime::live::clamp_risk(&mut risk, &limits));
    if c.strategy.kind == "hedge" {
        let u = serde_json::from_str::<HedgeCfg>(&c.bot.hedge_cfg_json).map_or(0.0, |h| h.max_leg_usd);
        let u = if cfg.max_total_notional_usd > 0.0 { u.min(cfg.max_total_notional_usd) } else { u };
        let u = if limits.probation { u.min(limits.probation_u_usd) } else { u };
        (u.min(risk.max_pair_notional_usd), notes)
    } else { (params.strategy.u_usd, notes) }
}

fn paper_check(c: &Ctx, cfg: &moi_runtime::LiveCfg) -> Check {
    if cfg.require_paper_days <= 0 {
        return check("纸面履历", Status::Skip, "配置里 require_paper_days = 0，没有要求纸面履历（不推荐）");
    }
    match c.paper_first {
        None => check("纸面履历", Status::Fail, format!("这个 Bot 还没有纸面运行记录。实盘前至少要先纸面跑 {} 天（Top 的设计要求）：先切回纸面启动它", cfg.require_paper_days)),
        Some(t) => {
            let days = (now() - t).max(0) as f64 / 86_400_000.0;
            if days >= cfg.require_paper_days as f64 {
                check("纸面履历", Status::Ok, format!("第一次纸面启动在 {days:.1} 天前（要求 ≥ {} 天）。这只证明时间跨度，不证明期间一直在跑", cfg.require_paper_days))
            } else {
                check("纸面履历", Status::Fail, format!("第一次纸面启动才 {days:.1} 天前，要求至少 {} 天", cfg.require_paper_days))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn signing_rehearsal(st: &ApiState, c: &Ctx, hl_p: &HlParams, lt_p: &LtParams, hl_rest: &str, lt_rest: &str, hl_secrets: &[(String, Zeroizing<String>)], lt_secrets: &[(String, Zeroizing<String>)]) -> Vec<Check> {
    let mut out = Vec::new();
    let Some(view) = c.bot_pairs.iter().filter(|p| p.enabled).find_map(|bp| c.pairs.iter().find(|v| v.pair.id == bp.market_pair_id)) else {
        return vec![check("签名演练", Status::Skip, "没有启用的匹配对")];
    };
    // Hyperliquid：用 prepare_place 签名一张订单但不发送
    match (find_secret(hl_secrets, "agent"), hl_asset_id(&view.hl)) {
        (Some(k), Some(asset)) => match HlSigner::from_hex(k, c.hl.network != "testnet") {
            Err(_) => out.push(check("签名演练 · Hyperliquid", Status::Fail, "agent 私钥无法解析")),
            Ok(signer) => {
                let vault = hl_p.vault_address.as_deref().and_then(|v| hex::decode(v.trim_start_matches("0x")).ok()).and_then(|b| <[u8; 20]>::try_from(b).ok());
                let mut ex = HlExchange::new(st.http.clone(), hl_rest, signer, vault, &hl_p.address);
                let req = OrderReq { cid: ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 }, venue: Venue::Hyperliquid, pair: 0, side: Side::Sell, qty: Qty::parse("0.001").unwrap_or(Qty(1_000_000)), limit_px: Px::parse("1.0").unwrap_or(Px(100_000_000)), tif: Tif::Ioc, reduce_only: false, class: Class::Open, expire_ms: None };
                match ex.prepare_place(&req, asset, now()) {
                    Ok((body, _)) if body.contains("signature") => out.push(check("签名演练 · Hyperliquid", Status::Ok, "能构造并签名一张订单（只签名，没有发送）")),
                    Ok(_) => out.push(check("签名演练 · Hyperliquid", Status::Fail, "签名结果里没有 signature")),
                    Err(e) => out.push(check("签名演练 · Hyperliquid", Status::Fail, format!("{e:#}"))),
                }
            }
        },
        (None, _) => out.push(check("签名演练 · Hyperliquid", Status::Skip, "没有 agent 私钥")),
        (_, None) => out.push(check("签名演练 · Hyperliquid", Status::Fail, "这个市场缺少 Hyperliquid 资产编号（目录同步里没有）")),
    }
    // Lighter：注册 key 后用共享签名器签一张订单，不发送
    let (Some(shared), Ok(chain_id)) = (st.signers.shared(), exchanges::resolve_chain_id(&c.lt.network, lt_p.chain_id)) else {
        out.push(check("签名演练 · Lighter", Status::Skip, "没有可用的签名库或 chain_id"));
        return out;
    };
    let market: i64 = view.lt.ext_id.parse().unwrap_or(0);
    for (name, k) in [("开仓", c.live.key_open), ("守护", c.live.key_guard)] {
        let Some(pk) = find_secret(lt_secrets, &format!("api:{k}")) else { continue };
        let kref = KeyRef { api_key_index: k as u8, account_index: lt_p.account_index };
        let (rest, pk) = (lt_rest.to_string(), pk.clone());
        let job = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut s = shared.lock();
            s.register_key(&rest, chain_id, kref, &pk)?;
            s.sign_create_order(kref, &CreateOrder { market_index: market, client_order_index: 1, base_amount: 10, price: 100, is_ask: true, order_type: 0, time_in_force: 0, reduce_only: false, trigger_price: 0, order_expiry: 0 }, 1)?;
            Ok(())
        });
        let label = format!("签名演练 · Lighter key #{k}（{name}）");
        match job.await {
            Ok(Ok(())) => out.push(check(label, Status::Ok, "能构造并签名一张订单（只签名，没有发送；不证明这把 key 已在交易所注册）")),
            Ok(Err(e)) => out.push(check(label, Status::Fail, format!("{e:#}"))),
            Err(e) => out.push(check(label, Status::Fail, format!("签名任务异常：{e}"))),
        }
    }
    out
}

#[derive(Serialize)]
pub struct PreflightOut {
    ok: bool,
    checks: Vec<Check>,
    hash: String,
    /// 武装时必须逐字输入这一句
    confirm_phrase: String,
    secret_required: bool,
}

pub async fn preflight(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<PreflightOut>> {
    let rt = gate(&st)?;
    let key_ok = st.key.read().is_some();
    if !key_ok {
        return Err(ApiError::locked());
    }
    let bot = load_bot(&st, id).await?;
    let p = run_preflight_bounded(&st, rt, id).await?;
    Ok(Json(PreflightOut { ok: p.ok, checks: p.checks, hash: p.hash, confirm_phrase: format!("LIVE {}", bot.name), secret_required: rt.live_cfg().start_secret_hash.is_some() }))
}

// ---------------------------------------------------------------- 武装

#[derive(Deserialize)]
pub struct ArmReq {
    /// 必须逐字等于 `LIVE <Bot 名称>`
    confirm: String,
    /// 配置里设置了 `live_start_secret_hash` 时必填
    #[serde(default)]
    secret: Option<String>,
}

/// 武装：重新预检，全过才发一个单次、60 秒有效、绑定这个 Bot 与它当前配置的 `live_token`。
pub async fn arm(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<ArmReq>) -> ApiResult<Json<Value>> {
    let rt = gate(&st)?;
    if st.key.read().is_none() {
        return Err(ApiError::locked());
    }
    let bot = load_bot(&st, id).await?;
    let phrase = format!("LIVE {}", bot.name);
    if req.confirm != phrase {
        return Err(ApiError::unprocessable("confirm_mismatch", format!("确认语不对：必须逐字输入「{phrase}」")));
    }
    if let Some(h) = rt.live_cfg().start_secret_hash {
        // 这道口令是会话被偷之后的最后一道门：同样按来源限速、过 argon2 的并发闸门（和保险库解锁共用一个计数）
        let who = remote.ip();
        st.limiter.lock().begin(who, Instant::now()).map_err(ApiError::too_many_attempts)?;
        let secret = Zeroizing::new(req.secret.clone().unwrap_or_default());
        let ok = !secret.is_empty() && crate::kdf_attempt(&st, &st.limiter, who, move || moi_accounts::secret::verify_secret(&h, &secret)).await?;
        if !ok {
            audit(&st, remote, "bot.live.arm.denied", &bot.name, "口令不对").await;
            return Err(ApiError::new(StatusCode::FORBIDDEN, "bad_secret", "进入实盘的口令不对"));
        }
        st.limiter.lock().succeeded(who);
    }
    let p = run_preflight_bounded(&st, rt, id).await?;
    if !p.ok {
        return Err(ApiError::conflict("preflight_failed", "预检没有通过，不能武装").with_details(json!({ "checks": p.checks })));
    }
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw).map_err(|e| ApiError::internal(format!("取随机数失败：{e}")))?;
    let token = hex::encode(raw);
    {
        let mut g = st.live_tokens.lock();
        let t = Instant::now();
        g.retain(|_, v| v.expires > t && v.bot_id != id); // 过期的清掉；同一个 Bot 只留最新的一个
        g.insert(token.clone(), LiveToken { bot_id: id, hash: p.hash.clone(), expires: t + TOKEN_TTL });
    }
    audit(&st, remote, "bot.live.arm", &bot.name, &format!("preflight={}", p.hash)).await;
    Ok(Json(json!({ "live_token": token, "expires_in_s": TOKEN_TTL.as_secs(), "hash": p.hash })))
}

// ---------------------------------------------------------------- 启动

/// 启动一个实盘 Bot：校验并消耗 token → 从保险库取密钥建网关 → 交给运行时。密钥用完即清零。
pub(crate) async fn start_live(st: &ApiState, remote: std::net::SocketAddr, bot: &BotRow, token: Option<String>) -> ApiResult<()> {
    let rt = gate(st)?;
    let id = bot.id;
    let key = require_key(st)?;
    // 已经在运行：不要消耗 token、更不要为它再建一套网关 / 重新注册签名 key
    if rt.bot_running(id) {
        return Err(ApiError::conflict("bot_running", "这个 Bot 已经在运行"));
    }
    // token：单次、未过期、绑定这个 Bot、配置没变
    let Some(token) = token else {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "live_token_required", "实盘 Bot 必须先预检并武装，拿到 live_token 才能启动"));
    };
    let held = st.live_tokens.lock().remove(&token);
    let c = load_ctx(st, id).await?;
    match held {
        Some(t) if t.bot_id == id && t.expires > Instant::now() => {
            if t.hash != config_hash(&c) {
                return Err(ApiError::conflict("live_token_stale", "预检之后配置变了（模板版本 / 匹配对 / 账户 / 实盘配置）：重新预检并武装"));
            }
        }
        Some(_) => return Err(ApiError::conflict("live_token_expired", "live_token 已过期（60 秒内必须启动）：重新武装")),
        None => return Err(ApiError::new(StatusCode::FORBIDDEN, "live_token_invalid", "live_token 无效或已经用过（单次有效）：重新预检并武装")),
    }
    if bot.mode != "live" || bot.algo != "e1" {
        return Err(ApiError::unprocessable("live_algo_not_allowed", "实盘 Bot 必须是实盘模式且只允许 E1"));
    }
    let cfg = rt.live_cfg();
    let (hl_id, lt_id) = (c.hl.id, c.lt.id);
    // 先把启动会做的所有检查（总闸、模板、匹配对、账户独占、匹配对被占……）只读地跑一遍，再去碰交易所：
    // 以前设置杠杆、读快照、预留意图序号都发生在这些检查**之前**，启动在最后一步才因冲突失败时，交易所上的杠杆已经被改了
    rt.precheck_live_start(id, hl_id, lt_id).await.map_err(crate::bots::bot_err)?;
    let key2 = key.clone();
    let (hl_secrets, lt_secrets) = db(st, move |s| Ok((s.load_secrets(&key, hl_id)?, s.load_secrets(&key2, lt_id)?))).await?;
    let hl_p = serde_json::from_str::<HlParams>(&c.hl.params_json).map_err(|_| ApiError::internal("账户参数无法解析"))?;
    let lt_p = serde_json::from_str::<LtParams>(&c.lt.params_json).map_err(|_| ApiError::internal("账户参数无法解析"))?;
    let hl_rest = exchanges::resolve_rest(Exchange::Hyperliquid, &c.hl.network, c.hl.rest_url.as_deref()).map_err(|m| ApiError::unprocessable("invalid_rest", m))?;
    let lt_rest = exchanges::resolve_rest(Exchange::Lighter, &c.lt.network, c.lt.rest_url.as_deref()).map_err(|m| ApiError::unprocessable("invalid_rest", m))?;
    if st.signers.is_mock() {
        return Err(ApiError::unprocessable("mock_signer", "当前是假签名器，实盘拒绝使用"));
    }
    let shared = st.signers.shared().ok_or_else(|| ApiError::unprocessable("no_signer", "没有可用的 Lighter 签名库"))?;
    let chain_id = exchanges::resolve_chain_id(&c.lt.network, lt_p.chain_id).map_err(|m| ApiError::unprocessable("invalid_chain_id", m))?;

    // 签名材料：HL agent 签名器；Lighter 两把 key 注册进共享签名器
    let agent = find_secret(&hl_secrets, "agent").ok_or_else(|| ApiError::unprocessable("no_agent_key", "没有保存 Hyperliquid agent 私钥"))?;
    let hl_signer = HlSigner::from_hex(agent, c.hl.network != "testnet").map_err(|_| ApiError::unprocessable("bad_agent_key", "agent 私钥无法解析"))?;
    let agent_addr = hl_signer.address();
    let hl_vault = hl_p.vault_address.as_deref().and_then(|v| hex::decode(v.trim_start_matches("0x")).ok()).and_then(|b| <[u8; 20]>::try_from(b).ok());
    let mut keys: Vec<(KeyRef, Zeroizing<String>)> = Vec::new();
    for k in [c.live.key_open, c.live.key_guard] {
        if keys.iter().any(|(r, _)| i64::from(r.api_key_index) == k) {
            continue;
        }
        let pk = find_secret(&lt_secrets, &format!("api:{k}")).ok_or_else(|| ApiError::unprocessable("no_api_key", format!("没有保存 Lighter API key #{k} 的私钥")))?;
        keys.push((KeyRef { api_key_index: k as u8, account_index: lt_p.account_index }, pk.clone()));
    }
    {
        let rest = lt_rest.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut s = shared.lock();
            for (kref, pk) in &keys {
                s.register_key(&rest, chain_id, *kref, pk)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("注册 key 的任务异常：{e}")))?
        .map_err(|e| ApiError::unprocessable("register_key_failed", format!("{e:#}")))?;
    }
    drop(hl_secrets);
    drop(lt_secrets);

    // 品种：顺序必须和运行时里引擎的下标一致（都是 bot_pairs 的顺序，含未启用的）
    let tier = parse_tier(&c.live.lt_tier).unwrap_or(LighterTier::Standard);
    // 网关记账用的手续费来自模板里的费率表（所以改费率要重启 Bot 才生效）；模板解析不了就不能启动，不能悄悄换成默认值
    let fees = serde_json::from_str::<ParamSet>(&c.strategy.params_json)
        .map_err(|e| ApiError::unprocessable("bad_template", format!("模板的参数无法解析：{e}")))?
        .strategy
        .fees;
    let mut specs = Vec::new();
    for bp in &c.bot_pairs {
        let view = c.pairs.iter().find(|p| p.pair.id == bp.market_pair_id).ok_or_else(|| ApiError::conflict("pair_missing", format!("匹配对 {} 已不存在", bp.market_pair_id)))?;
        let growth = serde_json::from_str::<Value>(&view.hl.extra_json).ok().and_then(|v| v.get("growth_mode")?.as_bool()).unwrap_or(false);
        let asset_id = hl_asset_id(&view.hl).ok_or_else(|| ApiError::unprocessable("no_asset_id", format!("{} 缺少 Hyperliquid 资产编号", view.pair.symbol)))?;
        let market_index: i64 = view.lt.ext_id.parse().map_err(|_| ApiError::unprocessable("bad_market", format!("Lighter 市场编号「{}」不是数字", view.lt.ext_id)))?;
        specs.push(PairSpec {
            coin: view.hl.symbol.clone(),
            asset_id,
            hl_cross_supported: hl_cross_supported(&view.hl),
            lighter: MarketSpec { market_index, size_decimals: view.lt.size_decimals, price_decimals: view.lt.price_decimals.unwrap_or(0) },
            fee_a_bp: fees.hl(growth, view.hl.dex.is_empty()).taker_bp,
            fee_b_bp: fees.lighter(tier).taker_bp,
            enabled: bp.enabled,
        });
    }
    let built = build(GatewayBuild {
        hl_ws: moi_venue_hl::ws_url_from_rest(&hl_rest),
        hl_rest,
        hl_dex: hl_p.dex.clone().unwrap_or_default(),
        lt_rest: lt_rest.clone(),
        lt_ws: moi_venue_lighter::ws_url_from_rest(&lt_rest),
        specs,
        lane: LaneBuild { hl_signer, hl_user: hl_p.address.clone(), hl_vault, lighter_signer: Box::new(crate::signers::SharedLighterSigner(shared)), lighter_account_index: lt_p.account_index, key_open: c.live.key_open as u8, key_guard: c.live.key_guard as u8 },
        leverage: (c.strategy.kind != "hedge" && (c.live.set_leverage || !hl_p.dex.as_deref().unwrap_or_default().is_empty())).then_some(c.live.leverage as u32),
        hl_poll: Duration::from_millis(1500),
    })
    .await
    .map_err(|e| ApiError::bad_gateway("gateway_failed", format!("建立实盘网关失败：{e:#}")))?;

    let intent_base = db(st, move |s| s.reserve_intent_base(lt_id, now())).await?;
    let attach = LiveAttach {
        sink: Box::new(built.link),
        lane: LaneAttach { tier, hl_account: hl_p.address.clone(), hl_signer: agent_addr, lighter_l1: lt_p.l1_address.clone().unwrap_or_default(), lighter_account_index: lt_p.account_index },
        positions: built.snapshot.positions,
        margins: built.snapshot.margins,
        leverage_errors: built.leverage_errors,
        intent_base,
        hl_account_id: hl_id,
        lt_account_id: lt_id,
        limits: LiveLimits { probation: probation_on(&cfg, &c.live), probation_u_usd: cfg.probation_u_usd, total_notional_ceiling_usd: cfg.max_total_notional_usd, auto_resume_secs: cfg.auto_resume_secs },
        health: built.health,
        clamps: vec![],
        restored_lots: None,
    };
    rt.start_bot_live(id, attach).await.map_err(crate::bots::bot_err)?;
    db(st, move |s| s.mark_live_since(id, now())).await?;
    audit(st, remote, "bot.start.live", &bot.name, &format!("{}试用期，暂停状态，意图序号从 {intent_base} 起", if probation_on(&cfg, &c.live) { "" } else { "无" })).await;
    Ok(())
}
