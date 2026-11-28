//! 阶段 7 验证：注册第 3 家模拟 Perp DEX 插件（`paradex`）到 `VenueRegistry`，
//! 不改任何核心/API 代码即可走通：
//! `GET /api/venues` → 账户创建（KeyPair 槽位）→ 数据源同步 → 跨所配对（`leg_a_market_id`/`leg_b_market_id`）
//! → 创建 Bot（`first_leg = "leg_a"` + `latencies_ms`）→ 按交易所作用域 kill/解除 kill。

use axum::http::StatusCode;
use moi_accounts::vault::fingerprint;
use moi_api::{ApiState, NoSigner, VenueRegistry};
use moi_core::{FeedCmd, VenueId};
use moi_runtime::Runtime;
use moi_store::{NewMarket, NewSource, Store};
use moi_strategy::Calendar;
use moi_venue_api::{
    AccountAdapter, AccountContext, AccountOverview, AccountSchema, BookMode, BoxFuture, CatalogAdapter, CheckItem, CheckStatus, ExecutionAdapter,
    FeeTierDescriptor, FeedAdapter, FeedCtl, NetworkPreset, ParamField, ParamFieldKind, SecretField, SecretSchema, SourceSchema, ValidatedAccount,
    ValidatedPatch, ValidatedSecret, ValidationError, VenueCapabilities, VenueDescriptor, VenueKind, VenueMarket, VenuePlugin,
};
use serde_json::{json, Value};
use std::any::Any;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

struct MockParadexPlugin;

impl CatalogAdapter for MockParadexPlugin {
    fn fetch_markets<'a>(&'a self, _http: &'a reqwest::Client, _rest_url: &'a str, _scope: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<VenueMarket>>> {
        Box::pin(async {
            Ok(vec![VenueMarket {
                ext_id: "BTC-USD-PERP".into(),
                symbol: "BTC-USD-PERP".into(),
                status: "active".into(),
                size_decimals: 4,
                price_decimals: Some(2),
                min_base: Some(0.001),
                min_quote: Some(10.0),
                max_leverage: Some(20.0),
                mark_px: Some(90_000.0),
                index_px: Some(90_000.0),
                funding_bp_h: Some(0.1),
                open_interest: Some(100.0),
                day_ntl_vlm: Some(1_000_000.0),
                extra_json: "{}".into(),
            }])
        })
    }

    fn fetch_mid<'a>(&'a self, _http: &'a reqwest::Client, _rest_url: &'a str, _ext_id: &'a str, _symbol: &'a str) -> BoxFuture<'a, anyhow::Result<f64>> {
        Box::pin(async { Ok(90_000.0) })
    }

    fn source_label(&self, network: &str, _rest_url: &str, _scope: &str) -> String {
        format!("Paradex · {network}")
    }
}

impl AccountAdapter for MockParadexPlugin {
    fn validate_create(&self, _network: &str, params: &Value, secrets: &BTreeMap<String, String>) -> Result<ValidatedAccount, ValidationError> {
        let mut out = Vec::new();
        for (slot, raw) in secrets {
            if !self.valid_secret_slot(slot) {
                return Err(ValidationError::new("invalid_secrets", format!("不支持的槽位 {slot}")));
            }
            let key = Zeroizing::new(raw.trim().to_string());
            let hint = fingerprint(&key);
            out.push(ValidatedSecret { slot: slot.clone(), hint, plaintext: key });
        }
        Ok(ValidatedAccount { params_json: params.to_string(), secrets: out })
    }

    fn validate_patch(
        &self,
        _network: &str,
        existing_params_json: &str,
        params: Option<&Value>,
        secrets: &BTreeMap<String, String>,
        _remove_keys: &[String],
    ) -> Result<ValidatedPatch, ValidationError> {
        let mut out = Vec::new();
        for (slot, raw) in secrets {
            let key = Zeroizing::new(raw.trim().to_string());
            let hint = fingerprint(&key);
            out.push(ValidatedSecret { slot: slot.clone(), hint, plaintext: key });
        }
        let next = params.map(|v| v.to_string()).filter(|s| s != existing_params_json);
        Ok(ValidatedPatch { params_json: next, secrets: out })
    }

    fn valid_secret_slot(&self, slot: &str) -> bool {
        matches!(slot, "api_key" | "api_secret")
    }

    fn derive_scope(&self, _params_json: &str) -> Result<String, String> {
        Ok(String::new())
    }

    fn verify_account<'a>(&'a self, _http: &'a reqwest::Client, _ctx: &'a AccountContext, _secrets: &'a [(String, Zeroizing<String>)]) -> BoxFuture<'a, Vec<CheckItem>> {
        Box::pin(async { vec![CheckItem::new("连接", CheckStatus::Ok, "mock ok")] })
    }

    fn fetch_overview<'a>(&'a self, _http: &'a reqwest::Client, ctx: &'a AccountContext) -> BoxFuture<'a, AccountOverview> {
        Box::pin(async move {
            AccountOverview {
                exchange: ctx.exchange.clone(),
                fetched_at: moi_core::now_wall_ms(),
                account_mode: None,
                equity_usd: Some(10_000.0),
                margin_used_usd: Some(0.0),
                available_usd: Some(10_000.0),
                positions: vec![],
                rate_limit: None,
                errors: vec![],
            }
        })
    }
}

impl FeedAdapter for MockParadexPlugin {
    fn ws_url_from_rest(&self, rest_url: &str) -> String {
        rest_url.replace("https://", "wss://")
    }

    fn spawn_feed(&self, _ws_url: String, _markets: Vec<(String, u16)>, _ctl: FeedCtl, _cmd_rx: mpsc::UnboundedReceiver<FeedCmd>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async {})
    }
}

impl ExecutionAdapter for MockParadexPlugin {}

impl VenuePlugin for MockParadexPlugin {
    fn id(&self) -> VenueId {
        VenueId::new("paradex")
    }

    fn descriptor(&self) -> VenueDescriptor {
        VenueDescriptor {
            id: "paradex".into(),
            name: "Paradex".into(),
            short_name: "PDX".into(),
            kind: VenueKind::PerpDex,
            default_network: "mainnet".into(),
            networks: vec![
                NetworkPreset { id: "mainnet".into(), label: "主网".into(), rest: Some("https://api.prod.paradex.trade".into()), chain_id: None },
                NetworkPreset { id: "custom".into(), label: "自定义".into(), rest: None, chain_id: None },
            ],
            capabilities: VenueCapabilities {
                book_mode: BookMode::IncrementalSeq,
                order_types: vec!["ioc".into(), "gtc".into()],
                supports_cancel: true,
                supports_reduce_only: true,
                supports_batch: false,
                margin_modes: vec!["cross".into()],
                supports_set_leverage: true,
                requires_monotonic_intent_seq: false,
                default_latency_ms: 250,
                default_stale_ms: 2000,
                min_notional_usd: 10.0,
                fee_tiers: vec![FeeTierDescriptor { id: "default".into(), label: "Default".into(), default_taker_bp: 3.0, default_maker_bp: 0.0 }],
                available_label: "可用余额".into(),
                security_note: "仅保存交易 API 密钥".into(),
            },
            account_schema: AccountSchema {
                params: vec![ParamField {
                    key: "account_address".into(),
                    label: "账户地址".into(),
                    kind: ParamFieldKind::String,
                    required: true,
                    placeholder: "0x...".into(),
                    help: "Starknet 账户地址".into(),
                }],
                readonly_params: vec![],
                secrets: SecretSchema::KeyPair {
                    slots: vec![
                        SecretField { slot: "api_key".into(), label: "API Key".into(), required: true, placeholder: "...".into() },
                        SecretField { slot: "api_secret".into(), label: "API Secret".into(), required: true, placeholder: "...".into() },
                    ],
                    help: "Paradex API Key / Secret".into(),
                },
            },
            source_schema: SourceSchema { has_scope: false, scope_key: None, scope_label: None, scope_placeholder: None, scopes_endpoint: None },
            signer: self.signer_status(),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[tokio::test]
async fn third_perp_dex_plugin_works_end_to_end_without_core_edits() {
    let mut store = Store::open_memory().unwrap();
    // 预置一个 Hyperliquid BTC 市场用于跨所配对
    let (hl_src, _) = store
        .upsert_source(
            &NewSource {
                exchange: "hyperliquid".into(),
                network: "custom".into(),
                rest_url: "http://127.0.0.1:1".into(),
                dex: String::new(),
                label: "HL Mock".into(),
                origin: "manual".into(),
            },
            1,
        )
        .unwrap();
    store
        .replace_markets(
            hl_src,
            &[NewMarket {
                ext_id: "BTC".into(),
                symbol: "BTC".into(),
                base: "BTC".into(),
                status: "active".into(),
                size_decimals: 5,
                price_decimals: None,
                min_base: None,
                min_quote: Some(10.0),
                max_leverage: Some(40.0),
                mark_px: Some(90_005.0),
                index_px: Some(90_000.0),
                funding_bp_h: Some(0.1),
                open_interest: Some(500.0),
                day_ntl_vlm: Some(5_000_000.0),
                extra_json: r#"{"asset_id":0}"#.into(),
            }],
            2,
        )
        .unwrap();
    let hl_btc_id = store.markets_of_sources(&[hl_src]).unwrap()[0].id;
    let strat_id = store.create_strategy("default", "", &serde_json::to_string(&moi_trader::hotparams::ParamSet::template()).unwrap(), "test", "", 1).unwrap().id;

    let mut reg = VenueRegistry::new();
    reg.register(Arc::new(moi_venue_hl::plugin::HyperliquidPlugin::new()));
    reg.register(Arc::new(moi_venue_lighter::plugin::LighterPlugin::without_signer()));
    reg.register(Arc::new(MockParadexPlugin));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let state = ApiState::new(store, Arc::new(NoSigner), &[addr.port()], &[]).unwrap().with_registry(Arc::new(reg));
    let rt = Runtime::new(state.shared_store(), Calendar::nyse_default());
    rt.init_risk().await.unwrap();
    let state = state.with_runtime(rt);
    let session = state.test_session();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let srv = tokio::spawn(moi_api::serve_on(listener, state, async move {
        let mut rx = rx;
        let _ = rx.wait_for(|v| *v).await;
    }));

    let base = format!("http://{addr}");
    let http = reqwest::Client::new();
    let cookie = format!("moi_session={session}");
    let get = |path: &str| {
        let (http, url, cookie) = (http.clone(), format!("{base}{path}"), cookie.clone());
        async move {
            let r = http.get(&url).header("Cookie", &cookie).send().await.unwrap();
            let s = r.status();
            let v: Value = r.json().await.unwrap();
            (s, v)
        }
    };
    let post = |path: &str, body: Value| {
        let (http, url, cookie, origin) = (http.clone(), format!("{base}{path}"), cookie.clone(), base.clone());
        async move {
            let r = http.post(&url).header("Cookie", &cookie).header("Origin", &origin).json(&body).send().await.unwrap();
            let s = r.status();
            let v: Value = r.json().await.unwrap();
            (s, v)
        }
    };

    // 1. GET /api/venues 包含第 3 家交易所 paradex
    let (s, v) = get("/api/venues").await;
    assert_eq!(s, StatusCode::OK);
    let venues = v.as_array().unwrap();
    assert_eq!(venues.len(), 3);
    assert_eq!(venues[2]["id"], "paradex");
    assert_eq!(venues[2]["account_schema"]["secrets"]["kind"], "key_pair");

    // 2. 解锁保险库并创建 paradex 账户（通用 secrets.slots）→ 自动派生数据源
    assert_eq!(post("/api/vault/init", json!({"passphrase": "long-enough-test-passphrase"})).await.0, StatusCode::OK);
    let (s, v) = post(
        "/api/accounts",
        json!({
            "exchange": "paradex",
            "label": "pdx-main",
            "network": "mainnet",
            "params": { "account_address": "0x1234" },
            "secrets": { "slots": { "api_key": "k1", "api_secret": "s1" } }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["resolved_rest"], "https://api.prod.paradex.trade");
    assert_eq!(v["keys"].as_array().unwrap().len(), 2);

    // 3. 同步 paradex 数据源
    let (_, srcs) = get("/api/market-sources").await;
    let pdx_src = srcs["sources"].as_array().unwrap().iter().find(|x| x["exchange"] == "paradex").unwrap()["id"].as_i64().unwrap();
    let (s, v) = post(&format!("/api/market-sources/{pdx_src}/sync"), json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, mkts) = get("/api/markets?exchange=paradex").await;
    let pdx_btc_id = mkts["markets"][0]["id"].as_i64().unwrap();

    // 4. 创建 Paradex ↔ Hyperliquid 匹配对（使用通用 leg_a_market_id / leg_b_market_id）
    let (s, v) = post("/api/market-pairs", json!({ "leg_a_market_id": pdx_btc_id, "leg_b_market_id": hl_btc_id, "symbol": "BTC" })).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["leg_a"]["exchange"], "paradex");
    assert_eq!(v["leg_b"]["exchange"], "hyperliquid");
    let pair_id = v["id"].as_i64().unwrap();

    // 5. 创建 Bot（first_leg = "leg_a" + latencies_ms）
    let (s, v) = post(
        "/api/bots",
        json!({
            "name": "pdx-hl-bot",
            "strategy_id": strat_id,
            "first_leg": "leg_a",
            "pairs": [{ "pair_id": pair_id, "session_kind": "24x7", "enabled": true }],
            "paper": { "init_equity_usd": 5000, "hl_latency_ms": 600, "lighter_latency_ms": 400, "latencies_ms": { "paradex": 250, "hyperliquid": 600 }, "jitter_ms": 50, "depth_haircut": 0.5, "seed": 1 }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["first_leg"], "leg_a");
    assert_eq!(v["pairs"][0]["leg_a_venue"], "paradex");
    assert_eq!(v["pairs"][0]["leg_b_venue"], "hyperliquid");
    assert_eq!(v["paper"]["latencies_ms"]["paradex"], 250);

    // 6. 按交易所作用域 kill / clear-kill
    let (s, v) = post("/api/risk/kill", json!({ "level": 2, "scope": "venue", "target_id": "paradex" })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["kill_level"], 0, "单所 kill 不影响全局 kill");
    assert_eq!(v["kills"]["global"], 0);
    assert_eq!(v["kills"]["by_venue"]["paradex"], 2);

    let (s, v) = post("/api/risk/clear-kill", json!({ "scope": "venue", "target_id": "paradex" })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["kills"]["by_venue"].get("paradex").is_none());

    srv.abort();
}
