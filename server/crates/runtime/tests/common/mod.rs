//! 测试共用：本地 mock 交易所（HL 的 `/ws` 和 Lighter 的 `/stream`）和造数据的辅助函数。
#![allow(dead_code)]

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use moi_store::{NewBot, NewMarket, NewPair, NewSource, Store};
use moi_trader::hotparams::ParamSet;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
pub struct Mock {
    pub hl_conns: AtomicUsize,
    /// 每条 HL 连接订阅过的币
    pub hl_coins: Mutex<Vec<BTreeSet<String>>>,
    pub lt_conns: AtomicUsize,
    /// Lighter：取消订阅后又重新订阅同一个订单簿的次数（= 收到了 resync）
    pub lt_resubs: AtomicUsize,
    /// 武装后，Lighter 会故意发一次 nonce 对不上的增量
    pub lt_gap_armed: AtomicBool,
    /// Hyperliquid 全部价格相对基准的偏移（bp）。测试里把它调高就是制造“卖 HL 买 Lighter”的价差机会
    pub hl_offset_bp: Mutex<f64>,
    // ---- 有状态的账户（实盘测试用）：成交会改持仓，Lighter 的成交经私有订单流推回
    /// Hyperliquid / Lighter 上 NVDA 的持仓（带符号）
    pub hl_pos: Mutex<f64>,
    pub lt_pos: Mutex<f64>,
    /// 收到的 Hyperliquid `/exchange` 请求体
    pub hl_actions: Mutex<Vec<Value>>,
    pub hl_fills: Mutex<Vec<Value>>,
    /// 收到的 Lighter sendTx 解码后的订单
    pub lt_orders: Mutex<Vec<Value>>,
    /// 待推送的 Lighter 私有订单更新
    pub lt_updates: Mutex<std::collections::VecDeque<Value>>,
    /// Lighter 的 `sendTx` 拒单（返回错误码）
    pub lt_reject: AtomicBool,
}

fn now_ms() -> i64 {
    moi_core::now_wall_ms()
}

async fn hl_ws(ws: WebSocketUpgrade, State(m): State<Arc<Mock>>) -> impl IntoResponse {
    ws.on_upgrade(move |s| hl_session(s, m))
}

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

async fn hl_session(mut sock: WebSocket, m: Arc<Mock>) {
    m.hl_conns.fetch_add(1, Ordering::SeqCst);
    let idx = {
        let mut v = m.hl_coins.lock();
        v.push(BTreeSet::new());
        v.len() - 1
    };
    let mut coins: BTreeSet<String> = BTreeSet::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            msg = sock.recv() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                    if v["method"] == "subscribe" && v["subscription"]["type"] == "l2Book" {
                        coins.insert(v["subscription"]["coin"].as_str().unwrap().to_string());
                        m.hl_coins.lock()[idx] = coins.clone();
                        // 真实的 Hyperliquid 会回订阅回执；回放靠它识别“一个新会话开始了”
                        let ack = json!({"channel": "subscriptionResponse", "data": {"method": "subscribe", "subscription": v["subscription"]}});
                        if sock.send(text(ack)).await.is_err() { return; }
                    }
                }
                Some(Ok(_)) => {}
                _ => break,
            },
            _ = tick.tick() => {
                let k = 1.0 + *m.hl_offset_bp.lock() / 1e4;
                for c in &coins {
                    let lv = |p: f64| json!({"px": format!("{:.4}", p * k), "sz": "50", "n": 1});
                    let frame = json!({"channel": "l2Book", "data": {"coin": c, "time": now_ms(), "levels": [
                        [lv(100.00), lv(99.98), lv(99.96)], [lv(100.02), lv(100.04), lv(100.06)]]}});
                    let ctx = json!({"channel": "activeAssetCtx", "data": {"coin": c, "ctx": {"funding": "0.00001", "oraclePx": "100.01", "markPx": "100.01", "premium": "0", "openInterest": "10"}}});
                    if sock.send(text(frame)).await.is_err() || sock.send(text(ctx)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

async fn lt_ws(ws: WebSocketUpgrade, State(m): State<Arc<Mock>>) -> impl IntoResponse {
    ws.on_upgrade(move |s| lt_session(s, m))
}

fn lt_book(market: u32, kind: &str, nonce: u64, begin: u64, full: bool) -> Value {
    let lv = |p: &str| json!({"price": p, "size": "50"});
    let (bids, asks) = if full { (vec![lv("100.00"), lv("99.98"), lv("99.96")], vec![lv("100.02"), lv("100.04"), lv("100.06")]) } else { (vec![lv("100.00")], vec![]) };
    json!({"type": kind, "channel": format!("order_book:{market}"), "timestamp": now_ms(), "order_book": {"bids": bids, "asks": asks, "nonce": nonce, "begin_nonce": begin}})
}

async fn lt_session(mut sock: WebSocket, m: Arc<Mock>) {
    m.lt_conns.fetch_add(1, Ordering::SeqCst);
    let _ = sock.send(text(json!({"type": "connected"}))).await;
    let mut books: HashMap<u32, u64> = HashMap::new(); // market → 当前 nonce
    let mut unsubscribed: HashSet<u32> = HashSet::new();
    let mut private = false;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            msg = sock.recv() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap_or(Value::Null);
                    let (ty, ch) = (v["type"].as_str().unwrap_or(""), v["channel"].as_str().unwrap_or(""));
                    let Some((kind, id)) = ch.split_once('/') else { continue };
                    if kind == "account_all_orders" && ty == "subscribe" {
                        private = true;
                        continue;
                    }
                    if kind == "account_all_positions" && ty == "subscribe" {
                        let pos = *m.lt_pos.lock();
                        let snap = json!({"type": "subscribed/account_all_positions", "channel": format!("account_all_positions:{id}"), "positions": lt_positions(pos)});
                        if sock.send(text(snap)).await.is_err() { return; }
                        continue;
                    }
                    let Ok(market) = id.parse::<u32>() else { continue };
                    match (ty, kind) {
                        ("subscribe", "order_book") => {
                            if unsubscribed.remove(&market) {
                                m.lt_resubs.fetch_add(1, Ordering::SeqCst);
                            }
                            books.insert(market, 500);
                            if sock.send(text(lt_book(market, "subscribed/order_book", 500, 499, true))).await.is_err() { return; }
                        }
                        ("unsubscribe", "order_book") => {
                            books.remove(&market);
                            unsubscribed.insert(market);
                        }
                        ("subscribe", "market_stats") => {
                            let s = json!({"type": "subscribed/market_stats", "channel": format!("market_stats:{market}"), "timestamp": now_ms(),
                                "market_stats": {"index_price": "100.01", "mark_price": "100.01", "current_funding_rate": "0.001", "open_interest": "5"}});
                            if sock.send(text(s)).await.is_err() { return; }
                        }
                        _ => {}
                    }
                }
                Some(Ok(_)) => {}
                _ => break,
            },
            _ = tick.tick() => {
                if private {
                    let pending: Vec<Value> = m.lt_updates.lock().drain(..).collect();
                    for u in pending {
                        if sock.send(text(u)).await.is_err() { return; }
                    }
                }
                let gap = m.lt_gap_armed.swap(false, Ordering::SeqCst);
                for (market, nonce) in books.iter_mut() {
                    let prev = *nonce;
                    *nonce += 1;
                    // 故意断档：begin_nonce 不等于上一条的 nonce
                    let begin = if gap { prev + 50 } else { prev };
                    if sock.send(text(lt_book(*market, "update/order_book", *nonce, begin, false))).await.is_err() { return; }
                }
            }
        }
    }
}

pub async fn start_mock() -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let app = Router::new()
        .route("/ws", get(hl_ws))
        .route("/stream", get(lt_ws))
        .route("/exchange", post(rest_exchange))
        .route("/info", post(rest_info))
        .route("/api/v1/sendTx", post(rest_send_tx))
        .route("/api/v1/nextNonce", get(|| async { axum::Json(json!({"code":200,"nonce":100})) }))
        .route("/api/v1/account", get(rest_account))
        .with_state(mock.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, mock)
}

/// 在库里造一个已确认的匹配对（两边的数据源都指向 mock），返回匹配对 id
pub fn make_pair(s: &mut Store, base: &str, hl_coin: &str, lt_market: u32) -> i64 {
    let src = |ex: &str, label: String| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: base.into(), dex: if ex == "hyperliquid" { "io".into() } else { String::new() }, label, origin: "manual".into() };
    let hl = s.upsert_source(&src("hyperliquid", "mock-hl".into()), 1).unwrap().0;
    let lt = s.upsert_source(&src("lighter", "mock-lt".into()), 1).unwrap().0;
    let mk = |ext: &str, sz: u32| NewMarket {
        ext_id: ext.into(), symbol: ext.into(), base: "NVDA".into(), status: "active".into(), size_decimals: sz, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
        mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: json!({"asset_id": 200014, "growth_mode": true, "only_isolated": false}).to_string(),
    };
    // 同一个数据源下可以有多个市场：先取现有的，再追加
    let mut hl_markets: Vec<NewMarket> = s.markets_of_sources(&[hl]).unwrap().iter().map(|m| mk(&m.ext_id, 3)).collect();
    let mut lt_markets: Vec<NewMarket> = s.markets_of_sources(&[lt]).unwrap().iter().map(|m| mk(&m.ext_id, 4)).collect();
    hl_markets.push(mk(hl_coin, 3));
    lt_markets.push(mk(&lt_market.to_string(), 4));
    s.replace_markets(hl, &hl_markets, 2).unwrap();
    s.replace_markets(lt, &lt_markets, 2).unwrap();
    let hm = s.markets_of_sources(&[hl]).unwrap().into_iter().find(|m| m.ext_id == hl_coin).unwrap().id;
    let lm = s.markets_of_sources(&[lt]).unwrap().into_iter().find(|m| m.ext_id == lt_market.to_string()).unwrap().id;
    s.create_pair(&NewPair { symbol: hl_coin.rsplit(':').next().unwrap().into(), hl_market_id: hm, lt_market_id: lm, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
}

pub fn new_strategy(s: &mut Store, name: &str, pairs: &[i64]) -> i64 {
    let params = serde_json::to_string(&ParamSet::template()).unwrap();
    let st = s.create_strategy(name, "", &params, "test", "创建", 1).unwrap();
    s.set_strategy_watch(st.id, &pairs.iter().map(|p| (*p, "24x7".to_string())).collect::<Vec<_>>()).unwrap();
    st.id
}

pub async fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(std::time::Instant::now() < end, "等待超时：{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 预热只要几秒的策略模板（真实的预热要 30 分钟，测试等不起）
pub fn fast_strategy(s: &mut Store, name: &str) -> i64 {
    let mut p = ParamSet::template();
    p.strategy.warmup_samples = 5;
    p.strategy.warmup_rth_secs = 3.0;
    s.create_strategy(name, "", &serde_json::to_string(&p).unwrap(), "test", "创建", 1).unwrap().id
}

/// 纸面 Bot（延迟调小，测试里成交快一点）。匹配对一律按 24x7 运行，免得测试依赖今天是不是美股交易日
pub fn make_bot(s: &mut Store, name: &str, strategy: i64, pairs: &[i64]) -> i64 {
    let paper = json!({"hl_latency_ms": 50, "lighter_latency_ms": 50, "jitter_ms": 0});
    let nb = NewBot { name: name.into(), note: String::new(), strategy_id: strategy, mode: "paper".into(), algo: "e1".into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: paper.to_string(), hedge_cfg_json: String::new() };
    s.create_bot(&nb, &pairs.iter().map(|p| (*p, "24x7".to_string(), true)).collect::<Vec<_>>(), 1).unwrap().id
}

/// 实盘 Bot（E1，模式 live）。匹配对一律按 24x7 运行
pub fn make_live_bot(s: &mut Store, name: &str, strategy: i64, pairs: &[i64], algo: &str) -> i64 {
    let nb = NewBot { name: name.into(), note: String::new(), strategy_id: strategy, mode: "live".into(), algo: algo.into(), first_leg: "hyperliquid".into(), sizing_json: String::new(), paper_cfg_json: "{}".into(), hedge_cfg_json: String::new() };
    s.create_bot(&nb, &pairs.iter().map(|p| (*p, "24x7".to_string(), true)).collect::<Vec<_>>(), 1).unwrap().id
}


// ---------------------------------------------------------------- 有状态的 REST（实盘测试）

fn f(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

/// Hyperliquid `/exchange`：下单按限价全部成交并改持仓；撤单成功；改杠杆成功
async fn rest_exchange(State(m): State<Arc<Mock>>, axum::Json(b): axum::Json<Value>) -> axum::Json<Value> {
    m.hl_actions.lock().push(b.clone());
    let ty = b["action"]["type"].as_str().unwrap_or("");
    if ty == "cancelByCloid" {
        return axum::Json(json!({"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}));
    }
    if ty == "updateLeverage" {
        return axum::Json(json!({"status":"ok","response":{"type":"default"}}));
    }
    let o = &b["action"]["orders"][0];
    // 按盘口成交（买吃卖一、卖吃买一；盘口和行情推送里的一致），而不是按限价：IOC 的限价是带保护余量的，
    // 按限价成交会让每笔都平白亏掉保护余量，价差再大也赚不到钱
    let (sz, buy) = (f(&o["s"]), o["b"].as_bool().unwrap_or(true));
    let k = 1.0 + *m.hl_offset_bp.lock() / 1e4;
    let px = if buy { 100.02 * k } else { 100.00 * k };
    *m.hl_pos.lock() += if buy { sz } else { -sz };
    let mut fills = m.hl_fills.lock();
    let tid = fills.len() + 1;
    fills.push(json!({"coin":"io:NVDA","px":format!("{px}"),"sz":o["s"],"fee":"0.01",
        "tid":tid,"oid":tid,"time":now_ms(),"cloid":o["c"]}));
    axum::Json(json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":o["s"],"avgPx":format!("{px}"),"oid":77}}]}}}))
}

async fn rest_info(State(m): State<Arc<Mock>>, axum::Json(b): axum::Json<Value>) -> axum::Json<Value> {
    axum::Json(match b["type"].as_str().unwrap_or("") {
        "clearinghouseState" => {
            let pos = *m.hl_pos.lock();
            let positions = if pos == 0.0 { json!([]) } else { json!([{"type":"oneWay","position":{"coin":"io:NVDA","szi":format!("{pos}")}}]) };
            json!({"marginSummary":{"accountValue":"5000","totalMarginUsed":"50"},"assetPositions":positions,"time":moi_core::now_wall_ms()})
        }
        "userAbstraction" => json!("default"),
        "userFills" => json!(m.hl_fills.lock().clone()),
        "openOrders" => json!([]),
        "orderStatus" => json!({"status":"unknownOid"}),
        _ => json!({}),
    })
}

fn lt_positions(pos: f64) -> Value {
    if pos == 0.0 {
        json!({"15": {"market_id": 15, "sign": 1, "position": "0"}})
    } else {
        json!({"15": {"market_id": 15, "sign": if pos > 0.0 { 1 } else { -1 }, "position": format!("{:.4}", pos.abs())}})
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Lighter `sendTx`：解码 mock 签名器写进 tx_info 的订单，按限价全部成交、改持仓，并把成交经私有订单流推回
async fn rest_send_tx(State(m): State<Arc<Mock>>, body: String) -> axum::Json<Value> {
    if m.lt_reject.load(Ordering::SeqCst) {
        return axum::Json(json!({"code":21733,"message":"price too far from reference"}));
    }
    let info = body.split('&').find_map(|kv| kv.strip_prefix("tx_info=")).map(percent_decode).unwrap_or_default();
    let Ok(o) = serde_json::from_str::<Value>(&info) else { return axum::Json(json!({"code":400,"message":"bad tx_info"})) };
    let (coi, market) = (o["ClientOrderIndex"].as_i64().unwrap_or(-1), o["MarketIndex"].as_i64().unwrap_or(0));
    let size = o["BaseAmount"].as_f64().unwrap_or(0.0) / 1e4;
    let ask = o["IsAsk"].as_i64().unwrap_or(0) == 1;
    let px = if ask { 100.00 } else { 100.02 }; // 按盘口成交，理由同 Hyperliquid
    m.lt_orders.lock().push(o.clone());
    *m.lt_pos.lock() += if ask { -size } else { size };
    let n = m.lt_orders.lock().len();
    // 真实的 Lighter 在成交的同时经 account_all_positions 推新的持仓
    m.lt_updates.lock().push_back(json!({"type": "update/account_all_positions", "channel": "account_all_positions:7", "positions": lt_positions(*m.lt_pos.lock())}));
    m.lt_updates.lock().push_back(json!({
        "type": "update/account_all_orders", "channel": "account_all_orders:7",
        "orders": {market.to_string(): [{
            "client_order_index": coi, "order_index": 9000 + n, "market_index": market, "status": "filled",
            "initial_base_amount": format!("{size}"), "filled_base_amount": format!("{size}"), "remaining_base_amount": "0",
            "filled_quote_amount": format!("{}", size * px), "price": format!("{px}")
        }]}
    }));
    axum::Json(json!({"code":200,"message":"","tx_hash":"0xhash","predicted_execution_time_ms":300}))
}

async fn rest_account(State(m): State<Arc<Mock>>) -> axum::Json<Value> {
    let pos = *m.lt_pos.lock();
    let positions = if pos == 0.0 { json!([]) } else { json!([{"market_id":15,"sign": if pos > 0.0 {1} else {-1},"position":format!("{:.4}", pos.abs())}]) };
    axum::Json(json!({"code":200,"accounts":[{"index":7,"total_asset_value":"5000","available_balance":"4950","cross_initial_margin_requirement":"50","positions":positions}]}))
}

/// 用真实的 `LiveGateways`（接 mock 交易所）建一个实盘接入件。和 API 层做的事一样，只是签名器是假的。
pub async fn live_attach(base: &str, intent_base: u64) -> (moi_runtime::LiveAttach, Arc<moi_live::GwHealth>) {
    use moi_live::{build, GatewayBuild, LaneBuild, PairSpec};
    use moi_venue_lighter::signer::{KeyRef, LighterSigner, MockSigner};
    let (open, guard) = (KeyRef { api_key_index: 4, account_index: 7 }, KeyRef { api_key_index: 5, account_index: 7 });
    let mut signer = MockSigner::new();
    signer.register_key(base, 466324, open, "k4").unwrap();
    signer.register_key(base, 466324, guard, "k5").unwrap();
    let ws = base.replace("http://", "ws://");
    let built = build(GatewayBuild {
        hl_rest: base.into(),
        hl_dex: "io".into(),
        hl_ws: format!("{ws}/ws"),
        lt_rest: base.into(),
        lt_ws: format!("{ws}/stream"),
        specs: vec![PairSpec { coin: "io:NVDA".into(), asset_id: 200014, hl_cross_supported: true, lighter: moi_venue_lighter::trade::MarketSpec { market_index: 15, size_decimals: 4, price_decimals: 2 }, fee_a_bp: 0.9, fee_b_bp: 0.0, enabled: true }],
        lane: LaneBuild {
            hl_signer: moi_venue_hl::sign::HlSigner::from_hex("0x0123456789012345678901234567890123456789012345678901234567890123", true).unwrap(),
            hl_user: "0xuser".into(),
            hl_vault: None,
            lighter_signer: Box::new(signer),
            lighter_account_index: 7,
            key_open: 4,
            key_guard: 5,
        },
        leverage: None,
        hl_poll: Duration::from_millis(500),
    })
    .await
    .expect("建网关");
    let health = built.health.clone();
    let a = moi_runtime::LiveAttach {
        sink: Box::new(built.link),
        wakeup: Some(built.wakeup),
        lane: moi_runtime::LaneAttach { tier: moi_strategy::LighterTier::Standard, hl_account: "0xuser".into(), hl_signer: "0xagent".into(), lighter_l1: "0xl1".into(), lighter_account_index: 7 },
        positions: built.snapshot.positions,
        margins: built.snapshot.margins,
        leverage_errors: built.leverage_errors,
        intent_base,
        hl_account_id: 1,
        lt_account_id: 2,
        limits: moi_runtime::LiveLimits { total_notional_ceiling_usd: 0.0, auto_resume_secs: 30 },
        health: health.clone(),
        clamps: vec![],
        restored_lots: None,
    };
    (a, health)
}


// ---------------------------------------------------------------- Telegram mock（对外告警测试用）

/// 本地假的 Telegram Bot API：记录收到的 `sendMessage` 请求，按开关返回成功或故障。**不碰真实的 Telegram。**
#[derive(Default)]
pub struct Telegram {
    /// 收到的请求：(URL 路径, 请求体)
    pub requests: Mutex<Vec<(String, Value)>>,
    /// 接下来的响应（先进先出）：(HTTP 状态码, 响应体)。用完了就一律成功
    pub script: Mutex<std::collections::VecDeque<(u16, Value)>>,
}

impl Telegram {
    /// 收到的消息文字
    pub fn texts(&self) -> Vec<String> {
        self.requests.lock().iter().map(|(_, b)| b["text"].as_str().unwrap_or("").to_string()).collect()
    }
}

async fn tg_send(State(t): State<Arc<Telegram>>, axum::extract::Path(bot): axum::extract::Path<String>, axum::Json(body): axum::Json<Value>) -> impl IntoResponse {
    t.requests.lock().push((format!("/{bot}/sendMessage"), body));
    let (status, resp) = t.script.lock().pop_front().unwrap_or((200, json!({"ok": true, "result": {"message_id": 1}})));
    (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(resp))
}

pub async fn start_telegram() -> (String, Arc<Telegram>) {
    let t = Arc::new(Telegram::default());
    let app = Router::new().route("/{bot}/sendMessage", post(tg_send)).with_state(t.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, t)
}
