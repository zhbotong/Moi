//! 路由处理函数。所有写操作都记审计；审计与日志里**不出现任何机密或请求体**。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::exchanges::{self, Exchange};
use crate::model::*;
use crate::signers::SignerStatus;
use crate::verify;
use crate::ApiState;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use moi_accounts::vault::{MasterKey, VaultError, VaultHeader};
use moi_runtime::BotError;
use moi_store::{AccountPatch, AccountRow, NewAccount, SecretInput, Store, StoreError};
use moi_venue_hl::exchange::{AccountMode, HlInfo};
use moi_venue_lighter::trade::LighterRest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use zeroize::Zeroizing;

pub(crate) type Remote = ConnectInfo<SocketAddr>;

pub(crate) fn now() -> i64 {
    moi_core::now_wall_ms()
}

/// 在阻塞线程里操作数据库（argon2 与 SQLite 都不该占着 async 线程）
pub(crate) async fn db<T: Send + 'static>(st: &ApiState, f: impl FnOnce(&mut Store) -> Result<T, StoreError> + Send + 'static) -> ApiResult<T> {
    let store = st.store.clone();
    tokio::task::spawn_blocking(move || f(&mut store.lock()))
        .await
        .map_err(|_| ApiError::internal("数据库任务异常退出"))?
        .map_err(ApiError::from)
}

/// 「谁、从哪来」：`用户名@来源地址`。用户名来自登录会话（`auth::current_user`），地址是真实客户端地址
/// （经反代时由 `guard::client_addr` 从 `X-Forwarded-For` 换进来）。没登录的请求（登录 / 退出本身）只有地址。
pub(crate) fn actor(remote: SocketAddr) -> String {
    match crate::auth::current_user() {
        Some(user) => format!("{user}@{}", remote.ip()),
        None => remote.ip().to_string(),
    }
}

/// 审计写失败不影响请求本身，只记一条警告
pub(crate) async fn audit(st: &ApiState, remote: SocketAddr, action: &'static str, target: &str, detail: &str) {
    let (target, detail, addr) = (target.to_string(), detail.to_string(), actor(remote));
    if let Err(e) = db(st, move |s| s.insert_audit(now(), action, &target, &detail, &addr)).await {
        tracing::warn!("审计写入失败: {}", e.message);
    }
}

fn current_key(st: &ApiState) -> Option<Arc<MasterKey>> {
    st.key.read().clone()
}

pub(crate) fn require_key(st: &ApiState) -> ApiResult<Arc<MasterKey>> {
    current_key(st).ok_or_else(ApiError::locked)
}

async fn load_row(st: &ApiState, id: i64) -> ApiResult<AccountRow> {
    db(st, move |s| s.get_account(id)).await?.ok_or_else(|| ApiError::not_found("账户不存在"))
}

// ---------------------------------------------------------------- 基础

pub async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

pub async fn exchanges_list() -> Json<Value> {
    Json(exchanges::presets_json())
}

// ---------------------------------------------------------------- 保险库

async fn vault_json(st: &ApiState) -> ApiResult<Json<Value>> {
    let initialized = db(st, |s| s.vault_header()).await?.is_some();
    let (state, detail) = match st.signers.status() {
        SignerStatus::NotConfigured => ("not_configured", None),
        SignerStatus::Loaded => ("loaded", None),
        SignerStatus::Missing(e) => ("missing", Some(e)),
    };
    Ok(Json(json!({
        "initialized": initialized,
        "unlocked": current_key(st).is_some(),
        "lighter_signer": { "state": state, "detail": detail },
    })))
}

pub async fn vault_status(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    vault_json(&st).await
}

fn vault_err(e: VaultError) -> ApiError {
    match e {
        VaultError::PassphraseTooShort => ApiError::bad_request("passphrase_too_short", e.to_string()),
        VaultError::BadPassphraseOrCorrupt => ApiError::new(StatusCode::UNAUTHORIZED, "bad_passphrase", "口令错误"),
        other => ApiError::internal(other.to_string()),
    }
}

pub async fn vault_init(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<PassphraseReq>) -> ApiResult<Json<Value>> {
    if db(&st, |s| s.vault_header()).await?.is_some() {
        return Err(ApiError::conflict("vault_exists", "密钥库已经初始化"));
    }
    let pass = Zeroizing::new(req.passphrase.clone());
    let (header, key) = crate::kdf(&st, move || VaultHeader::create(&pass)).await?.map_err(vault_err)?;
    db(&st, move |s| s.init_vault(&header)).await?;
    *st.key.write() = Some(Arc::new(key));
    audit(&st, remote, "vault.init", "", "").await;
    vault_json(&st).await
}

pub async fn vault_unlock(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<PassphraseReq>) -> ApiResult<Json<Value>> {
    // 先占名额再校验（并发的请求也一个一个占）；按来源分桶，见 `Limiter`
    let who = remote.ip();
    st.limiter.lock().begin(who, std::time::Instant::now()).map_err(ApiError::too_many_attempts)?;
    let Some(header) = db(&st, |s| s.vault_header()).await? else {
        // 还没初始化：根本没有口令可试，不算一次尝试
        st.limiter.lock().refund(who);
        return Err(ApiError::conflict("vault_not_initialized", "密钥库还没有初始化"));
    };
    let pass = Zeroizing::new(req.passphrase.clone());
    let res = crate::kdf_attempt(&st, &st.limiter, who, move || header.unlock(&pass)).await?;
    match res {
        Ok(key) => {
            st.limiter.lock().succeeded(who);
            *st.key.write() = Some(Arc::new(key));
            audit(&st, remote, "vault.unlock", "", "").await;
            vault_json(&st).await
        }
        Err(e) => {
            if matches!(e, VaultError::BadPassphraseOrCorrupt) {
                audit(&st, remote, "vault.unlock_failed", "", "").await;
            } else {
                // 头部损坏之类：不是口令试错
                st.limiter.lock().refund(who);
            }
            Err(vault_err(e))
        }
    }
}

#[derive(Deserialize, Default)]
pub struct LockQuery {
    /// 有实盘 Bot 在运行时，必须显式要求先停掉它们（平仓、撤单）才能上锁
    #[serde(default)]
    stop_bots: bool,
}

pub async fn vault_lock(State(st): State<ApiState>, ConnectInfo(remote): Remote, Query(q): Query<LockQuery>) -> ApiResult<Json<Value>> {
    // 实盘网关一旦建好就不再依赖保险库，上锁**不会**让它们停下——所以有实盘 Bot 在跑时不能悄悄上锁：
    // 否则界面显示“已锁定”，实际上两个交易所的私钥还在进程里签名下单。
    if let Some(rt) = &st.runtime {
        let live = rt.running_live_bots();
        if !live.is_empty() {
            if !q.stop_bots {
                return Err(ApiError::conflict("live_bots_running", format!("有 {} 个实盘 Bot 在运行（#{}）。上锁不会让它们停下——私钥已经交给网关。先停止它们，或者用「停止实盘 Bot 并上锁」", live.len(), live.iter().map(|b| b.to_string()).collect::<Vec<_>>().join("、"))).with_details(json!({ "bots": live })));
            }
            for id in live {
                match rt.stop_bot(id, true).await {
                    Ok(out) if !out.flat => {
                        return Err(ApiError::conflict("live_stop_not_flat", format!("Bot #{id} 停止了，但没有确认已经平仓（还记着 {} 个 lot，敞口可能还在交易所上）。没有上锁：先去处理敞口", out.open_lots)));
                    }
                    Ok(_) | Err(BotError::NotRunning) => {}
                    // 别人（比如界面上刚点的“停止”）已经在停它了：等它停完再来，别在它还握着仓位时上锁
                    Err(BotError::Stopping) => {
                        return Err(ApiError::conflict("live_stop_in_progress", format!("实盘 Bot #{id} 正在停止（先平仓，最多 20 秒）。没有上锁：等它停完再试")));
                    }
                    // 以前这里把所有错误都吞了照样上锁，界面显示“已锁定”而 Bot 其实没停下来
                    Err(e) => {
                        return Err(ApiError::conflict("live_stop_failed", format!("实盘 Bot #{id} 没能停下：{e}。没有上锁")));
                    }
                }
            }
        }
    }
    // 丢掉我们持有的引用；主密钥在最后一个引用（含正在处理中的请求）释放时清零
    *st.key.write() = None;
    audit(&st, remote, "vault.lock", "", "").await;
    vault_json(&st).await
}

// ---------------------------------------------------------------- 账户

pub async fn accounts_list(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let rows = db(&st, |s| s.list_accounts()).await?;
    Ok(Json(json!({ "accounts": rows.iter().map(view).collect::<Vec<_>>() })))
}

pub async fn accounts_get(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<AccountView>> {
    Ok(Json(view(&load_row(&st, id).await?)))
}

fn opt_trim(s: Option<String>) -> Option<String> {
    s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty())
}

fn must_have_chain_id(network: &str, p: &LtParams) -> ApiResult<()> {
    exchanges::resolve_chain_id(network, p.chain_id).map(|_| ()).map_err(|m| ApiError::bad_request("invalid_params", m))
}

pub async fn accounts_create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<CreateReq>) -> ApiResult<(StatusCode, Json<AccountView>)> {
    let ex = parse_exchange(&req.exchange)?;
    let label = check_label(&req.label)?;
    let notes = check_notes(&req.notes)?;
    let rest_url = opt_trim(req.rest_url.clone());
    check_network(ex, &req.network, rest_url.as_deref())?;

    let (params_json, secrets) = match ex {
        Exchange::Hyperliquid => {
            if !req.secrets.api_keys.is_empty() {
                return Err(ApiError::bad_request("invalid_secrets", "Hyperliquid 只接受 agent_key"));
            }
            let mut p = parse_hl_params(&req.params)?;
            let mut secrets = Vec::new();
            if let Some(k) = &req.secrets.agent_key {
                let (sec, agent) = hl_agent_secret(k, &p.address)?;
                p.agent_address = Some(agent);
                secrets.push(sec);
            }
            (serde_json::to_string(&p).unwrap(), secrets)
        }
        Exchange::Lighter => {
            if req.secrets.agent_key.is_some() {
                return Err(ApiError::bad_request("invalid_secrets", "Lighter 只接受 api_keys"));
            }
            let p = parse_lt_params(&req.params)?;
            must_have_chain_id(&req.network, &p)?;
            (serde_json::to_string(&p).unwrap(), lt_secrets(&req.secrets.api_keys)?)
        }
    };
    // 只有要写入机密时才需要解锁（可以先建一个只读的"观察"账户）
    let key = if secrets.is_empty() { None } else { Some(require_key(&st)?) };

    let new = NewAccount { exchange: ex.as_str().into(), label: label.clone(), network: req.network.clone(), rest_url, enabled: req.enabled, notes, params_json };
    let n_keys = secrets.len();
    let id = db(&st, move |s| {
        let inputs: Vec<SecretInput<'_>> = secrets.iter().map(|x| SecretInput { slot: &x.slot, hint: &x.hint, plaintext: &x.plaintext }).collect();
        s.create_account(key.as_deref(), &new, &inputs, now())
    })
    .await?;
    audit(&st, remote, "account.create", &label, &format!("{} · {} 把密钥", ex.as_str(), n_keys)).await;
    let row = load_row(&st, id).await?;
    crate::catalog::ensure_account_source(&st, remote, &row).await;
    Ok((StatusCode::CREATED, Json(view(&row))))
}

pub async fn accounts_patch(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<PatchReq>) -> ApiResult<Json<AccountView>> {
    let existing = load_row(&st, id).await?;
    let ex = parse_exchange(&existing.exchange)?;
    let mut changed: Vec<&str> = Vec::new();

    let label = req.label.as_deref().map(check_label).transpose()?;
    let notes = req.notes.as_deref().map(check_notes).transpose()?;
    let network = req.network.clone().unwrap_or_else(|| existing.network.clone());
    let rest_url = match &req.rest_url {
        Some(v) => opt_trim(v.clone()),
        None => existing.rest_url.clone(),
    };
    check_network(ex, &network, rest_url.as_deref())?;

    for s in &req.remove_keys {
        let ok = valid_slot(s) && ((ex == Exchange::Hyperliquid) == (s == "agent"));
        if !ok {
            return Err(ApiError::bad_request("invalid_slot", "要删除的密钥槽位不属于这个交易所"));
        }
    }

    let mut secrets: Vec<OwnedSecret> = Vec::new();
    let params_json = match ex {
        Exchange::Hyperliquid => {
            if !req.secrets.api_keys.is_empty() {
                return Err(ApiError::bad_request("invalid_secrets", "Hyperliquid 只接受 agent_key"));
            }
            let old: HlParams = serde_json::from_str(&existing.params_json).map_err(|_| ApiError::internal("账户参数已损坏"))?;
            let mut p = match &req.params {
                Some(v) => HlParams { agent_address: old.agent_address.clone(), ..parse_hl_params(v)? },
                None => old.clone(),
            };
            if let Some(k) = &req.secrets.agent_key {
                let (sec, agent) = hl_agent_secret(k, &p.address)?;
                p.agent_address = Some(agent);
                secrets.push(sec);
            } else if p.agent_address.as_deref() == Some(p.address.as_str()) {
                // 只改了地址，新地址恰好等于已保存 agent 的地址
                return Err(ApiError::bad_request("main_wallet_key", "新的账户地址与已保存的 agent 地址相同。请同时更换 agent 私钥"));
            }
            if req.remove_keys.iter().any(|s| s == "agent") {
                if !secrets.is_empty() {
                    return Err(ApiError::bad_request("invalid_slot", "不能同时替换和删除同一把密钥"));
                }
                p.agent_address = None;
            }
            (p != old).then(|| serde_json::to_string(&p).unwrap())
        }
        Exchange::Lighter => {
            if req.secrets.agent_key.is_some() {
                return Err(ApiError::bad_request("invalid_secrets", "Lighter 只接受 api_keys"));
            }
            let old: LtParams = serde_json::from_str(&existing.params_json).map_err(|_| ApiError::internal("账户参数已损坏"))?;
            let p = match &req.params {
                Some(v) => parse_lt_params(v)?,
                None => old.clone(),
            };
            must_have_chain_id(&network, &p)?;
            secrets = lt_secrets(&req.secrets.api_keys)?;
            if secrets.iter().any(|s| req.remove_keys.contains(&s.slot)) {
                return Err(ApiError::bad_request("invalid_slot", "不能同时替换和删除同一把密钥"));
            }
            (p != old).then(|| serde_json::to_string(&p).unwrap())
        }
    };
    let key = if secrets.is_empty() { None } else { Some(require_key(&st)?) };

    if label.is_some() {
        changed.push("label");
    }
    if req.network.is_some() {
        changed.push("network");
    }
    if req.rest_url.is_some() {
        changed.push("rest_url");
    }
    if req.enabled.is_some() {
        changed.push("enabled");
    }
    if notes.is_some() {
        changed.push("notes");
    }
    if params_json.is_some() {
        changed.push("params");
    }
    if !secrets.is_empty() {
        changed.push("keys.replace");
    }
    if !req.remove_keys.is_empty() {
        changed.push("keys.remove");
    }

    let patch = AccountPatch {
        label: label.clone(),
        network: req.network.clone(),
        rest_url: req.rest_url.as_ref().map(|_| rest_url.clone()),
        enabled: req.enabled,
        notes,
        params_json,
    };
    let remove = req.remove_keys.clone();
    db(&st, move |s| {
        let inputs: Vec<SecretInput<'_>> = secrets.iter().map(|x| SecretInput { slot: &x.slot, hint: &x.hint, plaintext: &x.plaintext }).collect();
        s.update_account(id, &patch, key.as_deref(), &inputs, &remove, now())
    })
    .await?;
    audit(&st, remote, "account.update", label.as_deref().unwrap_or(&existing.label), &changed.join(",")).await;
    let row = load_row(&st, id).await?;
    crate::catalog::ensure_account_source(&st, remote, &row).await;
    Ok(Json(view(&row)))
}

pub async fn accounts_delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let row = load_row(&st, id).await?;
    if !db(&st, move |s| s.delete_account(id)).await? {
        return Err(ApiError::not_found("账户不存在"));
    }
    audit(&st, remote, "account.delete", &row.label, &format!("{} · {} 把密钥", row.exchange, row.keys.len())).await;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Serialize)]
pub struct VerifyResp {
    ok: bool,
    checks: Vec<verify::Check>,
    account: AccountView,
}

pub async fn accounts_verify(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<VerifyResp>> {
    let key = require_key(&st)?;
    let row = load_row(&st, id).await?;
    let secrets = db(&st, move |s| s.load_secrets(&key, id)).await?;
    let ctx = verify::Ctx { http: &st.http, signers: &*st.signers };
    let checks = verify::run(&ctx, &row, &secrets).await;
    drop(secrets); // 明文密钥在这里清零
    let ok = verify::passed(&checks);
    let json = serde_json::to_string(&checks).unwrap_or_else(|_| "[]".into());
    db(&st, move |s| s.set_last_check(id, now(), ok, &json)).await?;
    audit(&st, remote, "account.verify", &row.label, if ok { "通过" } else { "未通过" }).await;
    Ok(Json(VerifyResp { ok, checks, account: view(&load_row(&st, id).await?) }))
}

// ---------------------------------------------------------------- 实时概览（只读，不需要解锁）

#[derive(Serialize)]
struct PositionView {
    symbol: String,
    size: f64,
    entry_px: Option<f64>,
    liq_px: Option<f64>,
    position_value: Option<f64>,
    unrealized_pnl: Option<f64>,
    leverage: Option<f64>,
}

#[derive(Serialize)]
pub struct Overview {
    exchange: String,
    fetched_at: i64,
    /// Hyperliquid 的账户模式（标准账户 / 统一账户…）。统一账户的余额取自现货 USDC，页面据此提示；Lighter 为 None
    account_mode: Option<String>,
    equity_usd: Option<f64>,
    margin_used_usd: Option<f64>,
    /// Hyperliquid：可提余额；Lighter：可用余额
    available_usd: Option<f64>,
    positions: Vec<PositionView>,
    rate_limit: Option<Value>,
    /// 哪些部分没取到。取不到不让整个请求失败
    errors: Vec<String>,
}

pub async fn accounts_overview(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Overview>> {
    let row = load_row(&st, id).await?;
    let ex = parse_exchange(&row.exchange)?;
    let rest = exchanges::resolve_rest(ex, &row.network, row.rest_url.as_deref()).map_err(|m| ApiError::bad_request("invalid_rest_url", m))?;
    let mut o = Overview { exchange: row.exchange.clone(), fetched_at: now(), account_mode: None, equity_usd: None, margin_used_usd: None, available_usd: None, positions: vec![], rate_limit: None, errors: vec![] };
    match ex {
        Exchange::Hyperliquid => {
            let p: HlParams = serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("账户参数已损坏"))?;
            let info = HlInfo::new(st.http.clone(), &rest, &p.address);
            match verify::step(info.account(p.dex.as_deref().unwrap_or(""))).await {
                Ok(s) => {
                    o.account_mode = Some(s.mode.label());
                    if let AccountMode::Other(_) = &s.mode {
                        o.errors.push(format!("账户是{}，Moi 还没有适配，下面的权益可能偏低甚至为 0", s.mode.label()));
                    }
                    o.equity_usd = Some(s.equity_usd);
                    o.margin_used_usd = Some(s.margin_used_usd);
                    o.available_usd = s.withdrawable_usd;
                    o.positions = s
                        .positions
                        .into_iter()
                        .map(|x| PositionView { symbol: x.coin, size: x.size.to_f64(), entry_px: x.entry_px, liq_px: x.liq_px, position_value: x.position_value, unrealized_pnl: x.unrealized_pnl, leverage: x.leverage })
                        .collect();
                }
                Err(e) => o.errors.push(format!("账户状态：{e}")),
            }
            match verify::step(info.rate_limit()).await {
                Ok((used, cap)) => o.rate_limit = Some(json!({ "used": used, "cap": cap })),
                Err(e) => o.errors.push(format!("请求额度：{e}")),
            }
        }
        Exchange::Lighter => {
            let p: LtParams = serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("账户参数已损坏"))?;
            match verify::step(LighterRest::new(st.http.clone(), &rest).account(p.account_index)).await {
                Ok(s) => {
                    o.equity_usd = Some(s.margin.equity_usd);
                    o.margin_used_usd = Some(s.margin.margin_used_usd);
                    o.available_usd = Some(s.margin.available_usd);
                    o.positions = s
                        .positions
                        .into_iter()
                        .map(|x| PositionView {
                            symbol: x.symbol.unwrap_or_else(|| format!("market #{}", x.market_id)),
                            size: x.size.to_f64(),
                            entry_px: x.entry_px,
                            liq_px: x.liq_px,
                            position_value: x.position_value,
                            unrealized_pnl: x.unrealized_pnl,
                            leverage: None,
                        })
                        .collect();
                }
                Err(e) => o.errors.push(format!("账户状态：{e}")),
            }
        }
    }
    Ok(Json(o))
}

// ---------------------------------------------------------------- 审计

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<usize>,
}

pub async fn audit_list(State(st): State<ApiState>, Query(q): Query<AuditQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let rows = db(&st, move |s| s.list_audit(limit)).await?;
    Ok(Json(json!({ "audit": rows })))
}
