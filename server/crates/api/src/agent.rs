//! Agent HTTP 接口与 MCP 端点：
//! - 模型 Provider（程序内配置，API Key 复用密钥库 `XChaCha20-Poly1305` 加密存储，本地免密端点锁库态可用）
//! - 外部 MCP 令牌管理 + `POST /api/mcp`（独立 Bearer Token 鉴权，无权触达密钥库与实盘武装）
//! - Copilot 会话与异步多轮 ReAct 工具调用
//! - L2 人工审批（HITL）提案队列（批准时执行并记录完整审计日志）
//! - `agent_signal` 策略信号流查询与手动/外部注入

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::{actor, audit, db, now, Remote};
use crate::ApiState;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use moi_agent::llm::{LlmClient, LlmConfig};
use moi_agent::mcp::{handle_rpc, JsonRpcRequest};
use moi_agent::policy::CallerContext;
use moi_agent::runner::{run_session_turn, RunOptions};
use moi_agent::tools::ToolContext;
use moi_runtime::BotCmd;
use moi_store::{AgentProviderRow, NewAgentMessage, NewAgentProvider, NewAgentSignal, PatchAgentProvider};
use serde::Deserialize;
use serde_json::{json, Value};

fn resolve_provider_llm_config(st: &ApiState, p: &AgentProviderRow) -> ApiResult<LlmConfig> {
    let api_key = if p.has_api_key {
        let mk = st
            .key
            .read()
            .clone()
            .ok_or_else(|| ApiError::new(StatusCode::LOCKED, "vault_locked", "该模型配置了加密 API Key，请先在「账户管理」解锁密钥库"))?;
        let dec = st
            .store
            .lock()
            .decrypt_agent_provider_key(p.id, &mk)
            .map_err(ApiError::from)?;
        dec
    } else {
        None
    };
    Ok(LlmConfig {
        protocol: p.protocol.clone(),
        base_url: p.base_url.clone(),
        model: p.model.clone(),
        api_key,
        timeout_ms: p.timeout_ms.max(5000) as u64,
        max_tokens: p.max_tokens.clamp(128, 16384) as u32,
    })
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid", msg)
}

fn validate_protocol(protocol: &str) -> ApiResult<()> {
    if matches!(protocol, "openai" | "anthropic" | "gemini") {
        Ok(())
    } else {
        Err(bad("protocol 必须为 openai / anthropic / gemini"))
    }
}

// ------------------------------------------------------------ Providers

pub(crate) async fn providers_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let items = db(&st, |s| s.list_agent_providers()).await?;
    Ok(Json(json!({ "providers": items })))
}

#[derive(Deserialize)]
pub(crate) struct CreateProviderBody {
    name: String,
    protocol: String,
    base_url: String,
    model: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    is_default: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_timeout")]
    timeout_ms: i64,
    #[serde(default = "default_max_tokens")]
    max_tokens: i64,
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> i64 {
    60_000
}
fn default_max_tokens() -> i64 {
    4096
}

pub(crate) async fn providers_create(
    State(st): State<ApiState>,
    ConnectInfo(remote): Remote,
    ApiJson(body): ApiJson<CreateProviderBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = body.name.trim().to_string();
    let base_url = body.base_url.trim().to_string();
    let model = body.model.trim().to_string();
    if name.is_empty() || base_url.is_empty() || model.is_empty() {
        return Err(bad("名称、接口地址（base_url）和模型名不能为空"));
    }
    validate_protocol(&body.protocol)?;
    let raw_key = body.api_key.trim().to_string();
    let mk_opt = if !raw_key.is_empty() {
        Some(
            st.key
                .read()
                .clone()
                .ok_or_else(|| ApiError::new(StatusCode::LOCKED, "vault_locked", "保存模型 API Key 需要先在「账户管理」解锁密钥库"))?,
        )
    } else {
        None
    };

    let np = NewAgentProvider {
        name: name.clone(),
        protocol: body.protocol,
        base_url,
        model,
        is_default: body.is_default,
        enabled: body.enabled,
        timeout_ms: body.timeout_ms.clamp(3000, 300_000),
        max_tokens: body.max_tokens.clamp(128, 32_768),
    };
    let ts = now();
    let row = db(&st, move |s| {
        let key_arg = mk_opt.as_deref().map(|mk| (raw_key.as_str(), mk));
        s.create_agent_provider(&np, key_arg, ts)
    })
    .await?;
    audit(&st, remote, "agent.provider.create", &format!("provider:{}", row.id), &row.name).await;
    Ok((StatusCode::CREATED, Json(json!({ "provider": row }))))
}

#[derive(Deserialize)]
pub(crate) struct PatchProviderBody {
    name: Option<String>,
    protocol: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    /// `Some("")` 表示清除密钥；`Some("sk-...")` 表示替换密钥；`None` 保持不变
    api_key: Option<String>,
    is_default: Option<bool>,
    enabled: Option<bool>,
    timeout_ms: Option<i64>,
    max_tokens: Option<i64>,
}

pub(crate) async fn providers_patch(
    State(st): State<ApiState>,
    Path(id): Path<i64>,
    ConnectInfo(remote): Remote,
    ApiJson(body): ApiJson<PatchProviderBody>,
) -> ApiResult<Json<Value>> {
    if let Some(p) = &body.protocol {
        validate_protocol(p)?;
    }
    let mk_opt = match body.api_key.as_deref().map(str::trim) {
        Some(k) if !k.is_empty() => Some(
            st.key
                .read()
                .clone()
                .ok_or_else(|| ApiError::new(StatusCode::LOCKED, "vault_locked", "更新模型 API Key 需要先解锁密钥库"))?,
        ),
        _ => None,
    };
    let patch = PatchAgentProvider {
        name: body.name.map(|s| s.trim().to_string()),
        protocol: body.protocol,
        base_url: body.base_url.map(|s| s.trim().to_string()),
        model: body.model.map(|s| s.trim().to_string()),
        is_default: body.is_default,
        enabled: body.enabled,
        timeout_ms: body.timeout_ms.map(|v| v.clamp(3000, 300_000)),
        max_tokens: body.max_tokens.map(|v| v.clamp(128, 32_768)),
    };
    let api_key_opt = body.api_key;
    let ts = now();
    let row = db(&st, move |s| {
        let _ = s.patch_agent_provider(id, &patch, ts)?;
        if let Some(raw) = api_key_opt {
            if raw.trim().is_empty() {
                s.clear_agent_provider_key(id, ts)?;
            } else if let Some(mk) = mk_opt.as_deref() {
                s.set_agent_provider_key(id, raw.trim(), mk, ts)?;
            }
        }
        s.get_agent_provider(id)?.ok_or(moi_store::StoreError::NotFound)
    })
    .await?;
    audit(&st, remote, "agent.provider.update", &format!("provider:{id}"), &row.name).await;
    Ok(Json(json!({ "provider": row })))
}

pub(crate) async fn providers_delete(
    State(st): State<ApiState>,
    Path(id): Path<i64>,
    ConnectInfo(remote): Remote,
) -> ApiResult<Json<Value>> {
    db(&st, move |s| s.delete_agent_provider(id)).await?;
    audit(&st, remote, "agent.provider.delete", &format!("provider:{id}"), "").await;
    Ok(Json(json!({ "ok": true })))
}

pub(crate) async fn providers_test(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let p = db(&st, move |s| s.get_agent_provider(id))
        .await?
        .ok_or_else(|| ApiError::not_found("模型配置不存在"))?;
    let llm_cfg = resolve_provider_llm_config(&st, &p)?;
    let client = LlmClient::new();
    let t0 = std::time::Instant::now();
    match client.test_connection(&llm_cfg).await {
        Ok(reply) => Ok(Json(json!({ "ok": true, "latency_ms": t0.elapsed().as_millis() as u64, "reply": reply }))),
        Err(e) => Ok(Json(json!({ "ok": false, "latency_ms": t0.elapsed().as_millis() as u64, "error": e.to_string() }))),
    }
}

// ------------------------------------------------------------ MCP Tokens

pub(crate) async fn tokens_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let items = db(&st, |s| s.list_agent_tokens()).await?;
    Ok(Json(json!({ "tokens": items })))
}

#[derive(Deserialize)]
pub(crate) struct CreateTokenBody {
    name: String,
    #[serde(default = "default_scope")]
    scope: String,
}
fn default_scope() -> String {
    "readonly".into()
}

pub(crate) async fn tokens_create(
    State(st): State<ApiState>,
    ConnectInfo(remote): Remote,
    ApiJson(body): ApiJson<CreateTokenBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(bad("令牌名称不能为空"));
    }
    if !matches!(body.scope.as_str(), "readonly" | "paper_ops") {
        return Err(bad("scope 必须为 readonly 或 paper_ops"));
    }
    let (raw, hash, hint) = moi_agent::generate_agent_token().map_err(ApiError::internal)?;
    let scope = body.scope;
    let ts = now();
    let row = db(&st, move |s| s.create_agent_token(&name, &hash, &hint, &scope, ts)).await?;
    audit(&st, remote, "agent.token.create", &format!("token:{}", row.id), &format!("{} ({})", row.name, row.scope)).await;
    Ok((StatusCode::CREATED, Json(json!({ "token": row, "secret": raw }))))
}

pub(crate) async fn tokens_revoke(
    State(st): State<ApiState>,
    Path(id): Path<i64>,
    ConnectInfo(remote): Remote,
) -> ApiResult<Json<Value>> {
    let ts = now();
    db(&st, move |s| s.revoke_agent_token(id, ts)).await?;
    audit(&st, remote, "agent.token.revoke", &format!("token:{id}"), "").await;
    Ok(Json(json!({ "ok": true })))
}

// ------------------------------------------------------------ Sessions & Chat

pub(crate) async fn sessions_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let items = db(&st, |s| s.list_agent_sessions(50)).await?;
    Ok(Json(json!({ "sessions": items })))
}

#[derive(Deserialize)]
pub(crate) struct CreateSessionBody {
    #[serde(default)]
    title: String,
    provider_id: Option<i64>,
}

pub(crate) async fn sessions_create(
    State(st): State<ApiState>,
    ApiJson(body): ApiJson<CreateSessionBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let title = if body.title.trim().is_empty() {
        format!("对话 {}", chrono::Utc::now().format("%m-%d %H:%M"))
    } else {
        body.title.trim().to_string()
    };
    let ts = now();
    let pid = body.provider_id;
    let row = db(&st, move |s| s.create_agent_session(&title, "copilot", pid, ts)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "session": row }))))
}

pub(crate) async fn sessions_get(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let (session, messages) = db(&st, move |s| {
        let sess = s.get_agent_session(id)?.ok_or(moi_store::StoreError::NotFound)?;
        let msgs = s.list_agent_messages(id)?;
        Ok((sess, msgs))
    })
    .await?;
    Ok(Json(json!({ "session": session, "messages": messages })))
}

pub(crate) async fn sessions_delete(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    db(&st, move |s| s.delete_agent_session(id)).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct PostMessageBody {
    content: String,
    provider_id: Option<i64>,
    #[serde(default)]
    page_context: Option<String>,
}

pub(crate) async fn sessions_post_message(
    State(st): State<ApiState>,
    Path(session_id): Path<i64>,
    ApiJson(body): ApiJson<PostMessageBody>,
) -> ApiResult<Json<Value>> {
    let content = body.content.trim().to_string();
    if content.is_empty() {
        return Err(bad("消息内容不能为空"));
    }
    let req_pid = body.provider_id;
    let (sess, provider) = db(&st, move |s| {
        let sess = s.get_agent_session(session_id)?.ok_or(moi_store::StoreError::NotFound)?;
        let pid = req_pid.or(sess.provider_id);
        let p = match pid {
            Some(id) => s.get_agent_provider(id)?,
            None => s.get_default_agent_provider()?,
        };
        Ok((sess, p))
    })
    .await?;
    if sess.status == "running" {
        return Err(ApiError::new(StatusCode::CONFLICT, "session_running", "当前会话正在执行中，请等待本轮完成"));
    }
    let provider = provider.ok_or_else(|| bad("尚未配置可用的大模型 Provider，请先在「Agent 中心 → 模型与 MCP」添加"))?;
    if !provider.enabled {
        return Err(bad(format!("模型「{}」已停用", provider.name)));
    }
    let llm_cfg = resolve_provider_llm_config(&st, &provider)?;

    let ts = now();
    let msg = db(&st, move |s| {
        s.append_agent_message(
            &NewAgentMessage {
                session_id,
                role: "user".into(),
                content,
                tool_calls_json: None,
                tool_call_id: None,
                tool_name: None,
                usage_json: None,
            },
            ts,
        )
    })
    .await?;

    let tc = ToolContext { store: st.store.clone(), runtime: st.runtime.clone() };
    let caller = CallerContext::copilot(session_id);
    let extra_context = body.page_context;
    tokio::spawn(async move {
        let client = LlmClient::new();
        let _ = run_session_turn(&client, &llm_cfg, &tc, &caller, session_id, RunOptions { max_steps: 8, extra_context }).await;
    });

    Ok(Json(json!({ "message": msg, "status": "running" })))
}

// ------------------------------------------------------------ Proposals (HITL)

#[derive(Deserialize)]
pub(crate) struct ProposalsQuery {
    status: Option<String>,
    limit: Option<usize>,
}

pub(crate) async fn proposals_list(State(st): State<ApiState>, Query(q): Query<ProposalsQuery>) -> ApiResult<Json<Value>> {
    let ts = now();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let status = q.status;
    let (items, pending_count) = db(&st, move |s| {
        let items = s.list_agent_proposals(status.as_deref(), limit, ts)?;
        let pending = s.count_pending_agent_proposals(ts)?;
        Ok((items, pending))
    })
    .await?;
    Ok(Json(json!({ "proposals": items, "pending_count": pending_count })))
}

pub(crate) async fn proposals_approve(
    State(st): State<ApiState>,
    Path(id): Path<i64>,
    ConnectInfo(remote): Remote,
) -> ApiResult<Json<Value>> {
    let ts = now();
    let prop = db(&st, move |s| s.get_agent_proposal(id))
        .await?
        .ok_or_else(|| ApiError::not_found("提案不存在"))?;
    if prop.status != "pending" {
        return Err(bad(format!("提案状态为 {}，无法重复批准", prop.status)));
    }
    if prop.expires_at < ts {
        let _ = db(&st, move |s| s.finish_agent_proposal(id, "expired", "system", None, ts)).await;
        return Err(bad("提案已过期"));
    }

    let who = actor(remote);
    let exec_res = moi_agent::execute_approved_proposal(&st.store, st.runtime.as_ref(), &prop, &who).await;
    let ts2 = now();
    let (final_status, res_json) = match exec_res {
        Ok(v) => ("executed", serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())),
        Err(e) => ("failed", json!({ "error": e }).to_string()),
    };
    let who_clone = who.clone();
    let res_clone = res_json.clone();
    let updated = db(&st, move |s| s.finish_agent_proposal(id, final_status, &who_clone, Some(&res_clone), ts2)).await?;
    audit(&st, remote, "agent.proposal.approve", &format!("proposal:{id}"), &format!("{} -> {final_status}", prop.action_kind)).await;
    if final_status == "failed" {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "proposal_exec_failed", format!("提案执行失败：{res_json}")));
    }
    Ok(Json(json!({ "proposal": updated })))
}

pub(crate) async fn proposals_reject(
    State(st): State<ApiState>,
    Path(id): Path<i64>,
    ConnectInfo(remote): Remote,
) -> ApiResult<Json<Value>> {
    let ts = now();
    let who = actor(remote);
    let updated = db(&st, move |s| s.finish_agent_proposal(id, "rejected", &who, None, ts)).await?;
    audit(&st, remote, "agent.proposal.reject", &format!("proposal:{id}"), &updated.action_kind).await;
    Ok(Json(json!({ "proposal": updated })))
}

// ------------------------------------------------------------ Agent Signals

#[derive(Deserialize)]
pub(crate) struct SignalsQuery {
    bot_id: Option<i64>,
    limit: Option<usize>,
}

pub(crate) async fn signals_list(State(st): State<ApiState>, Query(q): Query<SignalsQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let bot_id = q.bot_id;
    let items = db(&st, move |s| s.list_agent_signals(bot_id, limit)).await?;
    Ok(Json(json!({ "signals": items })))
}

#[derive(Deserialize)]
pub(crate) struct InjectSignalBody {
    symbol: String,
    bias: String,
    confidence: f64,
    #[serde(default = "default_signal_ttl")]
    ttl_ms: i64,
    #[serde(default = "default_scale")]
    max_notional_scale: f64,
    #[serde(default)]
    rationale: String,
}
fn default_signal_ttl() -> i64 {
    900_000
}
fn default_scale() -> f64 {
    1.0
}

pub(crate) async fn bot_inject_signal(
    State(st): State<ApiState>,
    Path(bot_id): Path<i64>,
    ConnectInfo(remote): Remote,
    ApiJson(body): ApiJson<InjectSignalBody>,
) -> ApiResult<Json<Value>> {
    let symbol = body.symbol.trim().to_string();
    let bias = body.bias.trim().to_ascii_lowercase();
    if symbol.is_empty() || !matches!(bias.as_str(), "long" | "short" | "flat") {
        return Err(bad("symbol 不能为空，bias 必须为 long / short / flat"));
    }
    let bot = db(&st, move |s| s.get_bot(bot_id))
        .await?
        .ok_or_else(|| ApiError::not_found("Bot 不存在"))?;
    let confidence = body.confidence.clamp(0.0, 1.0);
    let ttl_ms = body.ttl_ms.clamp(5_000, 24 * 3600 * 1000);
    let scale = body.max_notional_scale.clamp(0.1, 1.0);
    let who = actor(remote);

    let payload = json!({
        "symbol": symbol,
        "bias": bias,
        "confidence": confidence,
        "ttl_ms": ttl_ms,
        "max_notional_scale": scale,
        "rationale": body.rationale,
        "source": format!("ui:{who}"),
    });
    let (accepted, reject_reason) = match st.runtime.as_ref() {
        Some(rt) => match rt.bot_cmd(bot_id, BotCmd::InjectSignal(payload)) {
            Ok(()) => (true, String::new()),
            Err(e) => (false, e.to_string()),
        },
        None => (false, "策略运行时未启用".into()),
    };

    let ts = now();
    let rec = NewAgentSignal {
        bot_id,
        symbol: symbol.clone(),
        bias: bias.clone(),
        confidence,
        ttl_ms,
        max_notional_scale: scale,
        rationale: body.rationale,
        source: format!("ui:{who}"),
        accepted,
        reject_reason: reject_reason.clone(),
    };
    let saved = db(&st, move |s| s.record_agent_signal(&rec, ts)).await?;
    audit(&st, remote, "agent.signal.inject", &format!("bot:{bot_id}"), &format!("{} {} ({:.2})", bot.name, bias, confidence)).await;
    Ok(Json(json!({ "signal": saved })))
}

// ------------------------------------------------------------ MCP HTTP Endpoint

pub(crate) async fn mcp_rpc(
    State(st): State<ApiState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<JsonRpcRequest>,
) -> ApiResult<Json<Value>> {
    let auth_val = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let raw_token = auth_val
        .strip_prefix("Bearer ")
        .or_else(|| auth_val.strip_prefix("bearer "))
        .map(str::trim)
        .unwrap_or("");
    if raw_token.is_empty() {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "mcp_unauthorized", "缺少 Authorization: Bearer <token>"));
    }
    let hash = moi_agent::hash_agent_token(raw_token);
    let ts = now();
    let tok = db(&st, move |s| {
        let row = s.find_active_agent_token(&hash)?;
        if let Some(ref t) = row {
            let _ = s.touch_agent_token(t.id, ts);
        }
        Ok(row)
    })
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "mcp_unauthorized", "MCP 令牌无效或已撤销"))?;

    let tc = ToolContext { store: st.store.clone(), runtime: st.runtime.clone() };
    let caller = CallerContext::mcp(&tok.scope, &tok.name);
    match handle_rpc(&tc, &caller, req).await {
        Some(resp) => Ok(Json(serde_json::to_value(resp).unwrap_or(Value::Null))),
        None => Ok(Json(json!({ "ok": true }))),
    }
}
