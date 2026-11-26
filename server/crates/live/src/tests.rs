//! 网关测试：全部对着本地 mock 交易所（HTTP + 假签名器），从未碰过真实交易所。

use super::*;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use moi_core::trade::{Class, Side, Tif};
use moi_core::Px;
use moi_venue_hl::sign::HlSigner;
use moi_venue_lighter::signer::{LighterSigner, MockSigner};
use serde_json::{json, Value};

/// 本地模拟交易所：记录收到的请求，按开关返回成功或故障
#[derive(Clone, Default)]
struct Mock {
    exchange_bodies: Arc<Mutex<Vec<Value>>>,
    send_tx_forms: Arc<Mutex<Vec<String>>>,
    hl_down: Arc<AtomicBool>,
    hl_no_fill: Arc<AtomicBool>,
    lt_reject: Arc<AtomicBool>,
    lt_positions: Arc<Mutex<Option<Value>>>,
    cloid_for_fills: Arc<Mutex<String>>,
    hl_fills: Arc<Mutex<Vec<Value>>>,
    hide_hl_fills: Arc<AtomicBool>,
    hl_partial_qty: Arc<Mutex<Option<String>>>,
    hl_order_status: Arc<Mutex<Option<String>>>,
    lt_response_delay_ms: Arc<AtomicU64>,
    lt_request_started_ms: Arc<AtomicU64>,
    /// 撤单响应：success / gone / error
    cancel_mode: Arc<Mutex<&'static str>>,
    /// 挂单(ALO)下单响应：resting / post_only_reject
    alo_mode: Arc<Mutex<&'static str>>,
    open_orders: Arc<Mutex<Value>>,
}

async fn exchange(State(m): State<Mock>, Json(b): Json<Value>) -> (axum::http::StatusCode, Json<Value>) {
    m.exchange_bodies.lock().push(b.clone());
    if m.hl_down.load(Ordering::SeqCst) {
        return (axum::http::StatusCode::BAD_GATEWAY, Json(json!({"error":"upstream"})));
    }
    if b["action"]["type"] == "cancelByCloid" {
        let st = match *m.cancel_mode.lock() {
            "success" => json!("success"),
            "gone" => json!({"error":"Order was never placed, already canceled, or filled. asset=200014"}),
            _ => json!({"error":"Too many cancels"}),
        };
        return (axum::http::StatusCode::OK, Json(json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[st]}}})));
    }
    if b["action"]["type"] == "updateLeverage" {
        return (axum::http::StatusCode::OK, Json(json!({"status":"ok","response":{"type":"default"}})));
    }
    if b["action"]["orders"][0]["t"]["limit"]["tif"] == "Alo" {
        let st = match *m.alo_mode.lock() {
            "resting" => json!({"resting":{"oid":88}}),
            _ => json!({"error":"Post only order would have immediately matched, bbo was 187.50@187.60."}),
        };
        return (axum::http::StatusCode::OK, Json(json!({"status":"ok","response":{"type":"order","data":{"statuses":[st]}}})));
    }
    if m.hl_no_fill.load(Ordering::SeqCst) {
        return (axum::http::StatusCode::OK, Json(json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order could not immediately match against any resting orders."}]}}})));
    }
    let sz = m.hl_partial_qty.lock().clone().unwrap_or_else(|| b["action"]["orders"][0]["s"].as_str().unwrap_or("0").to_string());
    let mut fills = m.hl_fills.lock();
    let tid = 10_000 + fills.len();
    fills.push(json!({"coin":"io:NVDA","px":"187.521","sz":sz,"fee":"0.045","tid":tid,
        "time":now_wall_ms(),"oid":77,"cloid":b["action"]["orders"][0]["c"]}));
    (axum::http::StatusCode::OK, Json(json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":sz,"avgPx":"187.52","oid":77}}]}}})))
}

async fn info(State(m): State<Mock>, Json(b): Json<Value>) -> Json<Value> {
    Json(match b["type"].as_str().unwrap_or("") {
        "clearinghouseState" => json!({"marginSummary":{"accountValue":"5000","totalMarginUsed":"250"},"assetPositions":[{"type":"oneWay","position":{"coin":"io:NVDA","szi":"-2.666","liquidationPx":"222.5"}}],"time":1794029129448i64}),
        "userFills" if m.hide_hl_fills.load(Ordering::SeqCst) => json!([]),
        "userFills" if !m.cloid_for_fills.lock().is_empty() => json!([{"coin":"io:NVDA","px":"187.50","sz":"2.666","fee":"0.045","tid":4242,"time":1794029000000i64,"oid":9,"cloid": *m.cloid_for_fills.lock()}]),
        "userFills" => json!(m.hl_fills.lock().clone()),
        "userAbstraction" => json!("default"),
        "orderStatus" => json!({"status":"order","order":{"status":m.hl_order_status.lock().as_deref().unwrap_or("filled")}}),
        "openOrders" => m.open_orders.lock().clone(),
        _ => json!({}),
    })
}

async fn send_tx(State(m): State<Mock>, body: String) -> Json<Value> {
    m.send_tx_forms.lock().push(body);
    if m.lt_reject.load(Ordering::SeqCst) {
        Json(json!({"code":21733,"message":"price too far from reference"}))
    } else {
        Json(json!({"code":200,"message":"","tx_hash":"0xhash","predicted_execution_time_ms":300}))
    }
}

async fn account(State(m): State<Mock>) -> Json<Value> {
    m.lt_request_started_ms.store(now_wall_ms() as u64, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(m.lt_response_delay_ms.load(Ordering::SeqCst))).await;
    let positions = m.lt_positions.lock().clone().unwrap_or_else(|| json!([{"market_id":15,"sign":1,"position":"2.6660","liquidation_price":"150.5"}]));
    Json(json!({"code":200,"accounts":[{"index":7,"total_asset_value":"5010.25","available_balance":"4000","cross_initial_margin_requirement":"600","positions":positions}]}))
}

async fn start_mock() -> (String, Mock) {
    let m = Mock::default();
    let app = Router::new()
        .route("/exchange", post(exchange))
        .route("/info", post(info))
        .route("/api/v1/sendTx", post(send_tx))
        .route("/api/v1/nextNonce", get(|| async { Json(json!({"code":200,"nonce":100})) }))
        .route("/api/v1/account", get(account))
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, m)
}

fn gateways(base: &str) -> (LiveGateways, UnboundedReceiver<GwMsg>) {
    let http = reqwest::Client::new();
    let signer = HlSigner::from_hex("0x0123456789012345678901234567890123456789012345678901234567890123", true).unwrap();
    let hl = HlExchange::new(http.clone(), base, signer, None, "0xuser");
    let (open, guard) = (KeyRef { api_key_index: 4, account_index: 7 }, KeyRef { api_key_index: 5, account_index: 7 });
    let mut s = MockSigner::new();
    s.register_key(base, 466324, open, "k4").unwrap();
    s.register_key(base, 466324, guard, "k5").unwrap();
    let lt = LighterGateway::new(http, base, Box::new(s), open, guard);
    let lane = Lane::new(LaneId(0), hl, lt, 7, guard);
    let specs = vec![PairSpec { coin: "io:NVDA".into(), asset_id: 200014, hl_cross_supported: true, lighter: MarketSpec { market_index: 15, size_decimals: 4, price_decimals: 2 }, fee_a_bp: 0.9, fee_b_bp: 0.0, enabled: true }];
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (LiveGateways::new(tx, specs, vec![lane], "io"), rx)
}

fn alo(intent: u64, side: Side) -> OrderReq {
    OrderReq { tif: Tif::Alo, class: Class::Open, ..req(Venue::Hyperliquid, intent, side) }
}

fn req(venue: Venue, intent: u64, side: Side) -> OrderReq {
    OrderReq {
        cid: ClientId { lane: 0, intent, leg: 0, attempt: 0 },
        venue,
        pair: 0,
        side,
        qty: Qty::parse("2.666").unwrap(),
        limit_px: Px::parse("187.50").unwrap(),
        tif: Tif::Ioc,
        reduce_only: false,
        class: Class::Open,
        expire_ms: None,
    }
}

async fn recv(rx: &mut UnboundedReceiver<GwMsg>) -> GwMsg {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("等待网关消息超时").expect("通道关闭")
}

#[tokio::test]
async fn hl_order_flow_produces_ordered_events_with_a_signed_request() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    gw.handle(&Command::Place(req(Venue::Hyperliquid, 1, Side::Sell)), 0);
    // HTTP Filled 立刻发出 Acked + Fill + Done（驱动第二腿），不等待 userFills；
    // 随后后台对账补齐 userFills 并发出 FillAdjust 把费用/成交额校正到交易所精确值。
    let kinds = drain(&mut rx, 4).await;
    assert!(matches!(kinds[0], OrderEventKind::Acked));
    let (est_px, est_fee) = match &kinds[1] {
        OrderEventKind::Fill { qty, px, fee_usd } => {
            assert_eq!(*qty, Qty::parse("2.666").unwrap());
            assert_eq!(*px, Px::parse("187.52").unwrap());
            (px.to_f64(), *fee_usd)
        }
        other => panic!("{other:?}"),
    };
    assert!(matches!(kinds[2], OrderEventKind::Done { reason: DoneReason::Filled }));
    match &kinds[3] {
        OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd } => {
            assert!(((est_fee + fee_delta_usd) - 0.045).abs() < 1e-9);
            assert!(((2.666 * est_px + cost_delta_usd) - 2.666 * 187.521).abs() < 1e-6);
        }
        other => panic!("预期 FillAdjust：{other:?}"),
    }
    // 服务端收到的是签名过的 order 动作，cloid 能还原
    let b = mock.exchange_bodies.lock()[0].clone();
    assert_eq!(b["action"]["orders"][0]["a"], 200014);
    assert!(b["signature"]["r"].as_str().unwrap().starts_with("0x"));
    let cloid = b["action"]["orders"][0]["c"].as_str().unwrap();
    assert_eq!(ClientId::from_hl(u128::from_str_radix(cloid.trim_start_matches("0x"), 16).unwrap()), Some(ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 }));
}

#[tokio::test]
async fn lighter_order_ok_is_silent_and_rejection_is_reported() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    gw.handle(&Command::Place(req(Venue::Lighter, 2, Side::Buy)), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rx.try_recv().is_err(), "被接受的 Lighter 订单要等私有订单流才有结果");
    let form = mock.send_tx_forms.lock()[0].clone();
    assert!(form.contains("tx_type=14") && form.contains("tx_info="), "{form}");
    mock.lt_reject.store(true, Ordering::SeqCst);
    gw.handle(&Command::Place(req(Venue::Lighter, 3, Side::Buy)), 0);
    match recv(&mut rx).await {
        GwMsg::Order(OrderEvent { kind: OrderEventKind::Rejected { reason }, cid, .. }) => {
            assert!(reason.contains("21733"));
            assert_eq!(cid.intent, 3);
        }
        o => panic!("{o:?}"),
    }
}

#[tokio::test]
async fn lost_http_response_is_recovered_by_reconcile_exactly_once() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    mock.hl_down.store(true, Ordering::SeqCst); // 传输层故障：不会有任何事件
    let r = req(Venue::Hyperliquid, 5, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(rx.try_recv().is_err());
    // 交易所其实成交了：对账按 cloid 找回成交与终态
    let cloid = mock.exchange_bodies.lock()[0]["action"]["orders"][0]["c"].as_str().unwrap().to_string();
    *mock.cloid_for_fills.lock() = cloid;
    gw.handle(&Command::Reconcile { cid: r.cid }, 0);
    let mut got = vec![];
    for _ in 0..3 {
        if let GwMsg::Order(e) = recv(&mut rx).await {
            got.push(e.kind);
        }
    }
    assert!(matches!(&got[1], OrderEventKind::Fill { qty, fee_usd, .. } if *qty == Qty::parse("2.666").unwrap() && *fee_usd == 0.045));
    assert!(matches!(got.last().unwrap(), OrderEventKind::Done { reason: DoneReason::Filled }));
    // 再对账一次：已经报告过，不会重复
    gw.handle(&Command::Reconcile { cid: r.cid }, 0);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(no_more_orders(&mut rx));
}

#[tokio::test]
async fn startup_snapshot_reads_both_venues() {
    let (base, _mock) = start_mock().await;
    let (gw, _rx) = gateways(&base);
    let mut p = gw.snapshot_positions().await.unwrap();
    p.sort_by_key(|u| u.venue.code());
    assert_eq!(p.len(), 2);
    assert_eq!((p[0].venue, p[0].size), (Venue::Hyperliquid, Qty::parse("-2.666").unwrap()));
    assert_eq!((p[1].venue, p[1].size), (Venue::Lighter, Qty::parse("2.666").unwrap()));
}

#[tokio::test]
async fn hedge_leverage_is_confirmed_by_both_gateways_and_liq_prices_are_loaded() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    let snap = gw.snapshot().await.unwrap();
    assert!(snap.liqs.iter().any(|u| u.venue == Venue::Hyperliquid && u.liq_px == Some(222.5)));
    assert!(snap.liqs.iter().any(|u| u.venue == Venue::Lighter && u.liq_px == Some(150.5)));
    for venue in [Venue::Hyperliquid, Venue::Lighter] {
        gw.handle(&Command::SetLeverage { lane: LaneId(0), venue, pair: 0, leverage: 5, round: 7 }, 0);
    }
    let mut got = HashSet::new();
    for _ in 0..2 {
        match recv(&mut rx).await {
            GwMsg::Leverage { venue, pair: 0, leverage: 5, round: 7, ok: true, .. } => { got.insert(venue); }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(got.len(), 2);
    assert!(mock.exchange_bodies.lock().iter().any(|v| v["action"]["type"] == "updateLeverage" && v["action"]["isCross"] == true));
    assert!(mock.send_tx_forms.lock().iter().any(|v| v.contains("tx_type=20")));
}

#[tokio::test]
async fn hip3_without_cross_support_refuses_leverage_instead_of_using_isolated() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    Arc::make_mut(&mut gw.specs)[0].hl_cross_supported = false;
    gw.handle(&Command::SetLeverage { lane: LaneId(0), venue: Venue::Hyperliquid, pair: 0, leverage: 5, round: 9 }, 0);
    match recv(&mut rx).await {
        GwMsg::Leverage { ok: false, reason, .. } => assert!(reason.contains("全仓"), "{reason}"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(gw.setup_leverage(5).await.iter().any(|e| e.contains("全仓")));
    assert!(mock.exchange_bodies.lock().is_empty(), "不允许发送逐仓杠杆请求");
}

#[tokio::test]
async fn lighter_cross_account_positions_outside_the_bot_are_detected() {
    let (base, mock) = start_mock().await;
    *mock.lt_positions.lock() = Some(json!([{"market_id":15,"sign":1,"position":"2.6660"},{"market_id":99,"sign":1,"position":"0.25"}]));
    let (gw, _rx) = gateways(&base);
    gw.snapshot().await.unwrap();
    assert!(gw.health.lighter_external_positions.load(Ordering::Relaxed));
}

fn cloid_of(mock: &Mock, nth: usize) -> String {
    mock.exchange_bodies.lock().iter().filter(|b| b["action"]["type"] == "order").nth(nth).unwrap()["action"]["orders"][0]["c"].as_str().unwrap().to_string()
}

fn ws_fill(cloid: &str, tid: u64, sz: &str) -> Value {
    json!({"channel":"userFills","data":{"isSnapshot":false,"user":"0xuser","fills":[{"coin":"io:NVDA","px":"187.50","sz":sz,"fee":"0.01","tid":tid,"time":1794029000000i64,"oid":88,"cloid":cloid}]}})
}

fn ws_status(cloid: &str, status: &str) -> Value {
    json!({"channel":"orderUpdates","data":[{"order":{"coin":"io:NVDA","oid":88,"cloid":cloid},"status":status,"statusTimestamp":1794029000100i64}]})
}

/// 取 n 个订单事件。成交之后网关会主动校一次持仓（`nudge_positions`），那些 Position / Margin 消息在这里跳过
async fn drain(rx: &mut UnboundedReceiver<GwMsg>, n: usize) -> Vec<OrderEventKind> {
    let mut v = vec![];
    while v.len() < n {
        match recv(rx).await {
            GwMsg::Order(e) => v.push(e.kind),
            GwMsg::Position(_) | GwMsg::Margin { .. } | GwMsg::Liq(_) => {}
            o => panic!("{o:?}"),
        }
    }
    v
}

/// 没有（更多的）订单事件；持仓 / 保证金消息不算
fn no_more_orders(rx: &mut UnboundedReceiver<GwMsg>) -> bool {
    loop {
        match rx.try_recv() {
            Ok(GwMsg::Position(_) | GwMsg::Margin { .. } | GwMsg::Liq(_)) => {}
            Ok(_) => return false,
            Err(_) => return true,
        }
    }
}

#[tokio::test]
async fn maker_order_http_only_acks_and_the_private_stream_drives_fills_and_done() {
    let (base, mock) = start_mock().await;
    *mock.alo_mode.lock() = "resting";
    let (mut gw, mut rx) = gateways(&base);
    gw.handle(&Command::Place(alo(10, Side::Sell)), 0);
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Acked));
    let cloid = cloid_of(&mock, 0);

    // 部分成交 1.0；重复推送同一 tid 被去重
    gw.on_hl_ws(&ws_fill(&cloid, 11, "1.0"));
    gw.on_hl_ws(&ws_fill(&cloid, 11, "1.0"));
    let k = drain(&mut rx, 1).await;
    assert!(matches!(&k[0], OrderEventKind::Fill { qty, .. } if *qty == Qty::parse("1.0").unwrap()));
    assert!(rx.try_recv().is_err(), "重复的 tid 不能再报一次");

    // “已成交”状态先于剩余成交明细到达：先不发终态，等明细凑齐
    gw.on_hl_ws(&ws_status(&cloid, "filled"));
    assert!(rx.try_recv().is_err());
    gw.on_hl_ws(&ws_fill(&cloid, 12, "1.666"));
    let k = drain(&mut rx, 2).await;
    assert!(matches!(&k[0], OrderEventKind::Fill { qty, .. } if *qty == Qty::parse("1.666").unwrap()));
    assert!(matches!(k[1], OrderEventKind::Done { reason: DoneReason::Filled }));
    // 之后的重复终态不再上报
    gw.on_hl_ws(&ws_status(&cloid, "filled"));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn rest_and_ws_ioc_fills_are_deduplicated_and_foreign_orders_are_ignored() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    // IOC 已由 HTTP 抢先确认并经后台 REST userFills 完成 FillAdjust 校正；WS 重复到达不能重复计入
    gw.handle(&Command::Place(req(Venue::Hyperliquid, 1, Side::Sell)), 0);
    assert_eq!(drain(&mut rx, 4).await.len(), 4);
    let cloid = cloid_of(&mock, 0);
    gw.on_hl_ws(&ws_fill(&cloid, 99, "2.666"));
    // 不是本程序的单 / 本次运行没下过的单
    gw.on_hl_ws(&ws_fill("0x00000000000000000000000000000001", 100, "1.0"));
    let foreign = ClientId { lane: 0, intent: 777, leg: 0, attempt: 0 }.hl_hex([1; 5]);
    gw.on_hl_ws(&ws_fill(&foreign, 101, "1.0"));
    // 历史快照里的成交同理
    gw.on_hl_ws(&json!({"channel":"userFills","data":{"isSnapshot":true,"user":"0xuser","fills":[{"coin":"io:NVDA","px":"187.5","sz":"1","fee":"0","tid":5,"time":1,"oid":1,"cloid":foreign}]}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(no_more_orders(&mut rx));
}

#[tokio::test]
async fn ioc_uses_actual_fees_even_when_the_template_fee_is_zero() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    Arc::make_mut(&mut gw.specs)[0].fee_a_bp = 0.0;
    let r = req(Venue::Hyperliquid, 201, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    // 先由 HTTP Filled 立即发 Acked + Fill(est_fee=0) + Done，随后 userFills 以 FillAdjust 补回真实费用 0.045 与均价差
    let events = drain(&mut rx, 4).await;
    assert!(matches!(&events[1], OrderEventKind::Fill { fee_usd, px, .. } if *fee_usd == 0.0 && *px == Px::from_f64(187.52)));
    assert!(matches!(&events[2], OrderEventKind::Done { reason: DoneReason::Filled }));
    assert!(matches!(&events[3], OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd }
        if (*fee_delta_usd - 0.045).abs() < 1e-9 && (*cost_delta_usd - 2.666 * 0.001).abs() < 1e-6));
    let fills = mock.hl_fills.lock().clone();
    gw.on_hl_ws(&json!({"channel":"userFills","data":{"fills":fills}}));
    gw.handle(&Command::Reconcile { cid: r.cid }, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(no_more_orders(&mut rx), "WS + 重复 REST 不能重复费用或成交");
}

#[tokio::test]
async fn partial_ioc_emits_immediately_on_http_and_reconciles_actual_fills_without_duplicating() {
    let (base, mock) = start_mock().await;
    mock.hide_hl_fills.store(true, Ordering::SeqCst);
    *mock.hl_partial_qty.lock() = Some("0.5".into());
    let (mut gw, mut rx) = gateways(&base);
    let r = req(Venue::Hyperliquid, 202, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    // 即使 userFills 尚未到达，HTTP Filled(0.5) 也立刻发出 Acked + Fill(0.5) + Done(Expired) 驱动第二腿
    let first_three = drain(&mut rx, 3).await;
    assert!(matches!(first_three[0], OrderEventKind::Acked));
    let est_fee = match &first_three[1] {
        OrderEventKind::Fill { qty, px, fee_usd } => {
            assert_eq!(*qty, Qty::parse("0.5").unwrap());
            assert_eq!(*px, Px::parse("187.52").unwrap());
            *fee_usd
        }
        other => panic!("{other:?}"),
    };
    assert!(matches!(first_three[2], OrderEventKind::Done { reason: DoneReason::Expired }));
    let cloid = cloid_of(&mock, 0);
    let mut foreign = cloid.clone();
    foreign.replace_range(foreign.len() - 1.., if cloid.ends_with('0') { "1" } else { "0" });
    gw.on_hl_ws(&ws_fill(&foreign, 301, "0.1"));
    gw.on_hl_ws(&ws_status(&foreign, "canceled"));
    assert!(no_more_orders(&mut rx), "解码 intent 相同但完整 cloid 不同，仍是外部订单");
    // 真实逐笔明细陆续到达（0.1 + 0.4）：绝不再发 Fill 或 Done，攒齐 0.5 后发一次 FillAdjust 精确校正
    gw.on_hl_ws(&ws_fill(&cloid, 301, "0.1"));
    assert!(no_more_orders(&mut rx));
    gw.on_hl_ws(&ws_fill(&cloid, 302, "0.4"));
    let adj = drain(&mut rx, 1).await;
    assert!(matches!(&adj[0], OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd }
        if ((est_fee + fee_delta_usd) - 0.02).abs() < 1e-9 && ((0.5 * 187.52 + cost_delta_usd) - 0.5 * 187.50).abs() < 1e-6));
    gw.on_hl_ws(&ws_fill(&cloid, 302, "0.4"));
    assert!(no_more_orders(&mut rx));
}

#[tokio::test]
async fn canceled_ioc_without_http_total_does_not_drop_late_fills() {
    let (base, mock) = start_mock().await;
    mock.hl_down.store(true, Ordering::SeqCst);
    *mock.hl_order_status.lock() = Some("canceled".into());
    let (mut gw, mut rx) = gateways(&base);
    let r = req(Venue::Hyperliquid, 203, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let cloid = cloid_of(&mock, 0);
    gw.on_hl_ws(&ws_fill(&cloid, 401, "0.1"));
    let events = drain(&mut rx, 2).await;
    assert!(matches!(events[0], OrderEventKind::Acked));
    assert!(matches!(events[1], OrderEventKind::Fill { .. }));
    gw.handle(&Command::Reconcile { cid: r.cid }, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(no_more_orders(&mut rx), "canceled 状态没有累计成交量，不能把第一笔明细当成全部成交");
    gw.on_hl_ws(&ws_fill(&cloid, 402, "0.4"));
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Fill { .. }));
    assert!(no_more_orders(&mut rx));
    // 只有拿到权威累计数量，才能确认迟到明细已齐并结束第一腿。
    gw.expect_hl_fills(r.cid, Qty::from_f64(0.5), DoneReason::Expired, now_wall_ms());
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Done { reason: DoneReason::Expired }));
}

#[tokio::test]
async fn a_slow_lighter_rest_response_cannot_outrank_a_newer_ws_position() {
    let (base, mock) = start_mock().await;
    mock.lt_response_delay_ms.store(100, Ordering::SeqCst);
    let (gw, _) = gateways(&base);
    let lane = gw.lanes.get(&0).unwrap().clone();
    let task = tokio::spawn(async move { fetch_lighter_positions(&lane, &gw.specs).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(2), async {
        while mock.lt_request_started_ms.load(Ordering::SeqCst) == 0 { tokio::time::sleep(Duration::from_millis(1)).await; }
    }).await.unwrap();
    let newer_ws_ts = mock.lt_request_started_ms.load(Ordering::SeqCst) as i64 + 1;
    let (positions, ..) = task.await.unwrap();
    assert!(!positions.is_empty());
    assert!(positions.iter().all(|p| p.ts_ms < newer_ws_ts), "旧 REST 必须保留较早的时间，Portfolio 才能拒绝覆盖较新的 WS 持仓");
}

#[tokio::test]
async fn post_only_rejection_and_stream_cancel_are_reported() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    *mock.alo_mode.lock() = "post_only_reject";
    gw.handle(&Command::Place(alo(20, Side::Sell)), 0);
    match drain(&mut rx, 1).await.remove(0) {
        OrderEventKind::Rejected { reason } => assert!(reason.contains("Post only"), "{reason}"),
        k => panic!("{k:?}"),
    }
    *mock.alo_mode.lock() = "resting";
    gw.handle(&Command::Place(alo(21, Side::Sell)), 0);
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Acked));
    let cloid = cloid_of(&mock, 1);
    // 保证金不足被交易所撤销：经 orderUpdates 报告为 Canceled，且只报一次
    gw.on_hl_ws(&ws_status(&cloid, "marginCanceled"));
    gw.on_hl_ws(&ws_status(&cloid, "canceled"));
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Done { reason: DoneReason::Canceled }));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn cancel_success_reports_canceled_and_signs_a_cancel_by_cloid() {
    let (base, mock) = start_mock().await;
    *mock.alo_mode.lock() = "resting";
    *mock.cancel_mode.lock() = "success";
    let (mut gw, mut rx) = gateways(&base);
    let r = alo(30, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Acked));
    gw.handle(&Command::Cancel { cid: r.cid }, 0);
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Done { reason: DoneReason::Canceled }));
    let b = mock.exchange_bodies.lock().iter().find(|b| b["action"]["type"] == "cancelByCloid").cloned().unwrap();
    assert_eq!(b["action"]["cancels"][0]["asset"], 200014);
    assert_eq!(b["action"]["cancels"][0]["cloid"].as_str().unwrap(), cloid_of(&mock, 0));
    assert!(b["signature"]["r"].as_str().unwrap().starts_with("0x"));
    // 随后交易所自己的 canceled 推送不会重复上报
    gw.on_hl_ws(&ws_status(&cloid_of(&mock, 0), "canceled"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn cancel_of_an_already_filled_order_is_resolved_by_reconcile_not_guessed() {
    let (base, mock) = start_mock().await;
    *mock.alo_mode.lock() = "resting";
    *mock.cancel_mode.lock() = "gone"; // 撤单时订单其实已经成交
    let (mut gw, mut rx) = gateways(&base);
    let r = alo(31, Side::Sell);
    gw.handle(&Command::Place(r.clone()), 0);
    assert!(matches!(drain(&mut rx, 1).await[0], OrderEventKind::Acked));
    *mock.cloid_for_fills.lock() = cloid_of(&mock, 0);
    gw.handle(&Command::Cancel { cid: r.cid }, 0);
    // 对账从 userFills 找回成交（2.666 = 全部数量），orderStatus=filled → Done(Filled)；不能报 Canceled
    let k = drain(&mut rx, 2).await;
    assert!(matches!(&k[0], OrderEventKind::Fill { qty, .. } if *qty == Qty::parse("2.666").unwrap()), "{k:?}");
    assert!(matches!(k[1], OrderEventKind::Done { reason: DoneReason::Filled }), "{k:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(no_more_orders(&mut rx));
}

#[tokio::test]
async fn cancel_all_only_touches_our_own_orders_of_the_lane() {
    let (base, mock) = start_mock().await;
    *mock.cancel_mode.lock() = "success";
    let ours = ClientId { lane: 0, intent: 41, leg: 0, attempt: 0 }.hl_hex([7; 5]);
    let other_lane = ClientId { lane: 3, intent: 42, leg: 0, attempt: 0 }.hl_hex([7; 5]);
    *mock.open_orders.lock() = json!([
        {"coin":"io:NVDA","cloid":ours,"oid":1},
        {"coin":"io:NVDA","oid":2},                                    // 手工单：没有 cloid
        {"coin":"io:NVDA","cloid":"0x00000000000000000000000000000001","oid":3}, // 别的程序的 cloid
        {"coin":"io:NVDA","cloid":other_lane,"oid":4},                 // 别的 lane
        {"coin":"io:OTHER","cloid":ours,"oid":5},                      // 没配置的品种
    ]);
    let (mut gw, mut rx) = gateways(&base);
    gw.handle(&Command::CancelAll { lane: LaneId(0), venue: Venue::Hyperliquid, pair: None }, 0);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancels: Vec<_> = mock.exchange_bodies.lock().iter().filter(|b| b["action"]["type"] == "cancelByCloid").cloned().collect();
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["action"]["cancels"][0]["cloid"].as_str().unwrap(), ours);
    // Lighter 一侧没有挂单：什么都不做
    gw.handle(&Command::CancelAll { lane: LaneId(0), venue: Venue::Lighter, pair: None }, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.exchange_bodies.lock().iter().filter(|b| b["action"]["type"] == "cancelByCloid").count(), 1);
    assert!(rx.try_recv().is_err(), "订单表里没有这笔单（启动清理），不产生订单事件");
}

#[tokio::test]
async fn cancel_all_reports_an_alert_when_open_orders_cannot_be_read() {
    let (base, mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    // /info 在这个 mock 里总是成功；把 openOrders 弄成无法解析的内容来模拟“读不到挂单”
    *mock.open_orders.lock() = json!("not-a-list");
    gw.handle(&Command::CancelAll { lane: LaneId(0), venue: Venue::Hyperliquid, pair: None }, 0);
    match recv(&mut rx).await {
        GwMsg::Alert(AlertLevel::P0, m) => assert!(m.contains("全撤失败"), "{m}"),
        o => panic!("全撤读不到挂单必须告警（kill L4 不能静默失败）：{o:?}"),
    }
}

#[tokio::test]
async fn the_live_link_feeds_a_runner_and_drops_all_private_tasks_with_it() {
    let (base, _mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    // 把消息通道交给 LiveLink：submit 走网关，poll 取回回报
    let (tx2, rx2) = tokio::sync::mpsc::unbounded_channel();
    gw.tx = GwTx::new(tx2);
    rx.close();
    let mut link = LiveLink::new(gw, rx2, PrivateTasks::default());
    link.submit(&Command::Place(req(Venue::Hyperliquid, 7, Side::Sell)), 0);
    let mut got = vec![];
    for _ in 0..50 {
        got.extend(link.poll());
        if got.iter().filter(|o| matches!(o, SimOut::Order(_))).count() >= 3 && got.iter().any(|o| matches!(o, SimOut::Position(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let orders: Vec<_> = got.iter().filter_map(|o| if let SimOut::Order(e) = o { Some(e.kind.clone()) } else { None }).collect();
    assert!(matches!(orders.first(), Some(OrderEventKind::Acked)), "{got:?}");
    assert!(matches!(orders.last(), Some(OrderEventKind::Done { reason: DoneReason::Filled })), "{got:?}");
    // 成交之后网关主动校了一次持仓（两所各一份），守护据此判断第二腿到了没有
    assert!(got.iter().any(|o| matches!(o, SimOut::Position(_))), "{got:?}");

    // 私有任务由 PrivateTasks 持有：丢弃后立刻全部终止
    let alive = Arc::new(AtomicBool::new(true));
    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let f = Flag(alive.clone());
    let h = tokio::spawn(async move {
        let _f = f;
        std::future::pending::<()>().await;
    });
    let tasks = PrivateTasks(vec![h]);
    assert!(alive.load(Ordering::SeqCst));
    drop(tasks);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!alive.load(Ordering::SeqCst), "网关停掉后，私有任务必须被 abort，不能泄漏");
}


// ---------------------------------------------------------------- Lighter 私有流重连

/// 一个按剧本演的 Lighter 私有流：第 `i` 次连接在收到订阅之后依次推 `scripts[i]` 里的消息；第 0 次推完就断开（逼客户端重连），
/// 之后的连接保持打开。返回 ws 地址和累计连接数。
type StreamState = (Arc<Vec<Vec<Value>>>, Arc<std::sync::atomic::AtomicUsize>);

async fn start_lt_stream(scripts: Vec<Vec<Value>>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use axum::extract::ws::{Message as WsMsg, WebSocketUpgrade};
    use axum::response::IntoResponse;
    let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let state = (Arc::new(scripts), conns.clone());
    let handler = |ws: WebSocketUpgrade, State((scripts, conns)): State<StreamState>| async move {
        ws.on_upgrade(move |mut sock| async move {
            let i = conns.fetch_add(1, Ordering::SeqCst);
            let _ = sock.recv().await; // 订阅订单
            for m in scripts.get(i).into_iter().flatten() {
                if sock.send(WsMsg::Text(m.to_string().into())).await.is_err() {
                    return;
                }
            }
            if i == 0 {
                return; // 断开
            }
            while sock.recv().await.is_some() {}
        })
        .into_response()
    };
    let app = Router::new().route("/stream", get(handler)).with_state(state);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, conns)
}

fn lt_order_msg(kind: &str, coi: i64, status: &str, filled: &str, remaining: &str) -> Value {
    json!({"type": format!("{kind}/account_all_orders"), "channel": "account_all_orders:7", "orders": {"15": [{
        "order_index": 77, "client_order_index": coi, "market_index": 15, "status": status,
        "initial_base_amount": "3.0000", "remaining_base_amount": remaining, "filled_base_amount": filled,
        "filled_quote_amount": "187.0", "price": "187.50"
    }]}})
}

/// 私有流断开重连之后，订阅快照里带着断线前就报告过的订单：已经报告过的成交不能再报一遍。
/// （部分成交后被撤的 IOC：OrderRec 对已过期订单迟到的成交照单全收，重复报告会让 lot 数量算多）
#[tokio::test]
async fn a_reconnect_does_not_report_the_same_lighter_fill_twice() {
    let coi = ClientId { lane: 0, intent: 5, leg: 1, attempt: 0 }.to_lt() as i64;
    let (url, conns) = start_lt_stream(vec![
        // 第 1 次连接：3 张里成交了 1 张，挂着；然后连接断开
        vec![lt_order_msg("update", coi + 100, "filled", "3.0000", "0.0000"),
             lt_order_msg("update", coi, "open", "1.0000", "2.0000")],
        // 第 2 次连接：快照里这笔订单的最新状态——余下的被撤了（IOC 没吃完），累计成交仍是 1
        vec![lt_order_msg("subscribed", coi, "canceled-too-much-slippage", "1.0000", "2.0000")],
    ])
    .await;
    let (base, _mock) = start_mock().await;
    let (mut gw, mut rx) = gateways(&base);
    let mut order = req(Venue::Lighter, 5, Side::Buy);
    order.cid.leg = 1;
    gw.handle(&Command::Place(order), 0);
    let lane = gw.lanes.get(&0).unwrap().clone();
    let task = tokio::spawn(lighter_private_loop(gw, lane, url));

    // 收集订单回报，直到这笔订单的终态
    let (mut fills, mut done) = (vec![], None);
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(GwMsg::Order(e))) => match e.kind {
                OrderEventKind::Fill { qty, .. } => fills.push(qty),
                OrderEventKind::Done { reason } => {
                    done = Some(reason);
                    break;
                }
                _ => {}
            },
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => break,
        }
    }
    assert!(conns.load(Ordering::SeqCst) >= 2, "应当已经断开并重连过");
    assert!(matches!(done, Some(DoneReason::Expired)), "快照里的终态要报出来：{done:?}");
    assert_eq!(fills, vec![Qty::parse("1").unwrap()], "同一笔成交只能报告一次，重连之后也一样");
    task.abort();
}

#[test]
fn poll_failures_alert_on_the_fifth_in_a_row_then_every_thirtieth_and_success_resets() {
    let mut f = PollFails::default();
    let alerts: Vec<u32> = (1..=70).filter_map(|_| f.failed()).collect();
    assert_eq!(alerts, vec![5, 30, 60]);
    f.ok();
    let again: Vec<u32> = (1..=6).filter_map(|_| f.failed()).collect();
    assert_eq!(again, vec![5], "成功一次之后重新数");
}

#[tokio::test]
async fn an_unreachable_lighter_account_api_raises_a_p1_alert_after_five_failed_polls_and_a_healthy_one_stays_silent() {
    // 连不上：5 次失败后告警（运行时据此自动暂停开仓）
    let (gw, mut rx) = gateways("http://127.0.0.1:1");
    let lane = gw.lanes.get(&0).unwrap().clone();
    let task = tokio::spawn(lighter_poll_loop(lane, gw.specs.clone(), gw.tx.clone(), Duration::from_millis(20), gw.health.clone()));
    let mut alert = None;
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(GwMsg::Alert(l, m))) => {
                alert = Some((l, m));
                break;
            }
            Ok(None) => break,
            _ => {}
        }
    }
    task.abort();
    let (level, msg) = alert.expect("连续失败要告警");
    assert!(matches!(level, AlertLevel::P1) && msg.contains("Lighter 账户") && msg.contains("连续 5 次"), "{msg}");
    assert!(is_link_alert(&msg), "轮询连续失败是连接类告警：{msg}");
    assert!(gw.health.lighter_poll_failing.load(Ordering::Relaxed), "告警的同时标记“轮询失败中”，运行时据此判断原因是否还在");

    // 正常：持续送出保证金和持仓，不告警
    let (base, _mock) = start_mock().await;
    let (gw, mut rx) = gateways(&base);
    let lane = gw.lanes.get(&0).unwrap().clone();
    let task = tokio::spawn(lighter_poll_loop(lane, gw.specs.clone(), gw.tx.clone(), Duration::from_millis(20), gw.health.clone()));
    let (mut margins, mut alerts) = (0, 0);
    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(GwMsg::Margin { .. })) => margins += 1,
            Ok(Some(GwMsg::Alert(..))) => alerts += 1,
            _ => {}
        }
    }
    task.abort();
    assert!(margins >= 5 && alerts == 0, "margins={margins} alerts={alerts}");
    assert!(!gw.health.lighter_poll_failing.load(Ordering::Relaxed));
}

#[tokio::test]
async fn the_poll_failing_flag_clears_as_soon_as_a_poll_succeeds() {
    let (base, _mock) = start_mock().await;
    let (gw, _rx) = gateways(&base);
    let lane = gw.lanes.get(&0).unwrap().clone();
    gw.health.lighter_poll_failing.store(true, Ordering::Relaxed); // 之前连续失败过
    let task = tokio::spawn(lighter_poll_loop(lane, gw.specs.clone(), gw.tx.clone(), Duration::from_millis(20), gw.health.clone()));
    for _ in 0..100 {
        if !gw.health.lighter_poll_failing.load(Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    task.abort();
    assert!(!gw.health.lighter_poll_failing.load(Ordering::Relaxed), "轮询恢复后标志必须清掉，否则自动恢复永远等不到条件满足");
}

/// 分类靠告警文本里的关键字：文本由 `link_alert` 常量拼出，所以这里直接用真实的文本验证。
/// 全撤失败、拒单这类“交易所里状态可能不对”的告警不能被当成连接问题。
#[test]
fn link_alert_texts_are_classified() {
    assert!(is_link_alert(&format!("lane 0 的 {}：下单结果暂时看不到", link_alert::LIGHTER_STREAM)));
    assert!(is_link_alert(&format!("lane 0 的 {} 7 次失败", link_alert::HL_POLL)));
    assert!(is_link_alert(&format!("lane 0 的 {} 5 次轮询失败", link_alert::LIGHTER_POLL)));
    assert!(!is_link_alert("lane 0 全撤失败：无法读取挂单（timeout）"));
    assert!(!is_link_alert("全撤中一笔失败: 拒绝"));
    assert!(!is_link_alert("全撤中一笔传输错误: x"));
    assert!(!is_link_alert("60 秒内被拒单 3 次"));
}

#[tokio::test]
async fn diagnostics_preserve_no_fill_and_capture_books_at_actual_send() {
    let (base, mock) = start_mock().await;
    mock.hl_no_fill.store(true, Ordering::SeqCst);
    let (mut gw, mut rx) = gateways(&base);
    let now = now_wall_ms();
    let book = |ask| moi_core::BookTrace {
        received_ms: Some(now), exchange_ms: Some(now - 10), connected: true, synced: true,
        stale_after_ms: 3000, bids: vec![[187.4, 10.0]], asks: vec![[ask, 10.0]],
    };
    gw.diagnostics.update(0, [book(187.6), book(187.6)]);
    let lane = gw.lanes[&0].clone();
    let lock = lane.hl.lock().await;
    gw.handle(&Command::Place(req(Venue::Hyperliquid, 91, Side::Buy)), now);
    tokio::time::sleep(Duration::from_millis(25)).await;
    gw.diagnostics.update(0, [book(188.6), book(187.6)]);
    drop(lock);
    assert!(matches!(recv(&mut rx).await, GwMsg::Order(OrderEvent {kind:OrderEventKind::Acked, ..})));
    assert!(matches!(recv(&mut rx).await, GwMsg::Order(OrderEvent {kind:OrderEventKind::Done {reason:DoneReason::Expired}, ..})));
    let rows = gw.diagnostics.take();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["stage"], "decision");
    assert_eq!(rows[0]["touch_px"], 187.6);
    assert_eq!(rows[1]["stage"], "send");
    assert_eq!(rows[1]["touch_px"], 188.6, "发送时必须重新读取盘口，不能重复决策快照");
    assert!(rows[1]["queue_ms"].as_i64().unwrap() >= 20);
    assert_eq!(rows[1]["qty_at_limit_top20"], 0.0);
    assert_eq!(rows[2]["outcome"], "no_fill");
    assert_eq!(rows[2]["order_status"]["error"], "Order could not immediately match against any resting orders.");
    assert!(rows[2]["http_elapsed_ms"].is_number());
    let serialized = serde_json::to_string(&rows).unwrap();
    assert!(!serialized.contains("signature"));
    assert!(!serialized.contains("0xuser"));
}

#[tokio::test]
async fn lighter_diagnostics_capture_send_after_preparation_and_accepted_response() {
    let (base, _) = start_mock().await;
    let (mut gw, rx) = gateways(&base);
    gw.handle(&Command::Place(req(Venue::Lighter, 92, Side::Buy)), now_wall_ms());
    let mut link = LiveLink::new(gw, rx, PrivateTasks::default());
    let rows = tokio::time::timeout(Duration::from_secs(5), async {
        let mut rows = vec![];
        loop {
            rows.extend(link.take_diagnostics());
            if rows.iter().any(|r| r["stage"] == "response") { break rows; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1]["stage"], "send");
    assert_eq!(rows[2]["outcome"], "accepted");
    assert_eq!(rows[2]["code"], 200);
    assert!(link.poll().is_empty(), "sendTx 接受不能冒充成交");
}

#[tokio::test]
async fn bot_startup_sets_selected_leverage_on_both_exchanges() {
    let (base, mock) = start_mock().await;
    let (gw, _rx) = gateways(&base);
    assert!(gw.setup_leverage(5).await.is_empty());
    assert!(mock.exchange_bodies.lock().iter().any(|v| v["action"]["type"] == "updateLeverage" && v["action"]["leverage"] == 5));
    assert!(mock.send_tx_forms.lock().iter().any(|v| v.contains("tx_type=20")));
}

#[tokio::test]
async fn readonly_queries_do_not_block_on_signing_locks_and_wakeup_fires() {
    let (base, _mock) = start_mock().await;
    let (gw, _rx) = gateways(&base);
    let lane = gw.lanes[&0].clone();
    // 故意长时间占住两所签名锁：只读持仓查询仍然必须无阻塞完成
    let _hl_guard = lane.hl.lock().await;
    let _lt_guard = lane.lt.lock().await;
    let (hl_res, lt_res) = tokio::time::timeout(
        Duration::from_secs(2),
        async { tokio::join!(fetch_hl_positions(&lane, &gw.specs, "io"), fetch_lighter_positions(&lane, &gw.specs)) },
    )
    .await
    .expect("只读查询不能被签名锁卡住");
    assert!(hl_res.is_ok() && lt_res.is_ok());

    // 发送任意网关消息时 wakeup 必须立刻触发
    let wakeup = gw.wakeup();
    let notified = wakeup.notified();
    send(&gw.tx, GwMsg::Alert(AlertLevel::P2, "ping".into()));
    tokio::time::timeout(Duration::from_millis(200), notified).await.expect("GwTx::send 必须立即唤醒监听者");
}

#[tokio::test]
async fn private_ws_sessions_disconnect_on_pong_timeout() {
    use axum::extract::ws::WebSocketUpgrade;
    use axum::response::IntoResponse;

    // 静默黑洞 WS：接受订阅后从不回 pong，模拟 TCP 半开僵尸连接
    let app = Router::new().route(
        "/silent",
        get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|mut sock| async move {
                while sock.recv().await.is_some() {}
            })
            .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}/silent", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (base, _mock) = start_mock().await;
    let (gw, _rx) = gateways(&base);
    let lane = gw.lanes[&0].clone();

    let hl_err = tokio::time::timeout(
        Duration::from_secs(2),
        hl_private_session_with(&gw, &lane, &ws_url, Duration::from_millis(40), Duration::from_millis(80)),
    )
    .await
    .expect("HL 僵尸连接应在超时内返回")
    .expect_err("应以心跳超时退出");
    assert!(hl_err.to_string().contains("心跳超时"), "{hl_err:#}");

    let mut tracker = FillTracker::default();
    let lt_err = tokio::time::timeout(
        Duration::from_secs(2),
        lighter_private_session_with(&gw, &lane, &ws_url, &mut tracker, Duration::from_millis(40), Duration::from_millis(80)),
    )
    .await
    .expect("Lighter 僵尸连接应在超时内返回")
    .expect_err("应以心跳超时退出");
    assert!(lt_err.to_string().contains("心跳超时"), "{lt_err:#}");
}

#[test]
fn seen_tids_and_finished_orders_are_bounded() {
    let mut tids = SeenTids::new(3);
    assert!(tids.insert(1) && !tids.insert(1));
    assert!(tids.insert(2) && tids.insert(3));
    assert_eq!(tids.len(), 3);
    assert!(tids.insert(4));
    assert_eq!(tids.len(), 3);
    // 1 已被淘汰，2/3/4 仍在去重窗口内
    assert!(!tids.insert(2) && !tids.insert(4) && tids.insert(1));

    let (gw, _rx) = gateways("http://127.0.0.1:1");
    let cid_old = ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 };
    let cid_active = ClientId { lane: 0, intent: 2, leg: 0, attempt: 0 };
    let cid_recent = ClientId { lane: 0, intent: 3, leg: 0, attempt: 0 };
    let mk = |done_sent: bool, updated_ms: i64| OrderLive {
        venue: Venue::Hyperliquid, pair: 0, cloid: String::new(), reported: true, via_ws: false,
        qty: Qty::from_f64(1.0), emitted_qty: Qty::ZERO, emitted_cost: 0.0, emitted_fee: 0.0,
        actual_qty: Qty::ZERO, actual_cost: 0.0, actual_fee: 0.0, http_provisional: false,
        reconciled_actual: true, acked: true, done_sent, pending_done: None, updated_ms,
    };
    {
        let mut g = gw.orders.lock();
        g.insert(cid_old, mk(true, 1_000));
        g.insert(cid_active, mk(false, 1_000));
        g.insert(cid_recent, mk(true, 1_000_000));
    }
    gw.prune_orders(1_000_000 + 10_000);
    let g = gw.orders.lock();
    assert!(!g.contains_key(&cid_old), "超时已终结订单应被清理");
    assert!(g.contains_key(&cid_active), "未终结订单必须保留");
    assert!(g.contains_key(&cid_recent), "近期终结订单保留用于迟到回报去重");
}
