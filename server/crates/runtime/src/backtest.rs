//! 回测作业：用录制的原始行情帧，按**当时的模板参数快照**重放一遍，输出报告。
//!
//! 约定：
//! - 回测和纸面 Bot 走同一份 `build_runner`（引擎 + 交易核心 + 模拟交易所），所以回测里的行为就是纸面里的行为；
//! - 同一时间只跑一个作业（`Semaphore(1)`）：回测吃 CPU 和内存，不能把正在跑的 Bot 的 tick 饿死；
//! - 作业行里存了复现所需的一切（参数快照、匹配对、时间范围、纸面参数、全局限额、录制目录）——同样的输入，报告字节一致；
//! - 回测是**样本内**的：它告诉你“这套参数在那段行情上会怎么样”，不告诉你“以后会怎么样”（Top 的设计要求只做 walk-forward 校准）。

use crate::bot::{build_runner, BotPairSpec, PaperCfg};
use crate::hub::FeedKey;
use crate::pairs::{build_pair, default_session_kind};
use crate::{BotError, Runtime};
use moi_accounts::{Algo, FirstLeg};
use moi_core::{PairCfg, Venue};
use moi_risk::RiskLimits;
use moi_sim::{load_frames, run_backtest_with, Report};
use moi_store::BacktestJob;
use moi_strategy::SessionKind;
use moi_trader::hotparams::ParamSet;
use moi_trader::HedgeCfg;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// 一次回测最长覆盖的时间范围（帧都要读进内存）
pub const MAX_RANGE_MS: i64 = 24 * 3_600_000;
/// 一次回测要读的录制文件（压缩后）最多这么大：帧要全部读进内存，压缩比约 8–15 倍，200 MB 压缩文件 ≈ 2–3 GB 内存
pub const MAX_DISK_BYTES: u64 = 200 * 1024 * 1024;
/// 排队 + 运行中的作业最多这么多（再多就是被刷爆了：每个排队的作业都占一个任务）
pub const MAX_ACTIVE_JOBS: usize = 10;
/// 库里只留最新这么多个已结束的作业（报告可能有一两兆）
pub const KEEP_FINISHED_JOBS: usize = 200;
/// 报告里最多带多少条已平 lot 明细（其余只体现在汇总里）
const MAX_CLOSED: usize = 5000;
const TICK_MS: i64 = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BtPair {
    pub pair_id: i64,
    /// 创建时的匹配对名称（匹配对之后被删了，作业里仍然看得懂）
    #[serde(default)]
    pub symbol: String,
    pub session_kind: String,
}

/// 存在作业行 `config_json` 里的配置：复现一次回测需要的全部输入（参数快照在 `params_json`）
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BacktestConfig {
    pub pairs: Vec<BtPair>,
    pub from_ms: i64,
    pub to_ms: i64,
    pub algo: String,
    pub first_leg: String,
    pub paper: PaperCfg,
    /// 创建时的全局风控限额（限额不在模板里，所以单独记下来）
    pub risk: RiskLimits,
    /// 数据来源：录制目录名
    pub hl_feed: String,
    pub lt_feed: String,
    pub tick_ms: i64,
    /// 跨所对冲的配置（模板是对冲类型时才有；旧作业没有这一项 = 价差套利）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge: Option<HedgeCfg>,
}

pub struct BacktestRequest {
    pub strategy_id: i64,
    /// (匹配对 id, 时段类型；缺省按数据源推)
    pub pairs: Vec<(i64, Option<String>)>,
    pub from_ms: i64,
    pub to_ms: i64,
    pub algo: String,
    pub first_leg: String,
    pub paper: PaperCfg,
    /// 对冲模板必须给，价差模板必须不给
    pub hedge: Option<HedgeCfg>,
}

/// 正在跑（或排队）的作业的控制柄
#[derive(Clone)]
pub(crate) struct JobCtl {
    cancel: Arc<AtomicBool>,
    /// 进度 × 1e6
    progress: Arc<AtomicU64>,
}

impl JobCtl {
    pub(crate) fn new() -> Self {
        Self { cancel: Arc::new(AtomicBool::new(false)), progress: Arc::new(AtomicU64::new(0)) }
    }
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub(crate) fn progress(&self) -> f64 {
        self.progress.load(Ordering::Relaxed) as f64 / 1e6
    }
}

fn parse_algo(a: &str) -> Algo {
    if a == "e3" {
        Algo::E3
    } else {
        Algo::E1
    }
}

fn parse_first_leg(a: &str) -> FirstLeg {
    match a {
        "lighter" => FirstLeg::Lighter,
        "auto" => FirstLeg::Auto,
        _ => FirstLeg::Hyperliquid,
    }
}

/// 跑一次回测（阻塞，在 `spawn_blocking` 里调）。返回 (报告 JSON, 是不是被取消)。
fn execute(cfg: &BacktestConfig, params: &ParamSet, pairs: &[BotPairSpec], hl_dir: PathBuf, lt_dir: PathBuf, calendar: &moi_strategy::Calendar, ctl: &JobCtl) -> Result<(String, bool), String> {
    let mut frames = load_frames(&hl_dir, Some(cfg.from_ms), Some(cfg.to_ms)).map_err(|e| format!("读取 Hyperliquid 录制失败：{e}"))?;
    frames.extend(load_frames(&lt_dir, Some(cfg.from_ms), Some(cfg.to_ms)).map_err(|e| format!("读取 Lighter 录制失败：{e}"))?);
    // 稳定排序：同一毫秒内保持“Hyperliquid 在前、各自的录制顺序不变”，所以同样的输入重放结果一致
    frames.sort_by_key(|f| f.ts_ms);
    if frames.is_empty() {
        return Err("所选时间范围内没有录制数据".into());
    }
    let pair_cfgs: Vec<PairCfg> = pairs
        .iter()
        .map(|p| {
            let mut c = p.built.cfg.clone();
            c.enabled = p.enabled;
            c
        })
        .collect();
    let runner = build_runner(params, &cfg.risk, parse_algo(&cfg.algo), parse_first_leg(&cfg.first_leg), &cfg.paper, pairs, calendar, None, cfg.hedge.as_ref());
    let mut report: Report = run_backtest_with(runner, &pair_cfgs, &frames, cfg.tick_ms, &mut |done, total| {
        ctl.progress.store(((done as f64 / total.max(1) as f64) * 1e6) as u64, Ordering::Relaxed);
        !ctl.cancel.load(Ordering::Relaxed)
    });
    let total_closed = report.closed.len();
    report.closed.truncate(MAX_CLOSED);
    let mut v = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    v["closed_total"] = total_closed.into();
    v["closed_truncated"] = (total_closed > MAX_CLOSED).into();
    Ok((v.to_string(), ctl.cancel.load(Ordering::Relaxed)))
}

impl Runtime {
    /// 创建并排队一个回测作业，立刻返回（作业在后台跑）。
    pub async fn start_backtest(self: &Arc<Self>, req: BacktestRequest) -> Result<BacktestJob, BotError> {
        let rec = self.recorder.lock().clone().ok_or_else(|| BotError::Invalid("行情录制没有配置（[strategy] 里没有可用的录制目录）".into()))?;
        if req.from_ms >= req.to_ms {
            return Err(BotError::Invalid("时间范围不合法：起点必须早于终点".into()));
        }
        if req.to_ms.saturating_sub(req.from_ms) > MAX_RANGE_MS {
            return Err(BotError::Invalid("一次回测最长 24 小时（录制帧要全部读进内存）".into()));
        }
        if req.pairs.is_empty() {
            return Err(BotError::Invalid("至少选一个匹配对".into()));
        }
        if self.bt_jobs.lock().len() >= MAX_ACTIVE_JOBS {
            return Err(BotError::Invalid(format!("排队和运行中的回测已经有 {MAX_ACTIVE_JOBS} 个：等它们跑完（或取消几个）再提交")));
        }
        req.paper.validate().map_err(BotError::Invalid)?;
        let sid = req.strategy_id;
        let store = self.store.clone();
        let (strategy, views) = tokio::task::spawn_blocking(move || {
            let s = store.lock();
            Ok::<_, moi_store::StoreError>((s.get_strategy(sid)?, s.list_pairs()?))
        })
        .await
        .map_err(|e| BotError::Internal(e.to_string()))?
        .map_err(|e| BotError::Internal(e.to_string()))?;
        let strategy = strategy.ok_or(BotError::NotFound)?;
        let params: ParamSet = serde_json::from_str(&strategy.params_json).map_err(|_| BotError::Internal("策略模板的参数数据已损坏".into()))?;
        let is_hedge = strategy.kind == "hedge";
        match (&req.hedge, is_hedge) {
            (Some(h), true) => h.validate().map_err(BotError::Invalid)?,
            (None, true) => return Err(BotError::Invalid("这是跨所对冲模板：回测要填对冲配置（持有 / 等待时间、杠杆、爆仓阈值、每腿名义额）".into())),
            (Some(_), false) => return Err(BotError::Invalid("这是价差套利模板，不接受对冲配置".into())),
            (None, false) => {}
        }

        let mut specs: Vec<BotPairSpec> = Vec::new();
        let mut bt_pairs = Vec::new();
        let mut sources = std::collections::HashSet::new();
        for (pid, kind) in &req.pairs {
            let view = views.iter().find(|v| v.pair.id == *pid).ok_or_else(|| BotError::Invalid(format!("匹配对 {pid} 不存在")))?;
            let kind = match kind {
                // 跨所对冲一律按全天候处理，不看美股时段
                _ if is_hedge => SessionKind::Continuous,
                Some(k) => SessionKind::parse(k).ok_or_else(|| BotError::Invalid("时段类型只能是 nyse 或 24x7".into()))?,
                None => default_session_kind(view),
            };
            let built = build_pair(view, kind).map_err(BotError::Invalid)?;
            sources.insert((FeedKey::new(Venue::Hyperliquid, &built.hl_rest), FeedKey::new(Venue::Lighter, &built.lt_rest)));
            bt_pairs.push(BtPair { pair_id: *pid, symbol: view.pair.symbol.clone(), session_kind: kind.as_str().into() });
            specs.push(BotPairSpec { built, enabled: true });
        }
        if sources.len() != 1 {
            return Err(BotError::Invalid("一次回测的所有匹配对必须来自同一个 Hyperliquid 数据源和同一个 Lighter 数据源".into()));
        }
        let (hl_key, lt_key) = sources.into_iter().next().expect("上面检查过恰好一个");
        let (hl_dir, lt_dir) = (rec.feed_dir(&hl_key), rec.feed_dir(&lt_key));
        for (name, d) in [("Hyperliquid", &hl_dir), ("Lighter", &lt_dir)] {
            if !d.exists() {
                return Err(BotError::Invalid(format!("还没有 {name} 这个数据源的录制数据：先打开行情录制，攒一段行情再回测")));
            }
        }
        // 内存预算：范围太大（行情多、时间长）就拒绝，说清楚怎么缩——比跑到一半 OOM 把整个进程带走强
        let bytes = moi_sim::frames_disk_bytes(&hl_dir, Some(req.from_ms), Some(req.to_ms)) + moi_sim::frames_disk_bytes(&lt_dir, Some(req.from_ms), Some(req.to_ms));
        if bytes > MAX_DISK_BYTES {
            return Err(BotError::Invalid(format!("这个范围要读 {:.0} MB 的录制文件（压缩后），超过上限 {} MB：回测要把所有帧读进内存，会撑爆。缩短时间范围，或者少录几个市场", bytes as f64 / 1_048_576.0, MAX_DISK_BYTES / 1_048_576)));
        }
        let cfg = BacktestConfig {
            pairs: bt_pairs,
            from_ms: req.from_ms,
            to_ms: req.to_ms,
            algo: req.algo,
            first_leg: req.first_leg,
            paper: req.paper,
            risk: self.risk_state().limits,
            hl_feed: crate::recording::feed_dir_name(&hl_key),
            lt_feed: crate::recording::feed_dir_name(&lt_key),
            tick_ms: TICK_MS,
            hedge: req.hedge,
        };
        let (cfg_json, params_json) = (serde_json::to_string(&cfg).map_err(|e| BotError::Internal(e.to_string()))?, serde_json::to_string(&params).map_err(|e| BotError::Internal(e.to_string()))?);
        let (name, version) = (strategy.name.clone(), strategy.version);
        let store = self.store.clone();
        let (pj, cj) = (params_json.clone(), cfg_json);
        let job = tokio::task::spawn_blocking(move || store.lock().create_backtest_job(sid, &name, version, &pj, &cj, moi_core::now_wall_ms()))
            .await
            .map_err(|e| BotError::Internal(e.to_string()))?
            .map_err(|e| BotError::Internal(e.to_string()))?;

        let ctl = JobCtl::new();
        self.bt_jobs.lock().insert(job.id, ctl.clone());
        let (rt, id, calendar) = (self.clone(), job.id, self.calendar.clone());
        tokio::spawn(async move {
            let _permit = rt.bt_sem.clone().acquire_owned().await;
            let finish = |status: &'static str, err: Option<String>, report: Option<String>| {
                let store = rt.store.clone();
                async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        let s = store.lock();
                        let _ = s.finish_backtest_job(id, status, err.as_deref(), report.as_deref(), moi_core::now_wall_ms());
                        let _ = s.prune_backtest_jobs(KEEP_FINISHED_JOBS);
                    })
                    .await;
                }
            };
            if ctl.cancel.load(Ordering::Relaxed) {
                finish("cancelled", None, None).await;
            } else {
                let store = rt.store.clone();
                let _ = tokio::task::spawn_blocking(move || store.lock().mark_backtest_running(id, moi_core::now_wall_ms())).await;
                let ctl2 = ctl.clone();
                let res = tokio::task::spawn_blocking(move || execute(&cfg, &params, &specs, hl_dir, lt_dir, &calendar, &ctl2)).await;
                match res {
                    Ok(Ok((json, cancelled))) => finish(if cancelled { "cancelled" } else { "done" }, None, Some(json)).await,
                    Ok(Err(e)) => finish("failed", Some(e), None).await,
                    Err(_) => finish("failed", Some("回测线程异常退出".into()), None).await,
                }
            }
            rt.bt_jobs.lock().remove(&id);
        });
        Ok(job)
    }

    /// 取消作业（排队的直接取消，跑着的在下一批帧时停下，已跑出的部分仍会生成报告）。作业不在运行 / 排队返回 false。
    pub fn cancel_backtest(&self, id: i64) -> bool {
        match self.bt_jobs.lock().get(&id) {
            Some(c) => {
                c.cancel();
                true
            }
            None => false,
        }
    }

    /// 作业的实时进度（0..1）；不在运行 / 排队返回 None
    pub fn backtest_progress(&self, id: i64) -> Option<f64> {
        self.bt_jobs.lock().get(&id).map(JobCtl::progress)
    }
}
