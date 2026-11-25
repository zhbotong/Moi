//! 跨所对冲 Bot 走真实的运行时：数据库 → 行情 hub（本地 mock 交易所的 WebSocket）→ Bot actor → 快照 / 落库。

mod common;

use common::*;
use moi_runtime::Runtime;
use moi_store::{NewBot, Store};
use moi_strategy::Calendar;
use moi_trader::hotparams::ParamSet;
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_hedge_bot_opens_a_round_is_healthy_without_warmup_and_its_round_is_saved_when_stopped() {
    let (base, _mock) = start_mock().await;
    let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
    let (bot, pair) = {
        let mut s = store.lock();
        let p = make_pair(&mut s, &base, "io:NVDA", 15);
        let mut params = ParamSet::template();
        params.hedge.slice_gap_s = 0.5;
        let st = s.create_strategy_kind("对冲", "", &serde_json::to_string(&params).unwrap(), "hedge", "test", "创建", 1).unwrap();
        let paper = json!({"hl_latency_ms": 50, "lighter_latency_ms": 50, "jitter_ms": 0});
        let hedge = json!({"hold_min_minutes": 30, "hold_max_minutes": 30, "wait_min_minutes": 5, "wait_max_minutes": 5, "leverage": 5, "liq_threshold_pct": 5, "max_leg_usd": 500, "seed": 9});
        let nb = NewBot { name: "对冲一号".into(), note: String::new(), strategy_id: st.id, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: paper.to_string(), hedge_cfg_json: hedge.to_string() };
        // 故意存成 nyse：对冲 Bot 启动时一律按全天候跑
        (s.create_bot(&nb, &[(p, "nyse".into(), true)], 1).unwrap().id, p)
    };
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    let mut limits = rt.risk_state().limits;
    limits.max_leg_leverage = 5.0;
    rt.on_risk_applied(limits, 2);
    rt.start_bot(bot).await.unwrap();
    rt.resume_bot(bot).await.unwrap();

    let snap = wait_for("建好第一轮的仓位", 20, || {
        let s = rt.bot_snapshot(bot)?;
        let h = s.trading.as_ref()?.hedge.as_ref()?;
        h.round.as_ref().filter(|r| r.phase == "holding").map(|_| s.clone())
    })
    .await;
    let h = snap.trading.as_ref().unwrap().hedge.as_ref().unwrap();
    let r = h.round.as_ref().unwrap();
    assert_eq!((r.symbol.as_str(), r.lev_hl), ("NVDA", 5), "{r:#?}");
    assert!((r.held_qty - r.target_qty).abs() < 1e-9, "{r:#?}");
    // 估计器没预热、按 nyse 存的对：价差 Bot 会报“预热中 / 休市”，对冲 Bot 不看这些
    assert_eq!(snap.pairs[0].view.session, "24X7", "按全天候跑");
    assert_eq!((snap.health.pairs_total, snap.health.pairs_ready), (1, 1), "{:#?}", snap.health);
    assert!(snap.health.issues.is_empty() && snap.health.idle_since_ms.is_none(), "{:#?}", snap.health);

    // 停止：先平仓，这一轮按“停止”结束并写进 hedge_rounds
    let out = rt.stop_bot(bot, true).await.unwrap();
    assert!(out.flat, "{out:?}");
    let rows = wait_for("轮次记录落库", 10, || {
        let rows = store.lock().hedge_rounds(bot, 10).unwrap();
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].end_reason.contains("停止"), "{:?}", rows[0]);
    assert_eq!(rows[0].symbol, "NVDA");
    assert!(rows[0].volume_usd > 1_500.0, "开平各两腿：{:?}", rows[0]);
    let rec: serde_json::Value = serde_json::from_str(&rows[0].json).unwrap();
    assert_eq!(rec["lev_hl"], 5);
    // 过程说明也进了 Bot 的事件
    let evs = store.lock().bot_events(bot, None, Some("Hedge"), 50).unwrap();
    assert!(evs.iter().any(|e| e.json.contains("第 1 轮")), "{evs:?}");
    let _ = pair;
    rt.shutdown();
}
