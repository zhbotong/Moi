//! 市场目录集成测试：进程内起真实的 axum 服务，交易所用本地 mock 代替（形状取自对真实接口的实测）。

mod common;

use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_store::Store;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

const ADDR: &str = "0xabababababababababababababababababababab";

// ---------------------------------------------------------------- 交易所 mock

#[derive(Default)]
struct Mock {
    /// dex（主 dex 是空字符串）→ `metaAndAssetCtxs` 的响应
    hl: HashMap<String, Value>,
    hl_dexes: Vec<&'static str>,
    /// 币名 → l2Book 中间价；没有的币返回空盘口（模拟取不到实时价）
    hl_mid: HashMap<String, f64>,
    lt_details: Value,
    /// market_id → orderBookOrders 中间价
    lt_mid: HashMap<u32, f64>,
    /// 所有请求都返回 500
    fail: bool,
    lt_delay_ms: u64,
    lt_failures_left: usize,
    lt_status: Option<u16>,
    lt_calls: usize,
}
type Cfg = Arc<Mutex<Mock>>;

/// `[meta, ctxs]`：每项 (币名, szDecimals, 最大杠杆, 是否已下架, 标记价)
fn hl_meta(ms: &[(&str, u32, u32, bool, f64)]) -> Value {
    let universe: Vec<Value> = ms.iter().map(|(n, d, l, del, _)| if *del { json!({"name": n, "szDecimals": d, "maxLeverage": l, "isDelisted": true}) } else { json!({"name": n, "szDecimals": d, "maxLeverage": l}) }).collect();
    let ctxs: Vec<Value> = ms.iter().map(|(_, _, _, _, px)| json!({"markPx": px.to_string(), "oraclePx": px.to_string(), "funding": "0.0000125", "openInterest": "1000", "dayNtlVlm": "2000000"})).collect();
    json!([{"universe": universe}, ctxs])
}

/// `orderBookDetails` 的响应：每项 (symbol, market_id, size_decimals, 标记价, min_base)
fn lt_details(ms: &[(&str, u32, u32, f64, &str)]) -> Value {
    json!({"code": 200, "order_book_details": ms.iter().map(|(s, id, sd, px, mb)| json!({
        "symbol": s, "market_id": id, "market_type": "perp", "status": "active", "supported_size_decimals": sd, "supported_price_decimals": 2,
        "min_base_amount": mb, "min_quote_amount": "10.000000", "min_initial_margin_fraction": 500, "mark_price": px.to_string(), "index_price": px.to_string(),
        "open_interest": 100.0, "daily_quote_token_volume": 5_000_000.0, "taker_fee": "0.0000", "maker_fee": "0.0000", "is_frozen": false,
    })).collect::<Vec<_>>()})
}

async fn hl_info(State(cfg): State<Cfg>, Json(body): Json<Value>) -> Result<Json<Value>, StatusCode> {
    let c = cfg.lock();
    if c.fail {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(Json(match body["type"].as_str().unwrap_or("") {
        "perpDexs" => {
            let mut v = vec![Value::Null];
            v.extend(c.hl_dexes.iter().map(|d| json!({"name": d, "fullName": d.to_uppercase()})));
            Value::Array(v)
        }
        "metaAndAssetCtxs" => c.hl.get(body["dex"].as_str().unwrap_or("")).cloned().unwrap_or_else(|| json!([{"universe": []}, []])),
        "l2Book" => match c.hl_mid.get(body["coin"].as_str().unwrap_or("")) {
            Some(m) => json!({"levels": [[{"px": (m - 0.05).to_string(), "sz": "1", "n": 1}], [{"px": (m + 0.05).to_string(), "sz": "1", "n": 1}]]}),
            None => json!({"levels": [[], []]}),
        },
        _ => json!({}),
    }))
}

async fn lt_order_book_details(State(cfg): State<Cfg>) -> Result<Json<Value>, StatusCode> {
    let (delay, fail, v) = {
        let mut c = cfg.lock();
        c.lt_calls += 1;
        if c.lt_failures_left > 0 {
            c.lt_failures_left -= 1;
            return Err(StatusCode::BAD_GATEWAY);
        }
        if let Some(status) = c.lt_status { return Err(StatusCode::from_u16(status).unwrap()); }
        (c.lt_delay_ms, c.fail, c.lt_details.clone())
    };
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    if fail {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(Json(v))
}

async fn lt_order_book_orders(State(cfg): State<Cfg>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let id: u32 = q.get("market_id").and_then(|v| v.parse().ok()).unwrap_or(0);
    Json(match cfg.lock().lt_mid.get(&id) {
        Some(m) => json!({"bids": [{"price": (m - 0.05).to_string()}], "asks": [{"price": (m + 0.05).to_string()}]}),
        None => json!({"bids": [], "asks": []}),
    })
}

async fn start_mock(cfg: Cfg) -> String {
    let app = Router::new().route("/info", post(hl_info)).route("/api/v1/orderBookDetails", get(lt_order_book_details)).route("/api/v1/orderBookOrders", get(lt_order_book_orders)).with_state(cfg);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

fn default_mock() -> Mock {
    let mut m = Mock { hl_dexes: vec!["io", "xyz"], ..Default::default() };
    m.hl.insert("io".into(), hl_meta(&[("io:NVDA", 3, 25, false, 187.7), ("io:AAPL", 3, 25, false, 342.4), ("io:AI", 2, 10, false, 0.1255), ("io:OLD", 2, 5, true, 1.0)]));
    m.hl.insert("xyz".into(), hl_meta(&[("xyz:NVDA", 3, 20, false, 187.72), ("xyz:GOLD", 4, 20, false, 4074.2)]));
    m.lt_details = lt_details(&[("NVDA", 15, 4, 187.91, "0.0400"), ("AAPL", 10, 4, 342.48, "0.0200"), ("AI", 7, 0, 0.03619, "5"), ("XAU", 40, 4, 4072.9, "0.0020"), ("SPY", 26, 4, 736.9, "0.01")]);
    m
}

// ---------------------------------------------------------------- 测试环境

struct Env {
    base: String,
    mock_url: String,
    mock: Cfg,
    http: reqwest::Client,
}

async fn env() -> Env {
    let mock: Cfg = Arc::new(Mutex::new(default_mock()));
    let mock_url = start_mock(mock.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), mock_url, mock, http }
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
    /// 建一个只读的 HL 账户（custom 网络指向 mock）。dex 为空 = 主 dex。
    async fn hl_account(&self, label: &str, dex: Option<&str>) -> (StatusCode, Value) {
        self.post("/api/accounts", json!({"exchange": "hyperliquid", "label": label, "network": "custom", "rest_url": self.mock_url, "params": {"address": ADDR, "dex": dex}})).await
    }
    async fn lt_account(&self, label: &str) -> (StatusCode, Value) {
        self.post("/api/accounts", json!({"exchange": "lighter", "label": label, "network": "custom", "rest_url": self.mock_url, "params": {"account_index": 7, "chain_id": 1}})).await
    }
    /// 一个 io 数据源 + 一个 xyz 数据源（手动）+ 一个 Lighter 数据源，并全部同步。返回 (io, xyz, lt) 的数据源 id。
    async fn synced(&self) -> (i64, i64, i64) {
        assert_eq!(self.hl_account("hl-io", Some("io")).await.0, StatusCode::CREATED);
        assert_eq!(self.lt_account("lt").await.0, StatusCode::CREATED);
        let (s, v) = self.post("/api/market-sources", json!({"exchange": "hyperliquid", "network": "custom", "rest_url": self.mock_url, "dex": "xyz"})).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        assert_eq!(v["sync"]["ok"], true, "追加后立即同步：{v}");
        let (_, v) = self.post("/api/markets/sync", json!({})).await;
        assert!(v["results"].as_array().unwrap().iter().all(|r| r["ok"] == true), "{v}");
        let (_, v) = self.get("/api/market-sources").await;
        let id = |ex: &str, dex: &str| v["sources"].as_array().unwrap().iter().find(|s| s["exchange"] == ex && s["dex"] == dex).unwrap()["id"].as_i64().unwrap();
        (id("hyperliquid", "io"), id("hyperliquid", "xyz"), id("lighter", ""))
    }
    async fn market_id(&self, source: i64, ext_id: &str) -> i64 {
        let (_, v) = self.get(&format!("/api/markets?source_ids={source}&limit=500")).await;
        v["markets"].as_array().unwrap().iter().find(|m| m["ext_id"] == ext_id).unwrap_or_else(|| panic!("没有市场 {ext_id}: {v}"))["id"].as_i64().unwrap()
    }
}

fn error_code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

// ---------------------------------------------------------------- 数据源

#[tokio::test]
async fn sources_follow_accounts_and_can_be_added_by_hand() {
    let e = env().await;
    assert!(e.get("/api/market-sources").await.1["sources"].as_array().unwrap().is_empty());

    // HL 账户（dex = io）→ 一个数据源，还没同步过
    e.hl_account("hl-io", Some("io")).await;
    let (_, v) = e.get("/api/market-sources").await;
    let s = &v["sources"][0];
    assert_eq!((s["exchange"].clone(), s["dex"].clone(), s["origin"].clone(), s["enabled"].clone(), s["last_sync_at"].clone()), (json!("hyperliquid"), json!("io"), json!("account"), json!(true), Value::Null));
    assert!(s["label"].as_str().unwrap().contains("io"));

    // Lighter 账户 → 第二个；同样的交易所 + 网络 + dex 再建账户不会重复
    e.lt_account("lt").await;
    e.hl_account("hl-io-2", Some("io")).await;
    assert_eq!(e.get("/api/market-sources").await.1["sources"].as_array().unwrap().len(), 2);

    // 账户改了 dex → 新数据源出现，旧的保留（可能已有匹配对）
    let hl_id = e.get("/api/accounts").await.1["accounts"].as_array().unwrap().iter().find(|a| a["label"] == "hl-io").unwrap()["id"].as_i64().unwrap();
    e.patch(&format!("/api/accounts/{hl_id}"), json!({"params": {"address": ADDR, "dex": "xyz"}})).await;
    assert_eq!(e.get("/api/market-sources").await.1["sources"].as_array().unwrap().len(), 3);
    // 主 dex（dex 为空）也是一个独立的数据源
    e.hl_account("hl-main", None).await;
    let (_, v) = e.get("/api/market-sources").await;
    assert!(v["sources"].as_array().unwrap().iter().any(|s| s["exchange"] == "hyperliquid" && s["dex"] == "" && s["label"].as_str().unwrap().contains("主 dex")));

    // 手动追加：重复 409；非法 dex / Lighter 带 dex / 未知网络 400
    let by_hand = |dex: Option<&str>| json!({"exchange": "hyperliquid", "network": "custom", "rest_url": e.mock_url, "dex": dex});
    assert_eq!(error_code(&e.post("/api/market-sources", by_hand(Some("xyz"))).await.1), "source_exists");
    assert_eq!(error_code(&e.post("/api/market-sources", by_hand(Some("a b"))).await.1), "invalid_dex");
    let (s, _) = e.post("/api/market-sources", json!({"exchange": "lighter", "network": "custom", "rest_url": e.mock_url, "dex": "io"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(e.post("/api/market-sources", json!({"exchange": "hyperliquid", "network": "nope"})).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.post("/api/market-sources", json!({"exchange": "hyperliquid", "network": "custom"})).await.0, StatusCode::BAD_REQUEST, "custom 必须带 rest_url");

    // 追加一个会失败的数据源（dex 不存在）：创建成功，同步结果里带错误
    let (s, v) = e.post("/api/market-sources", by_hand(Some("ghost"))).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!((v["sync"]["ok"].clone(), v["source"]["last_sync_ok"].clone(), v["source"]["origin"].clone()), (json!(false), json!(false), json!("manual")));
    assert!(v["sync"]["error"].as_str().unwrap().contains("ghost"), "{v}");

    // perpDexs 列表：主 dex + 各 HIP-3 dex
    let (s, v) = e.get(&format!("/api/market-sources/hl-dexes?network=custom&rest_url={}", e.mock_url)).await;
    assert_eq!(s, StatusCode::OK);
    let names: Vec<&str> = v["dexes"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["", "io", "xyz"]);

    // 启用 / 停用 / 删除
    let id = v_source(&e, "hyperliquid", "ghost").await;
    let (_, v) = e.patch(&format!("/api/market-sources/{id}"), json!({"enabled": false})).await;
    assert_eq!(v["enabled"], false);
    assert_eq!(e.delete(&format!("/api/market-sources/{id}")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/market-sources/{id}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.patch("/api/market-sources/9999", json!({"enabled": true})).await.0, StatusCode::NOT_FOUND);
}

async fn v_source(e: &Env, ex: &str, dex: &str) -> i64 {
    e.get("/api/market-sources").await.1["sources"].as_array().unwrap().iter().find(|s| s["exchange"] == ex && s["dex"] == dex).unwrap()["id"].as_i64().unwrap()
}

// ---------------------------------------------------------------- 同步

#[tokio::test]
async fn sync_populates_markets_and_reports_diffs() {
    let e = env().await;
    let (io, _xyz, lt) = e.synced().await;

    // HL io：4 个（含 1 个已下架）；Lighter：5 个永续
    let (_, v) = e.get(&format!("/api/markets?source_ids={io}")).await;
    assert_eq!(v["total"], 4);
    let nvda = v["markets"].as_array().unwrap().iter().find(|m| m["ext_id"] == "io:NVDA").unwrap();
    assert_eq!((nvda["base"].clone(), nvda["status"].clone(), nvda["tradable"].clone(), nvda["size_decimals"].clone(), nvda["max_leverage"].clone()), (json!("NVDA"), json!("active"), json!(true), json!(3), json!(25.0)));
    assert_eq!(nvda["extra"]["asset_id"], 110_000, "io 是 mock 的 perpDexs 里的第 1 个 dex、NVDA 是第 0 个市场：100000 + 1×10000 + 0");
    assert!((nvda["open_interest_usd"].as_f64().unwrap() - 187_700.0).abs() < 1e-6, "未平仓量折美元 = 1000 × 187.7");
    assert!((nvda["funding_bp_h"].as_f64().unwrap() - 0.125).abs() < 1e-9);
    let old = v["markets"].as_array().unwrap().iter().find(|m| m["ext_id"] == "io:OLD").unwrap();
    assert_eq!((old["status"].clone(), old["tradable"].clone()), (json!("delisted"), json!(false)));

    let (_, v) = e.get(&format!("/api/markets?source_ids={lt}")).await;
    assert_eq!(v["total"], 5);
    let lt_nvda = v["markets"].as_array().unwrap().iter().find(|m| m["symbol"] == "NVDA").unwrap();
    assert_eq!((lt_nvda["ext_id"].clone(), lt_nvda["price_decimals"].clone(), lt_nvda["min_base"].clone(), lt_nvda["max_leverage"].clone()), (json!("15"), json!(2), json!(0.04), json!(20.0)));

    // 过滤与分页
    assert_eq!(e.get("/api/markets?exchange=lighter").await.1["total"], 5);
    assert_eq!(e.get("/api/markets?q=nvda").await.1["total"], 3, "io:NVDA、xyz:NVDA、Lighter NVDA");
    assert_eq!(e.get("/api/markets?status=inactive").await.1["total"], 1, "只有 io:OLD");
    assert_eq!(e.get("/api/markets?status=tradable").await.1["total"], 10);
    let (_, page) = e.get("/api/markets?limit=3&offset=3").await;
    assert_eq!((page["total"].clone(), page["markets"].as_array().unwrap().len()), (json!(11), 3));
    assert_eq!(e.get("/api/markets?status=bogus").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.get("/api/markets?exchange=bybit").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.get("/api/markets?source_ids=1,x").await.0, StatusCode::BAD_REQUEST);

    // 第二次同步：AAPL 消失、NVDA 精度变了、新增 SNDK
    e.mock.lock().hl.insert("io".into(), hl_meta(&[("io:NVDA", 4, 25, false, 187.7), ("io:AI", 2, 10, false, 0.1255), ("io:OLD", 2, 5, true, 1.0), ("io:SNDK", 4, 15, false, 830.0)]));
    let (s, v) = e.post(&format!("/api/market-sources/{io}/sync"), json!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["diff"]["added"].clone(), v["diff"]["removed"].clone(), v["diff"]["changed"].clone()), (json!(["io:SNDK"]), json!(["io:AAPL"]), json!(["io:NVDA"])));
    assert_eq!(v["source"]["market_count"], 3, "market_count 是可交易的市场数：NVDA / AI / SNDK（OLD 已下架）");
    let (_, m) = e.get(&format!("/api/markets?source_ids={io}&q=AAPL")).await;
    assert_eq!((m["markets"][0]["active"].clone(), m["markets"][0]["tradable"].clone()), (json!(false), json!(false)), "消失的市场保留，只是不再可交易");

    // 审计里有同步记录，且包含差异摘要
    let (_, a) = e.get("/api/audit?limit=50").await;
    let sync: Vec<&Value> = a["audit"].as_array().unwrap().iter().filter(|r| r["action"] == "market.sync").collect();
    assert!(sync.iter().any(|r| r["detail"].as_str().unwrap().contains("新增：io:SNDK") && r["detail"].as_str().unwrap().contains("消失：io:AAPL")));
}

#[tokio::test]
async fn failed_or_empty_sync_keeps_old_data_and_records_the_error() {
    let e = env().await;
    let (io, _, lt) = e.synced().await;

    e.mock.lock().fail = true;
    let (s, v) = e.post(&format!("/api/market-sources/{io}/sync"), json!({})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::BAD_GATEWAY, "sync_failed"));
    let src = e.get("/api/market-sources").await.1["sources"].as_array().unwrap().iter().find(|s| s["id"] == io).cloned().unwrap();
    assert_eq!((src["last_sync_ok"].clone(), src["market_count"].clone()), (json!(false), json!(3)));
    assert!(src["last_sync_error"].as_str().unwrap().len() > 0);
    assert_eq!(e.get(&format!("/api/markets?source_ids={io}")).await.1["total"], 4, "失败不影响已有数据");

    // 批量同步：失败的逐个报告，不让整个请求失败
    let (s, v) = e.post("/api/markets/sync", json!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["results"].as_array().unwrap().iter().all(|r| r["ok"] == false && r["error"].is_string()));

    // 交易所返回 0 个市场（例如故障）：当作失败，不能把全部市场标成消失
    {
        let mut m = e.mock.lock();
        m.fail = false;
        m.lt_details = lt_details(&[]);
    }
    let (s, v) = e.post(&format!("/api/market-sources/{lt}/sync"), json!({})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::BAD_GATEWAY, "sync_failed"));
    assert!(v["error"]["message"].as_str().unwrap().contains("0 个市场"));
    assert_eq!(e.get(&format!("/api/markets?source_ids={lt}&status=tradable")).await.1["total"], 5);
}

#[tokio::test]
async fn only_one_sync_per_source_at_a_time() {
    let e = env().await;
    let (_, _, lt) = e.synced().await;
    e.mock.lock().lt_delay_ms = 600;
    let path = format!("/api/market-sources/{lt}/sync");
    let (a, b) = tokio::join!(e.post(&path, json!({})), async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        e.post(&path, json!({})).await
    });
    assert_eq!(a.0, StatusCode::OK, "{:?}", a.1);
    assert_eq!((b.0, error_code(&b.1)), (StatusCode::CONFLICT, "sync_in_progress"));
    // 同步结束后可以再来
    e.mock.lock().lt_delay_ms = 0;
    assert_eq!(e.post(&path, json!({})).await.0, StatusCode::OK);
}

// ---------------------------------------------------------------- 匹配

#[tokio::test]
async fn suggestions_list_candidates_but_never_confirm_anything() {
    let e = env().await;
    let (_io, _xyz, lt) = e.synced().await;
    let (s, v) = e.get("/api/market-pairs/suggestions").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["lt_source_id"].clone(), v["threshold_bp"].clone()), (json!(lt), json!(300.0)));
    let sug = v["suggestions"].as_array().unwrap();
    let of = |sym: &str| -> Vec<&Value> { sug.iter().filter(|x| x["lt"]["symbol"] == sym).collect() };

    // NVDA：两个 dex 的同名市场并列，价差更小的在前；都在阈值内
    let nv = of("NVDA");
    assert_eq!(nv.iter().map(|x| x["hl"]["symbol"].as_str().unwrap()).collect::<Vec<_>>(), vec!["xyz:NVDA", "io:NVDA"]);
    assert!(nv.iter().all(|x| x["price_ok"] == true && x["reason"] == "same_name" && x["already_paired"] == false));
    // AI：同名但价差巨大——仍然列出，但标记为价差异常
    let ai = of("AI");
    assert_eq!((ai.len(), ai[0]["price_ok"].clone()), (1, json!(false)));
    assert!(ai[0]["dev_bp"].as_f64().unwrap() > 10_000.0);
    // XAU ↔ xyz:GOLD 是别名建议
    let xau = of("XAU");
    assert_eq!((xau[0]["hl"]["symbol"].clone(), xau[0]["reason"].clone(), xau[0]["price_ok"].clone()), (json!("xyz:GOLD"), json!("alias"), json!(true)));
    // SPY 没有同名市场：没有建议；已下架的 io:OLD 不会成为候选
    assert!(of("SPY").is_empty());
    assert!(sug.iter().all(|x| x["hl"]["symbol"] != "io:OLD"));
    // 建议本身不会创建任何匹配
    assert!(e.get("/api/market-pairs").await.1["pairs"].as_array().unwrap().is_empty());

    // 参数校验
    let (s, _) = e.get(&format!("/api/market-pairs/suggestions?lt_source_id={}", v_source(&e, "hyperliquid", "io").await)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "lt_source_id 必须是 Lighter 数据源");
    assert_eq!(e.get(&format!("/api/market-pairs/suggestions?hl_source_ids={lt}")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.get("/api/market-pairs/suggestions?lt_source_id=9999").await.0, StatusCode::NOT_FOUND);
    // 只看 io：NVDA 只剩一个候选
    let io = v_source(&e, "hyperliquid", "io").await;
    let (_, v) = e.get(&format!("/api/market-pairs/suggestions?hl_source_ids={io}")).await;
    assert_eq!(v["suggestions"].as_array().unwrap().iter().filter(|x| x["lt"]["symbol"] == "NVDA").count(), 1);
}

#[tokio::test]
async fn creating_pairs_checks_price_deviation_with_live_mids() {
    let e = env().await;
    let (io, xyz, lt) = e.synced().await;
    let (io_nvda, xyz_nvda, lt_nvda) = (e.market_id(io, "io:NVDA").await, e.market_id(xyz, "xyz:NVDA").await, e.market_id(lt, "15").await);
    {
        let mut m = e.mock.lock();
        m.hl_mid.insert("io:NVDA".into(), 187.75);
        m.lt_mid.insert(15, 187.90);
    }

    // 价差正常：用实时中间价；一个 Lighter 市场可以同时配多个 HL 市场
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": io_nvda, "lt_market_id": lt_nvda})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let first = v["id"].as_i64().unwrap();
    assert_eq!((v["symbol"].clone(), v["state"].clone(), v["dev_basis"].clone(), v["dev_confirmed"].clone()), (json!("NVDA"), json!("active"), json!("mid"), json!(false)));
    let dev = v["dev_bp"].as_f64().unwrap();
    assert!((dev - 1e4 * (187.75f64 / 187.90).ln()).abs() < 1e-6 && dev < 0.0, "{dev}");
    assert_eq!(v["hl_asset_id"], 110_000, "匹配对里直接给出 HL 的资产 ID");
    // 共同下单限制：HL 3 位 / Lighter 4 位 → 步长 0.001；min_base 0.04、$10 / 187.91 ≈ 0.0532 → 向上取到 0.054；杠杆取较小者 20
    assert_eq!((v["limits"]["qty_step"].clone(), v["limits"]["step_decimals"].clone(), v["limits"]["min_qty"].clone(), v["limits"]["max_leverage"].clone()), (json!(0.001), json!(3), json!(0.054), json!(20.0)));
    assert_eq!(v["health"]["level"], "ok");
    let (s, _) = e.post("/api/market-pairs", json!({"hl_market_id": xyz_nvda, "lt_market_id": lt_nvda, "symbol": "NVDA-xyz", "note": "第二个 dex"})).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(e.get("/api/markets?q=NVDA&exchange=lighter").await.1["markets"][0]["pair_count"], 2, "浏览里能看到 Lighter NVDA 被匹配了 2 次");

    // 重复 / 引用错误
    assert_eq!(error_code(&e.post("/api/market-pairs", json!({"hl_market_id": io_nvda, "lt_market_id": lt_nvda})).await.1), "pair_exists");
    assert_eq!(error_code(&e.post("/api/market-pairs", json!({"hl_market_id": lt_nvda, "lt_market_id": io_nvda})).await.1), "wrong_exchange");
    assert_eq!(e.post("/api/market-pairs", json!({"hl_market_id": 99999, "lt_market_id": lt_nvda})).await.0, StatusCode::NOT_FOUND);
    let old = e.market_id(io, "io:OLD").await;
    assert_eq!(error_code(&e.post("/api/market-pairs", json!({"hl_market_id": old, "lt_market_id": lt_nvda})).await.1), "market_not_tradable");
    let bad = e.post("/api/market-pairs", json!({"hl_market_id": io_nvda, "lt_market_id": lt_nvda, "state": "bogus"})).await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.post("/api/market-pairs", json!({"hl_market_id": io_nvda, "lt_market_id": lt_nvda, "extra": 1})).await.0, StatusCode::BAD_REQUEST);

    // 同名但不是同一标的（AI 贵 3.5 倍）：不带确认 → 422，响应里带两边价格；带确认才能建，并记录"已二次确认"
    let (io_ai, lt_ai) = (e.market_id(io, "io:AI").await, e.market_id(lt, "7").await);
    {
        let mut m = e.mock.lock();
        m.hl_mid.insert("io:AI".into(), 0.1255);
        m.lt_mid.insert(7, 0.03619);
    }
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": io_ai, "lt_market_id": lt_ai})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::UNPROCESSABLE_ENTITY, "deviation_high"));
    let d = &v["error"]["details"];
    assert_eq!((d["basis"].clone(), d["hl_px"].clone(), d["lt_px"].clone(), d["threshold_bp"].clone()), (json!("mid"), json!(0.1255), json!(0.03619), json!(300.0)));
    assert!(d["dev_bp"].as_f64().unwrap() > 10_000.0);
    assert!(e.get("/api/market-pairs").await.1["pairs"].as_array().unwrap().iter().all(|p| p["hl"]["symbol"] != "io:AI"), "没确认就不能创建");
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": io_ai, "lt_market_id": lt_ai, "confirm_deviation": true, "state": "paused"})).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!((v["dev_confirmed"].clone(), v["state"].clone(), v["health"]["level"].clone()), (json!(true), json!("paused"), json!("warn")));
    assert!(v["health"]["reasons"][0].as_str().unwrap().contains("超过 300bp"));
    let ai_pair = v["id"].as_i64().unwrap();

    // 取不到实时价：退回标记价（basis = mark）
    let (io_aapl, lt_aapl) = (e.market_id(io, "io:AAPL").await, e.market_id(lt, "10").await);
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": io_aapl, "lt_market_id": lt_aapl})).await;
    assert_eq!((s, v["dev_basis"].clone()), (StatusCode::CREATED, json!("mark")));

    // 修改与重新校验
    let (s, v) = e.patch(&format!("/api/market-pairs/{first}"), json!({"state": "blacklisted", "note": "Pre-IPO，定价源不同"})).await;
    assert_eq!((s, v["state"].clone(), v["note"].clone()), (StatusCode::OK, json!("blacklisted"), json!("Pre-IPO，定价源不同")));
    assert_eq!(e.patch(&format!("/api/market-pairs/{first}"), json!({"state": "nope"})).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.patch("/api/market-pairs/99999", json!({"note": "x"})).await.0, StatusCode::NOT_FOUND);
    e.mock.lock().hl_mid.insert("io:NVDA".into(), 190.0);
    let (s, v) = e.post(&format!("/api/market-pairs/{first}/recheck"), json!({})).await;
    assert_eq!((s, v["dev_basis"].clone()), (StatusCode::OK, json!("mid")));
    assert!(v["dev_bp"].as_f64().unwrap() > 0.0, "HL 现在更贵：价差为正");
    e.mock.lock().hl_mid.clear();
    e.mock.lock().lt_mid.clear();
    let (_, v) = e.post(&format!("/api/market-pairs/{first}/recheck"), json!({})).await;
    assert_eq!(v["dev_basis"], "mark", "实时价取不到时，重新校验也退回标记价");

    // 列表
    let (_, v) = e.get("/api/market-pairs").await;
    assert_eq!(v["pairs"].as_array().unwrap().len(), 4);
    assert_eq!(v["threshold_bp"], 300.0);

    // 解除匹配
    assert_eq!(e.delete(&format!("/api/market-pairs/{ai_pair}")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/market-pairs/{ai_pair}")).await.0, StatusCode::NOT_FOUND);

    // 审计
    let (_, a) = e.get("/api/audit?limit=100").await;
    let acts: Vec<&str> = a["audit"].as_array().unwrap().iter().map(|r| r["action"].as_str().unwrap()).collect();
    for want in ["pair.create", "pair.update", "pair.delete", "market.sync", "source.create"] {
        assert!(acts.contains(&want), "缺少审计 {want}: {acts:?}");
    }
    let confirmed = a["audit"].as_array().unwrap().iter().find(|r| r["detail"].as_str().unwrap_or("").contains("已二次确认"));
    assert!(confirmed.is_some(), "二次确认要写进审计");
}

#[tokio::test]
async fn pairs_without_any_price_need_explicit_confirmation() {
    let e = env().await;
    let (io, _, lt) = e.synced().await;
    // 把两边的标记价都清掉（模拟同步到的数据没有价格），实时价也没有
    {
        let mut m = e.mock.lock();
        m.hl.insert("io".into(), json!([{"universe": [{"name": "io:NVDA", "szDecimals": 3, "maxLeverage": 25}]}, []]));
        m.lt_details = json!({"code": 200, "order_book_details": [{"symbol": "NVDA", "market_id": 15, "market_type": "perp", "status": "active", "supported_size_decimals": 4, "supported_price_decimals": 2, "min_base_amount": "0.04"}]});
    }
    e.post("/api/markets/sync", json!({})).await;
    let (h, l) = (e.market_id(io, "io:NVDA").await, e.market_id(lt, "15").await);
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": h, "lt_market_id": l})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::UNPROCESSABLE_ENTITY, "no_price"));
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": h, "lt_market_id": l, "confirm_deviation": true})).await;
    assert_eq!((s, v["dev_bp"].clone(), v["dev_confirmed"].clone()), (StatusCode::CREATED, Value::Null, json!(true)));
    let (s, v) = e.post(&format!("/api/market-pairs/{}/recheck", v["id"]), json!({})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::BAD_GATEWAY, "no_price"));
}

#[tokio::test]
async fn pair_health_follows_market_changes_and_sources_in_use_cannot_be_deleted() {
    let e = env().await;
    let (io, _xyz, lt) = e.synced().await;
    let (h, l) = (e.market_id(io, "io:NVDA").await, e.market_id(lt, "15").await);
    e.mock.lock().hl_mid.insert("io:NVDA".into(), 187.75);
    e.mock.lock().lt_mid.insert(15, 187.9);
    let (_, v) = e.post("/api/market-pairs", json!({"hl_market_id": h, "lt_market_id": l})).await;
    let pair = v["id"].as_i64().unwrap();
    assert_eq!(v["health"]["level"], "ok");

    // 数据源被停用 → 提示价格不再更新
    e.patch(&format!("/api/market-sources/{io}"), json!({"enabled": false})).await;
    let p = e.get("/api/market-pairs").await.1["pairs"][0].clone();
    assert_eq!(p["health"]["level"], "warn");
    assert!(p["health"]["reasons"][0].as_str().unwrap().contains("数据源已停用"));
    e.patch(&format!("/api/market-sources/{io}"), json!({"enabled": true})).await;

    // HL 把 NVDA 标记为下架 → bad；且不会被悄悄删掉
    e.mock.lock().hl.insert("io".into(), hl_meta(&[("io:NVDA", 3, 25, true, 187.7), ("io:AAPL", 3, 25, false, 342.4)]));
    e.post(&format!("/api/market-sources/{io}/sync"), json!({})).await;
    let p = e.get("/api/market-pairs").await.1["pairs"][0].clone();
    assert_eq!((p["id"].clone(), p["health"]["level"].clone(), p["state"].clone()), (json!(pair), json!("bad"), json!("active")), "状态不会被自动改掉，只是标出需要处理");
    assert!(p["health"]["reasons"][0].as_str().unwrap().contains("Hyperliquid 市场已下架"));

    // HL 里这个市场整个消失
    e.mock.lock().hl.insert("io".into(), hl_meta(&[("io:AAPL", 3, 25, false, 342.4)]));
    e.post(&format!("/api/market-sources/{io}/sync"), json!({})).await;
    let p = e.get("/api/market-pairs").await.1["pairs"][0].clone();
    assert!(p["health"]["reasons"][0].as_str().unwrap().contains("已从最新同步里消失"));
    assert_eq!(e.get(&format!("/api/markets?source_ids={io}&status=inactive")).await.1["total"], 3, "NVDA、AI、OLD 都不在这次快照里");
    // 已消失的市场不能再被匹配
    let (s, v) = e.post("/api/market-pairs", json!({"hl_market_id": h, "lt_market_id": e.market_id(lt, "10").await})).await;
    assert_eq!((s, error_code(&v)), (StatusCode::UNPROCESSABLE_ENTITY, "market_not_tradable"));

    // 价差漂移超阈值 → warn
    e.mock.lock().hl.insert("io".into(), hl_meta(&[("io:NVDA", 3, 25, false, 230.0)]));
    e.post(&format!("/api/market-sources/{io}/sync"), json!({})).await;
    let p = e.get("/api/market-pairs").await.1["pairs"][0].clone();
    assert_eq!(p["health"]["level"], "warn");
    assert!(p["health"]["reasons"][0].as_str().unwrap().contains("超过 300bp"));

    // 还有匹配对引用的数据源不能删；解除匹配后可以
    for src in [io, lt] {
        let (s, v) = e.delete(&format!("/api/market-sources/{src}")).await;
        assert_eq!((s, error_code(&v)), (StatusCode::CONFLICT, "in_use"));
    }
    assert_eq!(e.delete(&format!("/api/market-pairs/{pair}")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/market-sources/{io}")).await.0, StatusCode::OK);
    assert_eq!(e.get(&format!("/api/markets?source_ids={io}")).await.1["total"], 0, "市场随数据源一起删除");
}

#[tokio::test]
async fn catalog_routes_are_behind_the_request_guard() {
    let e = env().await;
    for path in ["/api/market-sources", "/api/markets", "/api/market-pairs"] {
        let r = e.http.get(format!("{}{path}", e.base)).header("host", "evil.example").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let r = e.http.post(format!("{}/api/market-pairs", e.base)).header("content-type", "text/plain").body("{}").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let r = e.http.post(format!("{}/api/markets/sync", e.base)).header("origin", "https://evil.example").header("content-type", "application/json").body("{}").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn transient_catalog_errors_retry_but_client_errors_do_not() {
    let e=env().await;
    let (_,_,lt)=e.synced().await;
    { let mut m=e.mock.lock(); m.lt_calls=0; m.lt_failures_left=2; }
    let (s,v)=e.post(&format!("/api/market-sources/{lt}/sync"),json!({})).await;
    assert_eq!(s,StatusCode::OK,"{v}");
    assert_eq!(e.mock.lock().lt_calls,3);
    assert_eq!(v["source"]["last_sync_ok"],true);
    { let mut m=e.mock.lock(); m.lt_calls=0; m.lt_status=Some(404); }
    assert_eq!(e.post(&format!("/api/market-sources/{lt}/sync"),json!({})).await.0,StatusCode::BAD_GATEWAY);
    assert_eq!(e.mock.lock().lt_calls,1);
    assert_eq!(e.get(&format!("/api/markets?source_ids={lt}&status=tradable")).await.1["total"],5);
    { let mut m=e.mock.lock(); m.lt_calls=0; m.lt_status=Some(502); }
    assert_eq!(e.post(&format!("/api/market-sources/{lt}/sync"),json!({})).await.0,StatusCode::BAD_GATEWAY);
    assert_eq!(e.mock.lock().lt_calls,3);
}
