//! Bot（纸面）端到端测试：本地 mock 交易所的真实 WebSocket 行情 → hub → 引擎 → 交易核心 → 模拟交易所。

mod common;

use common::*;
use moi_runtime::{BotCmd, BotError, Runtime};
use moi_store::Store;
use moi_strategy::Calendar;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// 等 Bot 的某个快照条件成立
async fn bot_when<F: Fn(&moi_runtime::BotSnapshot) -> bool>(rt: &Runtime, id: i64, what: &str, secs: u64, f: F) -> Arc<moi_runtime::BotSnapshot> {
    wait_for(what, secs, || rt.bot_snapshot(id).filter(|s| f(s))).await
}

fn lots(s: &moi_runtime::BotSnapshot) -> usize {
    s.trading.as_ref().map_or(0, |t| t.lots.len())
}

async fn env() -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, String) {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    (store, rt, mock, base)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paper_bot_opens_on_a_spread_and_takes_profit_when_it_converges_and_logs_events() {
    let (store, rt, mock, base) = env().await;
    let (bid, pid) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        (make_bot(&mut s, "paper-1", st, &[p]), p)
    };
    rt.start_bot(bid).await.unwrap();
    // 以暂停启动：预热完也不会自己开仓
    let s = bot_when(&rt, bid, "预热完成", 25, |s| s.pairs.first().is_some_and(|p| p.view.warmed && p.view.a.bid.is_some() && p.view.b.bid.is_some())).await;
    assert!(s.paused, "Bot 必须以暂停启动");
    assert_eq!((s.state, s.kill.as_str(), lots(&s)), ("running", "None", 0));
    assert_eq!(rt.bot_snapshot(bid).unwrap().pairs[0].market_pair_id, pid);

    // 价差打开但还在暂停：不开仓
    *mock.hl_offset_bp.lock() = 30.0;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(lots(&rt.bot_snapshot(bid).unwrap()), 0, "暂停中不能开仓");

    // 恢复交易 → 开一个 lot（卖 HL 买 Lighter），两腿都成交
    rt.resume_bot(bid).await.unwrap();
    let s = bot_when(&rt, bid, "开出一个 lot", 25, |s| lots(s) == 1).await;
    let t = s.trading.as_ref().unwrap();
    assert!(!s.paused && s.notional_usd > 100.0, "{:?}", (s.paused, s.notional_usd));
    assert_eq!(t.lots[0].dir, "+", "HL 比 Lighter 贵 → 卖 HL 买 Lighter");
    assert!(t.lots[0].entry_edge_bp > 15.0, "入场边际 {}", t.lots[0].entry_edge_bp);

    // 价差收敛 → 止盈平仓，已实现盈亏为正
    *mock.hl_offset_bp.lock() = 0.0;
    let s = bot_when(&rt, bid, "止盈平仓", 30, |s| lots(s) == 0 && s.trading.as_ref().is_some_and(|t| t.stats.completed >= 1 && t.realized_total_usd != 0.0)).await;
    assert!(s.trading.as_ref().unwrap().realized_total_usd > 0.0, "收敛后应当盈利：{}", s.trading.as_ref().unwrap().realized_total_usd);

    // 事件落库（落库线程每秒冲一次）：能看到启动、开仓、成交、平仓
    let kinds = wait_for("事件落库", 10, || {
        let ev = store.lock().bot_events(bid, None, None, 200).unwrap();
        let k: Vec<String> = ev.iter().map(|e| e.kind.clone()).collect();
        (k.contains(&"LotClosed".to_string())).then_some(k)
    })
    .await;
    for want in ["Control", "LotOpened", "Fill", "LotClosed"] {
        assert!(kinds.iter().any(|k| k == want), "缺少 {want} 事件：{kinds:?}");
    }
    // 事件内容是完整 JSON，kind 是变体名
    let closed = store.lock().bot_events_of_kind(bid, "LotClosed", 0, 10).unwrap();
    let v: serde_json::Value = serde_json::from_str(&closed[0].json).unwrap();
    assert!(v["LotClosed"]["closed"]["net_usd"].as_f64().unwrap() > 0.0, "{v}");

    // 停止：释放占用，desired_running 复位
    let out = rt.stop_bot(bid, true).await.unwrap();
    assert!(out.flat);
    assert!(store.lock().pair_claims().unwrap().is_empty());
    assert!(!store.lock().get_bot(bid).unwrap().unwrap().desired_running);
    assert!(!rt.bot_running(bid));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_kill_blocks_resume_survives_a_restart_and_clears() {
    let (store, rt, _mock, base) = env().await;
    let bid = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_bot(&mut s, "k", st, &[p])
    };
    rt.start_bot(bid).await.unwrap();
    bot_when(&rt, bid, "启动", 15, |s| !s.pairs.is_empty()).await;

    // kill L1：落库、扇出；恢复被拒并说明原因
    rt.set_kill(1).await.unwrap();
    bot_when(&rt, bid, "kill 生效", 10, |s| s.kill == "L1").await;
    assert_eq!(store.lock().get_risk_settings().unwrap().unwrap().kill_level, 1);
    match rt.resume_bot(bid).await {
        Err(BotError::Invalid(m)) => assert!(m.contains("kill"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(rt.bot_snapshot(bid).unwrap().paused);

    // “重启”：停掉再启动，kill 仍然生效（不会因为重启悄悄解除），而且还是暂停
    rt.stop_bot(bid, false).await.unwrap();
    rt.init_risk().await.unwrap();
    rt.start_bot(bid).await.unwrap();
    let s = bot_when(&rt, bid, "重启后 kill 仍在", 10, |s| s.kill == "L1").await;
    assert!(s.paused);

    // 解除 kill 之后才能恢复
    rt.clear_kill().await.unwrap();
    bot_when(&rt, bid, "kill 解除", 10, |s| s.kill == "None").await;
    rt.resume_bot(bid).await.unwrap();
    bot_when(&rt, bid, "恢复交易", 10, |s| !s.paused).await; // 应答先于快照发布，所以要等快照更新
    assert_eq!(store.lock().get_risk_settings().unwrap().unwrap().kill_level, 0);
    // pause_all 暂停所有运行中的 Bot
    assert_eq!(rt.pause_all(), 1);
    bot_when(&rt, bid, "全部暂停", 10, |s| s.paused).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pair_can_only_belong_to_one_running_bot() {
    let (store, rt, _mock, base) = env().await;
    let (a, b, c) = {
        let mut s = store.lock();
        let (p1, p2) = (make_pair(&mut s, &base, "io:NVDA", 15), make_pair(&mut s, &base, "io:AAPL", 10));
        let st = fast_strategy(&mut s, "t");
        (make_bot(&mut s, "A", st, &[p1, p2]), make_bot(&mut s, "B", st, &[p2]), make_bot(&mut s, "C", st, &[]))
    };
    rt.start_bot(a).await.unwrap();
    assert!(matches!(rt.start_bot(a).await, Err(BotError::AlreadyRunning)));
    // B 要的 p2 被运行中的 A 占着：拒绝，并说出是谁
    match rt.start_bot(b).await {
        Err(BotError::PairClaimed(v)) => assert_eq!(v.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), vec!["A"]),
        other => panic!("{other:?}"),
    }
    assert!(!rt.bot_running(b) && !store.lock().get_bot(b).unwrap().unwrap().desired_running);
    // 没有匹配对的 Bot 起不来
    assert!(matches!(rt.start_bot(c).await, Err(BotError::Invalid(_))));
    // A 停止后，B 就能起来；停掉之后占用释放
    rt.stop_bot(a, false).await.unwrap();
    rt.start_bot(b).await.unwrap();
    assert_eq!(store.lock().pair_claims().unwrap().len(), 1);
    rt.stop_bot(b, false).await.unwrap();
    assert!(store.lock().pair_claims().unwrap().is_empty());
    assert!(matches!(rt.stop_bot(b, false).await, Err(BotError::NotRunning)));
    assert!(matches!(rt.start_bot(9999).await, Err(BotError::NotFound)));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_total_notional_limit_counts_every_running_bot() {
    let (store, rt, mock, base) = env().await;
    let (a, b) = {
        let mut s = store.lock();
        let (p1, p2) = (make_pair(&mut s, &base, "io:NVDA", 15), make_pair(&mut s, &base, "io:AAPL", 10));
        let st = fast_strategy(&mut s, "t");
        (make_bot(&mut s, "A", st, &[p1]), make_bot(&mut s, "B", st, &[p2]))
    };
    // 全局总名义额上限 700：一个 500 美元的 lot 就占了大半，第二个 Bot 再开 500 会超
    let mut limits = rt.risk_state().limits;
    limits.max_pair_notional_usd = 700.0;
    limits.max_total_notional_usd = 700.0;
    rt.on_risk_applied(limits, 2);
    rt.start_bot(a).await.unwrap();
    rt.start_bot(b).await.unwrap();
    for id in [a, b] {
        bot_when(&rt, id, "预热", 25, |s| s.pairs.first().is_some_and(|p| p.view.warmed)).await;
    }
    *mock.hl_offset_bp.lock() = 30.0;
    // 只恢复 A：它开出第一个 lot
    rt.resume_bot(a).await.unwrap();
    bot_when(&rt, a, "A 开仓", 25, |s| lots(s) == 1).await;
    // 等跨 Bot 敞口汇总（每秒一次）推到 B，再恢复 B：它自己是空仓，但全局已经占了 ~500
    tokio::time::sleep(Duration::from_millis(2500)).await;
    rt.resume_bot(b).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let sb = rt.bot_snapshot(b).unwrap();
    assert_eq!(lots(&sb), 0, "全局总名义额已经被 A 占了大半，B 不能再开：{:?}", sb.trading.as_ref().map(|t| &t.stats));
    assert!(sb.pairs[0].view.tradable_plus, "B 这边的价差机会是真的存在的（被风控挡住，不是没有机会）");
    // A 平仓后（价差收敛）B 才有空间；这里只验证 A 还在、B 仍被挡
    assert_eq!(lots(&rt.bot_snapshot(a).unwrap()), 1);
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn template_params_hot_apply_to_running_bots() {
    let (store, rt, _mock, base) = env().await;
    let (bid, sid) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        (make_bot(&mut s, "h", st, &[p]), st)
    };
    rt.start_bot(bid).await.unwrap();
    let s0 = bot_when(&rt, bid, "启动", 15, |s| !s.pairs.is_empty()).await;
    let n0 = s0.pairs[0].view.notional_usd;
    let mut p = moi_trader::hotparams::ParamSet::template();
    p.strategy.warmup_samples = 5;
    p.strategy.warmup_rth_secs = 3.0;
    p.strategy.u_usd = 1000.0; // 热
    p.strategy.hl_a_s = 45.0; // 需重启
    rt.on_params_applied(sid, 2, p);
    let s = bot_when(&rt, bid, "新参数生效", 10, |s| s.version == 2).await;
    assert_eq!(s.pending_restart, vec!["strategy.hl_a_s".to_string()]);
    bot_when(&rt, bid, "单层名义额变大", 10, |s| s.pairs[0].view.notional_usd > n0 * 1.5).await;
    // 全局风控限额推给 Bot：快照里的交易核心用上新限额（这里用单品种上限间接验证：压到很小）
    let mut l = rt.risk_state().limits;
    l.max_pair_notional_usd = 1.0;
    l.max_total_notional_usd = 1.0;
    rt.on_risk_applied(l, 3);
    assert_eq!(rt.risk_state().version, 3);
    // 控制命令：解冻 / 停用对未知匹配对不会 panic
    rt.bot_cmd(bid, BotCmd::Unfreeze(424242)).unwrap();
    rt.bot_cmd(bid, BotCmd::DisablePair(424242)).unwrap();
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pair_marked_unhealthy_in_the_catalog_is_disabled_for_running_bots() {
    let (store, rt, _mock, base) = env().await;
    let (bid, p1, p2) = {
        let mut s = store.lock();
        let p1 = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        let st = fast_strategy(&mut s, "t");
        (make_bot(&mut s, "b", st, &[p1]), p1, p2)
    };
    // 没有运行中的 Bot：什么都不做
    assert!(rt.disable_unhealthy_pairs().await.is_empty());
    rt.start_bot(bid).await.unwrap();
    bot_when(&rt, bid, "启动", 15, |s| !s.pairs.is_empty()).await;
    // 一切正常：不动
    assert!(rt.disable_unhealthy_pairs().await.is_empty());
    // 在目录里把它标成黑名单；另一个没人用的匹配对也标成暂缓（不该被碰）
    {
        let s = store.lock();
        s.update_pair(p1, &moi_store::PairPatch { symbol: None, note: None, state: Some("blacklisted".into()) }, 5).unwrap();
        s.update_pair(p2, &moi_store::PairPatch { symbol: None, note: None, state: Some("paused".into()) }, 5).unwrap();
    }
    let r = rt.disable_unhealthy_pairs().await;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, p1);
    assert!(r[0].1.contains("黑名单"), "{}", r[0].1);
    // 落库（界面「停用的匹配对」里能看到原因），并且只停了用着的那一个
    let states = store.lock().list_pair_states().unwrap();
    assert_eq!(states.iter().map(|d| d.market_pair_id).collect::<Vec<_>>(), vec![p1]);
    assert!(states[0].reason.contains("目录检查"));
    // 幂等：已经停用的不会反复停用；Bot 事件里留了说明
    assert!(rt.disable_unhealthy_pairs().await.is_empty());
    wait_for("事件落库", 10, || store.lock().bot_events(bid, None, None, 100).unwrap().iter().any(|e| e.json.contains("已自动全局停用")).then_some(())).await;
    // 手动重新启用之后，只要目录里还是黑名单，下一轮检查会再次停用（不会悄悄放行）
    rt.set_pair_disabled(p1, false, String::new()).await.unwrap();
    assert_eq!(rt.disable_unhealthy_pairs().await.len(), 1);
    // 目录里改回启用：重新启用后不再被停用
    store.lock().update_pair(p1, &moi_store::PairPatch { symbol: None, note: None, state: Some("active".into()) }, 6).unwrap();
    rt.set_pair_disabled(p1, false, String::new()).await.unwrap();
    assert!(rt.disable_unhealthy_pairs().await.is_empty());
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_sizing_survives_template_and_global_risk_updates_and_restart() {
    let (store, rt, _mock, base) = env().await;
    let (sid, bid) = {
        let mut s = store.lock();
        let pair = make_pair(&mut s, &base, "io:NVDA", 15);
        let sid = fast_strategy(&mut s, "template");
        let bid = make_bot(&mut s, "sized", sid, &[pair]);
        s.update_bot(bid, &moi_store::BotPatch { sizing_json: Some(r#"{"leverage":5,"max_order_usd":100,"max_position_usd":300}"#.into()), ..Default::default() }, 1).unwrap();
        (sid, bid)
    };
    rt.start_bot(bid).await.unwrap();
    let s = bot_when(&rt, bid, "Bot 独立金额", 15, |s| s.pairs.first().is_some_and(|p| p.view.notional_usd > 90.0)).await;
    assert!(s.pairs[0].view.notional_usd <= 100.01);
    let mut params = moi_trader::hotparams::ParamSet::template();
    params.strategy.u_usd = 5000.0;
    params.trade.size_grid_max = 8;
    rt.on_params_applied(sid, 2, params);
    let s = bot_when(&rt, bid, "模板更新", 15, |s| s.version == 2).await;
    assert!(s.pairs[0].view.notional_usd <= 100.01, "模板不能覆盖 Bot 金额");
    let mut risk = rt.risk_state().limits;
    risk.max_total_notional_usd = 100_000.0;
    rt.on_risk_applied(risk, 2);
    rt.stop_bot(bid, false).await.unwrap();
    rt.start_bot(bid).await.unwrap();
    let s = bot_when(&rt, bid, "重启仍用 Bot 金额", 15, |s| s.pairs.first().is_some_and(|p| p.view.notional_usd > 90.0)).await;
    assert!(s.pairs[0].view.notional_usd <= 100.01);
    rt.shutdown();
}
