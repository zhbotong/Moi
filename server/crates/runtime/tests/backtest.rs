//! 行情录制 + 回测端到端：mock 交易所的真实 WebSocket 行情 → hub → 录制 → 回测作业 → 报告。

mod common;

use common::*;
use moi_runtime::{BacktestRequest, BotError, PaperCfg, Runtime};
use moi_store::Store;
use moi_strategy::Calendar;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

async fn env() -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, String, tempfile::TempDir) {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    rt.configure_recorder(dir.path().to_path_buf(), 7, 0);
    (store, rt, mock, base, dir)
}

fn paper() -> PaperCfg {
    PaperCfg { hl_latency_ms: 50, lighter_latency_ms: 50, jitter_ms: 0, ..PaperCfg::default() }
}

fn request(strategy_id: i64, pair: i64, from_ms: i64, to_ms: i64) -> BacktestRequest {
    BacktestRequest { strategy_id, pairs: vec![(pair, Some("24x7".into()))], from_ms, to_ms, algo: "e1".into(), first_leg: "hyperliquid".into(), paper: paper(), hedge: None }
}

/// 等作业结束（done / failed / cancelled），返回作业行（带报告）
async fn finished(store: &Arc<Mutex<Store>>, id: i64) -> moi_store::BacktestJob {
    wait_for("回测作业结束", 60, || store.lock().get_backtest_job(id).unwrap().filter(|j| matches!(j.status.as_str(), "done" | "failed" | "cancelled"))).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recording_feeds_a_deterministic_backtest_that_trades_the_recorded_spread() {
    let (store, rt, mock, base, dir) = env().await;
    let (st, pair) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        (fast_strategy(&mut s, "bt"), p)
    };
    // 先打开录制，再订阅行情（用一个观察对的模板把 feed 拉起来）
    rt.set_recording(true).await.unwrap();
    assert!(rt.recorder_status().enabled);
    assert_eq!(store.lock().get_setting("record_enabled").unwrap().as_deref(), Some("1"));
    store.lock().set_strategy_watch(st, &[(pair, "24x7".to_string())]).unwrap();
    assert_eq!(rt.refresh_strategy(st).await.unwrap(), 1);
    rt.snapshot(st).unwrap();

    // 录一段：先平静（预热），再打开 30bp 的价差，再收敛
    let t0 = moi_core::now_wall_ms();
    tokio::time::sleep(Duration::from_millis(4500)).await;
    *mock.hl_offset_bp.lock() = 30.0;
    tokio::time::sleep(Duration::from_millis(4000)).await;
    *mock.hl_offset_bp.lock() = 0.0;
    tokio::time::sleep(Duration::from_millis(4500)).await;
    let t1 = moi_core::now_wall_ms();
    rt.set_recording(false).await.unwrap(); // 关录制会让录制线程写完剩下的帧再退出
    tokio::time::sleep(Duration::from_millis(1500)).await;
    rt.stop_strategy(st);

    // 录到了：两个 feed 各一个目录
    let rec = rt.recordings().await;
    assert_eq!(rec.iter().map(|r| r.venue).collect::<Vec<_>>(), vec!["hyperliquid", "lighter"], "{rec:?}");
    assert!(rec.iter().all(|r| r.files >= 1 && r.bytes > 0));

    // 回测：用同一份录制回放，开出并平掉一个 lot，赚到价差
    let job = rt.start_backtest(request(st, pair, t0 - 2000, t1 + 2000)).await.unwrap();
    assert_eq!((job.status.as_str(), job.strategy_name.as_str()), ("queued", "bt"));
    let done = finished(&store, job.id).await;
    assert_eq!(done.status, "done", "{:?}", done.error);
    assert_eq!(done.progress, 1.0);
    let rep: serde_json::Value = serde_json::from_str(done.report_json.as_deref().unwrap()).unwrap();
    assert!(rep["frames"].as_u64().unwrap() > 100, "{}", rep["frames"]);
    assert!(rep["trades"].as_u64().unwrap() >= 1, "价差 30bp 应当至少做成一笔：{}", done.report_json.as_deref().unwrap().chars().take(600).collect::<String>());
    assert!(rep["net_usd"].as_f64().unwrap() > 0.0, "收敛后应当盈利：{}", rep["net_usd"]);
    assert_eq!(rep["closed_total"].as_u64(), rep["trades"].as_u64());
    assert_eq!(rep["closed_truncated"], false);
    assert!(!rep["equity_curve"].as_array().unwrap().is_empty());
    assert!(rt.backtest_progress(job.id).is_none(), "结束的作业不应留在运行表里");

    // 作业行里存了复现所需的一切：参数快照、对、时间范围、纸面参数、全局限额、录制目录
    let cfg: serde_json::Value = serde_json::from_str(&done.config_json).unwrap();
    assert_eq!(cfg["pairs"][0]["session_kind"], "24x7");
    assert_eq!(cfg["hl_feed"].as_str().unwrap().split('_').next(), Some("hyperliquid"));
    assert_eq!((cfg["from_ms"].as_i64(), cfg["to_ms"].as_i64()), (Some(t0 - 2000), Some(t1 + 2000)));
    assert!(done.params_json.contains("warmup_samples"));

    // 确定性：同样的输入再跑一次，报告逐字节一致
    let again = finished(&store, rt.start_backtest(request(st, pair, t0 - 2000, t1 + 2000)).await.unwrap().id).await;
    assert_eq!(again.status, "done");
    assert_eq!(again.report_json, done.report_json, "同一份录制、同一份参数，两次回测的报告必须逐字节一致");

    // 模板之后怎么改，都不影响已经跑出来的作业（参数快照在作业行里）
    let mut changed = moi_trader::hotparams::ParamSet::template();
    changed.strategy.warmup_samples = 999;
    store.lock().apply_strategy_params(st, 1, &serde_json::to_string(&changed).unwrap(), "[]", "test", "x", moi_core::now_wall_ms()).unwrap();
    assert_eq!(store.lock().get_backtest_job(job.id).unwrap().unwrap().params_json, done.params_json);

    rt.shutdown();
    drop(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backtest_requests_are_validated_before_anything_is_queued() {
    let (store, rt, _mock, base, dir) = env().await;
    let (st, pair, pair2) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        (fast_strategy(&mut s, "v"), p, p2)
    };
    let invalid = |r: Result<moi_store::BacktestJob, BotError>, want: &str| match r {
        Err(BotError::Invalid(m)) => assert!(m.contains(want), "期望包含「{want}」：{m}"),
        other => panic!("期望 Invalid({want})，得到 {:?}", other.map(|j| j.id)),
    };
    invalid(rt.start_backtest(request(st, pair, 2000, 1000)).await, "起点必须早于终点");
    invalid(rt.start_backtest(request(st, pair, 0, 25 * 3_600_000)).await, "24 小时");
    let mut none = request(st, pair, 0, 1000);
    none.pairs.clear();
    invalid(rt.start_backtest(none).await, "至少选一个");
    let mut bad = request(st, pair, 0, 1000);
    bad.paper.depth_haircut = 5.0;
    invalid(rt.start_backtest(bad).await, "纸面参数");
    let mut kind = request(st, pair, 0, 1000);
    kind.pairs = vec![(pair, Some("weekend".into()))];
    invalid(rt.start_backtest(kind).await, "nyse 或 24x7");
    invalid(rt.start_backtest(request(st, 9999, 0, 1000)).await, "不存在");
    // 还没录过任何东西
    invalid(rt.start_backtest(request(st, pair, 0, 1000)).await, "还没有");
    assert!(matches!(rt.start_backtest(request(9999, pair, 0, 1000)).await, Err(BotError::NotFound)));
    // 两个对来自同一对数据源（这里是同一个 mock），能一起回测；校验通过的前提是录制目录存在，所以这里仍然是“还没有”
    let mut two = request(st, pair, 0, 1000);
    two.pairs.push((pair2, None));
    invalid(rt.start_backtest(two).await, "还没有");
    // 没有排进任何作业
    assert!(store.lock().list_backtest_jobs(None, 10).unwrap().is_empty());
    // 没配置录制目录的运行时：直接说明
    let bare = Runtime::new(store.clone(), Calendar::nyse_default());
    invalid(bare.start_backtest(request(st, pair, 0, 1000)).await, "没有配置");
    assert!(bare.set_recording(true).await.is_err());
    assert!(!bare.recorder_status().available);
    rt.shutdown();
    drop(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backtest_over_an_empty_range_fails_with_a_reason_and_cancel_ends_cleanly() {
    let (store, rt, _mock, base, dir) = env().await;
    let (st, pair) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        (fast_strategy(&mut s, "e"), p)
    };
    // 造两个空的 feed 目录（录制过，但里面没有这个时间范围的帧）
    let hl = format!("hyperliquid_{}", base.trim_start_matches("http://").replace(':', "_"));
    let lt = format!("lighter_{}", base.trim_start_matches("http://").replace(':', "_"));
    for f in [&hl, &lt] {
        std::fs::create_dir_all(dir.path().join(f).join("20200101")).unwrap();
    }
    let job = rt.start_backtest(request(st, pair, 1_000, 2_000)).await.unwrap();
    let j = finished(&store, job.id).await;
    assert_eq!(j.status, "failed");
    assert!(j.error.as_deref().unwrap().contains("没有录制数据"), "{:?}", j.error);
    assert!(j.report_json.is_none());

    // 取消：不管取消落在排队、还是刚好在跑，作业最终都是终态，运行表里不留残余
    let job = rt.start_backtest(request(st, pair, 1_000, 2_000)).await.unwrap();
    rt.cancel_backtest(job.id);
    let j = finished(&store, job.id).await;
    assert!(matches!(j.status.as_str(), "cancelled" | "failed"), "{}", j.status);
    wait_for("运行表清空", 5, || rt.backtest_progress(job.id).is_none().then_some(())).await;
    assert!(!rt.cancel_backtest(job.id), "已结束的作业取消返回 false");
    rt.shutdown();
}
