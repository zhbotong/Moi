//! 回测与行情录制接口。
//!
//! - 回测用**录制的原始行情帧**重放，按创建那一刻的模板参数快照 + 全局限额跑一遍纸面交易，输出报告；
//!   作业行里存了复现所需的一切，模板之后怎么改都不影响已经跑出的作业；
//! - 同一时间只跑一个作业（其余排队）；一次最长 24 小时；
//! - **回测是样本内的**：它只回答“这套参数在那段行情上会怎样”，不能证明“以后也会这样”；
//! - 行情录制默认关，要手动打开（写磁盘是有成本的）；开关会让正在跑的行情连接重建一次。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::{audit, db, Remote};
use crate::ApiState;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use moi_runtime::{BacktestRequest, BotError, PaperCfg, Runtime};
use moi_store::BacktestJob;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

fn runtime(st: &ApiState) -> ApiResult<&Arc<Runtime>> {
    st.runtime.as_ref().ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "runtime_disabled", "策略运行时没有启用（配置里 [strategy] enabled = false）"))
}

fn bot_err(e: BotError) -> ApiError {
    match e {
        BotError::NotFound => ApiError::not_found("策略模板不存在"),
        BotError::Invalid(m) => ApiError::unprocessable("invalid_backtest", m),
        BotError::Internal(m) => ApiError::internal(m),
        other => ApiError::internal(other.to_string()),
    }
}

/// 列表里的一行：不带报告，进度对运行中的作业取实时值
#[derive(Serialize)]
struct JobOut {
    #[serde(flatten)]
    job: BacktestJob,
    /// 创建时的配置（匹配对、时间范围、算法、纸面参数、数据来源）
    config: Value,
}

fn job_out(rt: Option<&Arc<Runtime>>, mut job: BacktestJob) -> JobOut {
    if matches!(job.status.as_str(), "queued" | "running") {
        if let Some(p) = rt.and_then(|r| r.backtest_progress(job.id)) {
            job.progress = p;
        }
    }
    let config = serde_json::from_str(&job.config_json).unwrap_or(Value::Null);
    JobOut { job, config }
}

#[derive(Deserialize)]
pub struct ListQuery {
    strategy_id: Option<i64>,
    limit: Option<usize>,
}

pub async fn list(State(st): State<ApiState>, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let jobs = db(&st, move |s| s.list_backtest_jobs(q.strategy_id, limit)).await?;
    Ok(Json(json!({ "jobs": jobs.into_iter().map(|j| job_out(st.runtime.as_ref(), j)).collect::<Vec<_>>() })))
}

#[derive(Deserialize)]
pub struct CreateReq {
    strategy_id: i64,
    pairs: Vec<CreatePair>,
    from_ms: i64,
    to_ms: i64,
    /// `e1`（默认）
    algo: Option<String>,
    first_leg: Option<String>,
    paper: Option<PaperCfg>,
    /// 跨所对冲模板必填（持有 / 等待时间、杠杆、爆仓阈值、每腿名义额）；价差模板不能给
    #[serde(default)]
    hedge: Option<moi_trader::HedgeCfg>,
}

#[derive(Deserialize)]
pub struct CreatePair {
    pair_id: i64,
    /// `nyse` / `24x7`；不填按数据源推（HIP-3 dex → nyse，主 dex → 24x7）
    session_kind: Option<String>,
}

pub async fn create(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<CreateReq>) -> ApiResult<(StatusCode, Json<Value>)> {
    let rt = runtime(&st)?;
    let algo = req.algo.unwrap_or_else(|| "e1".into());
    if algo != "e1" {
        return Err(ApiError::unprocessable("invalid_backtest", "仅支持 E1 吃单对冲回测"));
    }
    let first_leg = req.first_leg.unwrap_or_else(|| "hyperliquid".into());
    if !matches!(first_leg.as_str(), "hyperliquid" | "lighter" | "auto") {
        return Err(ApiError::unprocessable("invalid_backtest", "先打哪一腿只能是 hyperliquid、lighter 或 auto"));
    }
    let job = rt
        .start_backtest(BacktestRequest {
            strategy_id: req.strategy_id,
            pairs: req.pairs.into_iter().map(|p| (p.pair_id, p.session_kind)).collect(),
            from_ms: req.from_ms,
            to_ms: req.to_ms,
            algo,
            first_leg,
            paper: req.paper.unwrap_or_default(),
            hedge: req.hedge.map(|mut h| {
                // 回测要可复现：没给种子就用一个固定的
                if h.seed == 0 {
                    h.seed = 1;
                }
                h
            }),
        })
        .await
        .map_err(bot_err)?;
    audit(&st, remote, "backtest.create", &job.strategy_name, &format!("job={} 范围 {}–{}", job.id, req.from_ms, req.to_ms)).await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job_out(Some(rt), job) }))))
}

/// 单个作业：带报告、当时的参数快照
pub async fn get_one(State(st): State<ApiState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let job = db(&st, move |s| s.get_backtest_job(id)).await?.ok_or_else(|| ApiError::not_found("回测作业不存在"))?;
    let row = job_out(st.runtime.as_ref(), job);
    if row.config.get("algo").is_some_and(|algo| !algo.is_null() && algo != "e1") {
        return Err(ApiError::not_found("回测作业不存在"));
    }
    let report: Value = row.job.report_json.as_deref().and_then(|r| serde_json::from_str(r).ok()).unwrap_or(Value::Null);
    let params: Value = serde_json::from_str(&row.job.params_json).unwrap_or(Value::Null);
    let mut out = serde_json::to_value(row).map_err(|e| ApiError::internal(e.to_string()))?;
    out["report"] = report;
    out["params"] = params;
    Ok(Json(out))
}

pub async fn cancel(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    let job = db(&st, move |s| s.get_backtest_job(id)).await?.ok_or_else(|| ApiError::not_found("回测作业不存在"))?;
    if !rt.cancel_backtest(id) {
        return Err(ApiError::conflict("not_running", "这个作业已经结束，不能取消"));
    }
    audit(&st, remote, "backtest.cancel", &job.strategy_name, &format!("job={id}")).await;
    Ok(Json(json!({ "ok": true })))
}

pub async fn delete(State(st): State<ApiState>, ConnectInfo(remote): Remote, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    let job = db(&st, move |s| s.get_backtest_job(id)).await?.ok_or_else(|| ApiError::not_found("回测作业不存在"))?;
    if matches!(job.status.as_str(), "queued" | "running") {
        return Err(ApiError::conflict("backtest_running", "作业还在排队 / 运行，先取消再删除"));
    }
    if !db(&st, move |s| s.delete_backtest_job(id)).await? {
        return Err(ApiError::not_found("回测作业不存在"));
    }
    audit(&st, remote, "backtest.delete", &job.strategy_name, &format!("job={id}")).await;
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------- 行情录制

pub async fn recordings(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    Ok(Json(json!({ "recordings": rt.recordings().await, "recorder": rt.recorder_status() })))
}

pub async fn recorder_get(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(runtime(&st)?.recorder_status())))
}

#[derive(Deserialize)]
pub struct RecorderReq {
    enabled: bool,
}

pub async fn recorder_put(State(st): State<ApiState>, ConnectInfo(remote): Remote, ApiJson(req): ApiJson<RecorderReq>) -> ApiResult<Json<Value>> {
    let rt = runtime(&st)?;
    if !rt.recorder_status().available {
        return Err(ApiError::conflict("recorder_unavailable", "没有配置行情录制目录（[strategy] rec_dir）"));
    }
    rt.set_recording(req.enabled).await.map_err(ApiError::internal)?;
    audit(&st, remote, "recorder.set", "行情录制", if req.enabled { "开启" } else { "关闭" }).await;
    Ok(Json(json!(rt.recorder_status())))
}
