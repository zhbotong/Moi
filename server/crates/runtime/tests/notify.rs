//! 对外告警（Telegram）：告警级事件怎么被合并、限流、重试，以及 token 不外泄。
//! 全部对着本地假的 Telegram（`common::start_telegram`），**没有任何测试碰过真实的 Telegram**。

mod common;

use common::*;
use moi_runtime::notify::{Limits, Notifier, TelegramCfg};
use moi_runtime::Persist;
use moi_store::{NewBot, NewBotEvent, Store};
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "123456789:AAE-secret_token-xyz";
const CHAT: &str = "-1001234567890";

fn fast() -> Limits {
    Limits { coalesce: Duration::from_millis(150), max_per_hour: 20, window: Duration::from_secs(3600), retry_delays: [Duration::from_millis(30), Duration::from_millis(30)] }
}

/// 库里有一个实盘 Bot「实盘一号」，返回 (库, Bot id)
fn store_with_a_live_bot() -> (Arc<Mutex<Store>>, i64) {
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let bot = {
        let mut s = store.lock();
        let st = s.create_strategy("t", "", "{}", "o", "", 1).unwrap();
        s.create_bot(&NewBot { name: "实盘一号".into(), note: String::new(), strategy_id: st.id, mode: "live".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into(), hedge_cfg_json: String::new() }, &[], 1).unwrap().id
    };
    (store, bot)
}

fn event(bot_id: i64, kind: &str, level: &str, body: serde_json::Value) -> NewBotEvent {
    NewBotEvent { bot_id, ts: moi_core::now_wall_ms(), kind: kind.into(), level: level.into(), json: json!({ kind: body }).to_string() }
}

fn alert(bot: i64, level: &str, msg: &str) -> NewBotEvent {
    event(bot, "Alert", "alert", json!({"level": level, "msg": msg}))
}

struct Rig {
    tg: Arc<Telegram>,
    persist: Persist,
    notifier: Notifier,
    bot: i64,
}

async fn rig(limits: Limits) -> Rig {
    let (base, tg) = start_telegram().await;
    let (store, bot) = store_with_a_live_bot();
    let persist = Persist::spawn(store.clone());
    let notifier = Notifier::spawn(TelegramCfg::new(TOKEN, CHAT).unwrap().with_api_base(&base), store, limits);
    assert!(persist.set_alert_sink(notifier.sink()));
    Rig { tg, persist, notifier, bot }
}

async fn settle(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_alert_level_events_are_pushed_and_a_burst_becomes_one_plain_text_message() {
    let r = rig(fast()).await;
    r.persist.bot_events(vec![
        event(r.bot, "Fill", "info", json!({"pair": 0})),
        alert(r.bot, "P1", "HL 拒单：Insufficient margin"),
        event(r.bot, "Alert", "warn", json!({"level": "P2", "msg": "只是个提示"})),
        alert(r.bot, "P1", "HL 拒单：Insufficient margin"),
        event(r.bot, "GuardFreeze", "alert", json!({"lane": 0, "pair": 0, "reason": "重试用尽"})),
        event(r.bot, "Risk", "warn", json!({"x": 1})),
    ]);
    wait_for("收到推送", 5, || (!r.tg.requests.lock().is_empty()).then_some(())).await;
    settle(600).await;
    let texts = r.tg.texts();
    assert_eq!(texts.len(), 1, "一阵告警合并成一条：{texts:?}");
    let t = &texts[0];
    assert!(t.contains("🚨 Moi 告警（3 条）") && t.contains("[实盘] 实盘一号"), "{t}");
    assert!(t.contains("P1 HL 拒单：Insufficient margin ×2") && t.contains("已冻结：重试用尽"), "{t}");
    assert!(!t.contains("提示") && !t.contains("Fill"), "info / warn 不推：{t}");
    // 纯文本：不开 Markdown / HTML 解析，事件里的字符不会变成格式或链接
    let (path, body) = r.tg.requests.lock()[0].clone();
    assert_eq!(path, format!("/bot{TOKEN}/sendMessage"));
    assert_eq!((body["chat_id"].as_str(), body["disable_web_page_preview"].as_bool()), (Some(CHAT), Some(true)));
    assert!(body.get("parse_mode").is_none(), "{body}");
    let st = r.notifier.status();
    assert_eq!((st.configured, st.sent, st.failed, st.suppressed, st.dropped), (true, 1, 0, 0, 0));
    assert!(st.last_sent_at.is_some() && st.last_error.is_none());
    // 安静下来就不再发
    settle(500).await;
    assert_eq!(r.tg.texts().len(), 1);
}

/// 纸面 Bot 的告警（模拟里的冻结、熔断、对账平账……）不推送，也不占每小时的条数；实盘的照推
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paper_bot_alerts_are_never_pushed_and_do_not_use_up_the_hourly_budget() {
    let (base, tg) = start_telegram().await;
    let (store, live) = store_with_a_live_bot();
    let paper = {
        let mut s = store.lock();
        let st = s.create_strategy("t2", "", "{}", "o", "", 1).unwrap();
        s.create_bot(&NewBot { name: "纸面一号".into(), note: String::new(), strategy_id: st.id, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into(), hedge_cfg_json: String::new() }, &[], 1).unwrap().id
    };
    let persist = Persist::spawn(store.clone());
    // 每小时只许发 1 条：如果纸面的告警占了名额，后面实盘的就发不出去
    let notifier = Notifier::spawn(TelegramCfg::new(TOKEN, CHAT).unwrap().with_api_base(&base), store, Limits { max_per_hour: 1, ..fast() });
    assert!(persist.set_alert_sink(notifier.sink()));

    persist.bot_events(vec![alert(paper, "P0", "纸面熔断"), event(paper, "GuardFreeze", "alert", json!({"lane": 0, "pair": 0, "reason": "模拟冻结"}))]);
    settle(700).await;
    assert!(tg.requests.lock().is_empty(), "纸面告警不推送：{:?}", tg.texts());
    let st = notifier.status();
    assert_eq!((st.sent, st.suppressed), (0, 0), "纸面告警不算被限流压掉的");

    // 同一阵里混着纸面和实盘：只剩实盘那一条，而且它还有名额
    persist.bot_events(vec![alert(paper, "P1", "纸面的假警报"), alert(live, "P0", "实盘真出事了")]);
    wait_for("收到推送", 5, || (!tg.requests.lock().is_empty()).then_some(())).await;
    settle(400).await;
    let texts = tg.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("🚨 Moi 告警（1 条）") && texts[0].contains("[实盘] 实盘一号") && texts[0].contains("实盘真出事了"), "{}", texts[0]);
    assert!(!texts[0].contains("纸面"), "{}", texts[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storm_is_rate_limited_and_the_next_message_says_what_was_held_back() {
    let r = rig(Limits { max_per_hour: 2, window: Duration::from_millis(1500), coalesce: Duration::from_millis(60), ..fast() }).await;
    let sent = |n: usize| {
        let tg = r.tg.clone();
        async move { wait_for("推送", 5, || (tg.requests.lock().len() >= n).then_some(())).await }
    };
    r.persist.bot_events(vec![alert(r.bot, "P1", "甲")]);
    sent(1).await;
    r.persist.bot_events(vec![alert(r.bot, "P1", "乙")]);
    sent(2).await;
    // 窗口内已经发了 2 条：后面的被压掉，但要计数
    r.persist.bot_events(vec![alert(r.bot, "P1", "丙")]);
    settle(250).await;
    r.persist.bot_events(vec![alert(r.bot, "P1", "丁"), alert(r.bot, "P1", "戊")]);
    settle(400).await;
    assert_eq!(r.tg.texts().len(), 2, "{:?}", r.tg.texts());
    assert_eq!(r.notifier.status().suppressed, 3);
    // 窗口过去之后的第一条会说明之前压掉了几条
    settle(1300).await;
    r.persist.bot_events(vec![alert(r.bot, "P0", "己")]);
    sent(3).await;
    let t = r.tg.texts()[2].clone();
    assert!(t.starts_with("（此前有 3 条告警") && t.contains("P0 己"), "{t}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transient_failures_are_retried_but_a_wrong_token_or_chat_is_not() {
    let r = rig(fast()).await;
    // 先 500 再 429（让它马上重试）再成功：同一条消息发 3 次，最终成功
    r.tg.script.lock().push_back((500, json!({"ok": false, "description": "Internal"})));
    r.tg.script.lock().push_back((429, json!({"ok": false, "description": "Too Many Requests", "parameters": {"retry_after": 0}})));
    r.notifier.announce("测试一").await.unwrap();
    assert_eq!(r.tg.requests.lock().len(), 3);
    assert!(r.tg.texts().iter().all(|t| t == "测试一"));
    let st = r.notifier.status();
    assert_eq!((st.sent, st.failed), (1, 0));

    // token 不对：Telegram 回 401，不重试，错误如实记下来
    r.tg.requests.lock().clear();
    r.tg.script.lock().push_back((401, json!({"ok": false, "error_code": 401, "description": "Unauthorized"})));
    let e = r.notifier.announce("测试二").await.unwrap_err();
    assert!(e.contains("401") && e.contains("Unauthorized"), "{e}");
    assert_eq!(r.tg.requests.lock().len(), 1, "401 重试没有意义");
    // chat 不对：400，同样不重试
    r.tg.script.lock().push_back((400, json!({"ok": false, "description": "Bad Request: chat not found"})));
    assert!(r.notifier.announce("测试三").await.unwrap_err().contains("chat not found"));
    assert_eq!(r.tg.requests.lock().len(), 2);
    // 一直 5xx：重试用尽就放弃，只算失败一次
    for _ in 0..3 {
        r.tg.script.lock().push_back((502, json!({"ok": false})));
    }
    assert!(r.notifier.announce("测试四").await.is_err());
    assert_eq!(r.tg.requests.lock().len(), 5);
    let st = r.notifier.status();
    assert_eq!((st.sent, st.failed), (1, 3));
    assert!(st.last_error.as_deref().is_some_and(|m| m.contains("UTC")), "{:?}", st.last_error);
    // 恢复之后成功会清掉最近的错误
    r.notifier.announce("测试五").await.unwrap();
    assert!(r.notifier.status().last_error.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bot_token_never_shows_up_in_errors_status_or_logs_text() {
    // 1) 连不上（URL 里有 token，reqwest 的错误默认会带 URL）
    let (store, _) = store_with_a_live_bot();
    let n = Notifier::spawn(TelegramCfg::new(TOKEN, CHAT).unwrap().with_api_base("http://127.0.0.1:1"), store, fast());
    let e = n.announce("x").await.unwrap_err();
    assert!(!e.contains("AAE-secret_token-xyz") && !e.contains(TOKEN), "{e}");
    let st = serde_json::to_string(&n.status()).unwrap();
    assert!(!st.contains("secret_token") && !st.contains(CHAT), "状态里不能有 token 和 chat id：{st}");
    // 2) 对端在响应里回显了 token（比如把请求路径写进错误说明）：也要抹掉
    let r = rig(fast()).await;
    r.tg.script.lock().push_back((400, json!({"ok": false, "description": format!("bad request to /bot{TOKEN}/sendMessage")})));
    let e = r.notifier.announce("x").await.unwrap_err();
    assert!(!e.contains("AAE-secret_token-xyz") && e.contains("<token>"), "{e}");
    assert!(!r.notifier.status().last_error.unwrap().contains("secret_token"));
}

/// 端到端：一个实盘 Bot 的网关告警触发自动暂停，这条 P1 告警会被推到 Telegram（Bot 名称、实盘标记、内容都在）
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bots_alert_reaches_telegram_through_the_runtime() {
    use moi_core::trade::{AlertLevel, Command, LaneId, MarginView};
    use moi_core::Venue;
    use moi_runtime::{LaneAttach, LiveAttach, LiveCfg, LiveLimits, Runtime};
    use moi_sim::{LiveSink, SimOut};
    use moi_strategy::{Calendar, LighterTier};
    use std::collections::VecDeque;

    struct Sink(Arc<Mutex<VecDeque<SimOut>>>);
    impl LiveSink for Sink {
        fn submit(&mut self, _: &Command, _: i64) {}
        fn poll(&mut self) -> Vec<SimOut> {
            self.0.lock().drain(..).collect()
        }
    }

    let (base, _mock) = start_mock().await;
    let (tg_base, tg) = start_telegram().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    rt.configure_live(LiveCfg { allow: true, ..LiveCfg::default() });
    // 没配置通道：状态是“没配置”，announce 明确报错
    assert!(!rt.alert_status().configured);
    assert!(rt.announce("x").await.unwrap_err().contains("没有配置"));
    rt.configure_alerts(TelegramCfg::new(TOKEN, CHAT).unwrap().with_api_base(&tg_base), Limits { coalesce: Duration::from_millis(100), ..fast() });
    assert!(rt.alert_status().configured);

    let live = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let st = fast_strategy(&mut s, "t");
        make_live_bot(&mut s, "实盘甲", st, &[p], "e1")
    };
    let out = Arc::new(Mutex::new(VecDeque::new()));
    let health = Arc::new(moi_live::GwHealth::default());
    health.lighter_stream_up.store(true, std::sync::atomic::Ordering::SeqCst);
    let att = LiveAttach {
        sink: Box::new(Sink(out.clone())),
        wakeup: None,
        lane: LaneAttach { tier: LighterTier::Standard, hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 7 },
        positions: vec![],
        margins: vec![
            (LaneId(0), Venue::Hyperliquid, MarginView { equity_usd: 5000.0, margin_used_usd: 0.0, available_usd: 5000.0 }),
            (LaneId(0), Venue::Lighter, MarginView { equity_usd: 5000.0, margin_used_usd: 0.0, available_usd: 5000.0 }),
        ],
        leverage_errors: vec![],
        intent_base: 5_000_000,
        hl_account_id: 1,
        lt_account_id: 2,
        limits: LiveLimits { total_notional_ceiling_usd: 1000.0, auto_resume_secs: 30 },
        health,
        clamps: vec![],
        restored_lots: None,
    };
    rt.start_bot_live(live, att).await.unwrap();
    wait_for("启动", 15, || rt.bot_snapshot(live).filter(|s| s.live.is_some())).await;
    rt.resume_bot(live).await.unwrap();
    wait_for("已恢复交易", 10, || rt.bot_snapshot(live).filter(|s| !s.paused)).await;
    // P2 提示：不推；P1 网关告警：自动暂停并推送
    out.lock().push_back(SimOut::Alert(AlertLevel::P2, "只是个提示".into()));
    out.lock().push_back(SimOut::Alert(AlertLevel::P1, "lane 0 的 Lighter 私有订单流断开".into()));
    wait_for("Telegram 收到告警", 10, || (!tg.requests.lock().is_empty() && rt.alert_status().sent >= 1).then_some(())).await;
    let t = tg.texts().join("\n---\n");
    assert!(t.contains("[实盘] 实盘甲") && t.contains("已自动暂停开仓") && t.contains("Lighter 私有订单流断开"), "{t}");
    assert!(!t.contains("只是个提示"), "{t}");
    assert!(rt.alert_status().sent >= 1);
    rt.shutdown();
}
