//! 市场目录接口：数据源、同步、浏览、匹配对。
//!
//! 市场数据都是交易所的公开信息，**不需要解锁密钥库**。铁律（沿用 Top）：匹配永远由用户确认，
//! 这里只提供候选建议；创建匹配时实时校验两边中间价，超过阈值必须带 `confirm_deviation: true`。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::exchanges::{self, Exchange};
use crate::handlers::{audit, db, now, Remote};
use crate::model;
use crate::ApiState;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use moi_catalog::{current_deviation_bp, hl_asset_id, pair_limits, suggest, Health, HealthCfg, PairLimits, Suggestion};
use moi_store::{AccountRow, MarketFilter, MarketView, NewPair, NewSource, PairPatch, PairRow, PairView, SourceRow, SyncDiff};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const SYNC_TIMEOUT: Duration = Duration::from_secs(30);

/// 市场目录的运行参数
#[derive(Debug, Clone, Copy)]
pub struct CatalogCfg {
    /// 两边价差阈值（bp），超过需要二次确认
    pub deviation_bp: f64,
    /// 数据源这么久没同步成功，匹配对会提示
    pub stale_ms: i64,
}

impl Default for CatalogCfg {
    fn default() -> Self {
        Self { deviation_bp: moi_catalog::DEFAULT_DEVIATION_BP, stale_ms: 120 * 60_000 }
    }
}

// ---------------------------------------------------------------- 数据源：从账户派生

/// 一个账户对应的数据源：交易所 + 网络（REST 地址）+ scope/dex。解析不了（数据损坏）返回 None。
pub(crate) fn account_source_with(registry: &moi_venue_api::VenueRegistry, row: &AccountRow) -> Option<NewSource> {
    let plugin = registry.get(&row.exchange)?;
    let rest = registry.resolve_rest(&row.exchange, &row.network, row.rest_url.as_deref()).ok()?;
    let scope = plugin.derive_scope(&row.params_json).ok()?;
    Some(NewSource {
        exchange: plugin.id().0,
        network: row.network.clone(),
        label: plugin.source_label(&row.network, &rest, &scope),
        rest_url: rest,
        dex: scope,
        origin: "account".into(),
    })
}

/// 兼容单测入口：使用默认注册表派生数据源
#[cfg(test)]
pub(crate) fn account_source(row: &AccountRow) -> Option<NewSource> {
    let reg = crate::default_registry(Arc::new(crate::NoSigner));
    account_source_with(&reg, row)
}

/// 账户创建 / 修改后确保它的数据源存在（已存在不动）。尽力而为：失败只记警告，不影响账户操作。
pub(crate) async fn ensure_account_source(st: &ApiState, remote: SocketAddr, row: &AccountRow) {
    let Some(ns) = account_source_with(&st.registry, row) else { return };
    let label = ns.label.clone();
    match db(st, move |s| s.upsert_source(&ns, now())).await {
        Ok((_, true)) => audit(st, remote, "source.create", &label, "由账户派生").await,
        Ok(_) => {}
        Err(e) => tracing::warn!("派生数据源失败: {}", e.message),
    }
}

/// 启动时对已有账户补一遍数据源
pub async fn bootstrap_sources(st: &ApiState) -> ApiResult<()> {
    let rows = db(st, |s| s.list_accounts()).await?;
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    for r in &rows {
        ensure_account_source(st, local, r).await;
    }
    Ok(())
}

// ---------------------------------------------------------------- 同步

struct SyncGuard {
    set: Arc<Mutex<HashSet<i64>>>,
    id: i64,
}
impl Drop for SyncGuard {
    fn drop(&mut self) {
        self.set.lock().remove(&self.id);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Trigger {
    Manual(SocketAddr),
    Background,
}

fn names(v: &[String]) -> String {
    v.iter().take(8).cloned().collect::<Vec<_>>().join("、") + if v.len() > 8 { " …" } else { "" }
}

fn diff_detail(d: &SyncDiff) -> String {
    let mut s = d.summary();
    for (k, v) in [("新增", &d.added), ("消失", &d.removed), ("变更", &d.changed)] {
        if !v.is_empty() {
            s += &format!(" · {k}：{}", names(v));
        }
    }
    s
}

/// 同步一个数据源。抓取失败 / 超时 / 返回 0 个市场：保留旧数据，只记录失败。
pub(crate) async fn sync_source_inner(st: &ApiState, id: i64, trigger: Trigger) -> ApiResult<SyncDiff> {
    let source = db(st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::not_found("数据源不存在"))?;
    let _guard = {
        let mut set = st.syncing.lock();
        if !set.insert(id) {
            return Err(ApiError::conflict("sync_in_progress", "这个数据源正在同步，请稍后"));
        }
        SyncGuard { set: st.syncing.clone(), id }
    };
    let fail = |msg: String| async move {
        let m = msg.clone();
        let _ = db(st, move |s| s.record_sync_failure(id, now(), &m)).await;
        Err::<SyncDiff, ApiError>(ApiError::bad_gateway("sync_failed", msg))
    };
    let fetch = async {
        for attempt in 0..3 {
            match moi_catalog::fetch_source_via(&st.registry, &st.http, &source).await {
                Ok(markets) => return Ok(markets),
                Err(e) => {
                    let retryable = e.chain().filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
                        .any(|e| e.is_timeout() || e.is_connect() || e.status().is_some_and(|s| s.is_server_error()));
                    if !retryable || attempt == 2 { return Err(e); }
                    let jitter = (now().unsigned_abs() % 251) as u64;
                    tokio::time::sleep(Duration::from_millis(500 * (1 << attempt) + jitter)).await;
                }
            }
        }
        unreachable!()
    };
    let markets = match tokio::time::timeout(SYNC_TIMEOUT, fetch).await {
        Err(_) => return fail(format!("同步超时（{} 秒）", SYNC_TIMEOUT.as_secs())).await,
        Ok(Err(e)) => return fail(format!("{e:#}")).await,
        Ok(Ok(m)) if m.is_empty() => return fail("交易所返回了 0 个市场，已忽略这次结果（保留原有数据）".into()).await,
        Ok(Ok(m)) => m,
    };
    let diff = db(st, move |s| s.replace_markets(id, &markets, now())).await?;
    match trigger {
        Trigger::Manual(remote) => audit(st, remote, "market.sync", &source.label, &diff_detail(&diff)).await,
        // 后台同步没有变化时不写审计，否则每半小时一条
        Trigger::Background if !diff.is_empty() => audit(st, SocketAddr::from(([127, 0, 0, 1], 0)), "market.sync", &source.label, &diff_detail(&diff)).await,
        Trigger::Background => {}
    }
    Ok(diff)
}

#[derive(Serialize)]
pub struct SyncResult {
    source_id: i64,
    label: String,
    ok: bool,
    error: Option<String>,
    diff: Option<SyncDiff>,
}

async fn sync_result(st: &ApiState, src: &SourceRow, trigger: Trigger) -> SyncResult {
    match sync_source_inner(st, src.id, trigger).await {
        Ok(d) => SyncResult { source_id: src.id, label: src.label.clone(), ok: true, error: None, diff: Some(d) },
        Err(e) => SyncResult { source_id: src.id, label: src.label.clone(), ok: false, error: Some(e.message), diff: None },
    }
}

/// 后台循环：`first_delay` 之后同步一次，之后每隔 `every` 同步全部已启用的数据源
pub fn spawn_sync_loop(st: ApiState, every: Duration, first_delay: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(first_delay).await;
        loop {
            match db(&st, |s| s.list_sources()).await {
                Ok(list) => {
                    for src in list.iter().filter(|s| s.enabled) {
                        if let Err(e) = sync_source_inner(&st, src.id, Trigger::Background).await {
                            tracing::warn!("后台同步 {} 失败: {}", src.label, e.message);
                        }
                    }
                }
                Err(e) => tracing::warn!("后台同步读取数据源失败: {}", e.message),
            }
            tokio::time::sleep(every).await;
        }
    })
}

// ---------------------------------------------------------------- 输出结构

#[derive(Serialize)]
pub struct SourceView {
    #[serde(flatten)]
    row: SourceRow,
    /// 与 `dex` 同值，供多交易所前端统一读取
    scope: String,
    syncing: bool,
}

fn source_view(st: &ApiState, row: SourceRow) -> SourceView {
    let syncing = st.syncing.lock().contains(&row.id);
    let scope = row.dex.clone();
    SourceView { row, scope, syncing }
}

#[derive(Clone, Serialize)]
pub struct MarketOut {
    #[serde(flatten)]
    m: MarketView,
    tradable: bool,
    /// 未平仓量折成美元（币本位数量 × 标记价）
    open_interest_usd: Option<f64>,
    extra: Value,
}

fn market_out(m: MarketView) -> MarketOut {
    MarketOut { tradable: m.tradable(), open_interest_usd: m.open_interest.zip(m.mark_px).map(|(o, p)| o * p), extra: serde_json::from_str(&m.extra_json).unwrap_or(Value::Null), m }
}

#[derive(Serialize)]
pub struct PairOut {
    #[serde(flatten)]
    pair: PairRow,
    leg_a_market_id: i64,
    leg_b_market_id: i64,
    leg_a: MarketOut,
    leg_b: MarketOut,
    hl: MarketOut,
    lt: MarketOut,
    /// 共同数量步长 / 最小量 / 杠杆上限
    limits: PairLimits,
    health: Health,
    /// 按两边最近一次同步的标记价算的价差（bp，Leg A 相对 Leg B）
    current_dev_bp: Option<f64>,
    hl_asset_id: Option<u32>,
}

fn pair_out(p: PairView, cfg: &CatalogCfg, now_ms: i64) -> PairOut {
    let limits = pair_limits(&p.hl, &p.lt, None);
    let health = moi_catalog::health(&p, now_ms, &HealthCfg { deviation_bp: cfg.deviation_bp, stale_ms: cfg.stale_ms });
    let current_dev_bp = current_deviation_bp(&p.hl, &p.lt);
    let leg_a_market_id = p.pair.hl_market_id;
    let leg_b_market_id = p.pair.lt_market_id;
    let leg_a = market_out(p.hl.clone());
    let leg_b = market_out(p.lt.clone());
    PairOut {
        hl_asset_id: hl_asset_id(&p.hl),
        limits,
        health,
        current_dev_bp,
        leg_a_market_id,
        leg_b_market_id,
        leg_a: leg_a.clone(),
        leg_b: leg_b.clone(),
        hl: leg_a,
        lt: leg_b,
        pair: p.pair,
    }
}

async fn load_pair(st: &ApiState, id: i64) -> ApiResult<PairView> {
    db(st, move |s| s.get_pair(id)).await?.ok_or_else(|| ApiError::not_found("匹配对不存在"))
}

fn parse_ids(s: Option<&str>) -> ApiResult<Vec<i64>> {
    match s.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(vec![]),
        Some(s) => s.split(',').map(|x| x.trim().parse::<i64>().map_err(|_| ApiError::bad_request("invalid_ids", "id 列表必须是用逗号分隔的整数"))).collect(),
    }
}

// ---------------------------------------------------------------- 数据源接口

pub async fn sources_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let rows = db(&st, |s| s.list_sources()).await?;
    Ok(Json(json!({ "sources": rows.into_iter().map(|r| source_view(&st, r)).collect::<Vec<_>>() })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSourceReq {
    exchange: String,
    network: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    dex: Option<String>,
    #[serde(default)]
    rest_url: Option<String>,
}

pub async fn sources_create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<NewSourceReq>) -> ApiResult<(StatusCode, Json<Value>)> {
    let plugin = st
        .registry
        .get(&req.exchange)
        .ok_or_else(|| ApiError::bad_request("invalid_exchange", format!("不支持的交易所「{}」", req.exchange)))?
        .clone();
    let desc = plugin.descriptor();
    let rest_url = req.rest_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    if !desc.networks.iter().any(|n| n.id == req.network) {
        return Err(ApiError::bad_request("invalid_network", "未知网络"));
    }
    let rest = moi_venue_api::resolve_network_rest(&desc.networks, &req.network, rest_url.as_deref()).map_err(|m| ApiError::bad_request("invalid_rest_url", m))?;
    let scope = req.scope.or(req.dex).map(|d| d.trim().to_string()).unwrap_or_default();
    plugin.validate_scope(&scope).map_err(|m| ApiError::bad_request("invalid_dex", m))?;
    let ns = NewSource {
        exchange: plugin.id().0,
        network: req.network.clone(),
        label: plugin.source_label(&req.network, &rest, &scope),
        rest_url: rest,
        dex: scope,
        origin: "manual".into(),
    };
    let label = ns.label.clone();
    let (id, created) = db(&st, move |s| s.upsert_source(&ns, now())).await?;
    if !created {
        return Err(ApiError::conflict("source_exists", "这个数据源已经存在"));
    }
    audit(&st, remote, "source.create", &label, "手动追加").await;
    // 追加后立即同步一次；同步失败不让创建失败（数据源已经建好，可以稍后重试）
    let row = db(&st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::internal("数据源丢失"))?;
    let sync = sync_result(&st, &row, Trigger::Manual(remote)).await;
    let row = db(&st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::internal("数据源丢失"))?;
    Ok((StatusCode::CREATED, Json(json!({ "source": source_view(&st, row), "sync": sync }))))
}

#[derive(Deserialize)]
pub struct DexQuery {
    network: Option<String>,
    rest_url: Option<String>,
}

/// 通用接口：列出指定交易所的可选 scope/dex（例如 Hyperliquid HIP-3 dex）
pub async fn venue_scopes(State(st): State<ApiState>, Path(venue_id): Path<String>, Query(q): Query<DexQuery>) -> ApiResult<Json<Value>> {
    let plugin = st
        .registry
        .get(&venue_id)
        .ok_or_else(|| ApiError::not_found(format!("不支持的交易所「{venue_id}」")))?
        .clone();
    let desc = plugin.descriptor();
    let network = q.network.unwrap_or_else(|| desc.default_network.clone());
    let rest_url = q.rest_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    if !desc.networks.iter().any(|n| n.id == network) {
        return Err(ApiError::bad_request("invalid_network", "未知网络"));
    }
    let rest = moi_venue_api::resolve_network_rest(&desc.networks, &network, rest_url.as_deref()).map_err(|m| ApiError::bad_request("invalid_rest_url", m))?;
    let scopes = crate::verify::step(plugin.list_scopes(&st.http, &rest)).await.map_err(|e| ApiError::bad_gateway("fetch_failed", e))?;
    Ok(Json(json!({ "scopes": scopes })))
}

/// 列出 Hyperliquid 的 perp dex，供「追加数据源」选择（主 dex 用空名字表示）
pub async fn hl_dexes(State(st): State<ApiState>, Query(q): Query<DexQuery>) -> ApiResult<Json<Value>> {
    let network = q.network.unwrap_or_else(|| "mainnet".into());
    let rest_url = q.rest_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    model::check_network(Exchange::Hyperliquid, &network, rest_url.as_deref())?;
    let rest = exchanges::resolve_rest(Exchange::Hyperliquid, &network, rest_url.as_deref()).map_err(|m| ApiError::bad_request("invalid_rest_url", m))?;
    let dexes = crate::verify::step(moi_venue_hl::fetch_perp_dexs(&st.http, &rest)).await.map_err(|e| ApiError::bad_gateway("fetch_failed", e))?;
    let mut out = vec![json!({ "index": 0, "name": "", "full_name": "主 dex" })];
    out.extend(dexes.into_iter().map(|d| json!({ "index": d.index, "name": d.name, "full_name": d.full_name })));
    Ok(Json(json!({ "dexes": out })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePatch {
    enabled: bool,
}

pub async fn sources_patch(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<SourcePatch>) -> ApiResult<Json<SourceView>> {
    db(&st, move |s| s.set_source_enabled(id, req.enabled)).await?;
    let row = db(&st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::not_found("数据源不存在"))?;
    audit(&st, remote, "source.update", &row.label, if req.enabled { "启用" } else { "停用" }).await;
    Ok(Json(source_view(&st, row)))
}

pub async fn sources_delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let row = db(&st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::not_found("数据源不存在"))?;
    if !db(&st, move |s| s.delete_source(id)).await? {
        return Err(ApiError::not_found("数据源不存在"));
    }
    audit(&st, remote, "source.delete", &row.label, &format!("{} 个市场一并删除", row.market_count)).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn source_sync(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let diff = sync_source_inner(&st, id, Trigger::Manual(remote)).await?;
    let row = db(&st, move |s| s.get_source(id)).await?.ok_or_else(|| ApiError::not_found("数据源不存在"))?;
    Ok(Json(json!({ "diff": diff, "source": source_view(&st, row) })))
}

/// 同步全部已启用的数据源（逐个进行，避免同时打满交易所的 IP 限频）
pub async fn markets_sync_all(State(st): State<ApiState>, ConnectInfo(remote): Remote) -> ApiResult<Json<Value>> {
    let list = db(&st, |s| s.list_sources()).await?;
    let mut results = Vec::new();
    for src in list.iter().filter(|s| s.enabled) {
        results.push(sync_result(&st, src, Trigger::Manual(remote)).await);
    }
    Ok(Json(json!({ "results": results })))
}

// ---------------------------------------------------------------- 市场浏览

#[derive(Deserialize)]
pub struct MarketsQuery {
    source_ids: Option<String>,
    exchange: Option<String>,
    q: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

pub async fn markets_list(State(st): State<ApiState>, Query(q): Query<MarketsQuery>) -> ApiResult<Json<Value>> {
    let exchange = match q.exchange.as_deref() {
        Some(e) => {
            let p = st
                .registry
                .get(e)
                .ok_or_else(|| ApiError::bad_request("invalid_exchange", format!("不支持的交易所「{e}」")))?;
            Some(p.id().0)
        }
        None => None,
    };
    let status = match q.status.as_deref() {
        None | Some("") | Some("all") => None,
        Some(s @ ("tradable" | "inactive")) => Some(s.to_string()),
        Some(_) => return Err(ApiError::bad_request("invalid_status", "status 只能是 all / tradable / inactive")),
    };
    let f = MarketFilter { source_ids: parse_ids(q.source_ids.as_deref())?, exchange, q: q.q, status, limit: q.limit.unwrap_or(50), offset: q.offset.unwrap_or(0) };
    let (total, rows) = db(&st, move |s| s.list_markets(&f)).await?;
    Ok(Json(json!({ "total": total, "markets": rows.into_iter().map(market_out).collect::<Vec<_>>() })))
}

// ---------------------------------------------------------------- 匹配对

pub async fn pairs_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let rows = db(&st, |s| s.list_pairs()).await?;
    let (cfg, t) = (st.catalog, now());
    Ok(Json(json!({ "threshold_bp": cfg.deviation_bp, "pairs": rows.into_iter().map(|p| pair_out(p, &cfg, t)).collect::<Vec<_>>() })))
}

#[derive(Deserialize)]
pub struct SuggestQuery {
    leg_b_source_id: Option<i64>,
    leg_a_source_ids: Option<String>,
    lt_source_id: Option<i64>,
    hl_source_ids: Option<String>,
}

#[derive(Serialize)]
struct SuggestionOut {
    #[serde(flatten)]
    s: Suggestion,
    leg_a_market_id: i64,
    leg_b_market_id: i64,
    leg_a: MarketOut,
    leg_b: MarketOut,
    hl: MarketOut,
    lt: MarketOut,
}

pub async fn pairs_suggestions(State(st): State<ApiState>, Query(q): Query<SuggestQuery>) -> ApiResult<Json<Value>> {
    let sources = db(&st, |s| s.list_sources()).await?;
    let leg_b_req = q.leg_b_source_id.or(q.lt_source_id);
    let leg_a_req = q.leg_a_source_ids.as_deref().or(q.hl_source_ids.as_deref());
    let is_legacy_query = q.leg_b_source_id.is_none() && q.leg_a_source_ids.is_none();

    let leg_b_src = match leg_b_req {
        Some(id) => {
            let s = sources.iter().find(|s| s.id == id).ok_or_else(|| ApiError::not_found("Leg B 数据源不存在"))?;
            if is_legacy_query && q.lt_source_id.is_some() && s.exchange != "lighter" {
                return Err(ApiError::bad_request("wrong_exchange", "lt_source_id 必须是 Lighter 数据源"));
            }
            Some((id, s.exchange.clone()))
        }
        None => sources.iter().find(|s| s.exchange == "lighter" && s.enabled).map(|s| (s.id, s.exchange.clone())),
    };
    let given = parse_ids(leg_a_req)?;
    let leg_a_ids: Vec<i64> = if given.is_empty() {
        let leg_b_ex = leg_b_src.as_ref().map(|(_, ex)| ex.as_str());
        sources
            .iter()
            .filter(|s| s.enabled && (leg_b_ex.map_or(s.exchange == "hyperliquid", |bx| s.exchange != bx)))
            .map(|s| s.id)
            .collect()
    } else {
        for id in &given {
            match sources.iter().find(|s| s.id == *id) {
                None => return Err(ApiError::not_found("Leg A 数据源不存在")),
                Some(s) if is_legacy_query && q.hl_source_ids.is_some() && s.exchange != "hyperliquid" => {
                    return Err(ApiError::bad_request("wrong_exchange", "hl_source_ids 必须都是 Hyperliquid 数据源"))
                }
                Some(s) if leg_b_src.as_ref().is_some_and(|(_, bx)| s.exchange == *bx) => {
                    return Err(ApiError::bad_request("wrong_exchange", "Leg A 与 Leg B 数据源不能属于同一个交易所"))
                }
                _ => {}
            }
        }
        given
    };
    let Some((leg_b_id, _)) = leg_b_src else {
        return Ok(Json(json!({
            "leg_b_source_id": null,
            "leg_a_source_ids": leg_a_ids,
            "lt_source_id": null,
            "hl_source_ids": leg_a_ids,
            "threshold_bp": st.catalog.deviation_bp,
            "suggestions": []
        })));
    };
    let leg_a_ids2 = leg_a_ids.clone();
    let (leg_as, leg_bs, pairs) = db(&st, move |s| Ok((s.markets_of_sources(&leg_a_ids2)?, s.markets_of_sources(&[leg_b_id])?, s.list_pairs()?))).await?;
    let paired: HashSet<(i64, i64)> = pairs.iter().flat_map(|p| [(p.pair.hl_market_id, p.pair.lt_market_id), (p.pair.lt_market_id, p.pair.hl_market_id)]).collect();
    let found = suggest(&leg_as, &leg_bs, &paired, st.catalog.deviation_bp);
    let a_by: HashMap<i64, &MarketView> = leg_as.iter().map(|m| (m.id, m)).collect();
    let b_by: HashMap<i64, &MarketView> = leg_bs.iter().map(|m| (m.id, m)).collect();
    let out: Vec<SuggestionOut> = found
        .into_iter()
        .filter_map(|s| {
            let (a, b) = (a_by.get(&s.hl_market_id)?, b_by.get(&s.lt_market_id)?);
            let ma = market_out((*a).clone());
            let mb = market_out((*b).clone());
            Some(SuggestionOut {
                leg_a_market_id: s.hl_market_id,
                leg_b_market_id: s.lt_market_id,
                leg_a: ma.clone(),
                leg_b: mb.clone(),
                hl: ma,
                lt: mb,
                s,
            })
        })
        .collect();
    Ok(Json(json!({
        "leg_b_source_id": leg_b_id,
        "leg_a_source_ids": leg_a_ids,
        "lt_source_id": leg_b_id,
        "hl_source_ids": leg_a_ids,
        "threshold_bp": st.catalog.deviation_bp,
        "suggestions": out
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPairReq {
    #[serde(default)]
    leg_a_market_id: Option<i64>,
    #[serde(default)]
    leg_b_market_id: Option<i64>,
    #[serde(default)]
    hl_market_id: Option<i64>,
    #[serde(default)]
    lt_market_id: Option<i64>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    state: Option<String>,
    /// 价差超阈值（或拿不到价格）时，用户已二次确认
    #[serde(default)]
    confirm_deviation: bool,
}

fn check_state(s: &str) -> ApiResult<()> {
    if matches!(s, "active" | "paused" | "blacklisted") {
        Ok(())
    } else {
        Err(ApiError::bad_request("invalid_state", "state 只能是 active / paused / blacklisted"))
    }
}

fn check_symbol(s: &str) -> ApiResult<String> {
    let t = s.trim();
    if t.is_empty() || t.chars().count() > model::MAX_LABEL || t.chars().any(|c| c.is_control()) {
        return Err(ApiError::bad_request("invalid_symbol", format!("品种名不能为空，且不超过 {} 个字符", model::MAX_LABEL)));
    }
    Ok(t.to_string())
}

async fn load_market(st: &ApiState, id: i64, what: &str) -> ApiResult<MarketView> {
    db(st, move |s| s.get_market(id)).await?.ok_or_else(|| ApiError::not_found(format!("{what} 市场不存在")))
}

pub async fn pairs_create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<NewPairReq>) -> ApiResult<(StatusCode, Json<PairOut>)> {
    let is_legacy = req.leg_a_market_id.is_none() && req.leg_b_market_id.is_none();
    let leg_a_id = req
        .leg_a_market_id
        .or(req.hl_market_id)
        .ok_or_else(|| ApiError::bad_request("missing_market", "需要提供 leg_a_market_id（或 hl_market_id）"))?;
    let leg_b_id = req
        .leg_b_market_id
        .or(req.lt_market_id)
        .ok_or_else(|| ApiError::bad_request("missing_market", "需要提供 leg_b_market_id（或 lt_market_id）"))?;
    let leg_a = load_market(&st, leg_a_id, "Leg A").await?;
    let leg_b = load_market(&st, leg_b_id, "Leg B").await?;
    if is_legacy && (leg_a.exchange != "hyperliquid" || leg_b.exchange != "lighter") {
        return Err(ApiError::bad_request("wrong_exchange", "一对必须是 (Hyperliquid 市场, Lighter 市场)"));
    }
    if leg_a.exchange == leg_b.exchange {
        return Err(ApiError::bad_request("wrong_exchange", "匹配对的两个市场必须来自不同的交易所"));
    }
    for m in [&leg_a, &leg_b] {
        if !m.tradable() {
            return Err(ApiError::unprocessable("market_not_tradable", format!("{} 市场 {} 当前不可交易（已下架、消失或冻结），不能匹配", m.exchange, m.symbol)));
        }
    }
    let symbol = check_symbol(req.symbol.as_deref().unwrap_or(&leg_b.base))?;
    let note = model::check_notes(&req.note)?;
    let state = req.state.as_deref().unwrap_or("active");
    check_state(state)?;

    // 实时价差校验：取不到实时价就退回最近一次同步的标记价；都没有就必须由用户确认
    let (live_a, live_b) = moi_catalog::live_mids_via(&st.registry, &st.http, &leg_a, &leg_b).await;
    let check = moi_catalog::choose_prices(live_a, live_b, &leg_a, &leg_b);
    let threshold = st.catalog.deviation_bp;
    let mut confirmed = false;
    match check {
        None if !req.confirm_deviation => {
            return Err(ApiError::unprocessable("no_price", "拿不到两边的价格，无法校验价差。确认它们是同一标的后可以强制创建").with_details(json!({ "threshold_bp": threshold })));
        }
        None => confirmed = true,
        Some(c) if c.dev_bp.abs() > threshold => {
            if !req.confirm_deviation {
                return Err(ApiError::unprocessable("deviation_high", format!("两边价差 {:.0}bp，超过 {:.0}bp 阈值：很可能不是同一标的", c.dev_bp.abs(), threshold)).with_details(
                    json!({ "dev_bp": c.dev_bp, "basis": c.basis, "leg_a_px": c.hl_px, "leg_b_px": c.lt_px, "hl_px": c.hl_px, "lt_px": c.lt_px, "threshold_bp": threshold }),
                ));
            }
            confirmed = true;
        }
        Some(_) => {}
    }
    let np = NewPair {
        symbol,
        hl_market_id: leg_a.id,
        lt_market_id: leg_b.id,
        state: state.into(),
        note,
        dev_bp: check.map(|c| c.dev_bp),
        dev_basis: check.map(|c| c.basis.to_string()),
        dev_at: check.map(|_| now()),
        dev_confirmed: confirmed,
    };
    let id = db(&st, move |s| s.create_pair(&np, now())).await?;
    let detail = match check {
        Some(c) => format!("{} ↔ {} · 价差 {:+.1}bp（{}）{}", leg_a.symbol, leg_b.symbol, c.dev_bp, c.basis, if confirmed { " · 已二次确认" } else { "" }),
        None => format!("{} ↔ {} · 无价格，已强制确认", leg_a.symbol, leg_b.symbol),
    };
    audit(&st, remote, "pair.create", &leg_b.base, &detail).await;
    Ok((StatusCode::CREATED, Json(pair_out(load_pair(&st, id).await?, &st.catalog, now()))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPatchReq {
    symbol: Option<String>,
    note: Option<String>,
    state: Option<String>,
}

pub async fn pairs_patch(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<PairPatchReq>) -> ApiResult<Json<PairOut>> {
    let patch = PairPatch {
        symbol: req.symbol.as_deref().map(check_symbol).transpose()?,
        note: req.note.as_deref().map(model::check_notes).transpose()?,
        state: match req.state {
            Some(s) => {
                check_state(&s)?;
                Some(s)
            }
            None => None,
        },
    };
    let before = load_pair(&st, id).await?;
    let mut changed = Vec::new();
    if patch.symbol.is_some() {
        changed.push("symbol");
    }
    if patch.note.is_some() {
        changed.push("note");
    }
    if let Some(s) = &patch.state {
        changed.push(if *s == before.pair.state { "state(unchanged)" } else { "state" });
    }
    db(&st, move |s| s.update_pair(id, &patch, now())).await?;
    audit(&st, remote, "pair.update", &before.pair.symbol, &changed.join(",")).await;
    Ok(Json(pair_out(load_pair(&st, id).await?, &st.catalog, now())))
}

/// 重新取两边中间价，更新这一对的价差记录
pub async fn pairs_recheck(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<PairOut>> {
    let p = load_pair(&st, id).await?;
    let (live_hl, live_lt) = moi_catalog::live_mids_via(&st.registry, &st.http, &p.hl, &p.lt).await;
    let c = moi_catalog::choose_prices(live_hl, live_lt, &p.hl, &p.lt).ok_or_else(|| ApiError::bad_gateway("no_price", "拿不到两边的价格，无法重新校验"))?;
    db(&st, move |s| s.set_pair_deviation(id, c.dev_bp, c.basis, now(), None)).await?;
    Ok(Json(pair_out(load_pair(&st, id).await?, &st.catalog, now())))
}

pub async fn pairs_delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let p = load_pair(&st, id).await?;
    if !db(&st, move |s| s.delete_pair(id)).await? {
        return Err(ApiError::not_found("匹配对不存在"));
    }
    audit(&st, remote, "pair.delete", &p.pair.symbol, &format!("{} ↔ {}", p.hl.symbol, p.lt.symbol)).await;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(exchange: &str, network: &str, rest: Option<&str>, params: &str) -> AccountRow {
        AccountRow {
            id: 1,
            exchange: exchange.into(),
            label: "a".into(),
            network: network.into(),
            rest_url: rest.map(Into::into),
            enabled: true,
            notes: String::new(),
            params_json: params.into(),
            keys: vec![],
            last_check: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn accounts_derive_sources_by_exchange_network_and_dex() {
        let hl = account("hyperliquid", "mainnet", None, r#"{"address":"0xabababababababababababababababababababab","dex":"io","vault_address":null,"agent_address":null}"#);
        let s = account_source(&hl).unwrap();
        assert_eq!((s.exchange.as_str(), s.dex.as_str(), s.rest_url.as_str(), s.origin.as_str()), ("hyperliquid", "io", "https://api.hyperliquid.xyz", "account"));
        assert_eq!(s.label, "Hyperliquid 主网 · io");

        let main = account("hyperliquid", "mainnet", None, r#"{"address":"0xabababababababababababababababababababab","dex":null,"vault_address":null}"#);
        let s = account_source(&main).unwrap();
        assert_eq!((s.dex.as_str(), s.label.as_str()), ("", "Hyperliquid 主网 · 主 dex"), "dex 为空 = 主 dex");

        let lt = account("lighter", "robinhood", None, r#"{"account_index":7,"l1_address":null,"chain_id":null}"#);
        let s = account_source(&lt).unwrap();
        assert_eq!((s.exchange.as_str(), s.dex.as_str(), s.rest_url.as_str(), s.label.as_str()), ("lighter", "", "https://api.rh.lighter.xyz", "Lighter · Robinhood Chain 主网"));

        let custom = account("lighter", "custom", Some("http://127.0.0.1:9000/"), r#"{"account_index":7,"l1_address":null,"chain_id":1}"#);
        let s = account_source(&custom).unwrap();
        assert_eq!((s.rest_url.as_str(), s.label.as_str()), ("http://127.0.0.1:9000", "Lighter · 自定义（127.0.0.1）"));

        // 数据损坏：不派生，也不 panic
        assert!(account_source(&account("hyperliquid", "mainnet", None, "not json")).is_none());
        assert!(account_source(&account("bybit", "mainnet", None, "{}")).is_none());
    }

    #[test]
    fn id_lists_parse_strictly() {
        assert_eq!(parse_ids(Some("1, 2,3")).unwrap(), vec![1, 2, 3]);
        assert!(parse_ids(None).unwrap().is_empty() && parse_ids(Some("  ")).unwrap().is_empty());
        assert!(parse_ids(Some("1,x")).is_err());
    }

    #[test]
    fn diff_detail_lists_names_and_truncates() {
        let d = SyncDiff { added: (0..10).map(|i| format!("M{i}")).collect(), removed: vec!["OLD".into()], changed: vec![], total: 20 };
        let s = diff_detail(&d);
        assert!(s.starts_with("共 20 个 · 新增 10 · 消失 1 · 变更 0"));
        assert!(s.contains("新增：M0、M1") && s.contains("…") && s.contains("消失：OLD") && !s.contains("变更："), "{s}");
    }
}
