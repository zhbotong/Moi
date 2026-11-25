//! Bot 与全局风控接口。
//!
//! Bot = 一个策略模板 + 一批匹配对 + 运行方式。纸面（默认）：吃真实行情、成交由本地模拟交易所按保守模型撮合，
//! 不读任何密钥、不下任何真单。实盘（`mode = "live"`）要配置文件里 `allow_live = true` 才放行，否则一律 403 `live_disabled`；
//! 它的配置 / 预检 / 武装 / 启动在 `live.rs`。
//!
//! 约定：
//! - 配置（模板、匹配对、算法、纸面参数）只能在 Bot **停止**时改（409 `bot_running`），运行中的 Bot 配置不会被悄悄改掉；
//!   能热更新的只有模板的热更新参数（在「策略管理」里改，自动推给运行中的 Bot）和全局风控限额；
//! - 启动一律是**暂停**状态，要人工点“恢复交易”；被 kill 挡着时恢复会被拒；
//! - kill 没有任何确认步骤，随时一键生效，并且重启后保持；解除 kill 才能恢复；
//! - 全局风控限额是全局的（总名义额对同一类 Bot 合计生效），和策略模板的参数分开，同样带版本号、历史和乐观并发。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::{actor, audit, db, now, Remote};
use crate::{model, ApiState};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use moi_runtime::{default_session_kind, BotCmd, BotError, BotSnapshot, PaperCfg, Runtime};
use moi_catalog::pair_limits;
use moi_store::{BotPairInput, BotPairRow, BotPatch, BotRow, NewBot, PairView};
use moi_strategy::SessionKind;
use moi_trader::hotparams::{self, Change, ParamSet, Scope};
use moi_trader::{HedgeCfg, TradeParams};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

const MAX_PAIRS: usize = 50;

fn runtime(st: &ApiState) -> ApiResult<&Arc<Runtime>> {
    st.runtime.as_ref().ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "runtime_disabled", "策略运行时没有启用（配置里 [strategy] enabled = false）"))
}

/// 风控类接口用：运行时 + 确保全局风控的数据库行已经初始化（幂等；`moid` 启动时会做一次，这里是兜底，
/// 否则在没初始化的库上“应用限额 / kill”会得到“记录不存在”）
async fn risk_rt(st: &ApiState) -> ApiResult<&Arc<Runtime>> {
    let rt = runtime(st)?;
    if rt.risk_state().version == 0 {
        rt.init_risk().await.map_err(ApiError::internal)?;
    }
    Ok(rt)
}

pub(crate) fn bot_err(e: BotError) -> ApiError {
    match e {
        BotError::NotFound => ApiError::not_found("Bot 不存在"),
        BotError::AlreadyRunning => ApiError::conflict("bot_running", "Bot 已经在运行"),
        BotError::NotRunning => ApiError::conflict("bot_not_running", "Bot 没有在运行"),
        BotError::Stopping => ApiError::conflict("bot_stopping", "Bot 正在停止（先平仓再停，最多 20 秒）：等它停完"),
        BotError::PairClaimed(v) => ApiError::conflict("pair_claimed", format!("这些匹配对已经被别的运行中的 Bot 占用：{}。一个匹配对同一时间只能属于一个运行中的 Bot。", v.iter().map(|(_, n)| format!("「{n}」")).collect::<Vec<_>>().join("、")))
            .with_details(json!({ "conflicts": v.iter().map(|(p, n)| json!({ "pair_id": p, "bot": n })).collect::<Vec<_>>() })),
        BotError::AccountClaimed { account_id, bot_id } => ApiError::conflict("account_in_use", format!("交易所账户 #{account_id} 正被运行中的实盘 Bot #{bot_id} 使用；等它停止后即可启动这个 Bot"))
            .with_details(json!({ "account_id": account_id, "bot_id": bot_id })),
        BotError::LiveNotAllowed => ApiError::new(StatusCode::FORBIDDEN, "live_disabled", "实盘没有开放：配置文件 [strategy] 里的 allow_live 是 false（默认），只能改配置文件并重启 moid 来打开"),
        BotError::Invalid(m) => ApiError::unprocessable("invalid_bot", m),
        BotError::Internal(m) => ApiError::internal(m),
    }
}

// ---------------------------------------------------------------- 输出

#[derive(Serialize)]
pub struct BotPairOut {
    market_pair_id: i64,
    session_kind: String,
    enabled: bool,
    position: i64,
    symbol: String,
    hl_symbol: String,
    lt_symbol: String,
    hl_dex: String,
    pair_state: String,
}

#[derive(Serialize)]
pub struct BotSummary {
    paused: bool,
    kill: String,
    notional_usd: f64,
    lots: usize,
    realized_today_usd: f64,
    realized_total_usd: f64,
    unrealized_usd: f64,
    /// 运行中的参数是模板的哪个版本
    version: i64,
    pending_restart: Vec<String>,
    tick_lag_ms: i64,
    error: Option<String>,
    /// 体检：哪些匹配对现在能开仓、不能的原因，以及“可开仓却一直没动静”从什么时候起算。
    /// Bot 的 `state` 只说进程活着；界面靠这个区分“正常的不交易”（休市、预热）和“该看一眼”（被风控停用、行情坏了）
    health: moi_runtime::BotHealth,
    /// 跨所对冲的当前阶段（价差套利为 None）：列表页不用再拉快照就能显示“等待下一轮 / 持有中 / 选不出标的”
    hedge: Option<HedgeBrief>,
}

#[derive(Serialize)]
pub struct HedgeBrief {
    /// `idle` / `waiting` / `blocked` / `building` / `holding` / `unwinding`
    phase: &'static str,
    until_ms: Option<i64>,
    blocked_reason: Option<String>,
    round_no: Option<u64>,
    symbol: Option<String>,
    close_due_ms: Option<i64>,
    /// 这一轮里两腿离爆仓的最近距离（%）
    min_dist_pct: Option<f64>,
    warned: bool,
    rounds_done: u64,
}

#[derive(Serialize)]
pub struct BotOut {
    #[serde(flatten)]
    row: BotRow,
    paper: Value,
    sizing: Option<moi_trader::BotSizing>,
    /// 策略类型：`spread` 价差套利 / `hedge` 跨所对冲（跟着模板走）
    kind: String,
    /// 跨所对冲的配置（价差套利为 None）
    hedge: Option<Value>,
    strategy_name: String,
    strategy_version: i64,
    pairs: Vec<BotPairOut>,
    /// `stopped` / `running` / `error`
    state: &'static str,
    /// 正在停止（先平仓再停）：这时 `state` 仍是 `running`，界面显示“停止中”，不要再点停止 / 启动
    stopping: bool,
    summary: Option<BotSummary>,
    /// 实盘配置与状态（纸面 Bot、还没配置过实盘的 Bot 为 None）
    live: Option<LiveInfo>,
}

#[derive(Serialize)]
pub struct LiveInfo {
    config: moi_store::BotLiveRow,
    /// 运行中的实盘状态（流是否连着、启动对账结果、做过的钳制）
    status: Option<moi_runtime::LiveStatus>,
    /// 库里保存的未平 lot 个数（> 0 = 交易所上有对应的真实持仓，这时不能改匹配对、不能删、不能切回纸面）
    open_lots: usize,
}

fn summary_of(s: &BotSnapshot) -> BotSummary {
    let t = s.trading.as_ref();
    BotSummary {
        paused: s.paused,
        kill: s.kill.clone(),
        notional_usd: s.notional_usd,
        lots: t.map_or(0, |t| t.lots.len()),
        realized_today_usd: t.map_or(0.0, |t| t.realized_today_usd),
        realized_total_usd: t.map_or(0.0, |t| t.realized_total_usd),
        unrealized_usd: t.map_or(0.0, |t| t.unrealized_usd),
        version: s.version,
        pending_restart: s.pending_restart.clone(),
        tick_lag_ms: s.tick_lag_ms,
        error: s.error.clone(),
        health: s.health.clone(),
        hedge: t.and_then(|t| t.hedge.as_ref()).map(|h| HedgeBrief {
            phase: h.phase,
            until_ms: h.until_ms,
            blocked_reason: h.blocked_reason.clone(),
            round_no: h.round.as_ref().map(|r| r.no),
            symbol: h.round.as_ref().map(|r| r.symbol.clone()),
            close_due_ms: h.round.as_ref().and_then(|r| r.close_due_ms),
            min_dist_pct: h.round.as_ref().and_then(|r| r.dist_hl_pct.into_iter().chain(r.dist_lt_pct).reduce(f64::min)),
            warned: h.round.as_ref().is_some_and(|r| r.warned || r.reduce_steps > 0 || r.emergency),
            rounds_done: h.rounds_done,
        }),
    }
}

struct Loaded {
    bots: Vec<BotRow>,
    bot_pairs: Vec<BotPairRow>,
    pairs: Vec<PairView>,
    strategies: Vec<moi_store::StrategyRow>,
    lives: Vec<moi_store::BotLiveRow>,
    lot_counts: Vec<(i64, usize)>,
}

async fn load_all(st: &ApiState) -> ApiResult<Loaded> {
    db(st, |s| Ok(Loaded { bots: s.list_bots()?, bot_pairs: s.all_bot_pairs()?, pairs: s.list_pairs()?, strategies: s.list_strategies(true)?, lives: s.list_bot_lives()?, lot_counts: s.bot_lot_counts()? })).await
}

fn bot_out(st: &ApiState, l: &Loaded, row: BotRow) -> BotOut {
    let pairs = l
        .bot_pairs
        .iter()
        .filter(|p| p.bot_id == row.id)
        .filter_map(|bp| {
            let p = l.pairs.iter().find(|p| p.pair.id == bp.market_pair_id)?;
            Some(BotPairOut {
                market_pair_id: bp.market_pair_id,
                session_kind: bp.session_kind.clone(),
                enabled: bp.enabled,
                position: bp.position,
                symbol: p.pair.symbol.clone(),
                hl_symbol: p.hl.symbol.clone(),
                lt_symbol: p.lt.symbol.clone(),
                hl_dex: p.hl.dex.clone(),
                pair_state: p.pair.state.clone(),
            })
        })
        .collect();
    let snap = st.runtime.as_ref().and_then(|rt| rt.bot_snapshot(row.id));
    let state = match snap.as_ref().map(|s| s.state) {
        Some("running") => "running",
        Some("error") => "error",
        _ => "stopped",
    };
    let strat = l.strategies.iter().find(|s| s.id == row.strategy_id);
    BotOut {
        sizing: serde_json::from_str(&row.sizing_json).ok(),
        paper: serde_json::from_str(&row.paper_cfg_json).unwrap_or(Value::Null),
        kind: if row.hedge_cfg_json.trim().is_empty() { "spread".into() } else { "hedge".into() },
        hedge: (!row.hedge_cfg_json.trim().is_empty()).then(|| serde_json::from_str(&row.hedge_cfg_json).unwrap_or(Value::Null)),
        strategy_name: strat.map_or_else(|| "（已删除）".into(), |s| s.name.clone()),
        strategy_version: strat.map_or(0, |s| s.version),
        pairs,
        state,
        stopping: st.runtime.as_ref().is_some_and(|rt| rt.bot_stopping(row.id)),
        summary: snap.as_deref().filter(|s| s.state != "stopped").map(summary_of),
        live: l.lives.iter().find(|x| x.bot_id == row.id).map(|cfg| LiveInfo {
            config: cfg.clone(),
            status: snap.as_deref().and_then(|s| s.live.clone()),
            open_lots: l.lot_counts.iter().find(|(b, _)| *b == row.id).map_or(0, |(_, n)| *n),
        }),
        row,
    }
}

async fn load_one(st: &ApiState, id: i64) -> ApiResult<BotOut> {
    let l = load_all(st).await?;
    let row = l.bots.iter().find(|b| b.id == id).cloned().ok_or_else(|| ApiError::not_found("Bot 不存在"))?;
    Ok(bot_out(st, &l, row))
}

pub async fn list(State(st): State<ApiState>) -> ApiResult<Json<Vec<BotOut>>> {
    let l = load_all(&st).await?;
    let out = l.bots.iter().cloned().map(|b| bot_out(&st, &l, b)).collect();
    Ok(Json(out))
}

pub async fn get_one(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<BotOut>> {
    Ok(Json(load_one(&st, id).await?))
}

// ---------------------------------------------------------------- 创建 / 修改 / 删除

#[derive(Deserialize)]
pub struct PairReq {
    pair_id: i64,
    #[serde(default)]
    session_kind: Option<String>,
    #[serde(default = "yes")]
    enabled: bool,
}
fn yes() -> bool {
    true
}

#[derive(Deserialize)]
pub struct CreateReq {
    name: String,
    #[serde(default)]
    note: String,
    strategy_id: i64,
    #[serde(default = "paper")]
    mode: String,
    #[serde(default = "e1")]
    algo: String,
    #[serde(default = "hl")]
    first_leg: String,
    pairs: Vec<PairReq>,
    #[serde(default)]
    paper: Option<PaperCfg>,
    #[serde(default)]
    sizing: Option<moi_trader::BotSizing>,
    /// 跨所对冲的配置：模板是对冲类型时必填，价差模板不能给
    #[serde(default)]
    hedge: Option<HedgeCfg>,
}
fn paper() -> String {
    "paper".into()
}
fn e1() -> String {
    "e1".into()
}
fn hl() -> String {
    "hyperliquid".into()
}

fn check_algo(a: &str) -> ApiResult<()> {
    if a == "e1" {
        Ok(())
    } else {
        Err(ApiError::bad_request("invalid_algo", "仅支持 E1 吃单对冲"))
    }
}
fn check_first_leg(a: &str) -> ApiResult<()> {
    if matches!(a, "hyperliquid" | "lighter" | "auto") {
        Ok(())
    } else {
        Err(ApiError::bad_request("invalid_first_leg", "第一腿只能是 hyperliquid / lighter / auto"))
    }
}

/// 校验匹配对：必须存在、不重复、来自同一个 HL 数据源和同一个 Lighter 数据源；缺省的时段类型按数据源推。
fn check_pairs(reqs: &[PairReq], all: &[PairView]) -> ApiResult<Vec<BotPairInput>> {
    if reqs.is_empty() {
        return Err(ApiError::bad_request("no_pairs", "至少选一个匹配对"));
    }
    if reqs.len() > MAX_PAIRS {
        return Err(ApiError::bad_request("too_many_pairs", format!("一个 Bot 最多 {MAX_PAIRS} 个匹配对")));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(reqs.len());
    let mut sources: HashSet<(i64, i64)> = HashSet::new();
    for r in reqs {
        if !seen.insert(r.pair_id) {
            return Err(ApiError::bad_request("duplicate_pair", format!("匹配对 {} 重复了", r.pair_id)));
        }
        let p = all.iter().find(|p| p.pair.id == r.pair_id).ok_or_else(|| ApiError::unprocessable("unknown_pair", format!("匹配对 {} 不存在，请先在「市场目录」里确认匹配", r.pair_id)))?;
        let kind = match &r.session_kind {
            Some(k) => SessionKind::parse(k).ok_or_else(|| ApiError::bad_request("invalid_session_kind", "时段类型只能是 nyse 或 24x7"))?,
            None => default_session_kind(p),
        };
        sources.insert((p.hl.source_id, p.lt.source_id));
        out.push((r.pair_id, kind.as_str().to_string(), r.enabled));
    }
    if sources.len() > 1 {
        return Err(ApiError::unprocessable("mixed_sources", "一个 Bot 的所有匹配对必须来自同一个 Hyperliquid 数据源（同一网络、同一个 dex）和同一个 Lighter 数据源"));
    }
    Ok(out)
}

fn check_hedge_order_min(h: &HedgeCfg, pairs: &[BotPairInput], all: &[PairView]) -> ApiResult<()> {
    for (id, _, enabled) in pairs {
        if !enabled { continue; }
        let Some(v) = all.iter().find(|v| v.pair.id == *id) else { continue };
        let min = pair_limits(&v.hl, &v.lt, v.hl.mark_px.or(v.lt.mark_px)).min_notional_usd;
        if h.max_leg_usd < min {
            return Err(ApiError::unprocessable("hedge_below_order_min", format!("{} 的每腿最大名义额 ${:.0} 低于两所最小下单额 ${min:.0}", v.pair.symbol, h.max_leg_usd)));
        }
    }
    Ok(())
}

/// 模式：`live` 要过配置闸门
fn check_mode(st: &ApiState, mode: &str) -> ApiResult<()> {
    match mode {
        "paper" => Ok(()),
        "live" => {
            let allowed = st.runtime.as_ref().is_some_and(|rt| rt.live_cfg().allow);
            if !allowed {
                return Err(bot_err(BotError::LiveNotAllowed));
            }
            Ok(())
        }
        _ => Err(ApiError::bad_request("invalid_mode", "mode 只能是 paper 或 live")),
    }
}

/// 这个 Bot 在库里有没有未平的实盘 lot（= 交易所上有对应的真实持仓）。有就不能改匹配对 / 删除 / 切回纸面：
/// lot 里存的是匹配对在 Bot 里的下标，匹配对一改就张冠李戴；删掉 Bot 则会让交易所上的仓位彻底没人记得。
async fn require_no_open_lots(st: &ApiState, id: i64, what: &str) -> ApiResult<()> {
    let n = db(st, move |s| Ok(s.bot_lot_counts()?.into_iter().find(|(b, _)| *b == id).map_or(0, |(_, n)| n))).await?;
    if n > 0 {
        return Err(ApiError::conflict(
            "bot_has_open_lots",
            format!("这个实盘 Bot 在库里还有 {n} 个未平的 lot（交易所上有对应的真实持仓），不能{what}。先启动它、让它把仓位平掉；或者你已经在交易所手工处理掉了，就在 Bot 详情里「清除已保存的 lot」"),
        )
        .with_details(json!({ "open_lots": n })));
    }
    Ok(())
}

/// 对冲配置：模板类型和配置要对得上。返回落库的 JSON（空串 = 价差套利）
fn check_hedge(kind: &str, _mode: &str, hedge: Option<&HedgeCfg>) -> ApiResult<String> {
    match (kind, hedge) {
        ("hedge", Some(h)) => {
            h.validate().map_err(|m| ApiError::unprocessable("invalid_hedge", m))?;
            let mut h = h.clone();
            if h.seed == 0 {
                // 每个 Bot 一个自己的随机序列：持有 / 等待时间、选标的都按它走，同一个种子重跑结果一样
                h.seed = (now() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            }
            serde_json::to_string(&h).map_err(|_| ApiError::internal("序列化对冲配置失败"))
        }
        ("hedge", None) => Err(ApiError::unprocessable("hedge_cfg_required", "这是跨所对冲模板：要填对冲配置（持有 / 等待时间、杠杆、爆仓阈值、每腿名义额）")),
        (_, Some(_)) => Err(ApiError::unprocessable("hedge_cfg_unexpected", "这是价差套利模板，不接受对冲配置")),
        _ => Ok(String::new()),
    }
}

/// 跨所对冲一律按全天候处理：匹配对的时段类型统一记成 24x7
fn force_continuous(pairs: &mut [BotPairInput]) {
    for p in pairs.iter_mut() {
        p.1 = SessionKind::Continuous.as_str().to_string();
    }
}

fn check_paper(p: &PaperCfg) -> ApiResult<String> {
    p.validate().map_err(|m| ApiError::unprocessable("invalid_paper", m))?;
    serde_json::to_string(p).map_err(|_| ApiError::internal("序列化纸面参数失败"))
}

pub async fn create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(mut req): ApiJson<CreateReq>) -> ApiResult<Json<BotOut>> {
    if let Some(h) = &req.hedge { h.validate().map_err(|e| ApiError::unprocessable("invalid_hedge", e))?; }
    let sizing = req.sizing.clone().unwrap_or_else(|| req.hedge.as_ref().map_or_else(Default::default, |h| moi_trader::BotSizing {
        leverage: h.leverage.floor() as u32, max_order_usd: 500.0_f64.min(h.max_leg_usd), max_position_usd: h.max_leg_usd,
    }));
    sizing.validate().map_err(|e| ApiError::unprocessable("invalid_sizing", e))?;
    let name = model::check_label(&req.name)?;
    let note = model::check_notes(&req.note)?;
    check_mode(&st, &req.mode)?;
    check_algo(&req.algo)?;
    check_first_leg(&req.first_leg)?;
    let paper_json = check_paper(&req.paper.clone().unwrap_or_default())?;
    let sid = req.strategy_id;
    let strategy = db(&st, move |s| s.get_strategy(sid)).await?.ok_or_else(|| ApiError::unprocessable("unknown_strategy", "策略模板不存在"))?;
    if strategy.archived {
        return Err(ApiError::unprocessable("strategy_archived", format!("策略模板「{}」已归档，先取消归档", strategy.name)));
    }
    check_hedge(&strategy.kind, &req.mode, req.hedge.as_ref())?;
    if let Some(h) = &mut req.hedge { h.leverage = sizing.leverage as f64; h.max_leg_usd = sizing.max_position_usd; }
    let hedge_json = check_hedge(&strategy.kind, &req.mode, req.hedge.as_ref())?;
    let all = db(&st, |s| s.list_pairs()).await?;
    let mut pairs = check_pairs(&req.pairs, &all)?;
    if !hedge_json.is_empty() {
        force_continuous(&mut pairs);
        if let Some(h) = &req.hedge { check_hedge_order_min(h, &pairs, &all)?; }
    }
    let sizing_json = serde_json::to_string(&sizing).map_err(|_| ApiError::internal("仓位配置序列化失败"))?;
    let nb = NewBot { name: name.clone(), note, strategy_id: sid, mode: req.mode, algo: req.algo, first_leg: req.first_leg, paper_cfg_json: paper_json, hedge_cfg_json: hedge_json, sizing_json };
    let row = db(&st, move |s| s.create_bot(&nb, &pairs, now())).await?;
    audit(&st, remote, "bot.create", &name, &format!("id={} {}", row.id, if row.mode == "live" { "实盘" } else { "纸面" })).await;
    Ok(Json(load_one(&st, row.id).await?))
}

#[derive(Deserialize)]
pub struct PatchReq {
    name: Option<String>,
    /// 切换纸面 / 实盘（Bot 必须停止）
    mode: Option<String>,
    note: Option<String>,
    strategy_id: Option<i64>,
    algo: Option<String>,
    first_leg: Option<String>,
    paper: Option<PaperCfg>,
    sizing: Option<moi_trader::BotSizing>,
    pairs: Option<Vec<PairReq>>,
    /// 跨所对冲的配置（只有对冲 Bot 能改）
    hedge: Option<HedgeCfg>,
}

pub async fn patch(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(mut req): ApiJson<PatchReq>) -> ApiResult<Json<BotOut>> {
    let before = load_one(&st, id).await?;
    if st.runtime.as_ref().is_some_and(|rt| rt.bot_running(id)) {
        return Err(ApiError::conflict("bot_running", "Bot 正在运行，先停止再改配置"));
    }
    // 兼容旧客户端：对冲配置里的仓位字段写入新的 Bot 配置，保持一个生效来源。
    if req.sizing.is_none() && before.kind == "hedge" {
        if let Some(h) = &req.hedge {
            h.validate().map_err(|e| ApiError::unprocessable("invalid_hedge", e))?;
            req.sizing = Some(moi_trader::BotSizing {
                leverage: h.leverage.floor() as u32,
                max_order_usd: before.sizing.as_ref().map_or(500.0, |s| s.max_order_usd).min(h.max_leg_usd),
                max_position_usd: h.max_leg_usd,
            });
        }
    }
    let mut changed = Vec::new();
    let mut patch = BotPatch::default();
    if let Some(sizing) = &req.sizing {
        sizing.validate().map_err(|e| ApiError::unprocessable("invalid_sizing", e))?;
        if before.sizing.as_ref() != Some(sizing) { require_no_open_lots(&st, id, "改仓位配置").await?; }
        patch.sizing_json = Some(serde_json::to_string(sizing).map_err(|_| ApiError::internal("仓位配置序列化失败"))?);
        changed.push("sizing");
    }
    if let Some(n) = &req.name {
        patch.name = Some(model::check_label(n)?);
        changed.push("name");
    }
    if let Some(n) = &req.note {
        patch.note = Some(model::check_notes(n)?);
    }
    let is_hedge = before.kind == "hedge";
    if is_hedge {
        if req.sizing.is_some() && req.hedge.is_none() { req.hedge = before.hedge.as_ref().and_then(|h| serde_json::from_value(h.clone()).ok()); }
        if let Some(h) = &mut req.hedge {
            h.validate().map_err(|e| ApiError::unprocessable("invalid_hedge", e))?;
            if let Some(s) = req.sizing.as_ref().or(before.sizing.as_ref()) { h.leverage = s.leverage as f64; h.max_leg_usd = s.max_position_usd; }
        }
    }
    if let Some(sid) = req.strategy_id {
        let strategy = db(&st, move |s| s.get_strategy(sid)).await?.ok_or_else(|| ApiError::unprocessable("unknown_strategy", "策略模板不存在"))?;
        if strategy.archived {
            return Err(ApiError::unprocessable("strategy_archived", format!("策略模板「{}」已归档", strategy.name)));
        }
        if (strategy.kind == "hedge") != is_hedge {
            return Err(ApiError::unprocessable("strategy_kind_mismatch", "不能在价差套利和跨所对冲之间切换模板类型：新建一个 Bot"));
        }
        patch.strategy_id = Some(sid);
        changed.push("strategy");
    }
    if let Some(h) = &req.hedge {
        if !is_hedge {
            return Err(ApiError::unprocessable("hedge_cfg_unexpected", "这是价差套利 Bot，没有对冲配置"));
        }
        let mut h = h.clone();
        if h.seed == 0 {
            // 没给种子就沿用原来的（改了配置也保持同一个随机序列）
            h.seed = before.hedge.as_ref().and_then(|v| v.get("seed")).and_then(|v| v.as_u64()).unwrap_or(0);
        }
        patch.hedge_cfg_json = Some(check_hedge("hedge", &before.row.mode, Some(&h))?);
        changed.push("hedge");
    }
    if let Some(a) = &req.algo {
        check_algo(a)?;
        patch.algo = Some(a.clone());
        changed.push("algo");
    }
    let new_mode = req.mode.clone().filter(|m| *m != before.row.mode);
    if req.pairs.is_some() {
        require_no_open_lots(&st, id, "改匹配对").await?;
    }
    if new_mode.as_deref() == Some("paper") {
        require_no_open_lots(&st, id, "切回纸面").await?;
    }
    if let Some(m) = &new_mode {
        check_mode(&st, m)?;
        changed.push("mode");
    }
    if let Some(a) = &req.first_leg {
        check_first_leg(a)?;
        patch.first_leg = Some(a.clone());
    }
    if let Some(p) = &req.paper {
        patch.paper_cfg_json = Some(check_paper(p)?);
        changed.push("paper");
    }
    let pairs = match &req.pairs {
        Some(reqs) => {
            let all = db(&st, |s| s.list_pairs()).await?;
            changed.push("pairs");
            let mut p = check_pairs(reqs, &all)?;
            if is_hedge {
                force_continuous(&mut p);
            }
            Some(p)
        }
        None => None,
    };
    if is_hedge && (req.hedge.is_some() || pairs.is_some()) {
        let h = req.hedge.clone().or_else(|| before.hedge.as_ref().and_then(|v| serde_json::from_value(v.clone()).ok()))
            .ok_or_else(|| ApiError::unprocessable("hedge_cfg_required", "缺少对冲配置"))?;
        let current: Vec<BotPairInput> = before.pairs.iter().map(|p| (p.market_pair_id, p.session_kind.clone(), p.enabled)).collect();
        let all = db(&st, |s| s.list_pairs()).await?;
        check_hedge_order_min(&h, pairs.as_deref().unwrap_or(&current), &all)?;
    }
    let mode_for_db = new_mode.clone();
    db(&st, move |s| {
        s.update_bot(id, &patch, now())?;
        if let Some(p) = &pairs {
            s.set_bot_pairs(id, p)?;
        }
        if let Some(m) = &mode_for_db {
            s.set_bot_mode(id, m, now())?;
        }
        Ok(())
    })
    .await?;
    audit(&st, remote, "bot.update", &before.row.name, &(changed.join(",") + &new_mode.map_or(String::new(), |m| format!(" → {m}")))).await;
    Ok(Json(load_one(&st, id).await?))
}

pub async fn delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let before = load_one(&st, id).await?;
    if st.runtime.as_ref().is_some_and(|rt| rt.bot_running(id)) {
        return Err(ApiError::conflict("bot_running", "Bot 正在运行，先停止再删除"));
    }
    require_no_open_lots(&st, id, "删除").await?;
    if !db(&st, move |s| s.delete_bot(id)).await? {
        return Err(ApiError::not_found("Bot 不存在"));
    }
    audit(&st, remote, "bot.delete", &before.row.name, &format!("id={id}")).await;
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------- 运行控制

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct StartReq {
    /// 实盘 Bot 必须带：先预检并武装才拿得到
    live_token: Option<String>,
}

pub async fn start(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<StartReq>) -> ApiResult<Json<BotOut>> {
    let rt = runtime(&st)?;
    let b = load_one(&st, id).await?;
    if b.row.mode == "live" {
        crate::live::start_live(&st, remote, &b.row, req.live_token).await?;
        return Ok(Json(load_one(&st, id).await?));
    }
    rt.start_bot(id).await.map_err(bot_err)?;
    audit(&st, remote, "bot.start", &b.row.name, "纸面，暂停状态").await;
    Ok(Json(load_one(&st, id).await?))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct StopReq {
    /// `flatten`（默认）：先平掉未平 lot 再停；`hold`：立刻停
    how: Option<String>,
}

pub async fn stop(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<StopReq>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    let name = load_one(&st, id).await?.row.name;
    let flatten = match req.how.as_deref() {
        None | Some("flatten") => true,
        Some("hold") => false,
        Some(_) => return Err(ApiError::bad_request("invalid_how", "how 只能是 flatten 或 hold")),
    };
    let out = rt.stop_bot(id, flatten).await.map_err(bot_err)?;
    audit(&st, remote, "bot.stop", &name, if flatten { "flatten" } else { "hold" }).await;
    Ok(Json(json!({ "bot": load_one(&st, id).await?, "outcome": out })))
}

pub async fn resume(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    let name = load_one(&st, id).await?.row.name;
    rt.resume_bot(id).await.map_err(|e| match e {
        BotError::Invalid(m) => ApiError::conflict("resume_blocked", m),
        other => bot_err(other),
    })?;
    audit(&st, remote, "bot.resume", &name, "").await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn pause(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    let name = load_one(&st, id).await?.row.name;
    rt.bot_cmd(id, BotCmd::Pause).map_err(bot_err)?;
    audit(&st, remote, "bot.pause", &name, "").await;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct UnfreezeReq {
    pair_id: i64,
}

/// 解除一个对的冻结（对冲守护在持仓与 lot 长时间不一致时会冻结它；解冻前请先核对两边的真实持仓）
pub async fn unfreeze(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>, ApiJson(req): ApiJson<UnfreezeReq>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    let name = load_one(&st, id).await?.row.name;
    rt.bot_cmd(id, BotCmd::Unfreeze(req.pair_id)).map_err(bot_err)?;
    audit(&st, remote, "bot.unfreeze", &name, &format!("pair={}", req.pair_id)).await;
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------- 快照 / 事件 / 盈亏

/// 运行中的完整快照（信号、持仓 lot、统计）；没有运行就是 `{state: "stopped"}`
pub async fn snapshot(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    load_one(&st, id).await?;
    let rt = runtime(&st)?;
    match rt.bot_snapshot(id) {
        Some(s) => Ok(Json(serde_json::to_value(&*s).map_err(|_| ApiError::internal("序列化快照失败"))?)),
        None => Ok(Json(json!({ "bot_id": id, "state": "stopped", "pairs": [] }))),
    }
}

#[derive(Deserialize)]
pub struct EventsQuery {
    after_id: Option<i64>,
    kind: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
pub struct EventOut {
    id: i64,
    ts: i64,
    kind: String,
    level: String,
    data: Value,
}

/// 事件流：不给 `after_id` = 最新的 `limit` 条（新的在前）；给了 = 比它更新的（旧的在前），前端用最大 id 当游标追加
pub async fn events(State(st): State<ApiState>, Path(id): Path<i64>, Query(q): Query<EventsQuery>) -> ApiResult<Json<Vec<EventOut>>> {
    load_one(&st, id).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let rows = db(&st, move |s| s.bot_events(id, q.after_id, q.kind.as_deref(), limit)).await?;
    Ok(Json(rows.into_iter().map(|r| EventOut { id: r.id, ts: r.ts, kind: r.kind, level: r.level, data: serde_json::from_str(&r.json).unwrap_or(Value::Null) }).collect()))
}

#[derive(Deserialize)]
pub struct AlertsQuery {
    limit: Option<usize>,
}

#[derive(Serialize)]
pub struct AlertOut {
    id: i64,
    ts: i64,
    bot_id: i64,
    bot_name: String,
    /// 实盘 Bot（真钱）的告警
    live: bool,
    kind: String,
    level: String,
    data: Value,
    /// 事件里带品种下标（`pair`）时，对应的品种名；匹配对后来被改过就可能对不上，所以只是参考
    symbol: Option<String>,
}

/// 所有 Bot 最近的告警级事件（P0 / P1 告警、冻结），新的在前。界面右上角的通知读它：
/// 这些事件以前只写进各自 Bot 的事件列表，不点进那个 Bot 的详情就看不到。
pub async fn alerts(State(st): State<ApiState>, Query(q): Query<AlertsQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(30).clamp(1, 200);
    let (rows, bot_pairs, pairs) = db(&st, move |s| Ok((s.recent_alert_events(limit)?, s.all_bot_pairs()?, s.list_pairs()?))).await?;
    let symbol_of = |bot_id: i64, local: u64| -> Option<String> {
        // 引擎里的品种下标 = 这个 Bot 的匹配对按 position 排好之后的序号（`all_bot_pairs` 已经按它排序）
        let bp = bot_pairs.iter().filter(|p| p.bot_id == bot_id).nth(usize::try_from(local).ok()?)?;
        pairs.iter().find(|p| p.pair.id == bp.market_pair_id).map(|p| p.pair.symbol.clone())
    };
    let alerts: Vec<AlertOut> = rows
        .into_iter()
        .map(|r| {
            let data: Value = serde_json::from_str(&r.event.json).unwrap_or(Value::Null);
            let symbol = data.get(&r.event.kind).and_then(|v| v.get("pair")).and_then(Value::as_u64).and_then(|i| symbol_of(r.event.bot_id, i));
            AlertOut { id: r.event.id, ts: r.event.ts, bot_id: r.event.bot_id, bot_name: r.bot_name, live: r.live, kind: r.event.kind, level: r.event.level, data, symbol }
        })
        .collect();
    Ok(Json(json!({ "alerts": alerts })))
}

#[derive(Deserialize)]
pub struct PnlQuery {
    from: Option<i64>,
}

/// 盈亏曲线：每个已平 lot 一个点（累计美元），由 `LotClosed` 事件算出。事件保留 14 天，所以曲线最长 14 天。
pub async fn pnl(State(st): State<ApiState>, Path(id): Path<i64>, Query(q): Query<PnlQuery>) -> ApiResult<Json<Value>> {
    load_one(&st, id).await?;
    let from = q.from.unwrap_or(0);
    let rows = db(&st, move |s| s.bot_events_of_kind(id, "LotClosed", from, 5000)).await?;
    let mut cum = 0.0;
    let mut wins = 0usize;
    let points: Vec<Value> = rows
        .iter()
        .filter_map(|r| {
            let v: Value = serde_json::from_str(&r.json).ok()?;
            let c = &v["LotClosed"]["closed"];
            let net = c["net_usd"].as_f64()?;
            cum += net;
            if net > 0.0 {
                wins += 1;
            }
            Some(json!({ "ts": r.ts, "net_usd": net, "cum_usd": cum, "net_bp": c["net_bp"], "reason": c["reason"], "pair": c["pair"], "dir": c["dir"] }))
        })
        .collect();
    let n = points.len();
    Ok(Json(json!({ "points": points, "trades": n, "wins": wins, "total_usd": cum })))
}

// ---------------------------------------------------------------- 全局风控

#[derive(Serialize)]
struct RiskBot {
    id: i64,
    name: String,
    /// 实盘（真钱）还是纸面：总名义额上限对同一类 Bot 合计生效，两类分开算
    live: bool,
    state: &'static str,
    notional_usd: f64,
    paused: bool,
    kill: String,
}

fn risk_params(limits: &moi_risk::RiskLimits) -> ParamSet {
    ParamSet { strategy: moi_strategy::Params::default(), trade: TradeParams { risk: limits.clone(), ..Default::default() }, hedge: Default::default() }
}

async fn risk_json(st: &ApiState) -> ApiResult<Value> {
    let rt = risk_rt(st).await?;
    let rs = rt.risk_state();
    let (bots, states, pairs) = db(st, |s| Ok((s.list_bots()?, s.list_pair_states()?, s.list_pairs()?))).await?;
    let mut exposure = Vec::new();
    for b in bots {
        if let Some(snap) = rt.bot_snapshot(b.id).filter(|s| s.state != "stopped") {
            exposure.push(RiskBot { id: b.id, name: b.name, live: b.mode == "live", state: snap.state, notional_usd: snap.notional_usd, paused: snap.paused, kill: snap.kill.clone() });
        }
    }
    // `+ 0.0`：空集合的 f64 求和在 Rust 里是 -0.0，序列化出去界面会显示成“$-0”
    let total: f64 = exposure.iter().map(|b| b.notional_usd).sum::<f64>() + 0.0;
    let (live_total, paper_total): (f64, f64) = (exposure.iter().filter(|b| b.live).map(|b| b.notional_usd).sum::<f64>() + 0.0, exposure.iter().filter(|b| !b.live).map(|b| b.notional_usd).sum::<f64>() + 0.0);
    // 实盘的上限还要被配置文件里的 live_max_total_notional_usd 压低
    let live_cap = {
        let c = rt.live_cfg().max_total_notional_usd;
        if c > 0.0 { rs.limits.max_total_notional_usd.min(c) } else { rs.limits.max_total_notional_usd }
    };
    let fields: Vec<_> = hotparams::schema().into_iter().filter(|f| f.meta.group == "risk").collect();
    let disabled: Vec<Value> = states
        .iter()
        .map(|d| {
            let p = pairs.iter().find(|p| p.pair.id == d.market_pair_id);
            json!({ "market_pair_id": d.market_pair_id, "symbol": p.map(|p| p.pair.symbol.clone()), "reason": d.reason, "updated_at": d.updated_at })
        })
        .collect();
    Ok(json!({
        "limits": serde_json::to_value(&rs.limits).unwrap_or(Value::Null),
        "version": rs.version,
        "kill_level": rs.kill_level,
        "fields": fields,
        "exposure": { "bots": exposure, "total_notional_usd": total, "live_notional_usd": live_total, "paper_notional_usd": paper_total, "max_total_notional_usd": rs.limits.max_total_notional_usd, "max_live_total_notional_usd": live_cap },
        "disabled_pairs": disabled,
    }))
}

pub async fn risk_get(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    Ok(Json(risk_json(&st).await?))
}

#[derive(Deserialize)]
pub struct PreviewReq {
    patch: Value,
}

fn invalid_params(errors: Vec<String>) -> ApiError {
    let first = errors.first().cloned().unwrap_or_default();
    ApiError::unprocessable("invalid_params", first).with_details(json!({ "errors": errors }))
}

pub async fn risk_preview(State(st): State<ApiState>, ApiJson(req): ApiJson<PreviewReq>) -> ApiResult<Json<Value>> {
    let rs = risk_rt(&st).await?.risk_state();
    let p = hotparams::preview(&risk_params(&rs.limits), &req.patch, Scope::Risk).map_err(invalid_params)?;
    // 全局风控限额全部是热更新，没有“需重启”项；带上空数组让前端和策略模板的预览同一个形状
    Ok(Json(json!({ "version": rs.version, "changes": p.changes, "needs_restart": [] })))
}

#[derive(Deserialize)]
pub struct RiskApplyReq {
    patch: Value,
    expect_version: i64,
    #[serde(default)]
    note: String,
    /// 有运行中的实盘 Bot 时必须为 true：限额立刻对它们生效
    #[serde(default)]
    confirm_live: bool,
}

async fn apply_risk(st: &ApiState, remote: SocketAddr, patch: Value, expect_version: i64, note: String, confirm_live: bool) -> ApiResult<Json<Value>> {
    let rt = risk_rt(st).await?;
    let note = model::check_notes(&note)?;
    let rs = rt.risk_state();
    if rs.version != expect_version {
        return Err(moi_store::StoreError::VersionConflict { current: rs.version }.into());
    }
    let p = hotparams::preview(&risk_params(&rs.limits), &patch, Scope::Risk).map_err(invalid_params)?;
    if p.changes.is_empty() {
        return Err(ApiError::unprocessable("no_changes", "没有任何变更"));
    }
    crate::live::require_live_confirm(st, None, confirm_live).await?;
    let limits = p.merged.trade.risk.clone();
    let limits_json = serde_json::to_string(&limits).map_err(|_| ApiError::internal("序列化限额失败"))?;
    let changes_json = serde_json::to_string(&p.changes).map_err(|_| ApiError::internal("序列化变更失败"))?;
    let who = actor(remote);
    let saved = db(st, move |s| s.apply_risk_limits(expect_version, &limits_json, &changes_json, &who, &note, now())).await?;
    // 限额立刻推给所有运行中的 Bot（全部是热更新）
    rt.on_risk_applied(limits, saved.version);
    audit(st, remote, "risk.limits", "全局风控", &format!("v{} {}项变更", saved.version, p.changes.len())).await;
    Ok(Json(json!({ "risk": risk_json(st).await?, "changes": p.changes })))
}

pub async fn risk_apply(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<RiskApplyReq>) -> ApiResult<Json<Value>> {
    apply_risk(&st, remote, req.patch, req.expect_version, req.note, req.confirm_live).await
}

#[derive(Deserialize)]
pub struct RiskRollbackReq {
    expect_version: i64,
    #[serde(default)]
    confirm_live: bool,
}

pub async fn risk_rollback(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<RiskRollbackReq>) -> ApiResult<Json<Value>> {
    let rs = risk_rt(&st).await?.risk_state();
    if rs.version != req.expect_version {
        return Err(moi_store::StoreError::VersionConflict { current: rs.version }.into());
    }
    let version = rs.version;
    let last = db(&st, move |s| s.risk_history_at(version)).await?.ok_or_else(|| ApiError::unprocessable("no_rollback", "没有可回滚的变更"))?;
    let changes: Vec<Change> = serde_json::from_str(&last.changes_json).unwrap_or_default();
    if changes.is_empty() {
        return Err(ApiError::unprocessable("no_rollback", "这个版本是初始默认限额，没有可回滚的变更"));
    }
    apply_risk(&st, remote, hotparams::rollback_patch(&changes), req.expect_version, format!("回滚 v{version}"), req.confirm_live).await
}

#[derive(Serialize)]
pub struct RiskHistoryOut {
    version: i64,
    ts: i64,
    actor: String,
    note: String,
    changes: Vec<Change>,
}

pub async fn risk_history(State(st): State<ApiState>) -> ApiResult<Json<Vec<RiskHistoryOut>>> {
    let rows = db(&st, |s| s.risk_history(100)).await?;
    Ok(Json(rows.into_iter().map(|r| RiskHistoryOut { version: r.version, ts: r.ts, actor: r.actor, note: r.note, changes: serde_json::from_str(&r.changes_json).unwrap_or_default() }).collect()))
}

#[derive(Deserialize)]
pub struct KillReq {
    /// 1 = 禁止开新仓；2 = 只减仓；3 = 平掉全部 lot；4 = 全撤并停机
    level: u8,
}

/// kill：**没有确认步骤**，随时一键生效（落库、重启后保持、扇出到所有运行中的 Bot）
pub async fn kill(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<KillReq>) -> ApiResult<Json<Value>> {
    if !(1..=4).contains(&req.level) {
        return Err(ApiError::bad_request("invalid_level", "kill 等级是 1–4"));
    }
    risk_rt(&st).await?.set_kill(req.level).await.map_err(ApiError::internal)?;
    audit(&st, remote, "risk.kill", "全局风控", &format!("L{}", req.level)).await;
    Ok(Json(risk_json(&st).await?))
}

pub async fn clear_kill(State(st): State<ApiState>, ConnectInfo(remote): Remote) -> ApiResult<Json<Value>> {
    risk_rt(&st).await?.clear_kill().await.map_err(ApiError::internal)?;
    audit(&st, remote, "risk.clear_kill", "全局风控", "").await;
    Ok(Json(risk_json(&st).await?))
}

pub async fn pause_all(State(st): State<ApiState>, ConnectInfo(remote): Remote) -> ApiResult<Json<Value>> {
    let n = runtime(&st)?.pause_all();
    audit(&st, remote, "risk.pause_all", "全局风控", &format!("{n} 个 Bot")).await;
    Ok(Json(json!({ "paused": n })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct DisableReq {
    reason: String,
}

async fn set_pair_disabled(st: &ApiState, remote: SocketAddr, pair_id: i64, disabled: bool, reason: String) -> ApiResult<Json<Value>> {
    let rt = runtime(st)?;
    let reason = model::check_notes(&reason)?;
    let p = db(st, move |s| s.get_pair(pair_id)).await?.ok_or_else(|| ApiError::not_found("匹配对不存在"))?;
    rt.set_pair_disabled(pair_id, disabled, reason).await.map_err(ApiError::internal)?;
    audit(st, remote, if disabled { "risk.pair_disable" } else { "risk.pair_enable" }, &p.pair.symbol, "").await;
    Ok(Json(risk_json(st).await?))
}

pub async fn pair_disable(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(pair_id): Path<i64>, ApiJson(req): ApiJson<DisableReq>) -> ApiResult<Json<Value>> {
    set_pair_disabled(&st, remote, pair_id, true, req.reason).await
}

pub async fn pair_enable(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(pair_id): Path<i64>) -> ApiResult<Json<Value>> {
    set_pair_disabled(&st, remote, pair_id, false, String::new()).await
}
