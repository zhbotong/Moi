//! 跨所对冲的接口测试：模板类型、对冲 Bot 的创建 / 修改校验、杠杆与金额预览、历史轮次。

mod common;

use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_runtime::{LiveCfg, Runtime};
use moi_store::{NewHedgeRound, NewMarket, NewPair, NewSource, Store};
use moi_strategy::Calendar;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

struct Env {
    base: String,
    http: reqwest::Client,
    store: Arc<Mutex<Store>>,
}

impl Env {
    async fn call(&self, m: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.http.request(m.clone(), format!("{}{path}", self.base));
        if m != Method::GET {
            r = r.header("content-type", "application/json");
        }
        if let Some(b) = body {
            r = r.body(b.to_string());
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn get(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::GET, p, None).await
    }
    async fn post(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::POST, p, Some(b)).await
    }
    async fn patch(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, p, Some(b)).await
    }
    /// 在库里造一个已确认的匹配对（外键需要它真实存在）。`dex` 为空 = HL 主 dex。返回匹配对 id。
    fn make_pair(&self, hl_coin: &str, dex: &str, lt_market: u32) -> i64 {
        let mut s = self.store.lock();
        let src = |ex: &str| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: "http://127.0.0.1:1".into(), dex: if ex == "hyperliquid" { dex.into() } else { String::new() }, label: format!("{ex}-{dex}"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid"), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter"), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "X".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: if ext.contains(':') { r#"{"only_isolated":false}"#.into() } else { "{}".into() },
        };
        let mut hm: Vec<NewMarket> = s.markets_of_sources(&[hl]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        let mut lm: Vec<NewMarket> = s.markets_of_sources(&[lt]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        hm.push(mk(hl_coin));
        lm.push(mk(&lt_market.to_string()));
        s.replace_markets(hl, &hm, 2).unwrap();
        s.replace_markets(lt, &lm, 2).unwrap();
        let h = s.markets_of_sources(&[hl]).unwrap().into_iter().find(|m| m.ext_id == hl_coin).unwrap().id;
        let l = s.markets_of_sources(&[lt]).unwrap().into_iter().find(|m| m.ext_id == lt_market.to_string()).unwrap().id;
        s.create_pair(&NewPair { symbol: hl_coin.rsplit(':').next().unwrap().into(), hl_market_id: h, lt_market_id: l, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
    }
}

async fn env() -> Env {
    env_with_live(false).await
}

async fn env_with_live(allow_live: bool) -> Env {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let store = state.shared_store();
    let rt = Runtime::new(store.clone(), Calendar::nyse_default());
    if allow_live { rt.configure_live(LiveCfg { allow: true, ..Default::default() }); }
    state = state.with_runtime(rt);
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), http, store }
}

#[tokio::test]
async fn a_hedge_bot_can_be_configured_for_live_when_the_global_gate_is_open() {
    let e = env_with_live(true).await;
    let pair = e.make_pair("io:SNDK", "io", 15);
    let (_, strategy) = e.post("/api/strategies", json!({"name":"对冲", "kind":"hedge"})).await;
    let (status, bot) = e.post("/api/bots", json!({"name":"实盘对冲", "strategy_id":strategy["id"], "mode":"live", "algo":"e1", "first_leg":"hyperliquid", "pairs":[{"pair_id":pair}], "hedge":hedge_cfg()})).await;
    assert_eq!(status, StatusCode::OK, "{bot}");
    assert_eq!((bot["mode"].as_str(), bot["kind"].as_str()), (Some("live"), Some("hedge")));
    let (bad, body) = e.post("/api/bots", json!({"name":"错误算法", "strategy_id":strategy["id"], "mode":"paper", "algo":"e3", "pairs":[{"pair_id":pair}], "hedge":hedge_cfg()})).await;
    assert_eq!(bad, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_algo");
}

fn hedge_cfg() -> Value {
    json!({ "hold_min_minutes": 30, "hold_max_minutes": 90, "wait_min_minutes": 5, "wait_max_minutes": 20, "leverage": 10, "liq_threshold_pct": 5, "max_leg_usd": 500 })
}

#[tokio::test]
async fn templates_have_a_kind_and_the_schema_says_which_groups_belong_to_which() {
    let e = env().await;
    let (s, spread) = e.post("/api/strategies", json!({ "name": "价差" })).await;
    assert_eq!(s, StatusCode::OK, "{spread}");
    assert_eq!(spread["kind"], "spread", "不给类型 = 价差套利（和以前一样）");
    let (s, hedge) = e.post("/api/strategies", json!({ "name": "对冲", "kind": "hedge" })).await;
    assert_eq!(s, StatusCode::OK, "{hedge}");
    assert_eq!(hedge["kind"], "hedge");
    assert_eq!(hedge["params"]["hedge"]["cost_cap_bp"], 10.0, "对冲参数带默认值");
    // 复制时跟着源模板的类型
    let (_, copy) = e.post("/api/strategies", json!({ "name": "对冲副本", "copy_from": hedge["id"] })).await;
    assert_eq!(copy["kind"], "hedge");
    let (s, bad) = e.post("/api/strategies", json!({ "name": "坏", "kind": "other" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    // 参数表：对冲参数是热更新的；分组标了属于哪种模板
    let (_, schema) = e.get("/api/strategies/schema").await;
    let groups = schema["groups"].as_array().unwrap();
    let kinds_of = |id: &str| groups.iter().find(|g| g["id"] == id).unwrap()["kinds"].clone();
    assert_eq!(kinds_of("hedge_liq"), json!(["hedge"]));
    assert_eq!(kinds_of("signal"), json!(["spread"]));
    assert_eq!(kinds_of("fees"), json!(["spread", "hedge"]));
    let f = schema["fields"].as_array().unwrap().iter().find(|f| f["path"] == "hedge.open_dist_mult").unwrap().clone();
    assert_eq!((f["hot"].clone(), f["group"].clone()), (json!(true), json!("hedge_liq")));
    // 改对冲参数：跨字段约束（整轮平仓倍数 < 1 < 预警倍数 ≤ 开仓距离倍数）
    let id = hedge["id"].as_i64().unwrap();
    let (s, r) = e.post(&format!("/api/strategies/{id}/params/preview"), json!({ "patch": { "hedge": { "warn_mult": 3.0 } } })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    let (s, r) = e.post(&format!("/api/strategies/{id}/params/preview"), json!({ "patch": { "hedge": { "warn_mult": 2.0 } } })).await;
    assert_eq!(s, StatusCode::OK, "{r}");
}

#[tokio::test]
async fn hedge_bots_need_a_hedge_template_and_config_and_run_every_pair_around_the_clock() {
    let e = env().await;
    let p = e.make_pair("io:SNDK", "io", 15);
    let (_, spread) = e.post("/api/strategies", json!({ "name": "价差" })).await;
    let (_, hedge) = e.post("/api/strategies", json!({ "name": "对冲", "kind": "hedge" })).await;
    let (sid, hid) = (spread["id"].as_i64().unwrap(), hedge["id"].as_i64().unwrap());
    let pairs = json!([{ "pair_id": p, "session_kind": "nyse" }]);

    let (s, r) = e.post("/api/bots", json!({ "name": "缺配置", "strategy_id": hid, "pairs": pairs })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("hedge_cfg_required")), "{r}");
    let (s, r) = e.post("/api/bots", json!({ "name": "价差带配置", "strategy_id": sid, "pairs": pairs, "hedge": hedge_cfg() })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("hedge_cfg_unexpected")), "{r}");
    let mut bad = hedge_cfg();
    bad["hold_min_minutes"] = json!(100);
    let (s, r) = e.post("/api/bots", json!({ "name": "坏配置", "strategy_id": hid, "pairs": pairs, "hedge": bad })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_hedge")), "{r}");
    let mut missing_cap = hedge_cfg();
    missing_cap.as_object_mut().unwrap().remove("max_leg_usd");
    let (s, r) = e.post("/api/bots", json!({ "name": "缺每腿上限", "strategy_id": hid, "pairs": pairs, "hedge": missing_cap })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_hedge")), "{r}");

    let (s, bot) = e.post("/api/bots", json!({ "name": "对冲一号", "strategy_id": hid, "pairs": pairs, "hedge": hedge_cfg() })).await;
    assert_eq!(s, StatusCode::OK, "{bot}");
    assert_eq!(bot["kind"], "hedge");
    assert_eq!(bot["hedge"]["leverage"], 10.0);
    let seed = bot["hedge"]["seed"].as_u64().unwrap();
    assert!(seed != 0, "没给种子：接口随机给一个");
    assert_eq!(bot["pairs"][0]["session_kind"], "24x7", "对冲一律按全天候，不看美股时段");
    let id = bot["id"].as_i64().unwrap();

    // 不能换成价差模板；改对冲配置时种子保持不变
    let (s, r) = e.patch(&format!("/api/bots/{id}"), json!({ "strategy_id": sid })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("strategy_kind_mismatch")), "{r}");
    let mut cfg = hedge_cfg();
    cfg["leverage"] = json!(3);
    let (s, r) = e.patch(&format!("/api/bots/{id}"), json!({ "hedge": cfg })).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!((r["hedge"]["leverage"].clone(), r["hedge"]["seed"].as_u64()), (json!(3.0), Some(seed)));
    // 价差 Bot 不能塞对冲配置
    let (_, sb) = e.post("/api/bots", json!({ "name": "价差一号", "strategy_id": sid, "pairs": pairs })).await;
    assert_eq!(sb["kind"], "spread");
    let (s, r) = e.patch(&format!("/api/bots/{}", sb["id"]), json!({ "hedge": hedge_cfg() })).await;
    assert_eq!((s, r["error"]["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("hedge_cfg_unexpected")), "{r}");
    // 实盘总闸没打开时照例拒绝。
    let (s, _) = e.patch(&format!("/api/bots/{id}"), json!({ "mode": "live" })).await;
    assert!(s == StatusCode::FORBIDDEN || s == StatusCode::UNPROCESSABLE_ENTITY, "{s}");
}

#[tokio::test]
async fn preview_shows_the_effective_leverage_the_binding_limit_and_the_distance_to_liquidation() {
    let e = env().await;
    let p = e.make_pair("io:SNDK", "io", 15);
    let (_, hedge) = e.post("/api/strategies", json!({ "name": "对冲", "kind": "hedge" })).await;
    let (s, v) = e.post("/api/hedge/preview", json!({ "strategy_id": hedge["id"], "pairs": [p, 999], "hedge": hedge_cfg() })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["cfg_error"].is_null());
    let row = &v["rows"][0];
    // 全仓按账户权益限制名义额，10x 无须被逐仓爆仓公式钳到 8x；全局风控 3x 仍会挡住。
    assert_eq!((row["ok"].clone(), row["lev_hl"].clone(), row["lev_lt"].clone()), (json!(false), json!(10), json!(10)), "全局风控 3x 应挡住 10x：{row}");
    assert_eq!(row["lev_note"], "按你设的");
    assert!(row["note"].as_str().unwrap().contains("全局风控"), "{row}");
    assert!((row["fees_bp"].as_f64().unwrap() - 18.0).abs() < 1e-9, "默认费率表：这个市场不是 growth 模式，HIP-3 吃单 9bp × 2 + Lighter 0：{row}");
    assert_eq!(v["rows"][1]["ok"], false, "不存在的匹配对单独说明，不让整个预览失败");
    let mut within_global = hedge_cfg();
    within_global["leverage"] = json!(3);
    let (_, v) = e.post("/api/hedge/preview", json!({ "strategy_id": hedge["id"], "pairs": [p], "hedge": within_global })).await;
    let row = &v["rows"][0];
    assert_eq!((row["ok"].clone(), row["lev_hl"].clone(), row["leg_usd"].clone()), (json!(true), json!(3), json!(500.0)), "{row}");
    assert!(row["dist_hl_pct"].as_f64().unwrap() >= 10.0, "全仓按账户权益核算开仓爆仓距离：{row}");
    // 配置本身不合法：照样给预览，同时把错误带回来
    let mut bad = hedge_cfg();
    bad["wait_min_minutes"] = json!(50);
    let (_, v) = e.post("/api/hedge/preview", json!({ "pairs": [p], "hedge": bad })).await;
    assert!(v["cfg_error"].as_str().unwrap().contains("等待时间"), "{v}");
}

#[tokio::test]
async fn rounds_endpoint_lists_finished_rounds_newest_first_with_totals() {
    let e = env().await;
    let p = e.make_pair("io:SNDK", "io", 15);
    let (_, hedge) = e.post("/api/strategies", json!({ "name": "对冲", "kind": "hedge" })).await;
    let (_, bot) = e.post("/api/bots", json!({ "name": "对冲一号", "strategy_id": hedge["id"], "pairs": [{ "pair_id": p }], "hedge": hedge_cfg() })).await;
    let id = bot["id"].as_i64().unwrap();
    for (no, net) in [(1, -0.4), (2, 0.1)] {
        e.store.lock().insert_hedge_round(&NewHedgeRound { bot_id: id, round_no: no, symbol: "SNDK".into(), dir: "+".into(), started_at: no * 100, ended_at: no * 100 + 50, end_reason: "平仓完成".into(), volume_usd: 2000.0, fees_usd: 0.2, funding_usd: 0.05, net_usd: net, json: json!({ "no": no, "slices": 4 }).to_string() }).unwrap();
    }
    let (s, v) = e.get(&format!("/api/bots/{id}/rounds")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["totals"]["rounds"], 2);
    assert!((v["totals"]["net_usd"].as_f64().unwrap() + 0.3).abs() < 1e-9);
    assert_eq!(v["rounds"][0]["round_no"], 2, "新的在前");
    assert_eq!(v["rounds"][0]["record"]["slices"], 4, "完整记录解析后带上");
    let (s, _) = e.get("/api/bots/9999/rounds").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}
