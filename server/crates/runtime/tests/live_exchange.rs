//! 实盘 Bot 整条链路：真实的 `LiveGateways`（HTTP 签名下单、Lighter 私有订单流、持仓轮询）接一个**有状态的 mock 交易所**
//! （成交会改持仓，Lighter 的成交经私有订单流推回）。覆盖：开仓 / 平仓、lot 与意图序号落库、重启恢复、
//! kill L3 经网关发 reduce-only 平仓、对冲腿被拒时守护回滚。
//!
//! **没有任何测试碰过真实交易所。**

mod common;

use common::*;
use moi_runtime::{LiveCfg, Runtime};
use moi_store::{BotLiveInput, NewAccount, Store};
use moi_strategy::Calendar;
use parking_lot::Mutex;
use std::sync::atomic::Ordering;
use std::sync::Arc;

async fn env() -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, String, i64) {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    rt.configure_live(LiveCfg { allow: true, ..LiveCfg::default() });
    // Bot + 实盘配置（试用期计数 / 意图序号都挂在它的账户上）
    let bot = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        let bot = make_live_bot(&mut s, "live", st, &[p], "e1");
        let acct = |s: &mut Store, ex: &str, label: &str| s.create_account(None, &NewAccount { exchange: ex.into(), label: label.into(), network: "mainnet".into(), rest_url: None, enabled: true, notes: String::new(), params_json: "{}".into() }, &[], 1).unwrap();
        let (hl, lt) = (acct(&mut s, "hyperliquid", "hl"), acct(&mut s, "lighter", "lt"));
        s.put_bot_live(bot, &BotLiveInput { hl_account_id: hl, lt_account_id: lt, lt_tier: "standard".into(), key_open: 4, key_guard: 5, leverage: 3, set_leverage: false }, 1).unwrap();
        bot
    };
    (store, rt, mock, base, bot)
}

fn lots(s: &moi_runtime::BotSnapshot) -> usize {
    s.trading.as_ref().map_or(0, |t| t.lots.len())
}

async fn bot_when<F: Fn(&moi_runtime::BotSnapshot) -> bool>(rt: &Runtime, id: i64, what: &str, secs: u64, f: F) -> Arc<moi_runtime::BotSnapshot> {
    wait_for(what, secs, || rt.bot_snapshot(id).filter(|s| f(s))).await
}

/// 启动实盘 Bot，等预热完成和两条私有流连上
async fn start_and_warm(rt: &Runtime, bot: i64, base: &str, intent_base: u64) -> Arc<moi_live::GwHealth> {
    let (att, health) = live_attach(base, intent_base, false).await;
    rt.start_bot_live(bot, att).await.unwrap();
    bot_when(rt, bot, "预热完成", 30, |s| s.pairs.first().is_some_and(|p| p.view.warmed && p.view.a.bid.is_some() && p.view.b.bid.is_some())).await;
    let h = health.clone();
    wait_for("Lighter 私有订单流连上", 15, move || h.lighter_stream_up.load(Ordering::Relaxed).then_some(())).await;
    health
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_round_trip_through_the_real_gateways_is_persisted_end_to_end() {
    let (store, rt, mock, base, bot) = env().await;
    start_and_warm(&rt, bot, &base, 5_000_000).await;
    let s = rt.bot_snapshot(bot).unwrap();
    assert!(s.paused && s.live.as_ref().is_some_and(|l| l.startup_issues.is_empty() && !l.probation), "{:?}", s.live);

    // 价差打开 → 恢复交易 → 开一个 lot：卖 HL、买 Lighter，两腿都在交易所成交
    *mock.hl_offset_bp.lock() = 30.0;
    rt.resume_bot(bot).await.unwrap();
    bot_bot(&rt, bot, "开出一个 lot").await;
    let (hl, lt) = (*mock.hl_pos.lock(), *mock.lt_pos.lock());
    assert!(hl < 0.0 && lt > 0.0 && (hl + lt).abs() < 1e-9, "两腿应当对冲：HL {hl} Lighter {lt}");
    // 发出去的是签名过的真实请求：HL 的 order 动作带 cloid，Lighter 走 sendTx；序号从 intent_base 起
    {
        let acts = mock.hl_actions.lock();
        let order = acts.iter().find(|a| a["action"]["type"] == "order").expect("HL 下单请求");
        assert!(order["signature"]["r"].as_str().unwrap().starts_with("0x"));
        assert_eq!(order["action"]["orders"][0]["r"], false);
        let cloid = order["action"]["orders"][0]["c"].as_str().unwrap();
        let cid = moi_core::trade::ClientId::from_hl(u128::from_str_radix(cloid.trim_start_matches("0x"), 16).unwrap()).unwrap();
        assert!(cid.intent > 5_000_000, "意图序号必须从启动时保留的起点之后开始：{}", cid.intent);
    }
    assert!(!mock.lt_orders.lock().is_empty());
    // lot 落库（重启恢复要靠它）
    wait_for("lot 落库", 10, || store.lock().get_bot_lots(bot).unwrap().filter(|(_, j)| j.contains("entry_edge_bp")).map(|_| ())).await;

    // 价差收敛 → 止盈平仓：reduce-only 平掉两腿，持仓回零
    *mock.hl_offset_bp.lock() = 0.0;
    let s = bot_when(&rt, bot, "止盈平仓", 40, |s| lots(s) == 0 && s.trading.as_ref().is_some_and(|t| t.stats.completed >= 1 && t.realized_total_usd != 0.0)).await;
    assert_eq!(s.trading.as_ref().unwrap().stats.lots_closed, 1);
    wait_for("两腿持仓回零", 10, || ((*mock.hl_pos.lock()).abs() < 1e-9 && (*mock.lt_pos.lock()).abs() < 1e-9).then_some(())).await;
    assert!(mock.hl_actions.lock().iter().any(|a| a["action"]["orders"][0]["r"] == true), "平仓必须是 reduce-only");
    // 试用期计数、lot 清空、意图序号高水位都落了库
    wait_for("来回数落库", 10, || store.lock().get_bot_live(bot).unwrap().filter(|l| l.round_trips == 1).map(|_| ())).await;
    wait_for("lot 清空落库", 10, || store.lock().get_bot_lots(bot).unwrap().filter(|(_, j)| j.trim() == "[]").map(|_| ())).await;
    // 下一次启动的起点一定在这次用过的序号之上（高水位只升不降）
    wait_for("高水位已记录", 10, || {
        let base = store.lock().reserve_intent_base(2, moi_core::now_wall_ms()).unwrap();
        (base > 6_000_000).then_some(())
    })
    .await;

    let out = rt.stop_bot(bot, true).await.unwrap();
    assert!(out.flat);
    rt.shutdown();
}

async fn bot_bot(rt: &Runtime, bot: i64, what: &str) {
    bot_when(rt, bot, what, 40, |s| lots(s) == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_restart_restores_lots_and_kill_l3_flattens_through_the_gateway() {
    let (store, rt, mock, base, bot) = env().await;
    start_and_warm(&rt, bot, &base, 5_000_000).await;
    *mock.hl_offset_bp.lock() = 30.0;
    rt.resume_bot(bot).await.unwrap();
    bot_bot(&rt, bot, "开出一个 lot").await;
    wait_for("lot 落库", 10, || store.lock().get_bot_lots(bot).unwrap().filter(|(_, j)| j.contains("entry_edge_bp")).map(|_| ())).await;
    *mock.hl_offset_bp.lock() = 0.0;
    // 立刻停止、不平仓（hold）：持仓留在交易所，lot 留在库里
    let out = rt.stop_bot(bot, false).await.unwrap();
    assert!(!out.flat && out.open_lots == 1);
    assert!((*mock.hl_pos.lock()).abs() > 0.0 && (*mock.lt_pos.lock()).abs() > 0.0);

    // 重启：新的网关从交易所拉到真实持仓，库里的 lot 被恢复，启动对账通过（不会被当成“来历不明”冻结）
    let (att, _h) = live_attach(&base, 7_000_000, false).await;
    assert_eq!(att.positions.iter().filter(|p| p.size.0 != 0).count(), 2, "启动快照里两所都有持仓");
    rt.start_bot_live(bot, att).await.unwrap();
    let s = bot_when(&rt, bot, "lot 已恢复", 20, |s| lots(s) == 1 && s.live.is_some()).await;
    let l = s.live.as_ref().unwrap();
    assert!(l.startup_issues.is_empty(), "{:?}", l.startup_issues);
    assert!(!s.trading.as_ref().unwrap().lanes[0].frozen && s.paused);

    // 全局 kill L3：经网关发 reduce-only IOC 平仓，两腿回零，lot 清空
    rt.set_kill(3).await.unwrap();
    bot_when(&rt, bot, "kill 平仓", 40, |s| lots(s) == 0).await;
    wait_for("两腿持仓回零", 10, || ((*mock.hl_pos.lock()).abs() < 1e-9 && (*mock.lt_pos.lock()).abs() < 1e-9).then_some(())).await;
    assert!(mock.hl_actions.lock().iter().rev().take(3).any(|a| a["action"]["orders"][0]["r"] == true));
    assert!(mock.lt_orders.lock().iter().any(|o| o["ReduceOnly"] == 1));
    // 新一次启动的意图序号确实从更大的起点开始（没有复用旧序号）
    let max_intent = {
        let acts = mock.hl_actions.lock();
        acts.iter().filter(|a| a["action"]["type"] == "order").filter_map(|a| a["action"]["orders"][0]["c"].as_str()).filter_map(|c| u128::from_str_radix(c.trim_start_matches("0x"), 16).ok()).filter_map(moi_core::trade::ClientId::from_hl).map(|c| c.intent).max().unwrap()
    };
    assert!(max_intent > 7_000_000, "重启之后的订单序号必须在新起点之上：{max_intent}");
    rt.stop_bot(bot, false).await.unwrap();
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_the_second_leg_keeps_being_rejected_the_guard_gives_up_freezes_and_alerts_instead_of_thrashing() {
    let (store, rt, mock, base, bot) = env().await;
    start_and_warm(&rt, bot, &base, 5_000_000).await;
    mock.lt_reject.store(true, Ordering::SeqCst); // Lighter 一律拒单
    *mock.hl_offset_bp.lock() = 30.0;
    rt.resume_bot(bot).await.unwrap();
    // HL 腿成交，Lighter 腿被拒：守护尝试补 Lighter，反复被拒后重试用尽
    let s = bot_when(&rt, bot, "守护冻结", 40, |s| s.trading.as_ref().is_some_and(|t| !t.frozen.is_empty())).await;
    let t = s.trading.as_ref().unwrap();
    assert!(t.stats.guard_orders >= 1 && t.stats.rejects >= 3, "{:?}", t.stats);
    // 设计就是“冻结并告警，交给人处理”，不是自动回滚：敞口还在，但必须在界面上看得见、并且没人再去碰它
    assert!(t.lanes[0].frozen && t.positions[0].frozen);
    assert!(t.positions[0].net.abs() > 1.0, "未对冲的敞口必须如实显示出来：{:?}", t.positions[0]);
    assert!((*mock.hl_pos.lock() + *mock.lt_pos.lock()).abs() > 1.0);
    // 反复被拒：自动暂停，不会再开新仓
    let s = bot_when(&rt, bot, "拒单后自动暂停", 20, |s| s.paused).await;
    assert_eq!(lots(&s), 0);
    wait_for("P0 告警和守护事件落库", 10, || {
        let ev = store.lock().bot_events(bot, None, None, 500).unwrap();
        (ev.iter().any(|e| e.kind == "GuardFreeze") && ev.iter().any(|e| e.kind == "GuardOrder") && ev.iter().any(|e| e.json.contains("已自动暂停"))).then_some(())
    })
    .await;
    // 冻结之后不再下任何单（不会越补越乱）
    let (hl_n, lt_n) = (mock.hl_actions.lock().len(), mock.lt_orders.lock().len());
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert_eq!((mock.hl_actions.lock().len(), mock.lt_orders.lock().len()), (hl_n, lt_n), "冻结的 (lane, 品种) 不能再有任何下单");
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutting_down_flattens_running_live_bots_first() {
    let (_store, rt, mock, base, bot) = env().await;
    start_and_warm(&rt, bot, &base, 5_000_000).await;
    *mock.hl_offset_bp.lock() = 30.0;
    rt.resume_bot(bot).await.unwrap();
    bot_bot(&rt, bot, "开出一个 lot").await;
    assert!((*mock.hl_pos.lock()).abs() > 0.0 && (*mock.lt_pos.lock()).abs() > 0.0);
    // 进程退出前：先平仓再停——交易所上不能留着没人盯的真实持仓
    *mock.hl_offset_bp.lock() = 0.0;
    let r = rt.stop_all_live().await;
    assert_eq!(r, vec![(bot, true)]);
    assert!((*mock.hl_pos.lock()).abs() < 1e-9 && (*mock.lt_pos.lock()).abs() < 1e-9, "HL {} Lighter {}", mock.hl_pos.lock(), mock.lt_pos.lock());
    assert!(rt.running_live_bots().is_empty());
    assert!(rt.stop_all_live().await.is_empty(), "没有实盘 Bot 时什么都不做");
    rt.shutdown();
}
