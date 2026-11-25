//! 行情 hub + 监控 actor 的端到端测试：本地起一个 mock 交易所，走真实的 WebSocket 路径：feed → hub → 引擎 → 快照。

mod common;

use common::*;
use moi_runtime::Runtime;
use moi_store::Store;
use moi_strategy::Calendar;
use moi_trader::hotparams::ParamSet;
use parking_lot::Mutex;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn monitor_shows_live_books_from_both_feeds() {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let (sid, _pair) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        (new_strategy(&mut s, "t1", &[p]), p)
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    assert_eq!(rt.refresh_strategy(sid).await.unwrap(), 1);

    let snap = wait_for("两边行情都连上并有盘口", 15, || {
        let s = rt.snapshot(sid)?;
        let p = s.pairs.first()?;
        (p.view.a.connected && p.view.b.connected && p.view.a.bid.is_some() && p.view.b.bid.is_some() && p.view.b.ask.is_some()).then_some(s)
    })
    .await;
    let p = &snap.pairs[0].view;
    assert_eq!((p.session, p.meta.session_kind, p.symbol.as_str()), ("24X7", "24x7", "NVDA"));
    assert_eq!((p.a.bid, p.a.ask, p.b.bid, p.b.ask), (Some(100.00), Some(100.02), Some(100.00), Some(100.02)));
    assert_eq!(p.meta.hl_asset_id, Some(200014));
    assert!(p.meta.mapping_ok, "{}", p.meta.mapping_note);
    assert_eq!(snap.state, "running");
    assert_eq!(snap.dropped_events, 0);
    // 两个 feed，各一条连接
    let feeds = rt.feeds();
    assert_eq!(feeds.iter().map(|f| (f.venue, f.markets, f.subscribers, f.connected)).collect::<Vec<_>>(), vec![("hyperliquid", 1, 1, true), ("lighter", 1, 1, true)]);
    assert_eq!((mock.hl_conns.load(Ordering::SeqCst), mock.lt_conns.load(Ordering::SeqCst)), (1, 1));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchers_share_one_connection_and_a_new_market_rebuilds_the_feed() {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let (a, b, p1, p2) = {
        let mut s = store.lock();
        let p1 = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 10);
        (new_strategy(&mut s, "A", &[p1]), new_strategy(&mut s, "B", &[p1]), p1, p2)
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.refresh_strategy(a).await.unwrap();
    wait_for("A 连上", 15, || rt.snapshot(a).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.a.connected && s.pairs[0].view.b.connected)).await;
    // B 观察同一个对：不会新开连接，并且（晚加入）立刻就是连着的
    rt.refresh_strategy(b).await.unwrap();
    wait_for("B 连上", 15, || rt.snapshot(b).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.a.connected && s.pairs[0].view.b.bid.is_some())).await;
    tokio::time::sleep(Duration::from_millis(800)).await; // 给“误重建”留出发生的时间
    assert_eq!((mock.hl_conns.load(Ordering::SeqCst), mock.lt_conns.load(Ordering::SeqCst)), (1, 1), "同一批市场的第二个观察者不能触发重建");
    let f = rt.feeds();
    assert_eq!(f.iter().map(|x| (x.venue, x.subscribers)).collect::<Vec<_>>(), vec![("hyperliquid", 2), ("lighter", 2)]);

    // B 再加一个对：feed 的订阅集合变了 → 重建，新连接订阅两个币；A 也经历一次断线重连，然后恢复
    {
        let mut s = store.lock();
        s.set_strategy_watch(b, &[(p1, "24x7".into()), (p2, "24x7".into())]).unwrap();
    }
    assert_eq!(rt.refresh_strategy(b).await.unwrap(), 2);
    wait_for("HL 用新的订阅集合重建了连接", 15, || (mock.hl_conns.load(Ordering::SeqCst) == 2 && mock.hl_coins.lock().last().is_some_and(|c| c.len() == 2)).then_some(())).await;
    let sb = wait_for("B 的两个对都有盘口", 15, || rt.snapshot(b).filter(|s| s.pairs.len() == 2 && s.pairs.iter().all(|p| p.view.a.connected && p.view.a.bid.is_some() && p.view.b.bid.is_some()))).await;
    assert_eq!(sb.pairs.iter().map(|p| p.view.symbol.as_str()).collect::<Vec<_>>(), vec!["NVDA", "AAPL"]);
    wait_for("A 重连后恢复", 15, || rt.snapshot(a).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.a.connected && s.pairs[0].view.b.connected && s.pairs[0].view.a.bid.is_some())).await;
    let _ = p2;

    // 停掉 A、B 之后 feed 都收缩到没有订阅者
    rt.stop_strategy(a);
    rt.stop_strategy(b);
    wait_for("feed 释放", 10, || rt.feeds().iter().all(|f| f.subscribers == 0).then_some(())).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lighter_nonce_gap_makes_the_engine_ask_for_a_resubscribe() {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let sid = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        new_strategy(&mut s, "gap", &[p])
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.refresh_strategy(sid).await.unwrap();
    wait_for("连上", 15, || rt.snapshot(sid).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.b.connected && s.pairs[0].view.b.bid.is_some())).await;
    assert_eq!(mock.lt_resubs.load(Ordering::SeqCst), 0);

    // mock 故意发一条 nonce 对不上的增量 → 引擎发现断档 → 经 hub 路由回 Lighter feed → 取消订阅再订阅
    mock.lt_gap_armed.store(true, Ordering::SeqCst);
    wait_for("mock 收到了重订（取消订阅后又订阅）", 15, || (mock.lt_resubs.load(Ordering::SeqCst) >= 1).then_some(())).await;
    let s = wait_for("重订后恢复同步", 15, || rt.snapshot(sid).filter(|s| !s.pairs.is_empty() && s.engine.resync_requests >= 1 && s.engine.lighter_gaps >= 1 && s.pairs[0].view.b.bid.is_some())).await;
    assert!(s.engine.lighter_gaps >= 1);
    assert_eq!(mock.lt_conns.load(Ordering::SeqCst), 1, "重订是在同一条连接上做的，不是重连");
    rt.shutdown();
}

/// 回归：策略的监控（这里按 24x7 关注）和 Bot（同一个对按 nyse 跑）同时在跑时，它们曾经往 `spread_bars` 的同一行写，
/// 谁后写谁赢，SNDK 的历史曲线在 24X7 和 PRE / RTH / POST 两套估计之间来回跳。现在同一个对同一时刻只有一个来源写。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_monitor_and_a_bot_on_the_same_pair_do_not_overwrite_each_others_bars() {
    let (base, _mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let (sid, bot, pid) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let sid = new_strategy(&mut s, "p", &[p]); // 监控按 24x7 关注
        let paper = serde_json::json!({"hl_latency_ms": 50, "lighter_latency_ms": 50, "jitter_ms": 0});
        let nb = moi_store::NewBot { name: "b".into(), note: String::new(), strategy_id: sid, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: paper.to_string(), hedge_cfg_json: String::new() };
        let bot = s.create_bot(&nb, &[(p, "nyse".to_string(), true)], 1).unwrap().id; // Bot 按 nyse 跑
        (sid, bot, p)
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.refresh_strategy(sid).await.unwrap();
    rt.start_bot(bot).await.unwrap();
    wait_for("价差 bar 落库", 40, || (store.lock().spread_bars(pid, 0, i64::MAX / 2, 5000).unwrap().len() >= 1).then_some(())).await;
    // 前提：Bot 的引擎确实在按 nyse 跑（它的时段标签绝不会是 24X7），而且已经有行情；再等一个 bar 周期，让它的 bar 也有机会落库。
    // 没有这个前提，这个测试什么都证明不了（改回“谁都能写”时它必须失败，见提交说明里的变异检查）
    let b = wait_for("Bot 的引擎有了行情", 15, || rt.bot_snapshot(bot).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.a.bid.is_some())).await;
    assert_ne!(b.pairs[0].view.session, "24X7", "Bot 这个对应当按 nyse 跑：{}", b.pairs[0].view.session);
    tokio::time::sleep(Duration::from_secs(8)).await;
    let sessions: std::collections::BTreeSet<String> = store.lock().spread_bars(pid, 0, i64::MAX / 2, 5000).unwrap().into_iter().map(|b| b.session).collect();
    assert_eq!(sessions.iter().cloned().collect::<Vec<_>>(), vec!["24X7".to_string()], "只应该有监控（24X7）的 bar，Bot 的 bar 不能掺进来：{sessions:?}");
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bars_and_estimator_state_are_persisted_and_params_hot_apply() {
    let (base, _mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let (sid, pid) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        (new_strategy(&mut s, "p", &[p]), p)
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.refresh_strategy(sid).await.unwrap();
    // 5 秒 bar 落库（引擎每 5 秒聚合一根，落库线程每秒冲一次）
    wait_for("价差 bar 落库", 25, || {
        let n = store.lock().spread_bars(pid, 0, i64::MAX / 2, 5000).unwrap().len();
        (n >= 1).then_some(())
    })
    .await;
    let bars = store.lock().spread_bars(pid, 0, i64::MAX / 2, 5000).unwrap();
    assert_eq!(bars[0].session, "24X7");
    assert!(bars[0].x_mid_bp.is_some());
    // 单位回归：落库的时间戳必须是毫秒（接口、保留期清理都按毫秒）。曾经把引擎的“秒”原样落库，
    // 结果按时间范围查不到任何 bar，保留期清理还会把它们全当成过期删掉。
    let now = moi_core::now_wall_ms();
    assert!((now - bars[0].ts_bucket).abs() < 60_000, "bar 时间戳 {} 不是毫秒（现在 {now}）", bars[0].ts_bucket);
    assert_eq!(bars[0].ts_bucket % 5000, 0, "5 秒一格");
    let in_range = store.lock().spread_bars(pid, now - 120_000, now + 10_000, 600).unwrap();
    assert!(!in_range.is_empty(), "按最近两分钟的毫秒范围必须能查到刚写的 bar");
    // 保留期清理：7 天前的才删，刚写的不能被删
    assert_eq!(store.lock().prune_spread_bars(now - 7 * 24 * 3_600_000).unwrap(), 0);

    // 热更新：u_usd 立刻生效（快照里的 qty 随之变），需重启的参数列为待重启
    let before = rt.snapshot(sid).unwrap();
    let q0 = before.pairs[0].view.notional_usd;
    let mut newp = ParamSet::template();
    newp.strategy.u_usd = 1000.0;
    newp.strategy.hl_a_s = 45.0;
    rt.on_params_applied(sid, 2, newp);
    let after = wait_for("新版本参数生效", 15, || rt.snapshot(sid).filter(|s| s.version == 2)).await;
    assert_eq!(after.pending_restart, vec!["strategy.hl_a_s".to_string()]);
    wait_for("名义额跟着 u_usd 变大", 15, || rt.snapshot(sid).filter(|s| !s.pairs.is_empty() && s.pairs[0].view.notional_usd > q0 * 1.5)).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_feed_task_that_dies_is_revived_and_subscribers_see_the_gap() {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let sid = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        new_strategy(&mut s, "t", &[p])
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.refresh_strategy(sid).await.unwrap();
    wait_for("两边连上", 15, || rt.snapshot(sid).filter(|s| s.pairs.first().is_some_and(|p| p.view.a.connected && p.view.b.connected))).await;
    assert_eq!(rt.hub().revive_dead(), 0, "都活着：什么都不用做");
    assert_eq!(mock.hl_conns.load(Ordering::SeqCst), 1);

    // 任务意外死掉（比如解析时 panic）：看门狗发现并重建，订阅者重新收到行情
    rt.hub().debug_abort_feeds();
    wait_for("任务已结束", 5, || (rt.hub().revive_dead() > 0).then_some(())).await;
    wait_for("重新连上", 15, || (mock.hl_conns.load(Ordering::SeqCst) >= 2 && mock.lt_conns.load(Ordering::SeqCst) >= 2).then_some(())).await;
    wait_for("盘口恢复", 15, || rt.snapshot(sid).filter(|s| s.pairs.first().is_some_and(|p| p.view.a.connected && p.view.b.connected && p.view.a.bid.is_some()))).await;
    assert_eq!(rt.hub().revive_dead(), 0);
    rt.shutdown();
}
