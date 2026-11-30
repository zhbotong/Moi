//! API 集成测试：进程内起真实的 axum 服务（端口 0），再用 reqwest 访问；交易所用本地 mock 服务代替。

mod common;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use moi_accounts::vault::{KdfParams, VaultHeader};
use moi_api::{serve_on, ApiState, MockSignerFactory};
use moi_store::Store;
use moi_venue_hl::sign::HlSigner;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

const PASS: &str = "a very long passphrase";
const FAST: KdfParams = KdfParams { m_kib: 64, t: 1, p: 1 };
/// 测试用 agent 私钥（HL 官方示例里的那把）
const AGENT_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const ACCOUNT: &str = "0xabababababababababababababababababababab";
const LT_KEY_4: &str = "aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11";
const LT_KEY_5: &str = "bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22";

fn agent_address() -> String {
    HlSigner::from_hex(AGENT_KEY, true).unwrap().address()
}

// ---------------------------------------------------------------- 交易所 mock

#[derive(Default)]
struct MockCfg {
    /// `extraAgents` 的响应
    hl_agents: Value,
    /// Lighter `account` 返回的 l1_address
    lt_l1: String,
    /// `nextNonce` 对这个 key 下标报错
    lt_bad_key: Option<u8>,
    /// `userAbstraction` 的响应；空串 = "default"（标准账户）
    hl_abstraction: String,
}
type Cfg = Arc<Mutex<MockCfg>>;

async fn hl_info(State(cfg): State<Cfg>, Json(body): Json<Value>) -> Json<Value> {
    Json(match body["type"].as_str().unwrap_or("") {
        "clearinghouseState" => json!({
            "marginSummary": {"accountValue": "1500.5", "totalMarginUsed": "120.25"},
            "withdrawable": "1300.0",
            "assetPositions": [{"type": "oneWay", "position": {"coin": "BTC", "szi": "0.5", "entryPx": "60000", "unrealizedPnl": "12.5", "liquidationPx": "40000", "leverage": {"type": "isolated", "value": 3}}}],
            "time": 1
        }),
        "userAbstraction" => match cfg.lock().hl_abstraction.as_str() {
            "" => json!("default"),
            m => json!(m),
        },
        // 统一账户：钱在现货 USDC 里（形状取自真实接口）
        "spotClearinghouseState" => json!({
            "balances": [{"coin": "USDC", "token": 0, "total": "1211.5", "hold": "200.25", "entryNtl": "0.0"}],
            "tokenToAvailableAfterMaintenance": [[0, "1000.0"]]
        }),
        "userRateLimit" => json!({"nRequestsUsed": 10, "nRequestsCap": 10000}),
        "extraAgents" => cfg.lock().hl_agents.clone(),
        _ => json!({}),
    })
}

async fn lt_account(State(cfg): State<Cfg>) -> Json<Value> {
    Json(json!({"code": 200, "accounts": [{
        "index": 42, "l1_address": cfg.lock().lt_l1, "collateral": "900", "total_asset_value": "1000.5",
        "cross_initial_margin_requirement": "100", "available_balance": "800",
        "positions": [{"market_id": 2, "symbol": "ETH", "sign": -1, "position": "1.5", "avg_entry_price": "3000", "unrealized_pnl": "5"}]
    }]}))
}

async fn lt_next_nonce(State(cfg): State<Cfg>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> Result<Json<Value>, StatusCode> {
    if cfg.lock().lt_bad_key.map(|k| k.to_string()) == q.get("api_key_index").cloned() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Json(json!({"nonce": 7})))
}

async fn start_mock(cfg: Cfg) -> String {
    let app = Router::new().route("/info", post(hl_info)).route("/api/v1/account", get(lt_account)).route("/api/v1/nextNonce", get(lt_next_nonce)).with_state(cfg);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

// ---------------------------------------------------------------- 测试环境

struct Env {
    base: String,
    mock_url: String,
    mock: Cfg,
    http: reqwest::Client,
}

/// `init_vault`：预先用小参数初始化保险库（省掉 64 MiB 的 argon2），保持锁定态
async fn env(init_vault: bool) -> Env {
    let mock: Cfg = Arc::new(Mutex::new(MockCfg { hl_agents: json!([]), lt_l1: ACCOUNT.into(), lt_bad_key: None, hl_abstraction: String::new() }));
    let mock_url = start_mock(mock.clone()).await;
    let store = Store::open_memory().unwrap();
    if init_vault {
        let (h, _) = VaultHeader::create_with(PASS, FAST).unwrap();
        store.init_vault(&h).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = ApiState::new(store, Arc::new(MockSignerFactory::new()), &[port, 5173], &[]).unwrap();
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), mock_url, mock, http }
}

impl Env {
    async fn call(&self, m: Method, path: &str, body: Option<Value>) -> (StatusCode, Value, String) {
        let mut r = self.http.request(m.clone(), format!("{}{path}", self.base));
        if m != Method::GET {
            // 前端对所有改状态的请求都带 JSON Content-Type（见 guard.rs）
            r = r.header("content-type", "application/json");
        }
        if let Some(b) = body {
            r = r.body(b.to_string());
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
    }
    async fn get(&self, p: &str) -> (StatusCode, Value, String) {
        self.call(Method::GET, p, None).await
    }
    async fn post(&self, p: &str, b: Value) -> (StatusCode, Value, String) {
        self.call(Method::POST, p, Some(b)).await
    }
    async fn patch(&self, p: &str, b: Value) -> (StatusCode, Value, String) {
        self.call(Method::PATCH, p, Some(b)).await
    }
    async fn delete(&self, p: &str) -> (StatusCode, Value, String) {
        self.call(Method::DELETE, p, None).await
    }
    async fn unlock(&self) {
        let (s, _, _) = self.post("/api/vault/unlock", json!({"passphrase": PASS})).await;
        assert_eq!(s, StatusCode::OK);
    }
    fn hl_body(&self, label: &str, with_key: bool) -> Value {
        let mut b = json!({"exchange": "hyperliquid", "label": label, "network": "custom", "rest_url": self.mock_url, "params": {"address": ACCOUNT, "dex": "io"}});
        if with_key {
            b["secrets"] = json!({"agent_key": AGENT_KEY});
        }
        b
    }
    fn lt_body(&self, label: &str) -> Value {
        json!({"exchange": "lighter", "label": label, "network": "custom", "rest_url": self.mock_url,
               "params": {"account_index": 42, "l1_address": ACCOUNT, "chain_id": 466324},
               "secrets": {"api_keys": {"4": LT_KEY_4, "5": LT_KEY_5}}})
    }
}

fn check<'a>(resp: &'a Value, name: &str) -> &'a Value {
    resp["checks"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("缺少检查项 {name}: {resp}"))
}

// ---------------------------------------------------------------- 请求防护

#[tokio::test]
async fn guard_rejects_foreign_host_origin_and_non_json_posts() {
    let e = env(true).await;
    let url = format!("{}/api/health", e.base);

    assert_eq!(e.http.get(&url).send().await.unwrap().status(), StatusCode::OK);
    // 允许的 Origin（Vite 开发服务器）
    assert_eq!(e.http.get(&url).header("origin", "http://127.0.0.1:5173").send().await.unwrap().status(), StatusCode::OK);
    // DNS 重绑定：Host 是别人的域名
    let r = e.http.get(&url).header("host", "evil.example:80").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "bad_host");
    // 跨站 Origin
    let r = e.http.get(&url).header("origin", "https://evil.example").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["code"], "bad_origin");
    let r = e.http.get(&url).header("sec-fetch-site", "cross-site").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // 表单 / text/plain 的"简单请求"不能改状态
    for ct in ["text/plain", "application/x-www-form-urlencoded"] {
        let r = e.http.post(format!("{}/api/vault/lock", e.base)).header("content-type", ct).body("{}").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct}");
    }
    let r = e.http.post(format!("{}/api/vault/lock", e.base)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "没有 Content-Type 也不行");
    // 没有开 CORS：预检请求不会得到放行头
    let r = e.http.request(Method::OPTIONS, &url).header("origin", "http://127.0.0.1:5173").header("access-control-request-method", "POST").send().await.unwrap();
    assert!(r.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn unknown_api_path_is_json_404_and_root_serves_the_frontend() {
    let e = env(true).await;
    let (s, v, _) = e.get("/api/nope").await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let r = e.http.get(format!("{}/", e.base)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    assert!(r.headers().get("content-security-policy").is_some());
    let (s, v, _) = e.get("/api/exchanges").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 2);
}

#[test]
fn non_loopback_listen_address_is_refused() {
    assert!(moi_api::require_loopback(&"127.0.0.1:8787".parse().unwrap()).is_ok());
    assert!(moi_api::require_loopback(&"[::1]:8787".parse().unwrap()).is_ok());
    assert!(moi_api::require_loopback(&"0.0.0.0:8787".parse().unwrap()).is_err());
    assert!(moi_api::require_loopback(&"192.168.1.5:8787".parse().unwrap()).is_err());
}

// ---------------------------------------------------------------- 保险库

#[tokio::test]
async fn vault_init_unlock_lock_and_rate_limit() {
    let e = env(false).await;
    let (_, v, _) = e.get("/api/vault").await;
    assert_eq!((v["initialized"].clone(), v["unlocked"].clone()), (json!(false), json!(false)));
    assert_eq!(v["lighter_signer"]["state"], "loaded");

    let (s, v, _) = e.post("/api/vault/unlock", json!({"passphrase": PASS})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("vault_not_initialized")));
    let (s, v, _) = e.post("/api/vault/init", json!({"passphrase": "short"})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("passphrase_too_short")));

    // 真实参数（64 MiB argon2）只在这里跑一次
    let (s, v, _) = e.post("/api/vault/init", json!({"passphrase": PASS})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["initialized"].clone(), v["unlocked"].clone()), (json!(true), json!(true)));
    let (s, v, _) = e.post("/api/vault/init", json!({"passphrase": PASS})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("vault_exists")));

    let (_, v, _) = e.post("/api/vault/lock", json!({})).await;
    assert_eq!(v["unlocked"], false);
    let (_, v, _) = e.post("/api/vault/unlock", json!({"passphrase": PASS})).await;
    assert_eq!(v["unlocked"], true);
    e.post("/api/vault/lock", json!({})).await;

    // 连续错口令：5 次 401，第 6 次起 429（正确口令也要等）
    for _ in 0..5 {
        let (s, v, _) = e.post("/api/vault/unlock", json!({"passphrase": "wrong passphrase!"})).await;
        assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("bad_passphrase")));
    }
    let (s, v, _) = e.post("/api/vault/unlock", json!({"passphrase": PASS})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("too_many_attempts")));
    let (_, v, _) = e.get("/api/vault").await;
    assert_eq!(v["unlocked"], false);
}

// ---------------------------------------------------------------- Hyperliquid 账户

#[tokio::test]
async fn hyperliquid_account_lifecycle_never_leaks_the_key() {
    let e = env(true).await;
    let mut transcript = String::new();

    // 锁定态：写机密被拒；不带机密的"观察账户"可以建
    let (s, v, t) = e.post("/api/accounts", e.hl_body("with-key", true)).await;
    transcript += &t;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::LOCKED, Some("vault_locked")));
    let (s, v, t) = e.post("/api/accounts", e.hl_body("watch-only", false)).await;
    transcript += &t;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["keys"], json!([]));
    let watch_id = v["id"].as_i64().unwrap();

    e.unlock().await;

    // 主钱包私钥（推导出的地址 == 账户地址）被拒
    let main_addr = agent_address();
    let mut b = e.hl_body("main-key", true);
    b["params"]["address"] = json!(main_addr);
    let (s, v, t) = e.post("/api/accounts", b).await;
    transcript += &t;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("main_wallet_key")));

    // 正常创建
    let (s, v, t) = e.post("/api/accounts", e.hl_body("hl-main", true)).await;
    transcript += &t;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_i64().unwrap();
    assert_eq!(v["params"]["agent_address"], json!(agent_address()));
    assert_eq!(v["params"]["address"], ACCOUNT);
    assert_eq!(v["keys"][0]["slot"], "agent");
    assert_eq!(v["keys"][0]["hint"].as_str().unwrap().len(), 8);
    assert_eq!(v["resolved_rest"], e.mock_url.as_str());

    // 重名、非法字段
    let (s, v, _) = e.post("/api/accounts", e.hl_body("hl-main", false)).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("label_taken")));
    let mut b = e.hl_body("bad", false);
    b["params"]["address"] = json!("0x123");
    assert_eq!(e.post("/api/accounts", b).await.0, StatusCode::BAD_REQUEST);
    let mut b = e.hl_body("bad", false);
    b["unknown_field"] = json!(1);
    assert_eq!(e.post("/api/accounts", b).await.0, StatusCode::BAD_REQUEST);
    let mut b = e.hl_body("bad", false);
    b["secrets"] = json!({"agent_key": "zz-not-hex-0123456789abcdef"});
    let (s, v, t) = e.post("/api/accounts", b).await;
    transcript += &t;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_agent_key")));
    assert!(!t.contains("zz-not-hex"), "校验报错不能回显输入");
    // 请求体类型不对：报错不回显值
    let (s, _, t) = e.post("/api/accounts", json!({"exchange": "hyperliquid", "label": AGENT_KEY, "network": 5, "params": {}})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(!t.contains(&AGENT_KEY[2..]), "类型错误的报错不能回显请求内容");

    // 列表 / 详情
    let (_, v, t) = e.get("/api/accounts").await;
    transcript += &t;
    assert_eq!(v["accounts"].as_array().unwrap().len(), 2);
    let (s, _, t) = e.get(&format!("/api/accounts/{id}")).await;
    transcript += &t;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(e.get("/api/accounts/999").await.0, StatusCode::NOT_FOUND);

    // 局部更新：不动密钥；rest_url 缺省 = 不改，null = 清空
    let (s, v, t) = e.patch(&format!("/api/accounts/{id}"), json!({"label": "hl-renamed", "enabled": false, "notes": "备注"})).await;
    transcript += &t;
    assert_eq!((s, v["label"].clone(), v["enabled"].clone(), v["keys"].as_array().unwrap().len()), (StatusCode::OK, json!("hl-renamed"), json!(false), 1));
    assert_eq!(v["rest_url"], e.mock_url.as_str());
    let (s, v, _) = e.patch(&format!("/api/accounts/{id}"), json!({"rest_url": null})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_rest_url")), "custom 网络清空 rest_url 后不自洽，应被拒绝");
    // 只改地址、新地址恰好等于已保存 agent 的地址
    let (s, v, _) = e.patch(&format!("/api/accounts/{id}"), json!({"params": {"address": main_addr}})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("main_wallet_key")));
    // 删除密钥后 agent_address 清空
    let (s, v, _) = e.patch(&format!("/api/accounts/{id}"), json!({"remove_keys": ["agent"]})).await;
    assert_eq!((s, v["keys"].clone(), v["params"]["agent_address"].clone()), (StatusCode::OK, json!([]), Value::Null));
    assert_eq!(e.patch(&format!("/api/accounts/{id}"), json!({"remove_keys": ["api:4"]})).await.0, StatusCode::BAD_REQUEST, "槽位必须属于这个交易所");
    // 重新写入密钥
    let (s, v, t) = e.patch(&format!("/api/accounts/{id}"), json!({"secrets": {"agent_key": AGENT_KEY}})).await;
    transcript += &t;
    assert_eq!((s, v["keys"].as_array().unwrap().len()), (StatusCode::OK, 1));

    // 删除
    assert_eq!(e.delete(&format!("/api/accounts/{id}")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/accounts/{id}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.delete(&format!("/api/accounts/{watch_id}")).await.0, StatusCode::OK);

    // 审计：有记录，且不含任何机密
    let (_, v, t) = e.get("/api/audit?limit=100").await;
    transcript += &t;
    let actions: Vec<&str> = v["audit"].as_array().unwrap().iter().map(|r| r["action"].as_str().unwrap()).collect();
    for want in ["vault.unlock", "account.create", "account.update", "account.delete"] {
        assert!(actions.contains(&want), "审计里缺少 {want}: {actions:?}");
    }
    // 「谁、从哪来」：登录用户 @ 来源地址
    assert_eq!(v["audit"][0]["remote_addr"], "admin@127.0.0.1");

    // 全程所有响应里都没有私钥
    assert!(!transcript.contains(&AGENT_KEY[2..]), "响应里出现了 agent 私钥");
    assert!(!transcript.contains("0123456789012345678901234567890123456789012345678901234567890123"));
}

#[tokio::test]
async fn hyperliquid_verify_reports_each_check() {
    let e = env(true).await;
    e.unlock().await;
    let (_, v, _) = e.post("/api/accounts", e.hl_body("hl", true)).await;
    let id = v["id"].as_i64().unwrap();

    // 1. agent 在授权列表里 → 全部通过
    e.mock.lock().hl_agents = json!([{"address": agent_address().to_uppercase().replace("0X", "0x"), "name": "bot", "validUntil": 9_999_999_999_999i64}]);
    let (s, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(check(&v, "agent 私钥")["status"], "ok");
    assert_eq!(check(&v, "账户状态")["status"], "ok");
    assert!(check(&v, "账户状态")["detail"].as_str().unwrap().contains("$1500.50"));
    assert_eq!(check(&v, "请求额度")["detail"], "已用 10 / 10000");
    assert_eq!(check(&v, "agent 授权")["status"], "ok");
    // 结果写回账户
    assert_eq!(v["account"]["last_check"]["ok"], true);
    let (_, a, _) = e.get(&format!("/api/accounts/{id}")).await;
    assert_eq!(a["last_check"]["checks"].as_array().unwrap().len(), 4);

    // 2. 不在授权列表里 → 失败
    e.mock.lock().hl_agents = json!([{"address": "0x1111111111111111111111111111111111111111"}]);
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!((v["ok"].clone(), check(&v, "agent 授权")["status"].clone()), (json!(false), json!("fail")));

    // 3. 授权已过期 → 失败
    e.mock.lock().hl_agents = json!([{"address": agent_address(), "validUntil": 1}]);
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!(check(&v, "agent 授权")["status"], "fail");

    // 4. 响应形状无法识别 → 跳过，不算失败
    e.mock.lock().hl_agents = json!({"error": "weird"});
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!((v["ok"].clone(), check(&v, "agent 授权")["status"].clone()), (json!(true), json!("skip")));

    // 5. 锁定后不能校验
    e.post("/api/vault/lock", json!({})).await;
    let (s, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::LOCKED, Some("vault_locked")));
}

#[tokio::test]
async fn overview_works_while_locked_and_unreachable_exchange_degrades() {
    let e = env(true).await;
    e.unlock().await;
    let (_, v, _) = e.post("/api/accounts", e.hl_body("hl", true)).await;
    let hl = v["id"].as_i64().unwrap();
    let (_, v, _) = e.post("/api/accounts", e.lt_body("lt")).await;
    let lt = v["id"].as_i64().unwrap();
    e.post("/api/vault/lock", json!({})).await;

    let (s, v, _) = e.get(&format!("/api/accounts/{hl}/overview")).await;
    assert_eq!(s, StatusCode::OK, "只读概览不需要解锁");
    assert_eq!((v["equity_usd"].clone(), v["available_usd"].clone(), v["errors"].clone()), (json!(1500.5), json!(1300.0), json!([])));
    assert_eq!(v["positions"][0]["symbol"], "BTC");
    assert_eq!(v["positions"][0]["size"], 0.5);
    assert_eq!(v["positions"][0]["entry_px"], 60000.0);
    assert_eq!(v["rate_limit"], json!({"used": 10, "cap": 10000}));

    let (_, v, _) = e.get(&format!("/api/accounts/{lt}/overview")).await;
    assert_eq!((v["equity_usd"].clone(), v["margin_used_usd"].clone(), v["available_usd"].clone()), (json!(1000.5), json!(100.0), json!(800.0)));
    assert_eq!((v["positions"][0]["symbol"].clone(), v["positions"][0]["size"].clone()), (json!("ETH"), json!(-1.5)));

    // 交易所连不上：整个请求仍然 200，错误放进 errors
    let (_, v, _) = e.patch(&format!("/api/accounts/{hl}"), json!({"rest_url": "http://127.0.0.1:1"})).await;
    assert!(v["error"].is_null(), "{v}");
    let (s, v, _) = e.get(&format!("/api/accounts/{hl}/overview")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["equity_usd"], Value::Null);
    assert_eq!(v["errors"].as_array().unwrap().len(), 2);
}

/// 统一账户的钱在现货 USDC 里，perp 侧读不到。Entropy 线上账户就是这样显示成 0 的（2026-11-10）。
#[tokio::test]
async fn unified_account_overview_and_verify_read_spot_collateral() {
    let e = env(true).await;
    e.unlock().await;
    let (_, v, _) = e.post("/api/accounts", e.hl_body("hl", true)).await;
    let id = v["id"].as_i64().unwrap();

    // 标准账户：照旧读 perp 侧
    let (_, v, _) = e.get(&format!("/api/accounts/{id}/overview")).await;
    assert_eq!((v["account_mode"].clone(), v["equity_usd"].clone(), v["errors"].clone()), (json!("标准账户"), json!(1500.5), json!([])));
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert!(check(&v, "账户状态")["detail"].as_str().unwrap().contains("标准账户"), "{v}");

    // 统一账户：权益 / 可用取现货 USDC；占用取现货 hold 与 perp 侧较大者；持仓仍来自 perp 侧
    e.mock.lock().hl_abstraction = "unifiedAccount".into();
    let (_, v, _) = e.get(&format!("/api/accounts/{id}/overview")).await;
    assert_eq!(v["account_mode"], "统一账户");
    assert_eq!((v["equity_usd"].clone(), v["margin_used_usd"].clone(), v["available_usd"].clone(), v["errors"].clone()), (json!(1211.5), json!(200.25), json!(1000.0), json!([])));
    assert_eq!(v["positions"][0]["symbol"], "BTC");
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    let c = check(&v, "账户状态");
    assert_eq!(c["status"], "ok", "{v}");
    let d = c["detail"].as_str().unwrap();
    assert!(d.contains("统一账户") && d.contains("$1211.50"), "{c}");

    // 没适配的模式：不能悄悄按标准账户读成偏低的数，要在概览和检测里明说
    e.mock.lock().hl_abstraction = "portfolioMargin".into();
    let (_, v, _) = e.get(&format!("/api/accounts/{id}/overview")).await;
    assert_eq!(v["account_mode"], "`portfolioMargin` 模式");
    assert_eq!(v["errors"].as_array().unwrap().len(), 1, "{v}");
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!(check(&v, "账户状态")["status"], "warn", "{v}");
}

// ---------------------------------------------------------------- Lighter 账户

#[tokio::test]
async fn lighter_account_lifecycle_and_verify() {
    let e = env(true).await;
    e.unlock().await;
    let mut transcript = String::new();

    let (s, v, t) = e.post("/api/accounts", e.lt_body("lt")).await;
    transcript += &t;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_i64().unwrap();
    assert_eq!(v["keys"].as_array().unwrap().iter().map(|k| k["slot"].as_str().unwrap()).collect::<Vec<_>>(), vec!["api:4", "api:5"]);
    assert_eq!(v["resolved_chain_id"], 466324);

    // 自定义网络必须有 chain_id
    let mut b = e.lt_body("lt2");
    b["params"] = json!({"account_index": 42});
    let (s, v, _) = e.post("/api/accounts", b).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_params")));
    // Lighter 不接受 agent_key
    let mut b = e.lt_body("lt3");
    b["secrets"] = json!({"agent_key": AGENT_KEY});
    assert_eq!(e.post("/api/accounts", b).await.0, StatusCode::BAD_REQUEST);

    // 预设网络：chain_id 从预设来
    let mut b = e.lt_body("rh");
    b["network"] = json!("robinhood");
    b["rest_url"] = Value::Null;
    b["params"] = json!({"account_index": 7});
    let (s, v, _) = e.post("/api/accounts", b).await;
    assert_eq!((s, v["resolved_chain_id"].clone(), v["resolved_rest"].clone()), (StatusCode::CREATED, json!(466324), json!("https://api.rh.lighter.xyz")));

    // 验证：全部通过
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(check(&v, "签名库")["status"], "ok");
    assert_eq!(check(&v, "账户状态")["status"], "ok");
    for n in [4, 5] {
        assert_eq!(check(&v, &format!("API key #{n} · nextNonce"))["status"], "ok");
        assert_eq!(check(&v, &format!("API key #{n} · 本地签名"))["status"], "ok");
    }

    // key #5 的 nextNonce 报错 → 整体不通过，key #4 不受影响
    e.mock.lock().lt_bad_key = Some(5);
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!((v["ok"].clone(), check(&v, "API key #5 · nextNonce")["status"].clone(), check(&v, "API key #4 · nextNonce")["status"].clone()), (json!(false), json!("fail"), json!("ok")));
    e.mock.lock().lt_bad_key = None;

    // 账户绑定的 L1 地址和填写的不一致 → 失败
    e.mock.lock().lt_l1 = "0xcccccccccccccccccccccccccccccccccccccccc".into();
    let (_, v, _) = e.post(&format!("/api/accounts/{id}/verify"), json!({})).await;
    assert_eq!(check(&v, "账户状态")["status"], "fail");

    // 替换一把 key + 删除另一把
    let new_key = "cc33".repeat(20);
    let (s, v, t) = e.patch(&format!("/api/accounts/{id}"), json!({"secrets": {"api_keys": {"6": new_key}}, "remove_keys": ["api:4"]})).await;
    transcript += &t;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["keys"].as_array().unwrap().iter().map(|k| k["slot"].as_str().unwrap()).collect::<Vec<_>>(), vec!["api:5", "api:6"]);
    assert_eq!(e.patch(&format!("/api/accounts/{id}"), json!({"remove_keys": ["agent"]})).await.0, StatusCode::BAD_REQUEST);

    assert!(!transcript.contains(LT_KEY_4) && !transcript.contains(LT_KEY_5) && !transcript.contains(&"cc33".repeat(20)), "响应里出现了 API 私钥");
}

#[tokio::test]
async fn venues_endpoint_vault_signers_and_generic_secret_slots_work() {
    let e = env(true).await;
    e.unlock().await;

    // 1. GET /api/venues returns descriptors with schemas and capabilities
    let (s, v, _) = e.get("/api/venues").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let venues = v.as_array().unwrap();
    assert_eq!(venues.len(), 2);
    assert_eq!(venues[0]["id"], "hyperliquid");
    assert_eq!(venues[0]["account_schema"]["secrets"]["kind"], "single");
    assert_eq!(venues[0]["source_schema"]["has_scope"], true);
    assert_eq!(venues[1]["id"], "lighter");
    assert_eq!(venues[1]["account_schema"]["secrets"]["kind"], "indexed_keys");
    assert_eq!(venues[1]["signer"]["required"], true);
    assert_eq!(venues[1]["signer"]["state"], "loaded");

    // 2. GET /api/vault includes both legacy lighter_signer and generic signers[]
    let (s, v, _) = e.get("/api/vault").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["lighter_signer"]["state"], "loaded");
    assert_eq!(v["signers"][0]["venue"], "lighter");
    assert_eq!(v["signers"][0]["state"], "loaded");

    // 3. Generic secrets.slots works for both HL ("agent") and Lighter ("api:4")
    let (s, v, _) = e
        .post(
            "/api/accounts",
            json!({
                "exchange": "hyperliquid",
                "label": "hl-slots",
                "network": "custom",
                "rest_url": e.mock_url,
                "params": { "address": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "dex": "io" },
                "secrets": { "slots": { "agent": AGENT_KEY } }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["keys"][0]["slot"], "agent");

    let (s, v, _) = e
        .post(
            "/api/accounts",
            json!({
                "exchange": "lighter",
                "label": "lt-slots",
                "network": "custom",
                "rest_url": e.mock_url,
                "params": { "account_index": 77, "chain_id": 466324 },
                "secrets": { "slots": { "api:4": LT_KEY_4 } }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["keys"][0]["slot"], "api:4");
}

#[tokio::test]
async fn account_fee_params_create_patch_and_validate() {
    let e = env(true).await;
    e.unlock().await;

    // 1. /api/venues schema exposes fee fields as kind = "number"
    let (s, venues, _) = e.get("/api/venues").await;
    assert_eq!(s, StatusCode::OK, "{venues}");
    let hl_params = venues[0]["account_schema"]["params"].as_array().unwrap();
    assert!(hl_params.iter().any(|f| f["key"] == "taker_fee_bp" && f["kind"] == "number"));
    assert!(hl_params.iter().any(|f| f["key"] == "growth_taker_fee_bp" && f["kind"] == "number"));
    assert!(hl_params.iter().any(|f| f["key"] == "maker_fee_bp" && f["kind"] == "number"));
    let lt_params = venues[1]["account_schema"]["params"].as_array().unwrap();
    assert!(lt_params.iter().any(|f| f["key"] == "taker_fee_bp" && f["kind"] == "number"));
    assert!(lt_params.iter().any(|f| f["key"] == "maker_fee_bp" && f["kind"] == "number"));

    // 2. Create HL account with custom fee rates (including negative maker rebate)
    let (s, hl, _) = e
        .post(
            "/api/accounts",
            json!({
                "exchange": "hyperliquid",
                "label": "hl-vip",
                "network": "custom",
                "rest_url": e.mock_url,
                "params": {
                    "address": ACCOUNT,
                    "taker_fee_bp": 3.2,
                    "growth_taker_fee_bp": 0.6,
                    "maker_fee_bp": -0.2
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{hl}");
    let hl_id = hl["id"].as_i64().unwrap();
    assert_eq!(hl["params"]["taker_fee_bp"], json!(3.2));
    assert_eq!(hl["params"]["growth_taker_fee_bp"], json!(0.6));
    assert_eq!(hl["params"]["maker_fee_bp"], json!(-0.2));

    // 3. Patch HL account fee rates and clear maker_fee_bp back to null
    let (s, patched, _) = e
        .patch(
            &format!("/api/accounts/{hl_id}"),
            json!({
                "params": {
                    "address": ACCOUNT,
                    "taker_fee_bp": 2.8,
                    "growth_taker_fee_bp": 0.5,
                    "maker_fee_bp": null
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["params"]["taker_fee_bp"], json!(2.8));
    assert_eq!(patched["params"]["growth_taker_fee_bp"], json!(0.5));
    assert!(patched["params"]["maker_fee_bp"].is_null());

    // 4. Create Lighter account with 0 bp Standard fee
    let (s, lt, _) = e
        .post(
            "/api/accounts",
            json!({
                "exchange": "lighter",
                "label": "lt-std",
                "network": "custom",
                "rest_url": e.mock_url,
                "params": {
                    "account_index": 42,
                    "chain_id": 466324,
                    "taker_fee_bp": 0.0,
                    "maker_fee_bp": 0.0
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{lt}");
    assert_eq!(lt["params"]["taker_fee_bp"], json!(0.0));
    assert_eq!(lt["params"]["maker_fee_bp"], json!(0.0));

    // 5. Out-of-range fees are rejected
    let (s, bad, _) = e
        .post(
            "/api/accounts",
            json!({
                "exchange": "hyperliquid",
                "label": "hl-bad-fee",
                "network": "custom",
                "rest_url": e.mock_url,
                "params": {
                    "address": ACCOUNT,
                    "taker_fee_bp": 150.0
                }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    assert_eq!(bad["error"]["code"], "invalid_fee");
}
