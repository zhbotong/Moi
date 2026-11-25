//! 回测与行情录制接口集成测试：真实 HTTP + SQLite（内存库）。
//! 录制 → 回放的完整链路（带 mock 交易所的真实 WebSocket）在 moi-runtime 的 `tests/backtest.rs` 里；
//! 这里只验证接口本身：校验、状态流转、删除 / 取消的约束、录制开关的持久化和不可用时的说明。

mod common;

use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_runtime::Runtime;
use moi_store::{NewMarket, NewPair, NewSource, Store};
use moi_strategy::Calendar;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

struct Env {
    base: String,
    http: reqwest::Client,
    store: Arc<Mutex<Store>>,
    rt: Option<Arc<Runtime>>,
}

async fn env(runtime: bool, rec_dir: Option<&std::path::Path>) -> Env {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let store = state.shared_store();
    let mut rt = None;
    if runtime {
        let r = Runtime::new(store.clone(), Calendar::nyse_default());
        if let Some(d) = rec_dir {
            r.configure_recorder(d.to_path_buf(), 7, 0);
        }
        state = state.with_runtime(r.clone());
        rt = Some(r);
    }
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), http, store, rt }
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
    async fn put(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, p, Some(b)).await
    }
    async fn delete(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::DELETE, p, None).await
    }

    fn make_pair(&self, hl_coin: &str, lt_market: u32) -> i64 {
        let mut s = self.store.lock();
        let src = |ex: &str| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: "http://127.0.0.1:1".into(), dex: if ex == "hyperliquid" { "io".into() } else { String::new() }, label: ex.into(), origin: "manual".into() };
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
async fn requests_are_validated_and_say_why_when_recording_is_unavailable() {
    let e = env(true, None).await;
    let p = e.make_pair("io:NVDA", 15);
    let sid = strategy(&e, "模板").await;
    let req = |extra: Value| {
        let mut b = json!({"strategy_id": sid, "pairs": [{"pair_id": p}], "from_ms": 1000, "to_ms": 5000});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    // 没有配置录制目录：回测和录制开关都明确说明
    let (s, b) = e.post("/api/backtests", req(json!({}))).await;
    assert_eq!((s, err_code(&b)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_backtest"));
    assert!(b["error"]["message"].as_str().unwrap().contains("没有配置"), "{b}");
    let (s, b) = e.put("/api/recorder", json!({"enabled": true})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "recorder_unavailable"));
    let (s, b) = e.get("/api/recorder").await;
    assert_eq!((s, b["available"].clone(), b["enabled"].clone()), (StatusCode::OK, json!(false), json!(false)));
    // 参数校验（先于“有没有录制”之外的检查都由服务端给出原因）
    assert_eq!(err_code(&e.post("/api/backtests", req(json!({"algo": "e9"}))).await.1), "invalid_backtest");
    assert_eq!(err_code(&e.post("/api/backtests", req(json!({"algo": "e3"}))).await.1), "invalid_backtest");
    assert_eq!(err_code(&e.post("/api/backtests", req(json!({"first_leg": "x"}))).await.1), "invalid_backtest");
    // 没排进任何作业
    assert_eq!(e.get("/api/backtests").await.1["jobs"].as_array().unwrap().len(), 0);
    assert_eq!(e.get("/api/backtests/9999").await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.post("/api/backtests/9999/cancel", json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.delete("/api/backtests/9999").await.0, StatusCode::NOT_FOUND);
    // 没有运行时：整组接口 503
    let off = env(false, None).await;
    assert_eq!(off.get("/api/recordings").await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(off.post("/api/backtests", req(json!({}))).await.0, StatusCode::SERVICE_UNAVAILABLE);
    // 列表（读库）没有运行时也能看历史作业
    assert_eq!(off.get("/api/backtests").await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recorder_switch_persists_and_jobs_are_listed_read_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let e = env(true, Some(dir.path())).await;
    // 开关：默认关；打开后落库；runtime 状态里也能看到
    let (s, b) = e.get("/api/recorder").await;
    assert_eq!((s, b["available"].clone(), b["enabled"].clone(), b["retention_days"].clone()), (StatusCode::OK, json!(true), json!(false), json!(7)));
    let (s, b) = e.put("/api/recorder", json!({"enabled": true})).await;
    assert_eq!((s, b["enabled"].clone()), (StatusCode::OK, json!(true)), "{b}");
    assert_eq!(e.store.lock().get_setting("record_enabled").unwrap().as_deref(), Some("1"));
    assert_eq!(e.get("/api/runtime").await.1["recorder"]["enabled"], json!(true));
    let (_, r) = e.get("/api/recordings").await;
    assert_eq!(r["recordings"].as_array().unwrap().len(), 0, "还没录到东西");
    assert_eq!(r["recorder"]["dir"].as_str().map(str::to_owned), Some(dir.path().to_string_lossy().to_string()));
    assert_eq!(e.put("/api/recorder", json!({"enabled": false})).await.1["enabled"], json!(false));
    assert_eq!(e.store.lock().get_setting("record_enabled").unwrap().as_deref(), Some("0"));
    assert_eq!(e.put("/api/recorder", json!({"enable": true})).await.0, StatusCode::BAD_REQUEST, "缺字段必须报错，不能当成关闭");

    // 调用方给的时间戳是任意的 i64：极端值只能得到 4xx，不能让服务端的减法溢出 panic（debug 构建会直接崩这个请求）
    let (s, b) = e.post("/api/backtests", json!({"strategy_id": 1, "pairs": [{"pair_id": 1}], "from_ms": i64::MIN, "to_ms": i64::MAX})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_backtest"), "{b}");
    let (s, _) = e.post("/api/backtests", json!({"strategy_id": 1, "pairs": [{"pair_id": 1}], "from_ms": i64::MAX, "to_ms": i64::MIN})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = e.get("/api/strategies/1/pairs/1/bars?to=-9223372036854775808").await;
    assert!(s.is_client_error(), "{s}");
    let (s, _) = e.get("/api/strategies/1/pairs/1/bars?from=-9223372036854775808&to=9223372036854775807").await;
    assert!(s.is_client_error(), "{s}");

    // 没有录制数据：说清楚要先录
    let p = e.make_pair("io:NVDA", 15);
    let sid = strategy(&e, "模板").await;
    let (s, b) = e.post("/api/backtests", json!({"strategy_id": sid, "pairs": [{"pair_id": p}], "from_ms": 1000, "to_ms": 5000})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_backtest"));
    assert!(b["error"]["message"].as_str().unwrap().contains("还没有"), "{b}");
    assert_eq!(e.post("/api/backtests", json!({"strategy_id": 9999, "pairs": [{"pair_id": p}], "from_ms": 1000, "to_ms": 5000})).await.0, StatusCode::NOT_FOUND);

    // 直接在库里放几个作业，验证读 / 列表 / 过滤 / 删除
    let sid2 = strategy(&e, "另一个").await;
    let (done, queued, other, retired) = {
        let s = e.store.lock();
        let cfg = json!({"pairs": [{"pair_id": p, "symbol": "NVDA", "session_kind": "nyse"}], "from_ms": 1000, "to_ms": 5000}).to_string();
        let a = s.create_backtest_job(sid, "模板", 1, r#"{"strategy":{}}"#, &cfg, 10).unwrap();
        s.mark_backtest_running(a.id, 11).unwrap();
        s.finish_backtest_job(a.id, "done", None, Some(&json!({"frames": 100, "trades": 2, "net_usd": 3.5, "equity_curve": [[1, 0.0], [2, 3.5]]}).to_string()), 12).unwrap();
        let b = s.create_backtest_job(sid, "模板", 1, "{}", &cfg, 20).unwrap();
        let c = s.create_backtest_job(sid2, "另一个", 1, "{}", "{}", 30).unwrap();
        let retired = s.create_backtest_job(sid, "模板", 1, "{}", r#"{"algo":"e3"}"#, 40).unwrap();
        (a.id, b.id, c.id, retired.id)
    };
    let (s, l) = e.get("/api/backtests").await;
    assert_eq!(s, StatusCode::OK);
    let jobs = l["jobs"].as_array().unwrap();
    assert_eq!(jobs.iter().map(|j| j["id"].as_i64().unwrap()).collect::<Vec<_>>(), vec![other, queued, done], "新的在前");
    assert_eq!(e.get("/api/backtests?limit=1").await.1["jobs"][0]["id"], json!(other));
    assert_eq!(e.get(&format!("/api/backtests/{retired}")).await.0, StatusCode::NOT_FOUND);
    assert!(e.store.lock().get_backtest_job(retired).unwrap().is_some());
    assert!(jobs.iter().all(|j| j.get("report").is_none() && j.get("params_json").is_none()), "列表不带报告和参数快照");
    let d = jobs.iter().find(|j| j["id"] == json!(done)).unwrap();
    assert_eq!((d["status"].clone(), d["summary"]["trades"].clone(), d["summary"]["net_usd"].clone(), d["config"]["pairs"][0]["symbol"].clone()), (json!("done"), json!(2), json!(3.5), json!("NVDA")));
    assert_eq!(e.get(&format!("/api/backtests?strategy_id={sid2}")).await.1["jobs"].as_array().unwrap().len(), 1);

    // 单个作业带报告和参数快照
    let (s, one) = e.get(&format!("/api/backtests/{done}")).await;
    assert_eq!((s, one["report"]["trades"].clone(), one["params"].clone()), (StatusCode::OK, json!(2), json!({"strategy": {}})));
    // 排队中的作业不能直接删（没有运行时在跑它时，取消返回“已经结束”）
    assert_eq!(err_code(&e.delete(&format!("/api/backtests/{queued}")).await.1), "backtest_running");
    let (s, c) = e.post(&format!("/api/backtests/{queued}/cancel"), json!({})).await;
    assert_eq!((s, err_code(&c)), (StatusCode::CONFLICT, "not_running"));
    // 结束的可以删；模板删除后作业仍在
    assert_eq!(e.delete(&format!("/api/backtests/{done}")).await.0, StatusCode::OK);
    assert_eq!(e.get(&format!("/api/backtests/{done}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.delete(&format!("/api/strategies/{sid2}")).await.0, StatusCode::OK);
    let (_, one) = e.get(&format!("/api/backtests/{other}")).await;
    assert_eq!((one["strategy_id"].clone(), one["strategy_name"].clone()), (Value::Null, json!("另一个")));
    // 审计里能查到
    let audit = e.get("/api/audit").await.1["audit"].to_string();
    assert!(audit.contains("recorder.set") && audit.contains("backtest.delete"), "{audit}");
    e.rt.as_ref().unwrap().shutdown();
}
