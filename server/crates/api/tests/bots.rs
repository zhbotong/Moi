//! Bot 与全局风控接口集成测试：进程内起真实的 axum 服务，走真实的 HTTP + SQLite（内存库）。

mod common;

use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_runtime::Runtime;
use moi_store::{BotPatch, NewMarket, NewPair, NewSource, Store};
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

async fn env_with(runtime: bool) -> Env {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let store = state.shared_store();
    if runtime {
        state = state.with_runtime(Runtime::new(store.clone(), Calendar::nyse_default()));
    }
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), http, store }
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
    async fn delete(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::DELETE, p, None).await
    }

    /// 在库里造一个已确认的匹配对（外键需要它真实存在）。`dex` 为空 = HL 主 dex。返回匹配对 id。
    fn make_pair(&self, hl_coin: &str, dex: &str, lt_market: u32) -> i64 {
        let mut s = self.store.lock();
        let src = |ex: &str| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: "http://127.0.0.1:1".into(), dex: if ex == "hyperliquid" { dex.into() } else { String::new() }, label: format!("{ex}-{dex}"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid"), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter"), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "X".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: "{}".into(),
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

fn err_code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}


async fn strategy(e: &Env, name: &str) -> i64 {
    e.post("/api/strategies", json!({"name": name})).await.1["id"].as_i64().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_crud_validation_and_live_is_refused() {
    let e = env_with(true).await;
    let (p1, p2) = (e.make_pair("io:NVDA", "io", 15), e.make_pair("io:AAPL", "io", 10));
    let other_dex = e.make_pair("xyz:NVDA", "xyz", 15);
    let sid = strategy(&e, "模板").await;
    let body = |pairs: Value| json!({"name": "b1", "strategy_id": sid, "pairs": pairs});

    // 创建：缺省值、时段类型按数据源推
    let (s, b) = e.post("/api/bots", body(json!([{"pair_id": p1}, {"pair_id": p2, "session_kind": "24x7", "enabled": false}]))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!((b["mode"].clone(), b["algo"].clone(), b["state"].clone(), b["strategy_name"].clone()), (json!("paper"), json!("e1"), json!("stopped"), json!("模板")));
    assert_eq!(b["paper"]["init_equity_usd"], json!(5000.0), "纸面参数缺省是 Top 的默认值");
    let kinds: Vec<(String, bool)> = b["pairs"].as_array().unwrap().iter().map(|p| (p["session_kind"].as_str().unwrap().into(), p["enabled"].as_bool().unwrap())).collect();
    assert_eq!(kinds, vec![("nyse".into(), true), ("24x7".into(), false)]);
    let id = b["id"].as_i64().unwrap();

    // 校验
    assert_eq!(err_code(&e.post("/api/bots", body(json!([{"pair_id": p1}]))).await.1), "label_taken");
    let (s, live) = e.post("/api/bots", json!({"name": "L", "strategy_id": sid, "mode": "live", "pairs": [{"pair_id": p1}]})).await;
    assert_eq!((s, err_code(&live)), (StatusCode::FORBIDDEN, "live_disabled"));
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": []})).await.1), "no_pairs");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": [{"pair_id": p1}, {"pair_id": p1}]})).await.1), "duplicate_pair");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": [{"pair_id": 9999}]})).await.1), "unknown_pair");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": 9999, "pairs": [{"pair_id": p1}]})).await.1), "unknown_strategy");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "algo": "e9", "pairs": [{"pair_id": p1}]})).await.1), "invalid_algo");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": [{"pair_id": p1, "session_kind": "crypto"}]})).await.1), "invalid_session_kind");
    // 来自两个不同 HL 数据源（不同 dex）的匹配对不能放进同一个 Bot
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": [{"pair_id": p1}, {"pair_id": other_dex}]})).await.1), "mixed_sources");
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid, "paper": {"init_equity_usd": 1.0}, "pairs": [{"pair_id": p1}]})).await.1), "invalid_paper");
    // 归档的模板不能用
    let sid2 = strategy(&e, "旧").await;
    e.patch(&format!("/api/strategies/{sid2}"), json!({"archived": true})).await;
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "x", "strategy_id": sid2, "pairs": [{"pair_id": p1}]})).await.1), "strategy_archived");

    // 停止状态下可以换匹配对、改纸面参数
    let (s, u) = e.patch(&format!("/api/bots/{id}"), json!({"name": "b1x", "paper": {"init_equity_usd": 8000.0}, "pairs": [{"pair_id": p2}]})).await;
    assert_eq!(s, StatusCode::OK, "{u}");
    assert_eq!((u["name"].clone(), u["algo"].clone(), u["paper"]["init_equity_usd"].clone(), u["pairs"].as_array().unwrap().len()), (json!("b1x"), json!("e1"), json!(8000.0), 1));
    // 被 Bot 用着：模板删不掉、匹配对解除不了，并且说清楚是谁在用
    let (s, d) = e.delete(&format!("/api/strategies/{sid}")).await;
    assert_eq!((s, err_code(&d)), (StatusCode::CONFLICT, "in_use"));
    let (s, d) = e.delete(&format!("/api/market-pairs/{p2}")).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(d["error"]["message"].as_str().unwrap().contains("b1x"), "{d}");
    // 列表 / 详情 / 删除
    assert_eq!(e.get("/api/bots").await.1.as_array().unwrap().len(), 1);
    assert_eq!(e.get(&format!("/api/bots/{id}")).await.1["name"], json!("b1x"));
    assert_eq!(e.delete(&format!("/api/bots/{id}")).await.0, StatusCode::OK);
    assert_eq!(e.get(&format!("/api/bots/{id}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.delete(&format!("/api/strategies/{sid}")).await.0, StatusCode::OK, "Bot 删了，模板才能删");
}

#[tokio::test]
async fn removed_maker_bots_are_unavailable_in_the_api_and_kept_in_storage() {
    let e = env_with(true).await;
    let sid = strategy(&e, "模板").await;
    let pair = e.make_pair("NVDA", "", 15);
    let mut request = json!({"name": "旧 Bot", "strategy_id": sid, "pairs": [{"pair_id": pair}]});
    request["algo"] = json!("e3");
    assert_eq!(err_code(&e.post("/api/bots", request.clone()).await.1), "invalid_algo");
    request["algo"] = json!("e1");
    let (status, bot) = e.post("/api/bots", request).await;
    assert_eq!(status, StatusCode::OK, "{bot}");
    let id = bot["id"].as_i64().unwrap();
    let route = format!("/api/bots/{id}");
    assert_eq!(err_code(&e.patch(&route, json!({"algo": "e3"})).await.1), "invalid_algo");
    e.store.lock().update_bot(id, &BotPatch { algo: Some("e3".into()), ..Default::default() }, 20).unwrap();
    assert!(e.get("/api/bots").await.1.as_array().unwrap().is_empty());
    assert_eq!(e.get(&route).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.post(&format!("{route}/start"), json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.store.lock().get_bot(id).unwrap().unwrap().algo, "e3");
    assert_eq!(e.get("/api/arcus-maker").await.0, StatusCode::NOT_FOUND);
    assert!(e.get("/api/runtime").await.1.get("arcus").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_lifecycle_claims_pause_resume_and_stopped_snapshot() {
    let e = env_with(true).await;
    let (p1, p2) = (e.make_pair("io:NVDA", "io", 15), e.make_pair("io:AAPL", "io", 10));
    let sid = strategy(&e, "t").await;
    let a = e.post("/api/bots", json!({"name": "A", "strategy_id": sid, "pairs": [{"pair_id": p1}, {"pair_id": p2}]})).await.1["id"].as_i64().unwrap();
    let b = e.post("/api/bots", json!({"name": "B", "strategy_id": sid, "pairs": [{"pair_id": p2}]})).await.1["id"].as_i64().unwrap();

    // 没启动：快照是 stopped；运行控制是 409
    let (s, snap) = e.get(&format!("/api/bots/{a}/snapshot")).await;
    assert_eq!((s, snap["state"].clone()), (StatusCode::OK, json!("stopped")));
    assert_eq!(err_code(&e.post(&format!("/api/bots/{a}/pause"), json!({})).await.1), "bot_not_running");
    assert_eq!(err_code(&e.post(&format!("/api/bots/{a}/resume"), json!({})).await.1), "bot_not_running");

    // 启动：以暂停状态
    let (s, st) = e.post(&format!("/api/bots/{a}/start"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{st}");
    assert_eq!(st["state"], json!("running"));
    assert_eq!(err_code(&e.post(&format!("/api/bots/{a}/start"), json!({})).await.1), "bot_running");
    // 运行中不能改配置、不能删
    assert_eq!(err_code(&e.patch(&format!("/api/bots/{a}"), json!({"name": "zzz"})).await.1), "bot_running");
    assert_eq!(err_code(&e.delete(&format!("/api/bots/{a}")).await.1), "bot_running");
    // B 要的 p2 被运行中的 A 占着：409 并说出是谁
    let (s, c) = e.post(&format!("/api/bots/{b}/start"), json!({})).await;
    assert_eq!((s, err_code(&c)), (StatusCode::CONFLICT, "pair_claimed"));
    assert_eq!(c["error"]["details"]["conflicts"][0]["bot"], json!("A"), "{c}");

    // 快照（等第一次发布），初始是暂停的
    let mut snap = Value::Null;
    for _ in 0..40 {
        let (_, v) = e.get(&format!("/api/bots/{a}/snapshot")).await;
        if v["pairs"].as_array().is_some_and(|p| p.len() == 2) {
            snap = v;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!((snap["state"].clone(), snap["paused"].clone(), snap["kill"].clone()), (json!("running"), json!(true), json!("None")), "{snap}");
    // 恢复 → 不再暂停；再暂停
    assert_eq!(e.post(&format!("/api/bots/{a}/resume"), json!({})).await.0, StatusCode::OK);
    let mut paused = true;
    for _ in 0..40 {
        paused = e.get(&format!("/api/bots/{a}/snapshot")).await.1["paused"].as_bool().unwrap_or(true);
        if !paused {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(!paused, "恢复后快照里不应再是暂停");
    assert_eq!(e.post(&format!("/api/bots/{a}/pause"), json!({})).await.0, StatusCode::OK);
    // 列表里带汇总
    let (_, list) = e.get("/api/bots").await;
    assert_eq!(list[0]["state"], json!("running"));
    assert!(list[0]["summary"]["lots"].is_number(), "{list}");
    // 事件：启动留了一条 Control；游标之后没有新的
    let mut events = Value::Null;
    for _ in 0..40 {
        let (_, v) = e.get(&format!("/api/bots/{a}/events")).await;
        if v.as_array().is_some_and(|x| !x.is_empty()) {
            events = v;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(events[0]["kind"], json!("Control"), "{events}");
    let last = events[0]["id"].as_i64().unwrap();
    assert_eq!(e.get(&format!("/api/bots/{a}/events?after_id={last}")).await.1, json!([]));
    assert_eq!(e.get(&format!("/api/bots/{a}/pnl")).await.1["trades"], json!(0));
    // 解冻命令对没冻结的对是安全的
    assert_eq!(e.post(&format!("/api/bots/{a}/unfreeze"), json!({"pair_id": p1})).await.0, StatusCode::OK);

    // 停止：占用释放，B 可以起来
    let (s, out) = e.post(&format!("/api/bots/{a}/stop"), json!({"how": "hold"})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!((out["bot"]["state"].clone(), out["outcome"]["flat"].clone()), (json!("stopped"), json!(true)));
    assert_eq!(err_code(&e.post(&format!("/api/bots/{a}/stop"), json!({"how": "later"})).await.1), "invalid_how");
    assert_eq!(e.post(&format!("/api/bots/{b}/start"), json!({})).await.0, StatusCode::OK);
    // 默认 flatten 停止
    assert_eq!(e.post(&format!("/api/bots/{b}/stop"), json!({})).await.0, StatusCode::OK);
    // 运行时没启用时：控制接口 503，但配置照常
    let e2 = env_with(false).await;
    let p = e2.make_pair("io:NVDA", "io", 15);
    let sid = strategy(&e2, "t").await;
    let bid = e2.post("/api/bots", json!({"name": "x", "strategy_id": sid, "pairs": [{"pair_id": p}]})).await.1["id"].as_i64().unwrap();
    assert_eq!(err_code(&e2.post(&format!("/api/bots/{bid}/start"), json!({})).await.1), "runtime_disabled");
    assert_eq!(err_code(&e2.get("/api/risk").await.1), "runtime_disabled");
}

/// Bot 还在“运行”不等于在交易：列表里的 `summary.health` 要说出哪些匹配对现在不能开仓、为什么。
/// 2026-11-10 线上纸面 Bot 被风控停用品种后 16 小时没人知道，就是因为界面只看得到“运行中”。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_summary_health_names_pairs_that_cannot_open_and_risk_disabled_wins() {
    let e = env_with(true).await;
    let (p1, p2) = (e.make_pair("io:NVDA", "io", 15), e.make_pair("io:AAPL", "io", 10));
    let sid = strategy(&e, "t").await;
    let a = e.post("/api/bots", json!({"name": "H", "strategy_id": sid, "pairs": [{"pair_id": p1}, {"pair_id": p2}]})).await.1["id"].as_i64().unwrap();
    assert_eq!(e.post(&format!("/api/bots/{a}/start"), json!({})).await.0, StatusCode::OK);

    async fn health(e: &Env) -> Value {
        for _ in 0..60 {
            let (_, list) = e.get("/api/bots").await;
            let h = list[0]["summary"]["health"].clone();
            if h["pairs_total"] == json!(2) {
                return h;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Value::Null
    }
    let code_of = |h: &Value, pair: i64| h["issues"].as_array().and_then(|v| v.iter().find(|i| i["market_pair_id"] == json!(pair)).map(|i| i["code"].clone()));

    // 测试里没有行情：两个匹配对都不能开仓，原因是行情（data），不是休市也不是预热
    let h = health(&e).await;
    assert_eq!((h["pairs_total"].clone(), h["pairs_ready"].clone()), (json!(2), json!(0)), "{h}");
    assert_eq!((code_of(&h, p1), code_of(&h, p2)), (Some(json!("data")), Some(json!("data"))), "{h}");
    // 暂停着、没有可开仓的匹配对：没有“没动静”的计时
    assert!(h["idle_since_ms"].is_null(), "{h}");

    // 风控全局停用 p1：这一对的原因变成 risk_disabled（比行情问题优先——它是人 / 风控的决定，要让人看见），p2 不变
    assert_eq!(e.post(&format!("/api/risk/pairs/{p1}/disable"), json!({"reason": "t"})).await.0, StatusCode::OK);
    let mut seen = Value::Null;
    for _ in 0..60 {
        let h = health(&e).await;
        if code_of(&h, p1) == Some(json!("risk_disabled")) {
            seen = h;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!((code_of(&seen, p1), code_of(&seen, p2)), (Some(json!("risk_disabled")), Some(json!("data"))), "{seen}");
    // 快照里也带着：给界面和 Bot 详情用
    let (_, snap) = e.get(&format!("/api/bots/{a}/snapshot")).await;
    assert_eq!(snap["trading"]["disabled"].as_array().map(Vec::len), Some(1), "{snap}");
    assert!(snap["health"]["issues"].is_array(), "{snap}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_risk_limits_versions_kill_and_pair_disable() {
    let e = env_with(true).await;
    // 第一次读：默认限额，版本 1，没有 kill
    let (s, r) = e.get("/api/risk").await;
    assert_eq!(s, StatusCode::OK, "{r}");
    // 风控运行时要先 init（moid 启动时做）；这里用第一次 apply 之前的读取验证：没有初始化时版本是 0 → 先 apply 会 409
    let v0 = r["version"].as_i64().unwrap();
    assert!(r["fields"].as_array().unwrap().iter().all(|f| f["group"] == "risk"), "风控页只显示全局硬风控参数");
    assert_eq!(r["limits"]["max_total_notional_usd"], json!(20000.0));
    let url = |p: &str| format!("/api/risk/{p}");

    // 预览：列出变更；模板范围的参数在这里被拒
    let (s, pv) = e.post(&url("preview"), json!({"patch": {"trade": {"risk": {"max_total_notional_usd": 10000.0, "daily_loss_frac": 0.02}}}})).await;
    assert_eq!(s, StatusCode::OK, "{pv}");
    assert_eq!(pv["changes"].as_array().unwrap().len(), 2);
    let (s, bad) = e.post(&url("preview"), json!({"patch": {"strategy": {"u_usd": 300.0}}})).await;
    assert_eq!((s, err_code(&bad)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_params"));
    assert!(bad["error"]["message"].as_str().unwrap().contains("策略管理"), "{bad}");
    // 跨字段约束
    let (_, bad) = e.post(&url("preview"), json!({"patch": {"trade": {"risk": {"margin_warn": 0.8}}}})).await;
    assert!(bad["error"]["details"]["errors"][0].as_str().unwrap().contains("保证金线"), "{bad}");

    // 应用：版本 +1；过期版本 409；没有变更 422
    let (s, ap) = e.post(&url("apply"), json!({"patch": {"trade": {"risk": {"max_total_notional_usd": 10000.0}}}, "expect_version": v0, "note": "收紧"})).await;
    assert_eq!(s, StatusCode::OK, "{ap}");
    assert_eq!((ap["risk"]["version"].clone(), ap["risk"]["limits"]["max_total_notional_usd"].clone()), (json!(v0 + 1), json!(10000.0)));
    let (s, c) = e.post(&url("apply"), json!({"patch": {"trade": {"risk": {"max_total_notional_usd": 9000.0}}}, "expect_version": v0})).await;
    assert_eq!((s, err_code(&c), c["error"]["details"]["current_version"].clone()), (StatusCode::CONFLICT, "version_conflict", json!(v0 + 1)));
    assert_eq!(err_code(&e.post(&url("apply"), json!({"patch": {"trade": {"risk": {"max_total_notional_usd": 10000.0}}}, "expect_version": v0 + 1})).await.1), "no_changes");
    // 回滚：限额回到 20000，作为新版本
    let (s, rb) = e.post(&url("rollback"), json!({"expect_version": v0 + 1})).await;
    assert_eq!(s, StatusCode::OK, "{rb}");
    assert_eq!((rb["risk"]["version"].clone(), rb["risk"]["limits"]["max_total_notional_usd"].clone()), (json!(v0 + 2), json!(20000.0)));
    // 历史
    let (_, h) = e.get(&url("history")).await;
    assert_eq!(h[0]["version"], json!(v0 + 2));
    assert!(h[0]["note"].as_str().unwrap().contains("回滚"), "{h}");
    assert_eq!(h[1]["changes"][0]["path"], json!("trade.risk.max_total_notional_usd"));

    // kill：没有确认步骤，立刻生效并落库；等级非法 400；解除
    assert_eq!(err_code(&e.post(&url("kill"), json!({"level": 7})).await.1), "invalid_level");
    let (s, k) = e.post(&url("kill"), json!({"level": 2})).await;
    assert_eq!((s, k["kill_level"].clone()), (StatusCode::OK, json!(2)));
    assert_eq!(e.get("/api/risk").await.1["kill_level"], json!(2));
    let (_, k) = e.post(&url("clear-kill"), json!({})).await;
    assert_eq!(k["kill_level"], json!(0));
    assert_eq!(e.post(&url("pause-all"), json!({})).await.1["paused"], json!(0));

    // 匹配对的全局停用 / 启用
    let p = e.make_pair("io:NVDA", "io", 15);
    let (s, d) = e.post(&format!("/api/risk/pairs/{p}/disable"), json!({"reason": "数据有问题"})).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!((d["disabled_pairs"][0]["symbol"].clone(), d["disabled_pairs"][0]["reason"].clone()), (json!("NVDA"), json!("数据有问题")));
    let (_, d) = e.post(&format!("/api/risk/pairs/{p}/enable"), json!({})).await;
    assert_eq!(d["disabled_pairs"], json!([]));
    assert_eq!(e.post("/api/risk/pairs/9999/disable", json!({})).await.0, StatusCode::NOT_FOUND);
    // 审计里有 kill 和限额变更的记录
    let audit = e.get("/api/audit?limit=100").await.1.to_string();
    assert!(audit.contains("risk.kill") && audit.contains("risk.limits"), "{audit}");
}

/// `/api/alerts`：所有 Bot 的告警级事件汇到一处（界面右上角的通知读它），带 Bot 名称、是否实盘、品种名
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn alerts_collect_alert_level_events_of_every_bot_with_names_and_symbols() {
    let e = env_with(true).await;
    let (p1, p2) = (e.make_pair("io:NVDA", "io", 15), e.make_pair("io:AAPL", "io", 10));
    let sid = strategy(&e, "模板").await;
    let a = e.post("/api/bots", json!({"name": "甲", "strategy_id": sid, "pairs": [{"pair_id": p1}, {"pair_id": p2}]})).await.1["id"].as_i64().unwrap();
    let b = e.post("/api/bots", json!({"name": "乙", "strategy_id": sid, "pairs": [{"pair_id": p2}]})).await.1["id"].as_i64().unwrap();
    // 还没有任何告警
    assert_eq!(e.get("/api/alerts").await, (StatusCode::OK, json!({"alerts": []})));

    let ev = |bot_id: i64, ts: i64, kind: &str, level: &str, json: Value| moi_store::NewBotEvent { bot_id, ts, kind: kind.into(), level: level.into(), json: json.to_string() };
    e.store
        .lock()
        .insert_bot_events(&[
            ev(a, 1_000, "Fill", "info", json!({"Fill": {"pair": 0}})),
            ev(a, 2_000, "Alert", "alert", json!({"Alert": {"level": "P0", "msg": "UNHEDGED：lane 0 品种 1 冻结"}})),
            ev(a, 3_000, "GuardFreeze", "alert", json!({"GuardFreeze": {"lane": 0, "pair": 1, "reason": "重试用尽"}})),
            ev(b, 4_000, "Alert", "warn", json!({"Alert": {"level": "P2", "msg": "提醒"}})),
            ev(b, 5_000, "Alert", "alert", json!({"Alert": {"level": "P1", "msg": "已自动暂停开仓"}})),
        ])
        .unwrap();
    let (s, v) = e.get("/api/alerts").await;
    assert_eq!(s, StatusCode::OK);
    let rows = v["alerts"].as_array().unwrap();
    // 只有告警级的，新的在前，跨 Bot
    assert_eq!(rows.iter().map(|r| (r["ts"].as_i64().unwrap(), r["bot_name"].as_str().unwrap(), r["kind"].as_str().unwrap())).collect::<Vec<_>>(), vec![(5_000, "乙", "Alert"), (3_000, "甲", "GuardFreeze"), (2_000, "甲", "Alert")]);
    assert!(rows.iter().all(|r| r["level"] == "alert" && r["live"] == false));
    // 事件里的品种下标换成了品种名（甲的第 1 个匹配对是 AAPL）；没有下标的就是 null
    assert_eq!((rows[1]["symbol"].clone(), rows[1]["bot_id"].clone(), rows[1]["data"]["GuardFreeze"]["reason"].clone()), (json!("AAPL"), json!(a), json!("重试用尽")));
    assert_eq!((rows[0]["symbol"].clone(), rows[0]["data"]["Alert"]["msg"].clone()), (Value::Null, json!("已自动暂停开仓")));
    // limit
    assert_eq!(e.get("/api/alerts?limit=1").await.1["alerts"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_sizing_is_persisted_validated_and_independent_of_the_template() {
    let e = env_with(true).await;
    let pair = e.make_pair("io:NVDA", "io", 15);
    let sid = strategy(&e, "shared").await;
    let sizing = json!({"leverage": 5, "max_order_usd": 100.0, "max_position_usd": 800.0});
    let body = json!({"name": "sized", "strategy_id": sid, "pairs": [{"pair_id": pair}], "sizing": sizing});
    let (status, bot) = e.post("/api/bots", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{bot}");
    assert_eq!(bot["sizing"], sizing);
    let id = bot["id"].as_i64().unwrap();
    assert_eq!(e.get(&format!("/api/bots/{id}")).await.1["sizing"], sizing);
    let mut invalid = body;
    invalid["name"] = json!("invalid");
    invalid["sizing"]["max_position_usd"] = json!(50);
    assert_eq!(err_code(&e.post("/api/bots", invalid).await.1), "invalid_sizing");
    let updated = json!({"leverage": 2, "max_order_usd": 50.0, "max_position_usd": 300.0});
    let (status, bot) = e.patch(&format!("/api/bots/{id}"), json!({"sizing": updated})).await;
    assert_eq!(status, StatusCode::OK, "{bot}");
    assert_eq!(bot["sizing"], updated);
    let template = e.store.lock().get_strategy(sid).unwrap().unwrap();
    let params: Value = serde_json::from_str(&template.params_json).unwrap();
    assert_eq!(params["strategy"]["u_usd"], json!(500.0));
    let (status, _) = e.patch(&format!("/api/bots/{id}"), json!({"sizing": {"leverage": 0, "max_order_usd": 50, "max_position_usd": 300}})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(e.get(&format!("/api/bots/{id}")).await.1["sizing"], updated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_pair_overrides_roundtrip_and_validate_via_api() {
    let e = env_with(true).await;
    let nvda = e.make_pair("io:NVDA", "io", 15);
    let sndk = e.make_pair("io:SNDK", "io", 16);
    let sid = strategy(&e, "ov-strat").await;
    let ov = json!({
        "m_min": 8.0,
        "p_floor_bp": 4.0,
        "max_neg_entry_edge_bp": 2.0,
        "min_margin_cost_ratio": 2.0,
        "max_order_usd": 300.0,
        "max_position_usd": 800.0
    });
    let (status, bot) = e.post("/api/bots", json!({
        "name": "ov-bot",
        "strategy_id": sid,
        "pairs": [
            {"pair_id": nvda},
            {"pair_id": sndk, "overrides": ov}
        ]
    })).await;
    assert_eq!(status, StatusCode::OK, "{bot}");
    assert_eq!(bot["pairs"][0]["overrides"], json!({}));
    assert_eq!(bot["pairs"][1]["overrides"], ov);
    let id = bot["id"].as_i64().unwrap();
    let (_, fetched) = e.get(&format!("/api/bots/{id}")).await;
    assert_eq!(fetched["pairs"][1]["overrides"], ov);

    // PATCH 更新覆写并校验非法覆写
    let ov2 = json!({"m_min": 10.0, "max_position_usd": 600.0});
    let (status, patched) = e.patch(&format!("/api/bots/{id}"), json!({
        "pairs": [
            {"pair_id": nvda, "overrides": {}},
            {"pair_id": sndk, "overrides": ov2}
        ]
    })).await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["pairs"][1]["overrides"], ov2);

    let (status, err) = e.patch(&format!("/api/bots/{id}"), json!({
        "pairs": [{"pair_id": sndk, "overrides": {"max_order_usd": 0.0}}]
    })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err_code(&err), "invalid_overrides");
}

#[tokio::test]
async fn directional_bot_creates_with_single_market_starts_resumes_and_stops() {
    let e = env_with(true).await;
    // 在目录里放一个单市场（Hyperliquid BTC）
    let market_id = {
        let mut s = e.store.lock();
        let (src, _) = s.upsert_source(&NewSource { exchange: "hyperliquid".into(), network: "mainnet".into(), rest_url: "http://127.0.0.1:9".into(), dex: "".into(), label: "HL".into(), origin: "manual".into() }, 1).unwrap();
        s.replace_markets(src, &[NewMarket { ext_id: "0".into(), symbol: "BTC".into(), base: "BTC".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.001), min_quote: Some(10.0), max_leverage: Some(20.0), mark_px: Some(50000.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: "{}".into() }], 1).unwrap();
        s.markets_of_sources(&[src]).unwrap()[0].id
    };
    let (s, strat) = e.post("/api/strategies", json!({"name": "BTC 方向性", "kind": "directional"})).await;
    assert_eq!(s, StatusCode::OK, "{strat}");
    let sid = strat["id"].as_i64().unwrap();

    // 不选 targets 被拒
    let (s, err) = e.post("/api/bots", json!({"name": "空标的", "strategy_id": sid, "targets": []})).await;
    assert_eq!((s, err_code(&err)), (StatusCode::BAD_REQUEST, "no_targets"));

    // 创建单市场方向性纸面 Bot
    let (s, bot) = e.post("/api/bots", json!({"name": "BTC 均值回归 Bot", "strategy_id": sid, "targets": [{"market_id": market_id}]})).await;
    assert_eq!(s, StatusCode::OK, "{bot}");
    assert_eq!(bot["strategy_kind"], json!("directional"));
    assert_eq!(bot["targets"].as_array().unwrap().len(), 1);
    assert_eq!(bot["targets"][0]["symbol"], json!("BTC"));
    let bid = bot["id"].as_i64().unwrap();

    // 启动（默认暂停）→ 恢复 → 查快照 → 停止
    let (s, _) = e.post(&format!("/api/bots/{bid}/start"), json!({})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, snap) = e.get(&format!("/api/bots/{bid}/snapshot")).await;
    assert_eq!(s, StatusCode::OK, "{snap}");
    assert_eq!(snap["strategy_kind"], json!("directional"));
    assert_eq!(snap["paused"], json!(true));

    let (s, _) = e.post(&format!("/api/bots/{bid}/resume"), json!({})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, stop) = e.post(&format!("/api/bots/{bid}/stop"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{stop}");
    assert_eq!(stop["outcome"]["flat"], json!(true));
}
