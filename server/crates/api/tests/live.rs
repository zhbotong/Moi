//! 实盘接口集成测试：真实 HTTP + SQLite（内存库）+ 本地 mock 交易所（只有 REST，没有 WebSocket）。
//! 覆盖：配置闸门、预检、武装（确认语 / 口令 / token 单次且绑定配置）、启动、账户独占、试用期、上锁策略。
//!
//! **没有任何测试碰过真实交易所。** 实盘 Bot 的运行时行为（对账、冻结、自动暂停、整条下单链路）在 moi-runtime 的
//! `tests/live*.rs` 里测。

mod common;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use moi_accounts::vault::{KdfParams, VaultHeader};
use moi_api::signers::{SharedSigner, SignerFactory, SignerStatus};
use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_runtime::{LiveCfg, Runtime};
use moi_store::{NewMarket, NewPair, NewSource, Store};
use moi_strategy::Calendar;
use moi_venue_lighter::signer::MockSigner;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

const PASS: &str = "a very long passphrase";
const FAST: KdfParams = KdfParams { m_kib: 64, t: 1, p: 1 };
const AGENT_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const ACCOUNT: &str = "0xabababababababababababababababababababab";
const LT_KEY: &str = "aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11";

// ---------------------------------------------------------------- 签名器：不是假的 mock，但内部是 MockSigner

/// `MockSignerFactory` 会被实盘拒绝（`is_mock`）。这个包了一个 `MockSigner` 却自称真签名器，只用来在测试里走通流程。
struct TestSigner(SharedSigner);
impl TestSigner {
    fn new() -> Self {
        Self(Box::leak(Box::new(Mutex::new(MockSigner::new()))))
    }
}
impl SignerFactory for TestSigner {
    fn status(&self) -> SignerStatus {
        SignerStatus::Loaded
    }
    fn shared(&self) -> Option<SharedSigner> {
        Some(self.0)
    }
}

// ---------------------------------------------------------------- 交易所 mock

#[derive(Default)]
struct Mock {
    hl_equity: Mutex<f64>,
    hl_positions: Mutex<Value>,
    lt_equity: Mutex<f64>,
    lt_positions: Mutex<Value>,
    exchange_bodies: Mutex<Vec<Value>>,
}
type M = Arc<Mock>;

async fn info(State(m): State<M>, Json(b): Json<Value>) -> Json<Value> {
    Json(match b["type"].as_str().unwrap_or("") {
        "clearinghouseState" => json!({"marginSummary": {"accountValue": format!("{}", *m.hl_equity.lock()), "totalMarginUsed": "50"}, "assetPositions": m.hl_positions.lock().clone(), "time": 1}),
        "userAbstraction" => json!("default"),
        "userRateLimit" => json!({"nRequestsUsed": 1, "nRequestsCap": 10000}),
        "l2Book" => json!({"coin": b["coin"], "time": 1, "levels": [[{"px": "100.00", "sz": "50", "n": 1}], [{"px": "100.02", "sz": "50", "n": 1}]]}),
        _ => json!({}),
    })
}

async fn exchange(State(m): State<M>, Json(b): Json<Value>) -> Json<Value> {
    m.exchange_bodies.lock().push(b);
    Json(json!({"status": "ok", "response": {"type": "default"}}))
}

async fn lt_account(State(m): State<M>) -> Json<Value> {
    Json(json!({"code": 200, "accounts": [{"index": 42, "l1_address": ACCOUNT, "total_asset_value": format!("{}", *m.lt_equity.lock()), "cross_initial_margin_requirement": "50", "available_balance": "4900", "positions": m.lt_positions.lock().clone()}]}))
}

async fn start_mock(m: M) -> String {
    let app = Router::new()
        .route("/info", post(info))
        .route("/exchange", post(exchange))
        .route("/api/v1/account", get(lt_account))
        .route("/api/v1/nextNonce", get(|| async { Json(json!({"code": 200, "nonce": 7})) }))
        .route("/api/v1/orderBookOrders", get(|| async { Json(json!({"bids": [{"price": "100.00"}], "asks": [{"price": "100.02"}]})) }))
        .with_state(m);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

// ---------------------------------------------------------------- 测试环境

struct Env {
    base: String,
    mock_url: String,
    mock: M,
    http: reqwest::Client,
    store: Arc<Mutex<Store>>,
    rt: Arc<Runtime>,
}

async fn env(live: Option<LiveCfg>, real_signer: bool) -> Env {
    let mock: M = Arc::new(Mock { hl_equity: Mutex::new(5000.0), hl_positions: Mutex::new(json!([])), lt_equity: Mutex::new(5000.0), lt_positions: Mutex::new(json!([])), ..Default::default() });
    let mock_url = start_mock(mock.clone()).await;
    let store = Store::open_memory().unwrap();
    let (h, _) = VaultHeader::create_with(PASS, FAST).unwrap();
    store.init_vault(&h).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let signers: Arc<dyn SignerFactory> = if real_signer { Arc::new(TestSigner::new()) } else { Arc::new(MockSignerFactory::new()) };
    let mut state = ApiState::new(store, signers, &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let shared = state.shared_store();
    let rt = Runtime::new(shared.clone(), Calendar::nyse_default());
    if let Some(cfg) = live {
        rt.configure_live(cfg);
    }
    state = state.with_runtime(rt.clone());
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), mock_url, mock, http, store: shared, rt }
}

fn open_cfg() -> LiveCfg {
    LiveCfg { allow: true, max_total_notional_usd: 1000.0, require_probation: true, probation_u_usd: 25.0, require_paper_days: 0, start_secret_hash: None, auto_resume_secs: 30 }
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
    async fn patch(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, p, Some(b)).await
    }
    async fn delete(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::DELETE, p, None).await
    }
    async fn unlock(&self) {
        assert_eq!(self.post("/api/vault/unlock", json!({"passphrase": PASS})).await.0, StatusCode::OK);
    }

    /// 创建两个账户（HL + Lighter，都指向 mock）、一个匹配对、一个策略模板；返回 (hl 账户, lt 账户, 匹配对, 策略)
    async fn setup(&self) -> (i64, i64, i64, i64) {
        self.unlock().await;
        let (s, hl) = self.post("/api/accounts", json!({"exchange": "hyperliquid", "label": "hl", "network": "custom", "rest_url": self.mock_url, "params": {"address": ACCOUNT, "dex": "io"}, "secrets": {"agent_key": AGENT_KEY}})).await;
        assert_eq!(s, StatusCode::CREATED, "{hl}");
        let (s, lt) = self
            .post("/api/accounts", json!({"exchange": "lighter", "label": "lt", "network": "custom", "rest_url": self.mock_url, "params": {"account_index": 42, "l1_address": ACCOUNT, "chain_id": 466324}, "secrets": {"api_keys": {"4": LT_KEY, "5": LT_KEY}}}))
            .await;
        assert_eq!(s, StatusCode::CREATED, "{lt}");
        let pair = self.make_pair();
        let sid = self.post("/api/strategies", json!({"name": "模板"})).await.1["id"].as_i64().unwrap();
        (hl["id"].as_i64().unwrap(), lt["id"].as_i64().unwrap(), pair, sid)
    }

    fn make_pair(&self) -> i64 {
        self.make_pair_named("io:NVDA", 15)
    }

    fn make_pair_named(&self, coin: &str, lt_market: u32) -> i64 {
        let mut s = self.store.lock();
        let src = |ex: &str| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: self.mock_url.clone(), dex: if ex == "hyperliquid" { "io".into() } else { String::new() }, label: format!("{ex}-mock"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid"), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter"), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "NVDA".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: json!({"asset_id": 200014, "growth_mode": true, "only_isolated": false}).to_string(),
        };
        let mut hm: Vec<NewMarket> = s.markets_of_sources(&[hl]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        let mut lm: Vec<NewMarket> = s.markets_of_sources(&[lt]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        hm.push(mk(coin));
        lm.push(mk(&lt_market.to_string()));
        s.replace_markets(hl, &hm, 2).unwrap();
        s.replace_markets(lt, &lm, 2).unwrap();
        let h = s.markets_of_sources(&[hl]).unwrap().into_iter().find(|m| m.ext_id == coin).unwrap().id;
        let l = s.markets_of_sources(&[lt]).unwrap().into_iter().find(|m| m.ext_id == lt_market.to_string()).unwrap().id;
        s.create_pair(&NewPair { symbol: coin.rsplit(':').next().unwrap().into(), hl_market_id: h, lt_market_id: l, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
    }

    /// 创建一个实盘模式的 Bot 并写好实盘配置，返回 Bot id
    async fn live_bot(&self, name: &str, accounts: (i64, i64), pair: i64, sid: i64) -> i64 {
        let (s, b) = self.post("/api/bots", json!({"name": name, "strategy_id": sid, "mode": "live", "pairs": [{"pair_id": pair, "session_kind": "24x7"}]})).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let id = b["id"].as_i64().unwrap();
        let (s, c) = self.put(&format!("/api/bots/{id}/live"), json!({"hl_account_id": accounts.0, "lt_account_id": accounts.1, "key_open": 4, "key_guard": 5})).await;
        assert_eq!(s, StatusCode::OK, "{c}");
        id
    }
}

fn err_code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

fn check<'a>(resp: &'a Value, name: &str) -> &'a Value {
    resp["checks"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("缺少检查项「{name}」：{}", resp["checks"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap_or("")).collect::<Vec<_>>().join(" | ")))
}

fn failed_names(resp: &Value) -> Vec<String> {
    resp["checks"].as_array().unwrap().iter().filter(|c| c["status"] == "fail").map(|c| c["name"].as_str().unwrap().to_string()).collect()
}

// ---------------------------------------------------------------- 测试

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_is_closed_by_default_at_every_entry_point() {
    let e = env(None, true).await; // 默认配置：allow_live = false
    let (hl, lt, pair, sid) = e.setup().await;
    let (s, rt) = e.get("/api/runtime").await;
    assert_eq!((s, rt["live"]["allow"].clone()), (StatusCode::OK, json!(false)));
    // 创建 / 切换成实盘：403
    let body = json!({"name": "L", "strategy_id": sid, "mode": "live", "pairs": [{"pair_id": pair}]});
    let (s, b) = e.post("/api/bots", body).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_disabled"));
    let paper = e.post("/api/bots", json!({"name": "P", "strategy_id": sid, "pairs": [{"pair_id": pair}]})).await.1["id"].as_i64().unwrap();
    let (s, b) = e.patch(&format!("/api/bots/{paper}"), json!({"mode": "live"})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_disabled"));
    // 配置 / 预检 / 武装 / 解除试用期：403，而且是同一个说明
    for (m, path, body) in [
        (Method::PUT, format!("/api/bots/{paper}/live"), json!({"hl_account_id": hl, "lt_account_id": lt, "key_open": 4, "key_guard": 5})),
        (Method::POST, format!("/api/bots/{paper}/live/preflight"), json!({})),
        (Method::POST, format!("/api/bots/{paper}/live/arm"), json!({"confirm": "LIVE P"})),
        (Method::POST, format!("/api/bots/{paper}/live/clear-probation"), json!({"confirm": true})),
    ] {
        let (s, b) = e.call(m, &path, Some(body)).await;
        assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_disabled"), "{path}: {b}");
        assert!(b["error"]["message"].as_str().unwrap().contains("allow_live"), "{b}");
    }
    // 就算库里有一个实盘模式的 Bot（比如手工改库），启动也是 403，而且一个字节都不会发给交易所
    e.store.lock().set_bot_mode(paper, "live", 1).unwrap();
    let (s, b) = e.post(&format!("/api/bots/{paper}/start"), json!({"live_token": "whatever"})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_disabled"));
    assert!(e.mock.exchange_bodies.lock().is_empty());
    assert!(e.rt.running_live_bots().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_config_is_validated_and_stopped_bots_may_share_accounts() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let b1 = e.live_bot("L1", (hl, lt), pair, sid).await;
    // 校验
    let put = |body: Value| async { e.put(&format!("/api/bots/{b1}/live"), body).await };
    let ok = json!({"hl_account_id": hl, "lt_account_id": lt, "key_open": 4, "key_guard": 5});
    assert_eq!(err_code(&put(json!({"hl_account_id": lt, "lt_account_id": hl, "key_open": 4, "key_guard": 5})).await.1), "wrong_exchange");
    assert_eq!(err_code(&put(json!({"hl_account_id": 9999, "lt_account_id": lt, "key_open": 4, "key_guard": 5})).await.1), "unknown_account");
    let mut bad = ok.clone();
    bad["lt_tier"] = json!("gold");
    assert_eq!(err_code(&put(bad).await.1), "invalid_tier");
    let mut bad = ok.clone();
    bad["key_open"] = json!(300);
    assert_eq!(err_code(&put(bad).await.1), "invalid_key_index");
    let mut bad = ok.clone();
    bad["leverage"] = json!(50);
    assert_eq!(err_code(&put(bad).await.1), "invalid_leverage");
    // 未运行的 Bot 可以预先共用账户；占用只在启动时检查
    let b2 = e.post("/api/bots", json!({"name": "L2", "strategy_id": sid, "mode": "live", "pairs": [{"pair_id": pair}]})).await.1["id"].as_i64().unwrap();
    let (s, c) = e.put(&format!("/api/bots/{b2}/live"), ok).await;
    assert_eq!(s, StatusCode::OK, "{c}");
    // 被实盘配置用着的账户删不掉，并且说清楚是谁
    let (s, d) = e.delete(&format!("/api/accounts/{hl}")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{d}");
    assert!(d["error"]["message"].as_str().unwrap().contains("L1"), "{d}");
    // E3 不能当实盘
    assert_eq!(err_code(&e.post("/api/bots", json!({"name": "L3", "strategy_id": sid, "mode": "live", "algo": "e3", "pairs": [{"pair_id": pair}]})).await.1), "live_algo_not_allowed");
    assert_eq!(err_code(&e.patch(&format!("/api/bots/{b1}"), json!({"algo": "e3"})).await.1), "live_algo_not_allowed");
    // 切回纸面后才能改成 E3，然后删掉实盘配置
    assert_eq!(e.patch(&format!("/api/bots/{b1}"), json!({"mode": "paper", "algo": "e3"})).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/bots/{b1}/live")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/accounts/{hl}")).await.0, StatusCode::CONFLICT, "L2 仍引用这个账户");
    assert_eq!(e.patch(&format!("/api/bots/{b2}"), json!({"mode": "paper"})).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/bots/{b2}/live")).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/accounts/{hl}")).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_live_accounts_conflict_only_while_the_other_bot_is_running() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let b1 = e.live_bot("L1", (hl, lt), pair, sid).await;
    let token = e.post(&format!("/api/bots/{b1}/live/arm"), json!({"confirm": "LIVE L1"})).await.1["live_token"].as_str().unwrap().to_string();
    let (s, body) = e.post(&format!("/api/bots/{b1}/start"), json!({"live_token": token})).await;
    assert_eq!(s, StatusCode::OK, "{body}");

    // L1 正在运行时，创建和配置 L2 仍可使用同一账户；仅启动 L2 时发生冲突。
    let b2 = e.live_bot("L2", (hl, lt), pair, sid).await;

    let token = e.post(&format!("/api/bots/{b2}/live/arm"), json!({"confirm": "LIVE L2"})).await.1["live_token"].as_str().unwrap().to_string();
    let (s, body) = e.post(&format!("/api/bots/{b2}/start"), json!({"live_token": token})).await;
    assert_eq!((s, err_code(&body)), (StatusCode::CONFLICT, "account_in_use"), "{body}");
    assert_eq!(body["error"]["details"]["bot_id"], b1);
    assert_eq!(body["error"]["details"]["account_id"], hl);

    assert_eq!(e.post(&format!("/api/bots/{b1}/stop"), json!({})).await.0, StatusCode::OK);
    let token = e.post(&format!("/api/bots/{b2}/live/arm"), json!({"confirm": "LIVE L2"})).await.1["live_token"].as_str().unwrap().to_string();
    let (s, body) = e.post(&format!("/api/bots/{b2}/start"), json!({"live_token": token})).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(e.rt.running_live_bots(), vec![b2]);
    e.rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preflight_checks_every_gate_and_fails_closed() {
    // 假签名器：实盘一律拒绝
    let e = env(Some(open_cfg()), false).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let (s, p) = e.post(&format!("/api/bots/{bot}/live/preflight"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert_eq!(p["ok"], false);
    assert_eq!(check(&p, "Lighter 签名库")["status"], "fail");
    assert!(check(&p, "Lighter 签名库")["detail"].as_str().unwrap().contains("假签名器"));
    assert_eq!(p["confirm_phrase"], "LIVE L");

    // 真（非 mock）签名器：全部通过
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let (_, p) = e.post(&format!("/api/bots/{bot}/live/preflight"), json!({})).await;
    assert_eq!((p["ok"].clone(), failed_names(&p)), (json!(true), Vec::<String>::new()), "{p}");
    for name in ["保险库", "算法", "Lighter 签名库", "已有持仓", "Hyperliquid 权益", "Lighter 权益", "签名演练 · Hyperliquid", "签名演练 · Lighter key #4（开仓）", "匹配对 NVDA", "价差复检 NVDA", "本机时钟 · Hyperliquid"] {
        assert_ne!(check(&p, name)["status"], "fail", "{name}: {}", check(&p, name));
    }
    assert_eq!(check(&p, "纸面履历")["status"], "skip", "require_paper_days = 0 时跳过");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preflight_blocks_on_stray_positions_low_equity_missing_paper_history_and_a_locked_vault() {
    let e = env(Some(LiveCfg { require_paper_days: 14, ..open_cfg() }), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let url = format!("/api/bots/{bot}/live/preflight");
    // 没有纸面履历：硬阻断
    let (_, p) = e.post(&url, json!({})).await;
    assert!(failed_names(&p).contains(&"纸面履历".to_string()), "{p}");
    // 记一个“3 天前第一次纸面启动”：还是不够；20 天前：够
    e.store.lock().set_setting(&format!("paper_first_start:{bot}"), &(moi_core::now_wall_ms() - 3 * 86_400_000).to_string()).unwrap();
    let (_, p) = e.post(&url, json!({})).await;
    assert!(check(&p, "纸面履历")["detail"].as_str().unwrap().contains("才 3."), "{p}");
    e.store.lock().set_setting(&format!("paper_first_start:{bot}"), &(moi_core::now_wall_ms() - 20 * 86_400_000).to_string()).unwrap();
    let (_, p) = e.post(&url, json!({})).await;
    assert_eq!((check(&p, "纸面履历")["status"].clone(), p["ok"].clone()), (json!("ok"), json!(true)), "{p}");

    // 权益不足：总名义额上限 1000 ÷ 3 × 1.5 = 500
    *e.mock.hl_equity.lock() = 200.0;
    let (_, p) = e.post(&url, json!({})).await;
    assert!(failed_names(&p).contains(&"Hyperliquid 权益".to_string()), "{p}");
    *e.mock.hl_equity.lock() = 5000.0;
    // 这些市场上已经有持仓、而 Bot 没有 lot：会被当成来历不明而冻结 → 阻断
    *e.mock.lt_positions.lock() = json!([{"market_id": 15, "sign": 1, "position": "2.0"}]);
    let (_, p) = e.post(&url, json!({})).await;
    assert!(failed_names(&p).contains(&"已有持仓".to_string()), "{p}");
    assert!(check(&p, "已有持仓")["detail"].as_str().unwrap().contains("Lighter 市场 15"));
    // 库里有上次留下的 lot：降为警告（启动时会和它们对账）
    e.store.lock().put_bot_lots(bot, 1, "[{\"x\":1}]").unwrap();
    let (_, p) = e.post(&url, json!({})).await;
    assert_eq!(check(&p, "已有持仓")["status"], "warn");
    *e.mock.lt_positions.lock() = json!([]);
    e.store.lock().put_bot_lots(bot, 2, "[]").unwrap();

    // 纸面模式的 Bot 不能实盘
    assert_eq!(e.patch(&format!("/api/bots/{bot}"), json!({"mode": "paper"})).await.0, StatusCode::OK);
    let (_, p) = e.post(&url, json!({})).await;
    assert!(failed_names(&p).contains(&"运行模式".to_string()), "{p}");
    // 保险库锁着：423，不会泄漏任何东西
    assert_eq!(e.post("/api/vault/lock", json!({})).await.0, StatusCode::OK);
    let (s, b) = e.post(&url, json!({})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::LOCKED, "vault_locked"), "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn arming_needs_the_exact_phrase_and_the_secret_and_the_token_is_single_use_and_bound_to_the_config() {
    let hash = moi_accounts::secret::hash_secret_with("my-live-secret", 64, 1, 1).unwrap();
    let e = env(Some(LiveCfg { start_secret_hash: Some(hash), ..open_cfg() }), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("实盘一号", (hl, lt), pair, sid).await;
    let arm = |body: Value| async { e.post(&format!("/api/bots/{bot}/live/arm"), body).await };
    let start = |body: Value| async { e.post(&format!("/api/bots/{bot}/start"), body).await };

    // 确认语必须逐字相等
    for wrong in ["", "LIVE", "live 实盘一号", "LIVE 实盘一号 ", "LIVE 实盘二号"] {
        let (s, b) = arm(json!({"confirm": wrong, "secret": "my-live-secret"})).await;
        assert_eq!((s, err_code(&b)), (StatusCode::UNPROCESSABLE_ENTITY, "confirm_mismatch"), "「{wrong}」");
    }
    // 配了口令：没有 / 错误的口令都是 403，并留下审计
    let phrase = "LIVE 实盘一号";
    assert_eq!(err_code(&arm(json!({"confirm": phrase})).await.1), "bad_secret");
    let (s, b) = arm(json!({"confirm": phrase, "secret": "nope-nope-nope"})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "bad_secret"));
    assert!(e.get("/api/audit").await.1["audit"].to_string().contains("bot.live.arm.denied"));
    // 没有 token 就启动：403，什么都没发生
    let (s, b) = start(json!({})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_token_required"));
    assert_eq!(err_code(&start(json!({"live_token": "deadbeef"})).await.1), "live_token_invalid");
    assert!(e.rt.running_live_bots().is_empty() && e.mock.exchange_bodies.lock().is_empty());

    // 武装成功：拿到 token（预检重新跑了一遍）
    let (s, a) = arm(json!({"confirm": phrase, "secret": "my-live-secret"})).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["expires_in_s"], 60);
    let token = a["live_token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 48);

    // token 绑定配置：武装之后改了实盘配置（换了一把 key），token 作废
    assert_eq!(e.put(&format!("/api/bots/{bot}/live"), json!({"hl_account_id": hl, "lt_account_id": lt, "key_open": 5, "key_guard": 4})).await.0, StatusCode::OK);
    let (s, b) = start(json!({"live_token": token})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "live_token_stale"), "{b}");
    // 而且作废的 token 已经被消耗掉了，不能再用
    assert_eq!(err_code(&start(json!({"live_token": token})).await.1), "live_token_invalid");

    // 重新武装 → 启动成功：以暂停状态运行，试用期钳制生效
    let token = arm(json!({"confirm": phrase, "secret": "my-live-secret"})).await.1["live_token"].as_str().unwrap().to_string();
    let (s, b) = start(json!({"live_token": token.clone()})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!((b["mode"].clone(), b["state"].clone(), b["summary"]["paused"].clone()), (json!("live"), json!("running"), json!(true)));
    assert_eq!(b["live"]["probation"]["active"], true);
    assert!(b["live"]["config"]["live_since"].as_i64().is_some());
    // 已经在运行：再启动是 409，而且不会消耗 token、也不会再建一套网关
    assert_eq!(err_code(&start(json!({"live_token": token.clone()})).await.1), "bot_running");
    assert_eq!(e.rt.running_live_bots(), vec![bot]);
    // 意图序号从保留的起点开始，并且已经记入高水位
    let base = e.store.lock().reserve_intent_base(lt, 1).unwrap();
    assert!(base >= 2_000_000, "第一次启动保留了 1,000,000；这次再保留应当 ≥ 2,000,000：{base}");
    // 审计里有武装和启动
    let audit = e.get("/api/audit").await.1["audit"].to_string();
    assert!(audit.contains("bot.live.arm") && audit.contains("bot.start.live"), "{audit}");
    // 运行中不能改配置、不能删
    assert_eq!(err_code(&e.put(&format!("/api/bots/{bot}/live"), json!({"hl_account_id": hl, "lt_account_id": lt, "key_open": 4, "key_guard": 5})).await.1), "bot_running");
    assert_eq!(err_code(&e.delete(&format!("/api/bots/{bot}")).await.1), "bot_running");
    // 停下之后：token 是单次有效的，已经用掉了，不能拿它再启动
    assert_eq!(e.post(&format!("/api/bots/{bot}/stop"), json!({})).await.0, StatusCode::OK);
    let (s, b) = start(json!({"live_token": token})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::FORBIDDEN, "live_token_invalid"), "{b}");
    e.rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_vault_cannot_be_locked_under_a_running_live_bot_unless_it_is_stopped_first() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let token = e.post(&format!("/api/bots/{bot}/live/arm"), json!({"confirm": "LIVE L"})).await.1["live_token"].as_str().unwrap().to_string();
    assert_eq!(e.post(&format!("/api/bots/{bot}/start"), json!({"live_token": token})).await.0, StatusCode::OK);
    // 上锁不会让网关停下（私钥已经交给它），所以有实盘 Bot 在跑时必须明确拒绝
    let (s, b) = e.post("/api/vault/lock", json!({})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "live_bots_running"), "{b}");
    assert_eq!(b["error"]["details"]["bots"], json!([bot]));
    assert_eq!(e.get("/api/vault").await.1["unlocked"], true, "拒绝之后保险库仍然是解锁的，没有被悄悄上锁");
    // 显式要求停掉实盘 Bot 再上锁：先停（没有 lot，直接平）再锁
    let (s, b) = e.post("/api/vault/lock?stop_bots=true", json!({})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(e.get("/api/vault").await.1["unlocked"], false);
    assert!(e.rt.running_live_bots().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probation_is_cleared_only_explicitly_and_only_after_20_round_trips_or_72_hours() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let url = format!("/api/bots/{bot}/live/clear-probation");
    let (_, b) = e.get(&format!("/api/bots/{bot}")).await;
    assert_eq!((b["live"]["probation"]["active"].clone(), b["live"]["probation"]["can_clear"].clone(), b["live"]["probation"]["need_round_trips"].clone()), (json!(true), json!(false), json!(20)));
    assert_eq!(err_code(&e.post(&url, json!({"confirm": false})).await.1), "confirm_required");
    let (s, c) = e.post(&url, json!({"confirm": true})).await;
    assert_eq!((s, err_code(&c)), (StatusCode::CONFLICT, "probation_not_met"));
    // 19 个来回：还不行；20 个：可以
    e.store.lock().add_live_round_trips(bot, 19).unwrap();
    assert_eq!(err_code(&e.post(&url, json!({"confirm": true})).await.1), "probation_not_met");
    e.store.lock().add_live_round_trips(bot, 1).unwrap();
    let (_, b) = e.get(&format!("/api/bots/{bot}")).await;
    assert_eq!(b["live"]["probation"]["can_clear"], true);
    assert_eq!(e.post(&url, json!({"confirm": true})).await.0, StatusCode::OK);
    assert_eq!(err_code(&e.post(&url, json!({"confirm": true})).await.1), "probation_over");
    assert!(e.get("/api/audit").await.1["audit"].to_string().contains("bot.live.probation.clear"));
    // 解除之后预检里不再有“试用期钳制”的单笔额说明
    let (_, p) = e.post(&format!("/api/bots/{bot}/live/preflight"), json!({})).await;
    assert!(!p["checks"].to_string().contains("（试用期）"), "{p}");

    // 72 小时：用另一个 Bot 验证按时间满足
    let b2 = e.post("/api/bots", json!({"name": "L2", "strategy_id": sid, "mode": "live", "pairs": [{"pair_id": pair}]})).await.1["id"].as_i64().unwrap();
    e.store.lock().delete_bot_live(bot).unwrap();
    assert_eq!(e.put(&format!("/api/bots/{b2}/live"), json!({"hl_account_id": hl, "lt_account_id": lt, "key_open": 4, "key_guard": 5})).await.0, StatusCode::OK);
    e.store.lock().mark_live_since(b2, moi_core::now_wall_ms() - 73 * 3_600_000).unwrap();
    assert_eq!(e.post(&format!("/api/bots/{b2}/live/clear-probation"), json!({"confirm": true})).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn require_probation_false_turns_the_probation_clamps_off_and_there_is_nothing_to_clear() {
    // 对照：默认开着试用期时，预检会说明单笔额被钳了
    let on = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = on.setup().await;
    let bot = on.live_bot("L", (hl, lt), pair, sid).await;
    let (_, p) = on.post(&format!("/api/bots/{bot}/live/preflight"), json!({})).await;
    assert!(p["checks"].to_string().contains("（试用期）"), "{p}");

    let e = env(Some(LiveCfg { require_probation: false, ..open_cfg() }), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let (_, b) = e.get(&format!("/api/bots/{bot}")).await;
    assert_eq!((b["live"]["probation"]["required"].clone(), b["live"]["probation"]["active"].clone(), b["live"]["probation"]["can_clear"].clone()), (json!(false), json!(false), json!(false)));
    // 预检里没有“试用期钳制”的单笔额说明
    let (_, p) = e.post(&format!("/api/bots/{bot}/live/preflight"), json!({})).await;
    assert!(!p["checks"].to_string().contains("（试用期）"), "{p}");
    // 没有试用期可解除
    e.store.lock().add_live_round_trips(bot, 20).unwrap();
    let (s, c) = e.post(&format!("/api/bots/{bot}/live/clear-probation"), json!({"confirm": true})).await;
    assert_eq!((s, err_code(&c)), (StatusCode::CONFLICT, "probation_disabled"));
    // 界面读到的全局配置
    let (_, r) = e.get("/api/runtime").await;
    assert_eq!(r["live"]["require_probation"], false, "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_paper_start_is_recorded_for_the_preflight_track_record() {
    let e = env(Some(open_cfg()), true).await;
    let (_hl, _lt, pair, sid) = e.setup().await;
    let paper = e.post("/api/bots", json!({"name": "P", "strategy_id": sid, "pairs": [{"pair_id": pair, "session_kind": "24x7"}]})).await.1["id"].as_i64().unwrap();
    assert_eq!(e.post(&format!("/api/bots/{paper}/start"), json!({})).await.0, StatusCode::OK);
    let key = format!("paper_first_start:{paper}");
    let first = moi_runtime_wait(&e, &key).await;
    // 重启纸面 Bot 不会刷新“第一次”
    assert_eq!(e.post(&format!("/api/bots/{paper}/stop"), json!({})).await.0, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(e.post(&format!("/api/bots/{paper}/start"), json!({})).await.0, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(e.store.lock().get_setting(&key).unwrap().and_then(|v| v.parse::<i64>().ok()), Some(first));
    let (_, b) = e.get(&format!("/api/bots/{paper}")).await;
    assert!(b["live"].is_null(), "纸面 Bot 没有实盘信息");
    e.rt.shutdown();
}

async fn moi_runtime_wait(e: &Env, key: &str) -> i64 {
    for _ in 0..50 {
        if let Some(v) = e.store.lock().get_setting(key).unwrap().and_then(|v| v.parse::<i64>().ok()) {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("没有记录纸面首次启动时间");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parameter_and_limit_changes_that_reach_a_running_live_bot_need_explicit_confirmation() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let strat_v = |e: &Env| {
        let st = e.store.lock().get_strategy(sid).unwrap().unwrap();
        st.version
    };
    // 没有实盘 Bot 在跑：和以前一样，不需要确认
    let v = strat_v(&e);
    let (s, b) = e.post(&format!("/api/strategies/{sid}/params/apply"), json!({"patch": {"trade": {"p0_bp": 9.0}}, "expect_version": v})).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let token = e.post(&format!("/api/bots/{bot}/live/arm"), json!({"confirm": "LIVE L"})).await.1["live_token"].as_str().unwrap().to_string();
    assert_eq!(e.post(&format!("/api/bots/{bot}/start"), json!({"live_token": token})).await.0, StatusCode::OK);

    // 模板参数：会立刻推给运行中的实盘 Bot → 必须带 confirm_live
    let v = strat_v(&e);
    let (s, b) = e.post(&format!("/api/strategies/{sid}/params/apply"), json!({"patch": {"trade": {"p0_bp": 10.0}}, "expect_version": v})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "live_bots_affected"), "{b}");
    assert_eq!(b["error"]["details"]["bots"], json!(["L"]));
    assert_eq!(strat_v(&e), v, "没确认就不能改动任何东西");
    let (s, b) = e.post(&format!("/api/strategies/{sid}/params/apply"), json!({"patch": {"trade": {"p0_bp": 10.0}}, "expect_version": v, "confirm_live": true})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // 回滚同理
    let v = strat_v(&e);
    let (s, b) = e.post(&format!("/api/strategies/{sid}/params/rollback"), json!({"expect_version": v})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "live_bots_affected"), "{b}");
    assert_eq!(e.post(&format!("/api/strategies/{sid}/params/rollback"), json!({"expect_version": v, "confirm_live": true})).await.0, StatusCode::OK);
    // 预览不改任何东西，不需要确认
    assert_eq!(e.post(&format!("/api/strategies/{sid}/params/preview"), json!({"patch": {"trade": {"p0_bp": 11.0}}})).await.0, StatusCode::OK);

    // 全局风控限额：对所有实盘 Bot 立刻生效
    let rv = e.get("/api/risk").await.1["version"].as_i64().unwrap();
    let patch = json!({"trade": {"risk": {"max_pair_notional_usd": 4000.0}}});
    let (s, b) = e.post("/api/risk/apply", json!({"patch": patch, "expect_version": rv})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "live_bots_affected"), "{b}");
    assert_eq!(e.post("/api/risk/apply", json!({"patch": patch, "expect_version": rv, "confirm_live": true})).await.0, StatusCode::OK);
    // 停掉实盘 Bot 之后又不需要了
    assert_eq!(e.post(&format!("/api/bots/{bot}/stop"), json!({})).await.0, StatusCode::OK);
    let rv = e.get("/api/risk").await.1["version"].as_i64().unwrap();
    assert_eq!(e.post("/api/risk/apply", json!({"patch": {"trade": {"risk": {"max_pair_notional_usd": 3000.0}}}, "expect_version": rv})).await.0, StatusCode::OK);
    e.rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bot_with_open_lots_cannot_be_edited_deleted_or_switched_until_the_lots_are_forgotten() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    // 没有 lot：正常
    let (_, b) = e.get(&format!("/api/bots/{bot}")).await;
    assert_eq!(b["live"]["open_lots"], 0);
    // 库里有 2 个未平 lot（交易所上有对应的真实持仓）
    e.store.lock().put_bot_lots(bot, 1, "[{\"id\":1},{\"id\":2}]").unwrap();
    let (_, b) = e.get(&format!("/api/bots/{bot}")).await;
    assert_eq!(b["live"]["open_lots"], 2);
    // lot 里存的是匹配对的下标：改匹配对会张冠李戴，所以不允许
    let pair2 = e.make_pair_named("io:AAPL", 16);
    let (s, r) = e.patch(&format!("/api/bots/{bot}"), json!({"pairs": [{"pair_id": pair2, "session_kind": "24x7"}]})).await;
    assert_eq!((s, err_code(&r)), (StatusCode::CONFLICT, "bot_has_open_lots"), "{r}");
    assert_eq!(r["error"]["details"]["open_lots"], 2);
    // 切回纸面 / 删除：同样拒绝（删了 Bot，交易所上的仓位就彻底没人记得了）
    assert_eq!(err_code(&e.patch(&format!("/api/bots/{bot}"), json!({"mode": "paper"})).await.1), "bot_has_open_lots");
    assert_eq!(err_code(&e.delete(&format!("/api/bots/{bot}")).await.1), "bot_has_open_lots");
    // 不涉及匹配对的修改（备注）不受影响
    assert_eq!(e.patch(&format!("/api/bots/{bot}"), json!({"note": "还有仓位"})).await.0, StatusCode::OK);
    // 忘掉 lot 要显式确认，并且留下审计
    assert_eq!(err_code(&e.post(&format!("/api/bots/{bot}/live/forget-lots"), json!({"confirm": false})).await.1), "confirm_required");
    let (s, r) = e.post(&format!("/api/bots/{bot}/live/forget-lots"), json!({"confirm": true})).await;
    assert_eq!((s, r["forgotten"].clone()), (StatusCode::OK, json!(2)), "{r}");
    assert!(e.get("/api/audit").await.1["audit"].to_string().contains("bot.live.forget_lots"));
    // 之后就都可以了
    assert_eq!(e.patch(&format!("/api/bots/{bot}"), json!({"pairs": [{"pair_id": pair2, "session_kind": "24x7"}]})).await.0, StatusCode::OK);
    assert_eq!(e.patch(&format!("/api/bots/{bot}"), json!({"mode": "paper"})).await.0, StatusCode::OK);
    assert_eq!(e.delete(&format!("/api/bots/{bot}")).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn starting_an_already_running_live_bot_does_not_spend_the_token_or_build_another_gateway() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    let token = e.post(&format!("/api/bots/{bot}/live/arm"), json!({"confirm": "LIVE L"})).await.1["live_token"].as_str().unwrap().to_string();
    assert_eq!(e.post(&format!("/api/bots/{bot}/start"), json!({"live_token": token})).await.0, StatusCode::OK);
    let base_before = e.store.lock().reserve_intent_base(lt, 1).unwrap();
    // 武装在运行中会被预检挡住；就算手里有一个旧 token，对运行中的 Bot 启动也是 409，且不会再预留意图序号
    let (s, b) = e.post(&format!("/api/bots/{bot}/live/arm"), json!({"confirm": "LIVE L"})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "preflight_failed"));
    let (s, b) = e.post(&format!("/api/bots/{bot}/start"), json!({"live_token": "anything"})).await;
    assert_eq!((s, err_code(&b)), (StatusCode::CONFLICT, "bot_running"), "{b}");
    assert_eq!(e.store.lock().reserve_intent_base(lt, 2).unwrap(), base_before + 1_000_000, "没有为这次被拒的启动多预留序号");
    e.rt.shutdown();
}

/// 启动前的冲突在碰交易所之前就被挡住：不设置杠杆、不消耗意图序号。以前这两件事发生在最后的冲突检查**之前**
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_that_cannot_succeed_is_refused_before_leverage_is_set_or_an_intent_base_is_spent() {
    let e = env(Some(open_cfg()), true).await;
    let (hl, lt, pair, sid) = e.setup().await;
    // 第二套账户 + 第二个 Bot：用同一个匹配对，要求启动时设置杠杆
    let (s, hl2) = e.post("/api/accounts", json!({"exchange": "hyperliquid", "label": "hl2", "network": "custom", "rest_url": e.mock_url, "params": {"address": ACCOUNT, "dex": "io"}, "secrets": {"agent_key": AGENT_KEY}})).await;
    assert_eq!(s, StatusCode::CREATED, "{hl2}");
    let (s, lt2) = e
        .post("/api/accounts", json!({"exchange": "lighter", "label": "lt2", "network": "custom", "rest_url": e.mock_url, "params": {"account_index": 43, "l1_address": ACCOUNT, "chain_id": 466324}, "secrets": {"api_keys": {"4": LT_KEY, "5": LT_KEY}}}))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{lt2}");
    let (hl2, lt2) = (hl2["id"].as_i64().unwrap(), lt2["id"].as_i64().unwrap());
    let a = e.live_bot("A", (hl, lt), pair, sid).await;
    let b = e.live_bot("B", (hl2, lt2), pair, sid).await;
    assert_eq!(e.put(&format!("/api/bots/{b}/live"), json!({"hl_account_id": hl2, "lt_account_id": lt2, "key_open": 4, "key_guard": 5, "leverage": 3, "set_leverage": true})).await.0, StatusCode::OK);
    // 两个都先武装（这时谁也没在跑，预检都过）
    let arm = |id: i64, name: &str| {
        let body = json!({"confirm": format!("LIVE {name}")});
        let e = &e;
        async move { e.post(&format!("/api/bots/{id}/live/arm"), body).await.1["live_token"].as_str().unwrap().to_string() }
    };
    let (ta, tb) = (arm(a, "A").await, arm(b, "B").await);
    assert_eq!(e.post(&format!("/api/bots/{a}/start"), json!({"live_token": ta})).await.0, StatusCode::OK);
    // A 占着匹配对。现在启动 B：必须在碰交易所之前就被拒绝
    e.mock.exchange_bodies.lock().clear();
    let base_before = e.store.lock().reserve_intent_base(lt2, 1).unwrap();
    let (s, r) = e.post(&format!("/api/bots/{b}/start"), json!({"live_token": tb})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(r.to_string().contains("占"), "应当说明匹配对被别的 Bot 占着：{r}");
    assert!(e.mock.exchange_bodies.lock().is_empty(), "被拒的启动不能向交易所发任何请求（包括设置杠杆）：{:?}", e.mock.exchange_bodies.lock());
    assert_eq!(e.store.lock().reserve_intent_base(lt2, 2).unwrap(), base_before + 1_000_000, "被拒的启动不能消耗意图序号");
    assert!(!e.rt.bot_running(b));
    e.rt.shutdown();
}

/// 库里记着 1 个未平的实盘 lot（HL 空 1 / Lighter 多 1，方向 Plus）
fn one_open_lot_json() -> String {
    let mut p = moi_portfolio::Portfolio::new();
    p.open_lot(moi_portfolio::OpenFill { lane: moi_core::trade::LaneId(0), pair: 0, dir: moi_core::trade::Dir::Plus, layer: 0, qty: moi_core::Qty::from_f64(1.0), px_a: 100.1, px_b: 100.0, fees_usd: 0.0, ts: 1, expected_margin_bp: 10.0, mu_bp: 0.0 });
    serde_json::to_string(&p.lots_snapshot()).unwrap()
}

/// 停止中的实盘 Bot（先平仓，最多 20 秒）：接口如实标出“停止中”，上锁被拒绝（不能在它还握着仓位时上锁），停完之后才能锁
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_bot_that_is_stopping_is_reported_as_such_and_blocks_locking_the_vault() {
    let e = Arc::new(env(Some(open_cfg()), true).await);
    let (hl, lt, pair, sid) = e.setup().await;
    let bot = e.live_bot("L", (hl, lt), pair, sid).await;
    // 交易所上有对应的持仓，库里有对应的 lot：启动对账通过，之后 mock 不会成交平仓单，所以停止要等满平仓窗口
    *e.mock.hl_positions.lock() = json!([{"type": "oneWay", "position": {"coin": "io:NVDA", "szi": "-1.0"}}]);
    *e.mock.lt_positions.lock() = json!([{"market_id": 15, "sign": 1, "position": "1.0"}]);
    e.store.lock().put_bot_lots(bot, moi_core::now_wall_ms(), &one_open_lot_json()).unwrap();
    let (s, a) = e.post(&format!("/api/bots/{bot}/live/arm"), json!({"confirm": "LIVE L"})).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    let token = a["live_token"].as_str().unwrap().to_string();
    let (s, b) = e.post(&format!("/api/bots/{bot}/start"), json!({"live_token": token})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["stopping"], false);

    let stopper = {
        let e = e.clone();
        tokio::spawn(async move { e.post(&format!("/api/bots/{bot}/stop"), json!({})).await })
    };
    // 停止在进行：详情和列表都标出来
    let mut seen = false;
    for _ in 0..100 {
        if e.get(&format!("/api/bots/{bot}")).await.1["stopping"] == true {
            seen = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(seen, "停止期间详情里的 stopping 应当是 true");
    let list = e.get("/api/bots").await.1;
    assert!(list.as_array().unwrap().iter().any(|x| x["id"] == bot && x["stopping"] == true), "{list}");
    // 这时上锁（要求先停实盘 Bot）：别人已经在停它了，等它停完再来；保险库仍然解锁
    let (s, r) = e.post("/api/vault/lock?stop_bots=true", json!({})).await;
    assert_eq!((s, err_code(&r)), (StatusCode::CONFLICT, "live_stop_in_progress"), "{r}");
    assert_eq!(e.get("/api/vault").await.1["unlocked"], true, "没有上锁");
    // mock 不成交：超时后如实报告未平，并让 Bot 继续守护和尝试平仓
    let (s, out) = stopper.await.unwrap();
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["outcome"]["flat"], false, "{out}");
    assert_eq!(out["outcome"]["open_lots"], 1, "{out}");
    assert_eq!(e.rt.running_live_bots(), vec![bot]);
    assert_eq!(e.get(&format!("/api/bots/{bot}")).await.1["stopping"], false);
    let (s, r) = e.post("/api/vault/lock", json!({})).await;
    assert_eq!((s, err_code(&r)), (StatusCode::CONFLICT, "live_bots_running"), "{r}");
    assert_eq!(e.get("/api/vault").await.1["unlocked"], true);
    e.rt.shutdown();
}
