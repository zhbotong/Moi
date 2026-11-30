//! 实盘 Bot 的运行时测试（脚本化网关）：闸门、钳制、启动对账冻结、自动暂停、恢复前提。
//! 整条链路接真实的 `LiveGateways` + mock 交易所的测试在 `live_exchange.rs`。
//!
//! **没有任何测试碰过真实交易所。**

mod common;

use common::*;
use moi_core::trade::{AlertLevel, Command, LaneId, MarginView, OrderEvent, OrderEventKind, PositionUpdate};
use moi_core::{Qty, Venue};
use moi_live::GwHealth;
use moi_runtime::{BotCmd, BotError, LaneAttach, LiveAttach, LiveCfg, LiveLimits, Runtime};
use moi_sim::{LiveSink, SimOut};
use moi_store::Store;
use moi_strategy::{Calendar, LighterTier};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 脚本化的网关：记录收到的命令；可以让它拒掉所有下单，或者塞一条告警进去
#[derive(Clone, Default)]
struct Script {
    cmds: Arc<Mutex<Vec<Command>>>,
    out: Arc<Mutex<VecDeque<SimOut>>>,
    reject: Arc<AtomicBool>,
    /// 拒单时交易所给的理由（默认是个普通的、非暂时性的理由）
    reject_reason: Arc<Mutex<String>>,
}

struct ScriptSink(Script);

impl LiveSink for ScriptSink {
    fn submit(&mut self, cmd: &Command, now_ms: i64) {
        self.0.cmds.lock().push(cmd.clone());
        if let (true, Command::Place(r)) = (self.0.reject.load(Ordering::SeqCst), cmd) {
            let reason = self.0.reject_reason.lock().clone();
            let reason = if reason.is_empty() { "mock: 交易所拒单".to_string() } else { reason };
            self.0.out.lock().push_back(SimOut::Order(OrderEvent { ts_ms: now_ms, cid: r.cid, kind: OrderEventKind::Rejected { reason } }));
        }
    }
    fn poll(&mut self) -> Vec<SimOut> {
        self.0.out.lock().drain(..).collect()
    }
}

fn limits() -> LiveLimits {
    LiveLimits { total_notional_ceiling_usd: 1000.0, auto_resume_secs: 30 }
}

fn attach(script: &Script, mut positions: Vec<PositionUpdate>) -> (LiveAttach, Arc<GwHealth>) {
    // 真实网关对每个启用品种都会返回两所快照，包括明确的零持仓。
    // 空向量表示“还没收到持仓”，不能被实盘交易校验视为已确认空仓。
    for venue in [Venue::Hyperliquid, Venue::Lighter] {
        if !positions.iter().any(|p| p.venue == venue && p.pair == 0) {
            positions.push(PositionUpdate { ts_ms: moi_core::now_wall_ms(), lane: LaneId(0), venue, pair: 0, size: Qty::ZERO });
        }
    }
    let health = Arc::new(GwHealth::default());
    health.lighter_stream_up.store(true, Ordering::SeqCst);
    let a = LiveAttach {
        sink: Box::new(ScriptSink(script.clone())),
        wakeup: None,
        lane: LaneAttach { tier: LighterTier::Standard, hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 7 },
        positions,
        margins: vec![
            (LaneId(0), Venue::Hyperliquid, MarginView { equity_usd: 5000.0, margin_used_usd: 0.0, available_usd: 5000.0 }),
            (LaneId(0), Venue::Lighter, MarginView { equity_usd: 5000.0, margin_used_usd: 0.0, available_usd: 5000.0 }),
        ],
        leverage_errors: vec![],
        intent_base: 5_000_000,
        hl_account_id: 1,
        lt_account_id: 2,
        limits: limits(),
        health: health.clone(),
        clamps: vec![],
        restored_lots: None,
        fees: None,
    };
    (a, health)
}

async fn env() -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, String) {
    let (base, mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    (store, rt, mock, base)
}

fn allow(rt: &Runtime) {
    rt.configure_live(LiveCfg { allow: true, ..LiveCfg::default() });
}

async fn bot_when<F: Fn(&moi_runtime::BotSnapshot) -> bool>(rt: &Runtime, id: i64, what: &str, secs: u64, f: F) -> Arc<moi_runtime::BotSnapshot> {
    wait_for(what, secs, || rt.bot_snapshot(id).filter(|s| f(s))).await
}

fn events(store: &Arc<Mutex<Store>>, bot: i64) -> Vec<String> {
    store.lock().bot_events(bot, None, None, 500).unwrap().into_iter().map(|e| format!("{}:{}", e.kind, e.json)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_needs_the_config_gate_the_live_flow_and_e1() {
    let (store, rt, _mock, base) = env().await;
    let (live, paper, e3) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        (make_live_bot(&mut s, "live", st, &[p], "e1"), make_bot(&mut s, "paper", st, &[p]), make_live_bot(&mut s, "e3", st, &[p], "e3"))
    };
    let script = Script::default();
    // 配置里 allow_live 默认 false：什么都不会启动
    assert!(matches!(rt.start_bot_live(live, attach(&script, vec![]).0).await, Err(BotError::LiveNotAllowed)));
    assert!(script.cmds.lock().is_empty());
    allow(&rt);
    // 实盘 Bot 不能当纸面启动；纸面 Bot 不能接实盘网关
    match rt.start_bot(live).await {
        Err(BotError::Invalid(m)) => assert!(m.contains("实盘启动流程"), "{m}"),
        o => panic!("{o:?}"),
    }
    match rt.start_bot_live(paper, attach(&script, vec![]).0).await {
        Err(BotError::Invalid(m)) => assert!(m.contains("纸面"), "{m}"),
        o => panic!("{o:?}"),
    }
    // v1 实盘只允许 E1
    match rt.start_bot_live(e3, attach(&script, vec![]).0).await {
        Err(BotError::Invalid(m)) => assert!(m.contains("E1"), "{m}"),
        o => panic!("{o:?}"),
    }
    assert!(!rt.bot_running(live) && !rt.bot_running(e3) && rt.running_live_bots().is_empty());
    assert!(script.cmds.lock().is_empty(), "被拒的启动不能向网关发任何命令");
    rt.shutdown();
}

/// 只读预检：启动会遇到的拒绝（总闸、账户被占、匹配对被占）在碰交易所之前就能知道，而且预检自己什么都不占、不起
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_read_only_precheck_reports_the_same_refusals_as_a_real_start_and_claims_nothing() {
    let (store, rt, _mock, base) = env().await;
    let (a, b, c) = {
        let mut s = store.lock();
        let p1 = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        let st = fast_strategy(&mut s, "t");
        (make_live_bot(&mut s, "甲", st, &[p1], "e1"), make_live_bot(&mut s, "乙", st, &[p2], "e1"), make_live_bot(&mut s, "丙", st, &[p1], "e1"))
    };
    // 总闸没开
    assert!(matches!(rt.precheck_live_start(a, 1, 2).await, Err(BotError::LiveNotAllowed)));
    allow(&rt);
    // 可以启动：预检通过，而且没有占任何东西——紧接着真正启动能成功，别的 Bot 也不会被它挡住
    rt.precheck_live_start(a, 1, 2).await.unwrap();
    rt.precheck_live_start(a, 1, 2).await.unwrap();
    assert!(!rt.bot_running(a) && rt.running_live_bots().is_empty());
    assert!(store.lock().pair_claims().unwrap().is_empty(), "预检不能占匹配对");
    let script = Script::default();
    rt.start_bot_live(a, attach(&script, vec![]).0).await.unwrap();
    // 甲在跑：同一个账户被占 → 乙的预检就拒绝（真正启动也会拒绝）
    match rt.precheck_live_start(b, 1, 99).await {
        Err(BotError::AccountClaimed { account_id, bot_id }) => assert_eq!((account_id, bot_id), (1, a)),
        o => panic!("{o:?}"),
    }
    // 匹配对被占（丙和甲用同一个匹配对，账户不同）
    match rt.precheck_live_start(c, 50, 51).await {
        Err(BotError::PairClaimed(v)) => assert_eq!(v.len(), 1),
        o => panic!("{o:?}"),
    }
    // 乙换一对账户、用的匹配对也没被占：通过，而且仍旧不占东西
    rt.precheck_live_start(b, 60, 61).await.unwrap();
    assert!(!rt.bot_running(b));
    // 已经在运行的 Bot 自己预检：报“已在运行”
    assert!(matches!(rt.precheck_live_start(a, 1, 2).await, Err(BotError::AlreadyRunning)));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bot_starts_paused_clamped_and_cleans_up_its_own_stray_orders() {
    let (store, rt, _mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    rt.start_bot_live(live, attach(&script, vec![]).0).await.unwrap();
    let s = bot_when(&rt, live, "实盘状态出现", 15, |s| s.live.is_some()).await;
    let l = s.live.as_ref().unwrap();
    assert!(s.paused, "实盘 Bot 必须以暂停启动");
    assert!(l.lighter_stream_up && l.startup_issues.is_empty(), "{l:?}");
    // 实盘钳制：守护间隔、总名义额上限（配置里的 1000 压过全局风控的 20000）
    let joined = l.clamps.join(" | ");
    for want in ["守护补单间隔", "总名义额上限"] {
        assert!(joined.contains(want), "缺少「{want}」：{joined}");
    }
    // 启动清理：第一条发给网关的命令就是撤掉本 lane 在 Hyperliquid 的残留挂单
    assert!(matches!(script.cmds.lock().first(), Some(Command::CancelAll { lane, venue: Venue::Hyperliquid, pair: None }) if *lane == LaneId(0)), "{:?}", script.cmds.lock());
    assert_eq!(rt.running_live_bots(), vec![live]);
    // 事件里留痕
    wait_for("启动对账事件落库", 10, || events(&store, live).iter().any(|e| e.contains("启动对账通过")).then_some(())).await;

    // 同一个账户不能被第二个实盘 Bot 用
    let second = {
        let mut s = store.lock();
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        let st = fast_strategy(&mut s, "t2");
        make_live_bot(&mut s, "live2", st, &[p2], "e1")
    };
    match rt.start_bot_live(second, attach(&script, vec![]).0).await {
        Err(BotError::AccountClaimed { account_id, bot_id }) => assert_eq!((account_id, bot_id), (1, live)),
        o => panic!("{o:?}"),
    }
    // 停止后账户释放
    rt.stop_bot(live, false).await.unwrap();
    assert!(rt.running_live_bots().is_empty());
    rt.start_bot_live(second, attach(&script, vec![]).0).await.unwrap();
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_alert_pauses_the_bot_and_resume_needs_the_lighter_stream() {
    let (store, rt, _mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    let (a, health) = attach(&script, vec![]);
    rt.start_bot_live(live, a).await.unwrap();
    bot_when(&rt, live, "启动", 15, |s| s.live.is_some()).await;

    rt.resume_bot(live).await.unwrap();
    bot_when(&rt, live, "已恢复交易", 10, |s| !s.paused).await;
    // 网关告警（比如 Lighter 私有流断开）：自动暂停，并留下说明
    script.out.lock().push_back(SimOut::Alert(AlertLevel::P1, "lane 0 的 Lighter 私有订单流断开".into()));
    let s = bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    assert!(s.live.as_ref().unwrap().startup_issues.is_empty());
    wait_for("暂停原因落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("Lighter 私有订单流断开")).then_some(())).await;

    // 私有订单流没连上：不能恢复（下单结果会看不见）
    health.lighter_stream_up.store(false, Ordering::SeqCst);
    match rt.resume_bot(live).await {
        Err(BotError::Invalid(m)) => assert!(m.contains("私有订单流"), "{m}"),
        o => panic!("{o:?}"),
    }
    assert!(rt.bot_snapshot(live).unwrap().paused);
    health.lighter_stream_up.store(true, Ordering::SeqCst);
    rt.resume_bot(live).await.unwrap();
    bot_when(&rt, live, "再次恢复交易", 10, |s| !s.paused).await;
    // P2 级别的提示不会暂停
    script.out.lock().push_back(SimOut::Alert(AlertLevel::P2, "只是个提示".into()));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!rt.bot_snapshot(live).unwrap().paused);
    rt.shutdown();
}

// ───────── 系统自停之后的自动恢复 ─────────

/// 起一个已经恢复交易的实盘 Bot（Lighter 私有流连着），自动恢复的稳定时间设成 `secs`
async fn started_for_auto_resume(secs: i64) -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, i64, Script, Arc<GwHealth>) {
    let (store, rt, mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    let (mut a, health) = attach(&script, vec![]);
    a.limits.auto_resume_secs = secs;
    rt.start_bot_live(live, a).await.unwrap();
    bot_when(&rt, live, "启动", 15, |s| s.live.is_some()).await;
    rt.resume_bot(live).await.unwrap();
    bot_when(&rt, live, "已恢复交易", 10, |s| !s.paused).await;
    (store, rt, mock, live, script, health)
}

/// 网关报告 Lighter 私有流断开（真实网关发的就是这段文本，分类靠 `moi_live::link_alert`）
fn lighter_stream_dropped(script: &Script) {
    script.out.lock().push_back(SimOut::Alert(AlertLevel::P1, format!("lane 0 的 {}：下单结果暂时看不到", moi_live::link_alert::LIGHTER_STREAM)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_only_pause_lifts_itself_once_the_link_has_been_stable() {
    let (store, rt, _mock, live, script, _health) = started_for_auto_resume(1).await;
    lighter_stream_dropped(&script);
    let s = bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    assert!(s.live.as_ref().unwrap().auto_pause.as_deref().is_some_and(|m| m.contains("Lighter 私有订单流断开")), "{:?}", s.live);
    // 连接是好的、没有冻结 / kill / 守护敞口：稳定 1 秒后自己恢复
    let s = bot_when(&rt, live, "自动恢复", 15, |s| !s.paused).await;
    assert!(s.live.as_ref().unwrap().auto_pause.is_none(), "恢复之后“系统自停”的标记要清掉：{:?}", s.live);
    wait_for("自动恢复落库", 10, || events(&store, live).iter().any(|e| e.contains("系统自动恢复交易") && e.contains("Lighter 私有订单流断开")).then_some(())).await;
    let ev = events(&store, live);
    assert!(ev.iter().any(|e| e.contains("已自动暂停") && e.contains("连续稳定 1 秒后会自动恢复交易")), "暂停告警要说明会自动恢复：{ev:?}");
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_resume_waits_for_the_stream_to_come_back() {
    let (_store, rt, _mock, live, script, health) = started_for_auto_resume(1).await;
    health.lighter_stream_up.store(false, Ordering::SeqCst);
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "流还没连上：不能恢复");
    health.lighter_stream_up.store(true, Ordering::SeqCst);
    bot_when(&rt, live, "流连上之后自动恢复", 15, |s| !s.paused).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_new_stream_drop_restarts_the_stability_clock() {
    let (_store, rt, _mock, live, script, health) = started_for_auto_resume(1).await;
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    // 流一直“连着”（采样时看不出问题），但断线计数每 300ms 涨一次——比如告警被 60 秒去重吞掉的反复短断：稳定计时不能攒起来
    for _ in 0..9 {
        health.lighter_stream_drops.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(rt.bot_snapshot(live).unwrap().paused, "一直在断：不能恢复");
    bot_when(&rt, live, "不再断之后自动恢复", 15, |s| !s.paused).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pauses_with_a_non_connection_reason_never_lift_themselves() {
    let (store, rt, _mock, live, script, _health) = started_for_auto_resume(1).await;
    // 全撤失败：交易所里可能留着单，必须人看
    script.out.lock().push_back(SimOut::Alert(AlertLevel::P0, "lane 0 全撤失败：无法读取挂单（boom）".into()));
    let s = bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    assert!(s.live.as_ref().unwrap().auto_pause.is_some());
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "连接是好的也不能自动恢复");
    wait_for("暂停告警落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("需要人工恢复交易")).then_some(())).await;
    assert!(!events(&store, live).iter().any(|e| e.contains("系统自动恢复交易")));
    // 连接类的原因混进来也一样：只要有一个原因不是连接问题，就不再自动恢复
    let (_store, rt2, _mock2, live2, script2, _h2) = started_for_auto_resume(1).await;
    lighter_stream_dropped(&script2);
    bot_when(&rt2, live2, "自动暂停", 10, |s| s.paused).await;
    script2.out.lock().push_back(SimOut::Alert(AlertLevel::P1, "全撤中一笔失败: 拒绝".into()));
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt2.bot_snapshot(live2).unwrap().paused, "后来才来的非连接原因也要取消自动恢复");
    rt.shutdown();
    rt2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_human_taking_over_cancels_the_automatic_resume() {
    // 人亲手暂停：不再是系统自停，也不会被推翻
    let (_store, rt, _mock, live, script, _health) = started_for_auto_resume(1).await;
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    rt.bot_cmd(live, BotCmd::Pause).unwrap();
    bot_when(&rt, live, "标记作废", 10, |s| s.live.as_ref().is_some_and(|l| l.auto_pause.is_none())).await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "人暂停的，不能被自动恢复推翻");
    rt.shutdown();

    // 人动了 kill：之后就由人决定什么时候恢复
    let (_store, rt, _mock, live, script, _health) = started_for_auto_resume(1).await;
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    rt.bot_cmd(live, BotCmd::Kill(1)).unwrap();
    bot_when(&rt, live, "kill 生效", 10, |s| s.kill != "None").await;
    rt.bot_cmd(live, BotCmd::ClearKill).unwrap();
    bot_when(&rt, live, "kill 解除", 10, |s| s.kill == "None").await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "人动过 kill：不再自动恢复");
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_lane_blocks_the_automatic_resume() {
    let (store, rt, _mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    // 启动时就有一笔来历不明的持仓：lane 冻结
    let stray = PositionUpdate { ts_ms: moi_core::now_wall_ms(), lane: LaneId(0), venue: Venue::Hyperliquid, pair: 0, size: Qty::parse("1.0").unwrap() };
    let (mut a, _health) = attach(&script, vec![stray]);
    a.limits.auto_resume_secs = 1;
    rt.start_bot_live(live, a).await.unwrap();
    bot_when(&rt, live, "冻结", 15, |s| s.trading.as_ref().is_some_and(|t| t.lanes[0].frozen)).await;
    rt.resume_bot(live).await.unwrap();
    bot_when(&rt, live, "已恢复交易", 10, |s| !s.paused).await;
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "lane 冻结着：连接再好也不能自动恢复");
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_automatic_resume_is_capped_per_hour_and_can_be_switched_off() {
    let (store, rt, _mock, live, script, _health) = started_for_auto_resume(1).await;
    for i in 1..=3 {
        lighter_stream_dropped(&script);
        bot_when(&rt, live, &format!("第 {i} 次自动暂停"), 10, |s| s.paused).await;
        bot_when(&rt, live, &format!("第 {i} 次自动恢复"), 15, |s| !s.paused).await;
    }
    // 第 4 次：1 小时内已经自动恢复 3 次，连接在反复抖——停在暂停等人，并告警
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "第 4 次自动暂停", 10, |s| s.paused).await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "超过每小时上限：不再自动恢复");
    wait_for("上限告警落库", 10, || events(&store, live).iter().any(|e| e.contains("不再自动恢复") && e.contains("反复抖动")).then_some(())).await;
    let n = events(&store, live).iter().filter(|e| e.contains("系统自动恢复交易")).count();
    assert_eq!(n, 3, "{:?}", events(&store, live));
    rt.shutdown();

    // 配置里设成 0：关闭，一律人工
    let (store, rt, _mock, live, script, _health) = started_for_auto_resume(0).await;
    lighter_stream_dropped(&script);
    bot_when(&rt, live, "自动暂停", 10, |s| s.paused).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused);
    wait_for("暂停告警落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("需要人工恢复交易")).then_some(())).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_rejections_pause_the_bot() {
    let (store, rt, mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    script.reject.store(true, Ordering::SeqCst);
    // 不钳 u_usd，避免小额触发“低于最小名义额”而根本不下单
    rt.start_bot_live(live, attach(&script, vec![]).0).await.unwrap();
    bot_when(&rt, live, "预热完成", 25, |s| s.pairs.first().is_some_and(|p| p.view.warmed && p.view.a.bid.is_some() && p.view.b.bid.is_some())).await;
    *mock.hl_offset_bp.lock() = 30.0;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    rt.resume_bot(live).await.unwrap();
    bot_when(&rt, live, "已恢复交易", 10, |s| !s.paused).await;
    // 价差一直在，Bot 一次次尝试开仓、一次次被拒：60 秒内 3 次拒单后自动暂停
    let s = bot_when(&rt, live, "拒单触发自动暂停", 40, |s| s.paused).await;
    assert!(s.trading.as_ref().unwrap().stats.rejects >= 3, "{:?}", s.trading.as_ref().unwrap().stats);
    let placed = script.cmds.lock().iter().filter(|c| matches!(c, Command::Place(_))).count();
    assert!((3..=6).contains(&placed), "拒单暂停之后不应该继续下单：{placed}");
    wait_for("拒单暂停原因落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("拒单")).then_some(())).await;
    // 暂停之后不再有新的下单
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(script.cmds.lock().iter().filter(|c| matches!(c, Command::Place(_))).count(), placed);
    rt.shutdown();
}

/// 起一个“价差一直诱人、每张单都被拒”的实盘 Bot，并恢复交易。`reason` 是交易所给的拒单理由，`secs` 是自动恢复的稳定时间
async fn rejecting_bot(secs: i64, reason: &str) -> (Arc<Mutex<Store>>, Arc<Runtime>, Arc<Mock>, i64, Script) {
    let (store, rt, mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    script.reject.store(true, Ordering::SeqCst);
    *script.reject_reason.lock() = reason.to_string();
    // 不钳 u_usd，避免小额触发“低于最小名义额”而根本不下单
    let (mut a, _health) = attach(&script, vec![]);
    a.limits.auto_resume_secs = secs;
    rt.start_bot_live(live, a).await.unwrap();
    bot_when(&rt, live, "预热完成", 25, |s| s.pairs.first().is_some_and(|p| p.view.warmed && p.view.a.bid.is_some() && p.view.b.bid.is_some())).await;
    *mock.hl_offset_bp.lock() = 30.0;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    rt.resume_bot(live).await.unwrap();
    (store, rt, mock, live, script)
}

fn placed(script: &Script) -> usize {
    script.cmds.lock().iter().filter(|c| matches!(c, Command::Place(_))).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_upgrade_rejection_pauses_at_once_and_lifts_itself_after_the_longer_wait() {
    // 线上 2026-11-12：Hyperliquid 网络升级后几分钟内只收 post-only，E1 的吃单全被拒。以前要攒满 3 次拒单才停，
    // 停了之后还只能人工恢复，Bot 就这样停了 14 个小时。自动恢复的稳定时间设成 1 秒 → 暂时性限制要等 10 倍 = 10 秒
    let (store, rt, _mock, live, script) = rejecting_bot(1, "Only post-only orders allowed immediately after network upgrade").await;
    // 注意不能只等 paused：Bot 启动时本来就是暂停的，快照可能还停在“恢复之前”。要等“系统自停”的标记出现
    let s = bot_when(&rt, live, "第一次拒单就自动暂停", 40, |s| s.paused && s.live.as_ref().is_some_and(|l| l.auto_pause.is_some())).await;
    assert!(s.live.as_ref().unwrap().auto_pause.as_deref().is_some_and(|m| m.contains("交易所暂时性限制")), "{:?}", s.live);
    let n = placed(&script);
    assert!((1..=2).contains(&n), "交易所明说不收这种单：第一次拒单就该停，不能攒到 3 次，发了 {n} 张");
    wait_for("暂停说明落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("交易所暂时性限制") && e.contains("约 10 秒后会自动恢复交易")).then_some(())).await;
    // 连接是好的，但限制期还没过：等得比普通连接问题（1 秒）久得多
    tokio::time::sleep(Duration::from_millis(5000)).await;
    assert!(rt.bot_snapshot(live).unwrap().paused, "暂时性限制要等 10 倍的时间，不能 1 秒就恢复");
    assert_eq!(placed(&script), n, "暂停期间不能再发单");
    // 限制解除（不再拒单）之后，等够时间自己恢复
    script.reject.store(false, Ordering::SeqCst);
    let s = bot_when(&rt, live, "等够时间后自动恢复", 25, |s| !s.paused).await;
    assert!(s.live.as_ref().unwrap().auto_pause.is_none());
    wait_for("自动恢复落库", 10, || events(&store, live).iter().any(|e| e.contains("系统自动恢复交易") && e.contains("交易所暂时性限制")).then_some(())).await;
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ordinary_rejection_pause_stays_manual_even_with_auto_resume_on() {
    // 别的拒单理由（保证金不足、参数错、没权限…）说明问题在我们这边：连接再好、等再久也不能自动恢复，只会反复撞墙
    let (store, rt, _mock, live, _script) = rejecting_bot(1, "Insufficient margin to place order").await;
    bot_when(&rt, live, "拒单触发自动暂停", 40, |s| s.paused && s.live.as_ref().is_some_and(|l| l.auto_pause.is_some())).await;
    wait_for("暂停说明落库", 10, || events(&store, live).iter().any(|e| e.contains("已自动暂停") && e.contains("被拒单") && e.contains("需要人工恢复交易")).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(14_000)).await; // 比暂时性限制的等待（10 秒）还久
    assert!(rt.bot_snapshot(live).unwrap().paused, "非暂时性的拒单只能人工恢复");
    assert!(!events(&store, live).iter().any(|e| e.contains("系统自动恢复交易")));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unexplained_position_at_startup_freezes_the_lane_and_nothing_is_ever_sent() {
    let (store, rt, mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    let script = Script::default();
    // 启动时 Hyperliquid 上就有一笔 +1.0 的持仓，而这个 Bot 没有任何 lot：来历不明
    let stray = PositionUpdate { ts_ms: moi_core::now_wall_ms(), lane: LaneId(0), venue: Venue::Hyperliquid, pair: 0, size: Qty::parse("1.0").unwrap() };
    rt.start_bot_live(live, attach(&script, vec![stray]).0).await.unwrap();
    let s = bot_when(&rt, live, "冻结", 15, |s| s.live.as_ref().is_some_and(|l| !l.startup_issues.is_empty())).await;
    assert!(s.live.as_ref().unwrap().startup_issues[0].contains("交易所持仓"), "{:?}", s.live);
    assert!(s.trading.as_ref().unwrap().lanes[0].frozen, "lane 必须被冻结");
    wait_for("P0 告警落库", 10, || events(&store, live).iter().any(|e| e.contains("启动对账不一致") && e.contains("\"P0\"")).then_some(())).await;

    // 价差再诱人、恢复交易也没用：冻结的 lane 一单都不会发
    bot_when(&rt, live, "预热完成", 25, |s| s.pairs.first().is_some_and(|p| p.view.warmed && p.view.b.bid.is_some())).await;
    *mock.hl_offset_bp.lock() = 30.0;
    let _ = rt.resume_bot(live).await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(!script.cmds.lock().iter().any(|c| matches!(c, Command::Place(_))), "冻结的 lane 不能下单：{:?}", script.cmds.lock());
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bot_is_never_restored_automatically_after_a_restart_but_a_paper_bot_is() {
    let (store, rt, _mock, base) = env().await;
    allow(&rt);
    let (live, paper) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        let st = fast_strategy(&mut s, "t");
        let (l, pp) = (make_live_bot(&mut s, "live", st, &[p], "e1"), make_bot(&mut s, "paper", st, &[p2]));
        s.set_bot_desired(l, true).unwrap();
        s.set_bot_desired(pp, true).unwrap();
        (l, pp)
    };
    // 进程“重启”：启动实盘必须重新预检 + 确认 + 武装，密钥也只在那时取用，所以实盘 Bot 不会自己起来
    rt.start_all().await;
    wait_for("纸面 Bot 被恢复", 10, || rt.bot_running(paper).then_some(())).await;
    assert!(!rt.bot_running(live) && rt.running_live_bots().is_empty());
    assert!(!store.lock().get_bot(live).unwrap().unwrap().desired_running, "不会再被当成“应该在运行”");
    assert!(store.lock().get_bot(paper).unwrap().unwrap().desired_running);
    rt.shutdown();
}


/// 库里记着 1 个未平的实盘 lot（HL 空 1 / Lighter 多 1，方向 Plus）：Bot 启动时会恢复它，并和下面的持仓对账
fn one_open_lot_json() -> String {
    let mut p = moi_portfolio::Portfolio::new();
    p.open_lot(moi_portfolio::OpenFill { lane: LaneId(0), pair: 0, dir: moi_core::trade::Dir::Plus, layer: 0, qty: Qty::from_f64(1.0), px_a: 100.1, px_b: 100.0, fees_usd: 0.0, ts: 1, expected_margin_bp: 10.0, mu_bp: 0.0 });
    serde_json::to_string(&p.lots_snapshot()).unwrap()
}

fn matching_positions() -> Vec<PositionUpdate> {
    let ts = moi_core::now_wall_ms();
    vec![
        PositionUpdate { ts_ms: ts, lane: LaneId(0), venue: Venue::Hyperliquid, pair: 0, size: Qty::from_f64(-1.0) },
        PositionUpdate { ts_ms: ts, lane: LaneId(0), venue: Venue::Lighter, pair: 0, size: Qty::from_f64(1.0) },
    ]
}

/// 起一个带 1 个未平 lot、持仓对得上的实盘 Bot（网关脚本只记录命令、不成交，所以它平不掉）
async fn live_bot_with_an_open_lot(store: &Arc<Mutex<Store>>, rt: &Arc<Runtime>, base: &str) -> (i64, Script) {
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        let id = make_live_bot(&mut s, "live", st, &[p], "e1");
        s.put_bot_lots(id, moi_core::now_wall_ms(), &one_open_lot_json()).unwrap();
        id
    };
    allow(rt);
    let script = Script::default();
    rt.start_bot_live(live, attach(&script, matching_positions()).0).await.unwrap();
    let s = bot_when(rt, live, "启动对账完成", 15, |s| s.live.is_some() && s.trading.as_ref().is_some_and(|t| t.lots.len() == 1)).await;
    assert!(s.live.as_ref().unwrap().startup_issues.is_empty(), "持仓和 lot 应当对得上：{:?}", s.live);
    (live, script)
}

/// 停止要先平仓、最多等 20 秒：这段时间里 Bot 必须还留在表里——不能被再次启动、改配置，保险库也不能当它不存在而上锁
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bot_that_is_being_stopped_stays_registered_until_it_is_really_done() {
    let (store, rt, _mock, base) = env().await;
    let (live, script) = live_bot_with_an_open_lot(&store, &rt, &base).await;
    assert!(!rt.bot_stopping(live));

    let stop = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.stop_bot(live, true).await })
    };
    wait_for("进入“停止中”", 5, || rt.bot_stopping(live).then_some(())).await;
    // 平仓单发给网关了，但脚本网关不会成交，所以停止要一直等着
    wait_for("平仓单发出", 10, || script.cmds.lock().iter().any(|c| matches!(c, Command::Place(r) if r.reduce_only)).then_some(())).await;
    assert!(!stop.is_finished(), "还没平掉，停止不该返回");

    // 这段时间里：它仍然“在运行”、占着账户、算在运行中的实盘 Bot 里
    assert!(rt.bot_running(live), "停止中的 Bot 不能当作已经停了");
    assert_eq!(rt.running_live_bots(), vec![live]);
    assert!(rt.bot_snapshot(live).is_some_and(|s| s.state == "running"));
    // 不能再停一次，也不能再启动（否则旧实例收尾时会清掉新实例的认领）
    assert!(matches!(rt.stop_bot(live, false).await, Err(BotError::Stopping)));
    assert!(matches!(rt.start_bot_live(live, attach(&script, matching_positions()).0).await, Err(BotError::AlreadyRunning)));
    assert!(!store.lock().pair_claims().unwrap().is_empty(), "匹配对的认领还在");

    // 不等 20 秒：直接让进程“退出”，把 actor 掐掉，停止据此收尾
    rt.shutdown();
    let out = tokio::time::timeout(Duration::from_secs(5), stop).await.expect("actor 没了之后停止要立刻返回").unwrap().unwrap();
    assert!(!out.flat && out.open_lots == 1, "没有确认平仓：{out:?}");
    assert!(!rt.bot_stopping(live) && !rt.bot_running(live) && rt.running_live_bots().is_empty());
    assert!(store.lock().pair_claims().unwrap().is_empty(), "收尾时才释放匹配对");
    // 普通事件走批量落库队列（最多 1 秒一刷）
    wait_for("停止事件落库", 5, || events(&store, live).iter().any(|e| e.contains("真实持仓")).then_some(())).await;
}

/// 实盘 Bot 的 actor 崩溃之后：快照不能还写着“运行中”；对它点“停止”不能回答“已平仓”——库里还记着 lot
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crashed_live_bot_is_shown_as_failed_and_stopping_it_does_not_claim_it_is_flat() {
    let (store, rt, _mock, base) = env().await;
    let (live, _script) = live_bot_with_an_open_lot(&store, &rt, &base).await;
    assert!(rt.bot_snapshot(live).is_some_and(|s| s.state == "running"));

    rt.abort_actor_for_test(live);
    wait_for("actor 退出", 5, || (!rt.bot_running(live)).then_some(())).await;
    let s = rt.bot_snapshot(live).expect("崩溃的 Bot 还留在表里，等人来处理");
    assert_eq!(s.state, "error", "任务已经没了，不能再显示运行中");
    assert!(s.error.is_some());
    assert!(rt.running_live_bots().is_empty(), "已经死了的不算在运行");

    let out = rt.stop_bot(live, true).await.unwrap();
    assert!(!out.flat && out.open_lots == 1, "库里还记着 1 个 lot，交易所上很可能还有真实持仓：{out:?}");
    assert!(rt.bot_snapshot(live).is_none(), "清理之后从表里摘掉");
    assert!(store.lock().pair_claims().unwrap().is_empty());
    assert!(!store.lock().get_bot(live).unwrap().unwrap().desired_running);
    wait_for("停止事件落库", 5, || events(&store, live).iter().any(|e| e.contains("真实持仓") && e.contains("崩溃")).then_some(())).await;
    // lot 没丢：这个 Bot 仍然不能被删 / 改匹配对，直到人处理掉真实持仓
    assert_eq!(store.lock().bot_lot_counts().unwrap(), vec![(live, 1)]);
    rt.shutdown();
}

/// 纸面 Bot 崩溃后停止：纸面持仓本来就不跨重启保留，没有真实持仓，所以说“已清理”是对的
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_a_crashed_paper_bot_is_simply_a_cleanup() {
    let (store, rt, _mock, base) = env().await;
    let paper = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_bot(&mut s, "paper", st, &[p])
    };
    rt.start_bot(paper).await.unwrap();
    rt.abort_actor_for_test(paper);
    wait_for("actor 退出", 5, || (!rt.bot_running(paper)).then_some(())).await;
    assert_eq!(rt.bot_snapshot(paper).unwrap().state, "error");
    let out = rt.stop_bot(paper, true).await.unwrap();
    assert!(out.flat && out.open_lots == 0);
    // 再停一次：已经不在了
    assert!(matches!(rt.stop_bot(paper, true).await, Err(BotError::NotRunning)));
    rt.shutdown();
}


/// 单日亏损熔断是按全天累计算的：触发之后停一下再启动，今天已经亏掉的不能清零。
/// 存档里写着今天已实现 −$150（两边权益共 $10000，熔断线 1% = $100）→ 重启后第一个 tick 就该重新拉起 kill L2
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_does_not_clear_todays_realized_loss() {
    let (store, rt, _mock, base) = env().await;
    let (live, control) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let p2 = make_pair(&mut s, &base, "io:AAPL", 16);
        let st = fast_strategy(&mut s, "t");
        (make_live_bot(&mut s, "live", st, &[p], "e1"), make_live_bot(&mut s, "对照", st, &[p2], "e1"))
    };
    allow(&rt);
    let today = moi_strategy::et_day_key(moi_core::now_wall_ms());
    let save = |bot: i64, day: i64, usd: f64| store.lock().set_setting(&format!("risk_day:{bot}"), &format!(r#"{{"day":{day},"realized_usd":{usd}}}"#)).unwrap();
    save(live, today, -150.0);
    save(control, today - 1, -150.0); // 昨天的：不算
    let (script, script2) = (Script::default(), Script::default());
    let (mut a, _) = attach(&script, vec![]);
    a.hl_account_id = 11;
    a.lt_account_id = 12;
    rt.start_bot_live(control, a).await.unwrap();
    rt.start_bot_live(live, attach(&script2, vec![]).0).await.unwrap();

    let s = bot_when(&rt, live, "熔断重新生效", 10, |s| s.kill == "L2").await;
    assert_eq!(s.trading.as_ref().unwrap().realized_today_usd, -150.0, "界面上的“今日已实现”也要恢复");
    wait_for("恢复事件落库", 5, || events(&store, live).iter().any(|e| e.contains("已恢复今天")).then_some(())).await;
    // 对照：存档是昨天的，今天从 0 算，没有熔断
    let c = bot_when(&rt, control, "对照 Bot 跑起来", 10, |s| s.trading.is_some()).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(rt.bot_snapshot(control).unwrap().kill, "None");
    assert_eq!(c.trading.as_ref().unwrap().realized_today_usd, 0.0);
    // 熔断拉起之后恢复不了交易
    assert!(matches!(rt.resume_bot(live).await, Err(BotError::Invalid(_))));
    rt.shutdown();
}

/// 实盘 Bot 跑起来之后，“今天已实现盈亏”会写进库（重启时恢复用），而且带的是今天的日期
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bot_saves_todays_realized_pnl() {
    let (store, rt, _mock, base) = env().await;
    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "live", st, &[p], "e1")
    };
    allow(&rt);
    rt.start_bot_live(live, attach(&Script::default(), vec![]).0).await.unwrap();
    let today = moi_strategy::et_day_key(moi_core::now_wall_ms());
    let raw = wait_for("存档写入", 10, || store.lock().get_setting(&format!("risk_day:{live}")).unwrap()).await;
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!((v["day"].as_i64(), v["realized_usd"].as_f64()), (Some(today), Some(0.0)), "{raw}");
    rt.shutdown();
}

/// 纸面 Bot 不存：模拟账户重启是全新的
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_bot_does_not_save_a_daily_pnl() {
    let (store, rt, _mock, base) = env().await;
    let paper = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_bot(&mut s, "paper", st, &[p])
    };
    rt.start_bot(paper).await.unwrap();
    bot_when(&rt, paper, "纸面 Bot 跑起来", 10, |s| s.trading.is_some()).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(store.lock().settings_with_prefix("risk_day:").unwrap().is_empty());
    rt.shutdown();
}
