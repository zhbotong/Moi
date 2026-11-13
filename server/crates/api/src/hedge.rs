//! 跨所对冲接口：一个 Bot 的历史轮次，以及新建表单用的“每个标的按这套配置能开多大”预览。
//!
//! 纸面预览按模拟账户权益算；实盘预览读取所选账户当前权益。两种模式都尽量取实时盘口估算整轮成本，
//! 下单前仍会按新的余额、盘口和全局风控重算。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::db;
use crate::ApiState;
use crate::exchanges::{self, Exchange};
use crate::model::{HlParams, LtParams};
use axum::extract::{Path, Query, State};
use axum::Json;
use moi_core::trade::{Dir, LaneId, MarginView};
use moi_risk::{OpenCtx, Risk};
use moi_runtime::{build_pair, PaperCfg};
use moi_strategy::SessionKind;
use moi_trader::hedge::{leverage_plan, margin_room_usd, notional_caps};
use moi_trader::hotparams::ParamSet;
use moi_trader::HedgeCfg;
use moi_venue_hl::exchange::HlInfo;
use moi_venue_lighter::trade::LighterRest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

fn num(v: &Value) -> Option<f64> { v.as_f64().or_else(|| v.as_str()?.parse().ok()) }
fn book(v: &Value, hl: bool) -> Option<(Vec<(f64, f64)>, Vec<(f64, f64)>)> {
    let side = |name: &str, idx: usize| -> Option<Vec<(f64, f64)>> {
        let arr = if hl { v.get("levels")?.get(idx)?.as_array()? } else { v.get(name)?.as_array()? };
        let mut out: Vec<_> = arr.iter().filter_map(|x| {
            let qty = if hl { x.get("sz").or_else(|| x.get("size")) } else { x.get("remaining_base_amount").or_else(|| x.get("size")).or_else(|| x.get("sz")) };
            Some((num(x.get("px").or_else(|| x.get("price"))?)?, num(qty?)?))
        }).filter(|(p, q)| p.is_finite() && q.is_finite() && *p > 0.0 && *q > 0.0).collect();
        if name == "bids" { out.sort_by(|a, b| b.0.total_cmp(&a.0)); } else { out.sort_by(|a, b| a.0.total_cmp(&b.0)); }
        let mut levels: Vec<(f64, f64)> = Vec::new();
        for (price, qty) in out {
            if let Some(last) = levels.last_mut() {
                if last.0 == price { last.1 += qty; continue; }
            }
            if levels.len() == 3 { break; }
            levels.push((price, qty));
        }
        (!levels.is_empty()).then_some(levels)
    };
    Some((side("bids", 0)?, side("asks", 1)?))
}
fn vwap(levels: &[(f64, f64)], qty: f64) -> Option<f64> {
    let (mut left, mut cash) = (qty, 0.0);
    for (px, depth) in levels {
        let take = left.min(*depth);
        cash += take * px;
        left -= take;
        if left <= 1e-9 { return Some(cash / qty); }
    }
    None
}
async fn book_cost_bp(http: &reqwest::Client, v: &moi_store::PairView) -> Option<(f64, f64)> {
    let id: u32 = v.lt.ext_id.parse().ok()?;
    let hl = async { http.post(format!("{}/info", v.hl.rest_url.trim_end_matches('/'))).json(&json!({"type":"l2Book","coin":v.hl.symbol})).send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok() };
    let lt = async { http.get(format!("{}/api/v1/orderBookOrders", v.lt.rest_url.trim_end_matches('/'))).query(&[("market_id", id), ("limit", 20)]).send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok() };
    let (hv, lv) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(hl, lt) }).await.ok()?;
    let books = [book(&hv?, true)?, book(&lv?, false)?];
    let depth = books.iter().flat_map(|(b, a)| [b, a]).map(|s| s.iter().map(|(_, q)| q).sum::<f64>()).fold(f64::MAX, f64::min);
    let q = depth * 0.2;
    if q <= 0.0 { return None; }
    let cost = books.iter().map(|(b, a)| {
        let mid = (b[0].0 + a[0].0) / 2.0;
        Some((vwap(a, q)? - vwap(b, q)?) / mid * 1e4)
    }).sum::<Option<f64>>()?;
    Some((cost, depth))
}

#[derive(Deserialize)]
pub struct RoundsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

/// 历史轮次（新的在前）+ 全部轮次的合计
pub async fn rounds(State(st): State<ApiState>, Path(id): Path<i64>, Query(q): Query<RoundsQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let (bot, rows, totals) = db(&st, move |s| Ok((s.get_bot(id)?, s.hedge_rounds(id, limit)?, s.hedge_round_totals(id)?))).await?;
    if bot.is_none() {
        return Err(ApiError::not_found("Bot 不存在"));
    }
    let rounds: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let record: Value = serde_json::from_str(&r.json).unwrap_or(Value::Null);
            let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
            v["record"] = record;
            v
        })
        .collect();
    Ok(Json(json!({ "totals": totals, "rounds": rounds })))
}

#[derive(Deserialize)]
pub struct PreviewReq {
    /// 用哪个模板的手续费和对冲参数；不给用起步默认值
    #[serde(default)]
    strategy_id: Option<i64>,
    pairs: Vec<i64>,
    hedge: HedgeCfg,
    #[serde(default)]
    paper: Option<PaperCfg>,
    #[serde(default)]
    live: Option<PreviewLive>,
    #[serde(default)]
    bot_id: Option<i64>,
}

#[derive(Deserialize)]
struct PreviewLive { hl_account_id: i64, lt_account_id: i64 }

#[derive(Serialize)]
struct PreviewRow {
    pair_id: i64,
    symbol: String,
    ok: bool,
    note: String,
    hl_max_leverage: Option<f64>,
    lt_max_leverage: Option<f64>,
    hl_mmr_pct: Option<f64>,
    lt_mmr_pct: Option<f64>,
    lev_hl: Option<u32>,
    lev_lt: Option<u32>,
    lev_note: Option<String>,
    /// 开仓时离爆仓（%）：HIP-3 与 Lighter 全仓按账户权益 / 名义额，主 dex 逐仓按杠杆
    dist_hl_pct: Option<f64>,
    dist_lt_pct: Option<f64>,
    leg_usd: Option<f64>,
    usd_note: Option<String>,
    /// 一轮 4 次吃单的手续费（bp）；点差另计
    fees_bp: Option<f64>,
    /// 按实时盘口前 3 档和 20% 深度估算的整轮成本（含手续费）；盘口不可用时为空。
    cost_bp: Option<f64>,
}

impl PreviewRow {
    fn bad(pair_id: i64, symbol: String, note: String) -> Self {
        Self { pair_id, symbol, ok: false, note, hl_max_leverage: None, lt_max_leverage: None, hl_mmr_pct: None, lt_mmr_pct: None, lev_hl: None, lev_lt: None, lev_note: None, dist_hl_pct: None, dist_lt_pct: None, leg_usd: None, usd_note: None, fees_bp: None, cost_bp: None }
    }
}

/// 风控（数值限额）允许的最大每腿名义额：空仓、两所各 `equity`
fn risk_cap(risk: &Risk, a: &MarginView, b: &MarginView, upper: f64) -> f64 {
    let ctx = |add: f64| OpenCtx { lane: LaneId(0), pair: 0, dir: Dir::Plus, add_notional_usd: add, pair_notional_usd: 0.0, total_notional_usd: 0.0, net_delta_after_usd: 0.0, lane_notional_after_usd: add, margin_a: a.clone(), margin_b: b.clone() };
    if risk.size_ok(&ctx(upper)).is_ok() {
        return upper;
    }
    let (mut lo, mut hi) = (0.0, upper);
    for _ in 0..30 {
        let mid = (lo + hi) / 2.0;
        if risk.size_ok(&ctx(mid)).is_ok() {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

pub async fn preview(State(st): State<ApiState>, ApiJson(req): ApiJson<PreviewReq>) -> ApiResult<Json<Value>> {
    let cfg_error = req.hedge.validate().err();
    let is_live = req.live.is_some();
    let paper = req.paper.unwrap_or_default();
    paper.validate().map_err(|m| ApiError::unprocessable("invalid_paper", m))?;
    if req.pairs.len() > 50 {
        return Err(ApiError::bad_request("too_many_pairs", "一次最多 50 个匹配对"));
    }
    let sid = req.strategy_id;
    let (strategy, views) = db(&st, move |s| Ok((sid.map(|id| s.get_strategy(id)).transpose()?.flatten(), s.list_pairs()?))).await?;
    let params: ParamSet = match &strategy {
        Some(row) => serde_json::from_str(&row.params_json).map_err(|_| ApiError::internal("策略模板的参数数据已损坏"))?,
        None if sid.is_some() => return Err(ApiError::unprocessable("unknown_strategy", "策略模板不存在")),
        None => ParamSet::template(),
    };
    let mut limits = st.runtime.as_ref().map_or_else(Default::default, |rt| rt.risk_state().limits);
    let live_cfg = st.runtime.as_ref().map(|rt| rt.live_cfg());
    let probation = if is_live && live_cfg.as_ref().is_some_and(|c| c.require_probation) {
        match req.bot_id {
            Some(id) => db(&st, move |s| s.get_bot_live(id)).await?.is_none_or(|r| r.probation_cleared_at.is_none()),
            None => true,
        }
    } else { false };
    if is_live {
        if let Some(c) = &live_cfg {
            if c.max_total_notional_usd > 0.0 { limits.max_total_notional_usd = limits.max_total_notional_usd.min(c.max_total_notional_usd); }
        }
    }
    let risk = Risk::new(limits);
    let hp = &params.hedge;
    let mut sizing_cfg = req.hedge.clone();
    if probation { if let Some(c) = &live_cfg { sizing_cfg.max_leg_usd = sizing_cfg.max_leg_usd.min(c.probation_u_usd); } }
    let (margin_hl, margin_lt, basis) = if let Some(live) = req.live {
        let (hl, lt) = db(&st, move |s| Ok((s.get_account(live.hl_account_id)?, s.get_account(live.lt_account_id)?))).await?;
        let hl = hl.ok_or_else(|| ApiError::unprocessable("unknown_account", "Hyperliquid 账户不存在"))?;
        let lt = lt.ok_or_else(|| ApiError::unprocessable("unknown_account", "Lighter 账户不存在"))?;
        if hl.exchange != "hyperliquid" || lt.exchange != "lighter" { return Err(ApiError::unprocessable("wrong_exchange", "预览需要一所一个账户")); }
        let hp: HlParams = serde_json::from_str(&hl.params_json).map_err(|_| ApiError::unprocessable("invalid_account", "Hyperliquid 账户参数无法解析"))?;
        let lp: LtParams = serde_json::from_str(&lt.params_json).map_err(|_| ApiError::unprocessable("invalid_account", "Lighter 账户参数无法解析"))?;
        let hu = exchanges::resolve_rest(Exchange::Hyperliquid, &hl.network, hl.rest_url.as_deref()).map_err(|e| ApiError::unprocessable("invalid_account", e))?;
        let lu = exchanges::resolve_rest(Exchange::Lighter, &lt.network, lt.rest_url.as_deref()).map_err(|e| ApiError::unprocessable("invalid_account", e))?;
        let hl_info = HlInfo::new(st.http.clone(), &hu, &hp.address);
        let lt_rest = LighterRest::new(st.http.clone(), &lu);
        let (ha, la) = tokio::join!(hl_info.account(hp.dex.as_deref().unwrap_or("")), lt_rest.account(lp.account_index));
        let ha = ha.map_err(|e| ApiError::bad_gateway("preview_account_failed", format!("读取 Hyperliquid 权益失败：{e:#}")))?;
        let la = la.map_err(|e| ApiError::bad_gateway("preview_account_failed", format!("读取 Lighter 权益失败：{e:#}")))?;
        let hm = MarginView { equity_usd: ha.equity_usd, margin_used_usd: ha.margin_used_usd, available_usd: (ha.equity_usd-ha.margin_used_usd).max(0.0) };
        (hm, la.margin, "live")
    } else {
        let eq = paper.init_equity_usd;
        let m = MarginView { equity_usd: eq, margin_used_usd: 0.0, available_usd: eq };
        (m.clone(), m, "paper")
    };
    let eq = margin_hl.equity_usd.min(margin_lt.equity_usd);
    let mut rows = Vec::new();
    for pid in &req.pairs {
        let Some(view) = views.iter().find(|v| v.pair.id == *pid) else {
            rows.push(PreviewRow::bad(*pid, format!("#{pid}"), "匹配对不存在".into()));
            continue;
        };
        let symbol = view.pair.symbol.clone();
        let built = match build_pair(view, SessionKind::Continuous) {
            Ok(b) => b,
            Err(e) => {
                rows.push(PreviewRow::bad(*pid, symbol, e));
                continue;
            }
        };
        let meta = &built.meta;
        let fees = 2.0 * (params.strategy.fees.hl(meta.hl_growth, meta.hl_main_dex).taker_bp + params.strategy.fees.lighter(params.strategy.lighter_tier).taker_bp);
        let mut row = PreviewRow::bad(*pid, symbol, String::new());
        row.hl_max_leverage = (meta.hl_max_leverage > 0).then_some(meta.hl_max_leverage as f64);
        row.lt_max_leverage = (meta.lighter_max_leverage > 0.0).then_some(meta.lighter_max_leverage);
        row.fees_bp = Some(fees);
        let book = book_cost_bp(&st.http, view).await;
        row.cost_bp = book.map(|(b, _)| fees + b);
        if !meta.mapping_ok {
            row.note = meta.mapping_note.clone();
            rows.push(row);
            continue;
        }
        let plan = match leverage_plan(&sizing_cfg, hp, meta) {
            Ok(p) => p,
            Err(e) => {
                row.note = e;
                rows.push(row);
                continue;
            }
        };
        row.hl_mmr_pct = Some(plan.hl_mmr * 100.0);
        row.lt_mmr_pct = Some(plan.lt_mmr * 100.0);
        row.lev_hl = Some(plan.lev_hl);
        row.lev_lt = Some(plan.lev_lt);
        row.lev_note = Some(plan.note.clone());
        if plan.lev_hl as f64 > risk.limits.max_leg_leverage || plan.lev_lt as f64 > risk.limits.max_leg_leverage {
            row.note = format!("实际杠杆 {}x 高于全局风控每腿上限 {:.1}x", plan.lev_hl.max(plan.lev_lt), risk.limits.max_leg_leverage);
            rows.push(row);
            continue;
        }
        let caps = notional_caps(&sizing_cfg, hp, &plan, margin_hl.available_usd, margin_lt.available_usd, margin_hl.equity_usd, margin_lt.equity_usd);
        let (mut usd, mut note) = caps.iter().fold((f64::MAX, ""), |(v, n), (name, c)| if *c < v { (*c, *name) } else { (v, n) });
        let margin_room = margin_room_usd(&margin_hl, plan.lev_hl, risk.limits.margin_no_open)
            .min(margin_room_usd(&margin_lt, plan.lev_lt, risk.limits.margin_no_open));
        if margin_room < usd { usd = margin_room; note = "开仓后保证金占用"; }
        let px = view.hl.mark_px.or(view.lt.mark_px).unwrap_or(0.0);
        if let Some((_, depth)) = book {
            if depth * px < usd { usd = depth * px; note = "盘口前 3 档深度"; }
        }
        let rc = risk_cap(&risk, &margin_hl, &margin_lt, usd);
        if rc < usd - 1e-6 {
            usd = rc;
            note = "全局风控限额";
        }
        let min_usd = params.strategy.min_notional_usd.max(meta.lighter_min_base * px);
        row.leg_usd = Some(usd);
        row.usd_note = Some(note.to_string());
        row.dist_hl_pct = (usd > 0.0).then(|| plan.hl_distance(margin_hl.equity_usd, usd) * 100.0);
        row.dist_lt_pct = (usd > 0.0).then(|| (margin_lt.equity_usd / usd - plan.lt_mmr) * 100.0);
        if usd < min_usd {
            row.note = format!("能开的名义额 ${usd:.0}（受{note}限制）低于最小下单额 ${min_usd:.0}");
        } else if row.cost_bp.is_some_and(|cost| cost > hp.cost_cap_bp) {
            row.note = format!("当前盘口预计成本 {:.1}bp，超过模板的每轮成本上限 {:.1}bp", row.cost_bp.unwrap_or_default(), hp.cost_cap_bp);
        } else {
            row.ok = true;
            row.note = row.cost_bp.map_or_else(|| "实时盘口暂不可用，预计总成本要等行情到齐".into(), |cost| format!("按当前盘口预计每轮成本 {cost:.1}bp"));
        }
        rows.push(row);
    }
    Ok(Json(json!({ "cfg_error": cfg_error, "equity_usd": eq, "equity_hl": margin_hl.equity_usd, "equity_lt": margin_lt.equity_usd, "basis": basis, "probation": probation, "global_max_leg_leverage": risk.limits.max_leg_leverage, "rows": rows })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_book_uses_three_levels_and_both_sides() {
        let hl = json!({"levels":[[{"px":"99","sz":"2"},{"px":"98","sz":"3"},{"px":"97","sz":"4"},{"px":"96","sz":"100"}],[{"px":"101","sz":"2"},{"px":"102","sz":"3"},{"px":"103","sz":"4"}]]});
        let (bid, ask) = book(&hl, true).unwrap();
        assert_eq!((bid.len(), ask.len()), (3, 3));
        assert_eq!(vwap(&ask, 3.0), Some((2.0 * 101.0 + 102.0) / 3.0));
        assert!(vwap(&ask, 10.0).is_none());
        let lt = json!({"bids":[{"price":"99","size":"10","remaining_base_amount":"2"},{"price":"99","remaining_base_amount":"1"},{"price":"98","remaining_base_amount":"3"}],"asks":[{"price":"102","remaining_base_amount":"3"},{"price":"101","remaining_base_amount":"2"}]});
        let (bid, ask) = book(&lt, false).unwrap();
        assert_eq!((bid[0].0, ask[0].0), (99.0, 101.0));
        assert_eq!(bid[0].1, 3.0);
    }
}
