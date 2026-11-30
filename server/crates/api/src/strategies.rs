//! 策略模板接口：模板的增删改、参数（预览 / 应用 / 回滚 / 历史，乐观并发）、观察对、实时信号、价差 bar。
//!
//! 模板是参数的集合（Top 的 `ParamSet`），可以被复制、热更新、回滚。**不含风控限额**——限额是全局的，
//! 在「全局风控」里改（见 `hotparams::Scope`）。操作者记作 `<登录用户>@<来源地址>`（见 `handlers::actor`），写进参数历史和审计。
//!
//! 参数怎么算“合法”完全由 `moi_trader::hotparams` 决定（参数表 + 范围 + 跨字段约束），这里只做 HTTP 适配：
//! 校验失败返回 422 `invalid_params` 并把全部错误放在 `details.errors` 里，版本过期返回 409 `version_conflict`。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::{actor, audit, db, now, Remote};
use crate::{model, ApiState};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::Json;
use moi_runtime::default_session_kind;
use moi_store::{HistoryRow, PairView, StrategyRow, WatchRow};
use moi_strategy::SessionKind;
use moi_trader::hotparams::{self, Change, ParamSet, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;

const MAX_WATCH: usize = 50;

async fn load_strategy(st: &ApiState, id: i64) -> ApiResult<StrategyRow> {
    db(st, move |s| s.get_strategy(id)).await?.ok_or_else(|| ApiError::not_found("策略模板不存在"))
}

fn parse_params(row: &StrategyRow) -> ApiResult<ParamSet> {
    serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("策略模板的参数数据已损坏"))
}

#[derive(Serialize)]
pub struct MonitorBrief {
    /// `running` / `error` / `stopped`
    state: &'static str,
    /// 运行中的参数是模板的哪个版本
    version: i64,
    error: Option<String>,
    /// 模板里已经改了、但需要重启监控才生效的参数
    pending_restart: Vec<String>,
}

#[derive(Serialize)]
pub struct WatchOut {
    market_pair_id: i64,
    session_kind: String,
    position: i64,
    symbol: String,
    hl_symbol: String,
    lt_symbol: String,
    hl_dex: String,
    pair_state: String,
    /// 按这个对的数据源推出的默认时段类型（界面据此提示“你改了默认值”）
    default_session_kind: &'static str,
}

#[derive(Serialize)]
pub struct StrategyOut {
    #[serde(flatten)]
    row: StrategyRow,
    /// 完整参数集（`strategy` + `trade`）
    params: Value,
    watch: Vec<WatchOut>,
    monitor: Option<MonitorBrief>,
}

fn watch_out(w: WatchRow, pairs: &[PairView]) -> Option<WatchOut> {
    // 匹配对被删了（其实删不掉，RESTRICT）就不显示这一项，而不是让整个接口失败
    let p = pairs.iter().find(|p| p.pair.id == w.market_pair_id)?;
    Some(WatchOut {
        market_pair_id: w.market_pair_id,
        session_kind: w.session_kind,
        position: w.position,
        symbol: p.pair.symbol.clone(),
        hl_symbol: p.hl.symbol.clone(),
        lt_symbol: p.lt.symbol.clone(),
        hl_dex: p.hl.dex.clone(),
        pair_state: p.pair.state.clone(),
        default_session_kind: default_session_kind(p).as_str(),
    })
}

fn strategy_out(st: &ApiState, row: StrategyRow, watch: Vec<WatchRow>, pairs: &[PairView]) -> ApiResult<StrategyOut> {
    let params = serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("策略模板的参数数据已损坏"))?;
    let monitor = st.runtime.as_ref().and_then(|rt| rt.snapshot(row.id)).map(|s| MonitorBrief { state: s.state, version: s.version, error: s.error.clone(), pending_restart: s.pending_restart.clone() });
    let watch = watch.into_iter().filter_map(|w| watch_out(w, pairs)).collect();
    Ok(StrategyOut { row, params, watch, monitor })
}

async fn load_out(st: &ApiState, id: i64) -> ApiResult<StrategyOut> {
    let (row, watch, pairs) = db(st, move |s| {
        let row = s.get_strategy(id)?.ok_or(moi_store::StoreError::NotFound)?;
        Ok((row, s.strategy_watch(id)?, s.list_pairs()?))
    })
    .await
    .map_err(|e| if e.code == "not_found" { ApiError::not_found("策略模板不存在") } else { e })?;
    strategy_out(st, row, watch, &pairs)
}

// ---------------------------------------------------------------- 模板

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    archived: bool,
}

pub async fn list(State(st): State<ApiState>, Query(q): Query<ListQuery>) -> ApiResult<Json<Vec<StrategyOut>>> {
    let (rows, pairs) = db(&st, move |s| {
        let rows = s.list_strategies(q.archived)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let w = s.strategy_watch(r.id)?;
            out.push((r, w));
        }
        Ok((out, s.list_pairs()?))
    })
    .await?;
    let mut v = Vec::with_capacity(rows.len());
    for (row, watch) in rows {
        v.push(strategy_out(&st, row, watch, &pairs)?);
    }
    Ok(Json(v))
}

pub async fn get_one(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<StrategyOut>> {
    Ok(Json(load_out(&st, id).await?))
}

/// 已注册的全部策略类型及其参数 schema、标的模式、风控画像与交易所能力要求。
pub async fn kinds() -> Json<Value> {
    let list = moi_trader::default_strategy_registry().list();
    Json(serde_json::to_value(list).unwrap_or_else(|_| json!([])))
}

#[derive(Deserialize)]
pub struct CreateReq {
    name: String,
    #[serde(default)]
    note: String,
    /// 策略类型（默认 `"spread_arb"`；复制已有模板时自动沿用源模板类型）
    #[serde(default)]
    kind: Option<String>,
    /// 从哪个模板复制参数；不给就用该策略类型的起步默认值
    #[serde(default)]
    copy_from: Option<i64>,
}

pub async fn create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<CreateReq>) -> ApiResult<Json<StrategyOut>> {
    let name = model::check_label(&req.name)?;
    let note = model::check_notes(&req.note)?;
    let reg = moi_trader::default_strategy_registry();
    let (kind, params_json, why) = match req.copy_from {
        Some(src) => {
            let row = load_strategy(&st, src).await?;
            (row.kind.clone(), row.params_json.clone(), format!("复制自「{}」v{}", row.name, row.version))
        }
        None => {
            let kind = req.kind.as_deref().unwrap_or("spread_arb").trim().to_string();
            let Some(desc) = reg.get(&kind) else {
                return Err(ApiError::unprocessable("invalid_strategy_kind", format!("未知策略类型：{kind}")));
            };
            if !desc.implemented {
                return Err(ApiError::unprocessable("strategy_kind_unimplemented", format!("策略类型「{}」尚未开放创建", desc.name)));
            }
            let json_str = serde_json::to_string(&desc.default_params).map_err(|_| ApiError::internal("序列化默认参数失败"))?;
            (kind, json_str, "创建（起步默认值）".to_string())
        }
    };
    let who = actor(remote);
    let n2 = name.clone();
    let k2 = kind.clone();
    let row = db(&st, move |s| s.create_strategy_with_kind(&n2, &note, &k2, &params_json, &who, &why, now())).await?;
    audit(&st, remote, "strategy.create", &name, &format!("id={} kind={kind}", row.id)).await;
    Ok(Json(load_out(&st, row.id).await?))
}

#[derive(Deserialize)]
pub struct PatchReq {
    name: Option<String>,
    note: Option<String>,
    archived: Option<bool>,
}

pub async fn patch(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<PatchReq>) -> ApiResult<Json<StrategyOut>> {
    let name = req.name.as_deref().map(model::check_label).transpose()?;
    let note = req.note.as_deref().map(model::check_notes).transpose()?;
    let before = load_strategy(&st, id).await?;
    let archived = req.archived;
    db(&st, move |s| s.update_strategy_meta(id, name.as_deref(), note.as_deref(), archived, now())).await?;
    // 归档的模板不再监控；取消归档要重新起监控
    if let Some(rt) = &st.runtime {
        if let Err(e) = rt.refresh_strategy(id).await {
            tracing::warn!("策略 {id} 刷新监控失败：{e}");
        }
    }
    audit(&st, remote, "strategy.update", &before.name, "meta").await;
    Ok(Json(load_out(&st, id).await?))
}

pub async fn delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let row = load_strategy(&st, id).await?;
    if let Some(rt) = &st.runtime {
        rt.stop_strategy(id);
    }
    if !db(&st, move |s| s.delete_strategy(id)).await? {
        return Err(ApiError::not_found("策略模板不存在"));
    }
    audit(&st, remote, "strategy.delete", &row.name, &format!("id={id}")).await;
    Ok(Json(json!({ "ok": true })))
}

/// 参数表：中文名、单位、范围、是否热更新、是否整数、默认值——界面据此生成参数编辑器
pub async fn schema() -> Json<Value> {
    Json(json!({
        "fields": hotparams::schema(),
        "groups": [
            {"id": "signal", "label": "信号与成本"},
            {"id": "estimator", "label": "估计器"},
            {"id": "gates", "label": "行情与准入"},
            {"id": "exit", "label": "平仓与止损"},
            {"id": "exec", "label": "执行"},
            {"id": "guard", "label": "对冲守护"},
            {"id": "policy", "label": "策略风控"},
        ],
    }))
}

// ---------------------------------------------------------------- 参数

#[derive(Deserialize)]
pub struct PreviewReq {
    patch: Value,
}

fn invalid_params(errors: Vec<String>) -> ApiError {
    let first = errors.first().cloned().unwrap_or_default();
    ApiError::unprocessable("invalid_params", first).with_details(json!({ "errors": errors }))
}

fn preview_generic_params(kind: &str, cur: &Value, patch: &Value) -> Result<(Value, Vec<Change>, Vec<String>), Vec<String>> {
    let reg = moi_trader::default_strategy_registry();
    let Some(desc) = reg.get(kind) else {
        return Err(vec![format!("未知策略类型：{kind}")]);
    };
    fn flatten_obj(prefix: &str, v: &Value, out: &mut std::collections::BTreeMap<String, Value>) {
        if let Value::Object(m) = v {
            for (k, x) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten_obj(&p, x, out);
            }
        } else if !prefix.is_empty() {
            out.insert(prefix.to_string(), v.clone());
        }
    }
    fn merge_json(dst: &mut Value, src: &Value) {
        match (dst, src) {
            (Value::Object(d), Value::Object(s)) => {
                for (k, v) in s {
                    match d.get_mut(k) {
                        Some(slot) => merge_json(slot, v),
                        None => {
                            d.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            (slot, s) => *slot = s.clone(),
        }
    }
    let mut patch_flat = std::collections::BTreeMap::new();
    flatten_obj("", patch, &mut patch_flat);
    let mut cur_flat = std::collections::BTreeMap::new();
    flatten_obj("", cur, &mut cur_flat);

    let mut errors = Vec::new();
    let mut changes = Vec::new();
    let mut needs_restart = Vec::new();
    for (path, nv) in &patch_flat {
        let Some(meta) = desc.param_fields.iter().find(|f| f.path == *path) else {
            errors.push(format!("未知参数：`{path}`"));
            continue;
        };
        if let Some(choices) = &meta.choices {
            if !nv.as_str().is_some_and(|s| choices.iter().any(|c| c == s)) {
                errors.push(format!("`{path}` 只能是 {}", choices.join(" / ")));
                continue;
            }
        } else {
            match nv.as_f64() {
                Some(x) if x.is_finite() && x >= meta.min && x <= meta.max => {
                    if meta.int && x.fract() != 0.0 {
                        errors.push(format!("`{path}` 必须是整数"));
                        continue;
                    }
                }
                Some(x) => {
                    errors.push(format!("`{path}`（{}）= {x} 超出允许范围 [{}, {}]", meta.label, meta.min, meta.max));
                    continue;
                }
                None => {
                    errors.push(format!("`{path}` 必须是数字"));
                    continue;
                }
            }
        }
        let ov = cur_flat.get(path).cloned().unwrap_or(Value::Null);
        let same = match (ov.as_f64(), nv.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => ov == *nv,
        };
        if !same {
            if !meta.hot {
                needs_restart.push(path.clone());
            }
            changes.push(Change { path: path.clone(), old: ov, new: nv.clone() });
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut merged = cur.clone();
    merge_json(&mut merged, patch);
    Ok((merged, changes, needs_restart))
}

/// 预览：合并、校验、列出变更与需重启项；什么都不写
pub async fn params_preview(State(st): State<ApiState>, Path(id): Path<i64>, ApiJson(req): ApiJson<PreviewReq>) -> ApiResult<Json<Value>> {
    let row = load_strategy(&st, id).await?;
    if row.kind != "spread_arb" {
        let cur: Value = serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("策略模板的参数数据已损坏"))?;
        let (_, changes, needs_restart) = preview_generic_params(&row.kind, &cur, &req.patch).map_err(invalid_params)?;
        return Ok(Json(json!({ "version": row.version, "changes": changes, "needs_restart": needs_restart })));
    }
    let cur = parse_params(&row)?;
    let p = hotparams::preview(&cur, &req.patch, Scope::Template).map_err(invalid_params)?;
    Ok(Json(json!({ "version": row.version, "changes": p.changes, "needs_restart": p.needs_restart })))
}

#[derive(Deserialize)]
pub struct ApplyReq {
    patch: Value,
    /// 调用方看到的版本；和数据库里的不一致就是 409（防止两个人同时改）
    expect_version: i64,
    #[serde(default)]
    note: String,
    /// 有运行中的实盘 Bot 在用这个模板时必须为 true：改动会立刻推给它们
    #[serde(default)]
    confirm_live: bool,
}

async fn apply_patch(st: &ApiState, remote: SocketAddr, id: i64, patch: Value, expect_version: i64, note: String, confirm_live: bool) -> ApiResult<Json<Value>> {
    let note = model::check_notes(&note)?;
    let row = load_strategy(st, id).await?;
    if row.version != expect_version {
        return Err(moi_store::StoreError::VersionConflict { current: row.version }.into());
    }
    if row.kind != "spread_arb" {
        let cur: Value = serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("策略模板的参数数据已损坏"))?;
        let (merged, changes, needs_restart) = preview_generic_params(&row.kind, &cur, &patch).map_err(invalid_params)?;
        if changes.is_empty() {
            return Err(ApiError::unprocessable("no_changes", "没有任何变更"));
        }
        crate::live::require_live_confirm(st, Some(id), confirm_live).await?;
        let params_json = serde_json::to_string(&merged).map_err(|_| ApiError::internal("序列化参数失败"))?;
        let changes_json = serde_json::to_string(&changes).map_err(|_| ApiError::internal("序列化变更失败"))?;
        let who = actor(remote);
        let updated = db(st, move |s| s.apply_strategy_params(id, expect_version, &params_json, &changes_json, &who, &note, now())).await?;
        if let Some(rt) = &st.runtime {
            rt.on_raw_params_applied(id, updated.version, merged.clone());
        }
        audit(st, remote, "strategy.params", &updated.name, &format!("v{} {}项变更", updated.version, changes.len())).await;
        let out = load_out(st, id).await?;
        return Ok(Json(json!({ "strategy": out, "changes": changes, "needs_restart": needs_restart })));
    }
    let cur = parse_params(&row)?;
    let p = hotparams::preview(&cur, &patch, Scope::Template).map_err(invalid_params)?;
    if p.changes.is_empty() {
        return Err(ApiError::unprocessable("no_changes", "没有任何变更"));
    }
    crate::live::require_live_confirm(st, Some(id), confirm_live).await?;
    let params_json = serde_json::to_string(&p.merged).map_err(|_| ApiError::internal("序列化参数失败"))?;
    let changes_json = serde_json::to_string(&p.changes).map_err(|_| ApiError::internal("序列化变更失败"))?;
    let who = actor(remote);
    let updated = db(st, move |s| s.apply_strategy_params(id, expect_version, &params_json, &changes_json, &who, &note, now())).await?;
    // 热更新参数立刻推给正在跑的监控；需重启的参数它会记为待重启
    if let Some(rt) = &st.runtime {
        rt.on_params_applied(id, updated.version, p.merged.clone());
    }
    audit(st, remote, "strategy.params", &updated.name, &format!("v{} {}项变更", updated.version, p.changes.len())).await;
    let out = load_out(st, id).await?;
    Ok(Json(json!({ "strategy": out, "changes": p.changes, "needs_restart": p.needs_restart })))
}

pub async fn params_apply(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<ApplyReq>) -> ApiResult<Json<Value>> {
    apply_patch(&st, remote, id, req.patch, req.expect_version, req.note, req.confirm_live).await
}

#[derive(Deserialize)]
pub struct RollbackReq {
    expect_version: i64,
    #[serde(default)]
    confirm_live: bool,
}

fn active_history_changes(kind: &str, raw: &str) -> Vec<Change> {
    let mut changes: Vec<Change> = serde_json::from_str(raw).unwrap_or_default();
    if kind == "spread_arb" {
        changes.retain(|change| hotparams::meta_of(&change.path).is_some());
    } else if let Some(desc) = moi_trader::default_strategy_registry().get(kind) {
        changes.retain(|change| desc.param_fields.iter().any(|f| f.path == change.path));
    }
    changes
}

/// 回滚当前版本的那次变更：把它改过的参数恢复成旧值，作为一个新版本（历史里留痕）
pub async fn params_rollback(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<RollbackReq>) -> ApiResult<Json<Value>> {
    let row = load_strategy(&st, id).await?;
    if row.version != req.expect_version {
        return Err(moi_store::StoreError::VersionConflict { current: row.version }.into());
    }
    let version = row.version;
    let last = db(&st, move |s| s.strategy_history_at(id, version)).await?.ok_or_else(|| ApiError::unprocessable("no_rollback", "没有可回滚的变更"))?;
    let changes = active_history_changes(&row.kind, &last.changes_json);
    if changes.is_empty() {
        return Err(ApiError::unprocessable("no_rollback", "这个版本没有可回滚的变更"));
    }
    let patch = hotparams::rollback_patch(&changes);
    apply_patch(&st, remote, id, patch, req.expect_version, format!("回滚 v{version}"), req.confirm_live).await
}

#[derive(Serialize)]
pub struct HistoryOut {
    version: i64,
    ts: i64,
    actor: String,
    note: String,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    #[serde(default)]
    limit: Option<usize>,
}

pub async fn history(State(st): State<ApiState>, Path(id): Path<i64>, Query(q): Query<HistoryQuery>) -> ApiResult<Json<Vec<HistoryOut>>> {
    let row = load_strategy(&st, id).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let rows: Vec<HistoryRow> = db(&st, move |s| s.strategy_history(id, limit)).await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| HistoryOut { version: r.version, ts: r.ts, actor: r.actor, note: r.note, changes: active_history_changes(&row.kind, &r.changes_json) })
            .collect(),
    ))
}

// ---------------------------------------------------------------- 观察对与信号

#[derive(Deserialize)]
pub struct WatchItem {
    pair_id: i64,
    /// `nyse` / `24x7`；不给就按这个对的数据源推默认值（HIP-3 dex → nyse，主 dex → 24x7）
    #[serde(default)]
    session_kind: Option<String>,
}

#[derive(Deserialize)]
pub struct WatchReq {
    items: Vec<WatchItem>,
}

/// 整体替换模板观察的匹配对。匹配对必须是「市场目录」里已经确认存在的——这里不会按名字去猜。
pub async fn watch_put(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<WatchReq>) -> ApiResult<Json<StrategyOut>> {
    let row = load_strategy(&st, id).await?;
    if req.items.len() > MAX_WATCH {
        return Err(ApiError::bad_request("too_many_pairs", format!("一个模板最多观察 {MAX_WATCH} 个匹配对")));
    }
    let mut seen = HashSet::new();
    if let Some(d) = req.items.iter().find(|i| !seen.insert(i.pair_id)) {
        return Err(ApiError::bad_request("duplicate_pair", format!("匹配对 {} 重复了", d.pair_id)));
    }
    let pairs = db(&st, |s| s.list_pairs()).await?;
    let mut items: Vec<(i64, String)> = Vec::with_capacity(req.items.len());
    for it in &req.items {
        let Some(p) = pairs.iter().find(|p| p.pair.id == it.pair_id) else {
            return Err(ApiError::unprocessable("unknown_pair", format!("匹配对 {} 不存在，请先在「市场目录」里确认匹配", it.pair_id)));
        };
        let kind = match &it.session_kind {
            Some(k) => SessionKind::parse(k).ok_or_else(|| ApiError::bad_request("invalid_session_kind", "时段类型只能是 nyse 或 24x7"))?,
            None => default_session_kind(p),
        };
        items.push((it.pair_id, kind.as_str().to_string()));
    }
    let n = items.len();
    db(&st, move |s| s.set_strategy_watch(id, &items)).await?;
    if let Some(rt) = &st.runtime {
        if let Err(e) = rt.refresh_strategy(id).await {
            tracing::warn!("策略 {id} 刷新监控失败：{e}");
        }
    }
    audit(&st, remote, "strategy.watch", &row.name, &format!("{n} 个匹配对")).await;
    Ok(Json(load_out(&st, id).await?))
}

/// 实时信号：监控 actor 每秒发布的快照（只读，不会阻塞引擎）
pub async fn signals(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    load_strategy(&st, id).await?;
    let Some(rt) = &st.runtime else {
        return Err(ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, "runtime_disabled", "策略运行时没有启用（配置里 [strategy] enabled = false）"));
    };
    match rt.snapshot(id) {
        Some(s) => Ok(Json(serde_json::to_value(&*s).map_err(|_| ApiError::internal("序列化信号失败"))?)),
        None => Ok(Json(json!({ "strategy_id": id, "state": "idle", "pairs": [] }))),
    }
}

#[derive(Deserialize)]
pub struct BarsQuery {
    from: Option<i64>,
    to: Option<i64>,
    max_points: Option<usize>,
}

/// 一个匹配对的价差历史（5 秒 bar，按时间桶降采样到最多 `max_points` 个点）
pub async fn bars(State(st): State<ApiState>, Path((_, pair_id)): Path<(i64, i64)>, Query(q): Query<BarsQuery>) -> ApiResult<Json<Value>> {
    let to = q.to.unwrap_or_else(now);
    // 时间戳是调用方给的：用 saturating 运算，极端值（i64::MIN / MAX）不能让减法溢出 panic
    let from = q.from.unwrap_or(to.saturating_sub(6 * 3_600_000));
    if from >= to || to.saturating_sub(from) > 7 * 24 * 3_600_000 {
        return Err(ApiError::bad_request("invalid_range", "时间范围不合法（起点必须早于终点，最长 7 天）"));
    }
    let max = q.max_points.unwrap_or(600).clamp(10, 5000);
    if db(&st, move |s| s.get_pair(pair_id)).await?.is_none() {
        return Err(ApiError::not_found("匹配对不存在"));
    }
    let bars = db(&st, move |s| s.spread_bars(pair_id, from, to, max)).await?;
    Ok(Json(json!({ "pair_id": pair_id, "from": from, "to": to, "bars": bars })))
}

pub async fn runtime_status(State(st): State<ApiState>) -> Json<Value> {
    match &st.runtime {
        None => Json(json!({ "enabled": false, "feeds": [], "persist_dropped": 0, "live": { "allow": false }, "alerts": moi_runtime::AlertStatus::none() })),
        Some(rt) => Json(json!({ "enabled": true, "feeds": rt.feeds(), "persist_dropped": rt.persist_dropped(), "recorder": rt.recorder_status(), "live": live_cfg_json(rt), "live_bots": rt.running_live_bots(), "alerts": rt.alert_status(), "calendar": calendar_json(rt) })),
    }
}


/// 美股休市日历的覆盖情况：快到期 / 已过期时带一句 `warning`
fn calendar_json(rt: &moi_runtime::Runtime) -> Value {
    let c = rt.calendar_coverage();
    json!({ "through_year": c.through_year, "days_left": c.days_left, "state": c.state, "warning": c.warning() })
}

/// 实盘的全局配置（只读；改它只能改配置文件）。口令只告诉界面“要不要输入”，哈希不外露。
fn live_cfg_json(rt: &moi_runtime::Runtime) -> Value {
    let c = rt.live_cfg();
    json!({
        "allow": c.allow,
        "max_total_notional_usd": c.max_total_notional_usd,
        "auto_resume_secs": c.auto_resume_secs,
        "secret_required": c.start_secret_hash.is_some(),
    })
}
