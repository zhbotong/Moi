//! moi-venue-lighter：Lighter Robinhood Chain 实例的只读行情。
//!
//! REST 引导：`orderBooks`、`orderBookOrders`。WS：`order_book/{id}`（快照 + 增量）、`market_stats/{id}`。
//! 增量的 `begin_nonce` 必须等于上一条的 `nonce`，连续性检查在引擎里（见 `moi-book::LighterBook`）。

pub mod plugin;
pub mod signer;
pub mod signer_factory;
pub mod trade;

use anyhow::{anyhow, bail, Result};
use moi_core::{CtxUpdate, FeedCmd, Level, LinkState, Payload, Px, Qty, PAIR_NONE};
use moi_venue_api::{backoff, FeedCtl};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_REST: &str = "https://api.rh.lighter.xyz";
pub const DEFAULT_WS: &str = "wss://api.rh.lighter.xyz/stream";

#[derive(Debug, Clone, serde::Serialize)]
pub struct LtMarket {
    pub symbol: String,
    pub market_id: u32,
    pub status: String,
    pub market_type: String,
    pub min_base_amount: String,
    pub size_decimals: u32,
    pub price_decimals: u32,
    pub taker_fee: String,
    pub maker_fee: String,
}

#[derive(Deserialize)]
struct OrderBooksResp {
    order_books: Vec<RawMarket>,
}
#[derive(Deserialize)]
struct RawMarket {
    symbol: String,
    market_id: u32,
    #[serde(default)]
    status: String,
    #[serde(default)]
    market_type: String,
    #[serde(default)]
    min_base_amount: String,
    #[serde(default)]
    supported_size_decimals: u32,
    #[serde(default)]
    supported_price_decimals: u32,
    #[serde(default)]
    taker_fee: String,
    #[serde(default)]
    maker_fee: String,
}

pub async fn fetch_markets(http: &reqwest::Client, base: &str) -> Result<HashMap<u32, LtMarket>> {
    let r: OrderBooksResp = http.get(format!("{base}/api/v1/orderBooks")).send().await?.error_for_status()?.json().await?;
    Ok(r.order_books
        .into_iter()
        .map(|m| {
            (
                m.market_id,
                LtMarket {
                    symbol: m.symbol,
                    market_id: m.market_id,
                    status: m.status,
                    market_type: m.market_type,
                    min_base_amount: m.min_base_amount,
                    size_decimals: m.supported_size_decimals,
                    price_decimals: m.supported_price_decimals,
                    taker_fee: m.taker_fee,
                    maker_fee: m.maker_fee,
                },
            )
        })
        .collect())
}

/// 一个永续市场的元数据 + 行情快照（`orderBookDetails?filter=perp`）。数值字段容忍字符串 / 数字。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LtMarketDetail {
    pub symbol: String,
    pub market_id: u32,
    pub status: String,
    pub is_frozen: bool,
    pub size_decimals: u32,
    pub price_decimals: u32,
    pub min_base_amount: f64,
    pub min_quote_amount: f64,
    pub taker_fee: f64,
    pub maker_fee: f64,
    /// 最大杠杆 = 10000 ÷ `min_initial_margin_fraction`（500 = 5% → 20 倍）
    pub max_leverage: Option<f64>,
    /// 维持保证金率（比例）：`maintenance_margin_fraction` ÷ 10000（和 `min_initial_margin_fraction` 同一个单位）。没给 = None
    pub maintenance_margin: Option<f64>,
    pub mark_px: Option<f64>,
    pub index_px: Option<f64>,
    pub last_trade_px: Option<f64>,
    /// 未平仓量（币本位）
    pub open_interest: Option<f64>,
    /// 24h 成交额（计价币，约等于美元）
    pub daily_quote_volume: Option<f64>,
}

fn jnum(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::String(s) => s.parse().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// 解析 `orderBookDetails`。只保留永续（`market_type` 缺失时也算永续，因为请求里已带 `filter=perp`）。
pub fn parse_perp_details(v: &serde_json::Value) -> Result<Vec<LtMarketDetail>> {
    let arr = v.get("order_book_details").and_then(|a| a.as_array()).ok_or_else(|| anyhow!("orderBookDetails 缺少 order_book_details"))?;
    Ok(arr
        .iter()
        .filter(|m| m.get("market_type").and_then(|t| t.as_str()).map_or(true, |t| t == "perp"))
        .filter_map(|m| {
            let dec = |a: &str, b: &str| m.get(a).and_then(|x| x.as_u64()).or_else(|| m.get(b).and_then(|x| x.as_u64())).unwrap_or(0) as u32;
            let n = |k: &str| jnum(m.get(k));
            Some(LtMarketDetail {
                symbol: m.get("symbol")?.as_str()?.to_owned(),
                market_id: m.get("market_id")?.as_u64()? as u32,
                status: m.get("status").and_then(|s| s.as_str()).unwrap_or_default().to_owned(),
                is_frozen: m.get("is_frozen").and_then(|b| b.as_bool()).unwrap_or(false),
                size_decimals: dec("supported_size_decimals", "size_decimals"),
                price_decimals: dec("supported_price_decimals", "price_decimals"),
                min_base_amount: n("min_base_amount").unwrap_or(0.0),
                min_quote_amount: n("min_quote_amount").unwrap_or(0.0),
                taker_fee: n("taker_fee").unwrap_or(0.0),
                maker_fee: n("maker_fee").unwrap_or(0.0),
                max_leverage: n("min_initial_margin_fraction").filter(|f| *f > 0.0).map(|f| 10_000.0 / f),
                maintenance_margin: n("maintenance_margin_fraction").filter(|f| *f > 0.0).map(|f| f / 10_000.0),
                mark_px: n("mark_price").filter(|p| *p > 0.0),
                index_px: n("index_price").filter(|p| *p > 0.0),
                last_trade_px: n("last_trade_price").filter(|p| *p > 0.0),
                open_interest: n("open_interest"),
                daily_quote_volume: n("daily_quote_token_volume"),
            })
        })
        .collect())
}

/// 一次请求拿到全部永续市场的元数据与价格（比逐个 `orderBookDetails?market_id=` 省得多）。
pub async fn fetch_perp_details(http: &reqwest::Client, base: &str) -> Result<Vec<LtMarketDetail>> {
    let v: serde_json::Value = http.get(format!("{}/api/v1/orderBookDetails", base.trim_end_matches('/'))).query(&[("filter", "perp")]).send().await?.error_for_status()?.json().await?;
    parse_perp_details(&v)
}

/// REST 取一次盘口中间价（用于映射校验）。
pub async fn fetch_mid(http: &reqwest::Client, base: &str, market_id: u32) -> Result<f64> {
    let v: serde_json::Value =
        http.get(format!("{base}/api/v1/orderBookOrders?market_id={market_id}&limit=20")).send().await?.error_for_status()?.json().await?;
    let best = |k: &str, max: bool| -> Option<f64> {
        let it = v[k].as_array()?.iter().filter_map(|o| o["price"].as_str()?.parse::<f64>().ok());
        if max { it.fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x)))) } else { it.fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.min(x)))) }
    };
    match (best("bids", true), best("asks", false)) {
        (Some(b), Some(a)) => Ok((a + b) / 2.0),
        _ => bail!("market {market_id} 盘口为空"),
    }
}

// ---------------------------------------------------------------- WS

#[derive(Deserialize)]
struct Head<'a> {
    #[serde(rename = "type", default)]
    ty: &'a str,
    #[serde(default)]
    channel: &'a str,
    #[serde(default)]
    timestamp: Option<i64>,
}

#[derive(Deserialize)]
struct BookMsg<'a> {
    #[serde(borrow)]
    order_book: Ob<'a>,
}
#[derive(Deserialize)]
struct Ob<'a> {
    #[serde(borrow, default)]
    asks: Vec<Lv<'a>>,
    #[serde(borrow, default)]
    bids: Vec<Lv<'a>>,
    #[serde(default)]
    nonce: u64,
    #[serde(default)]
    begin_nonce: u64,
}
#[derive(Deserialize)]
struct Lv<'a> {
    price: &'a str,
    size: &'a str,
}

#[derive(Deserialize)]
struct StatsMsg<'a> {
    #[serde(borrow)]
    market_stats: Stats<'a>,
}
#[derive(Deserialize)]
struct Stats<'a> {
    index_price: Option<&'a str>,
    mark_price: Option<&'a str>,
    current_funding_rate: Option<&'a str>,
    premium: Option<&'a str>,
    open_interest: Option<&'a str>,
}

fn levels(v: &[Lv<'_>]) -> Vec<Level> {
    v.iter().filter_map(|l| Some(Level { px: Px::parse(l.price)?, qty: Qty::parse(l.size)? })).collect()
}
fn f(s: Option<&str>) -> Option<f64> {
    s?.parse().ok()
}

pub struct LtFeedCfg {
    pub ws_url: String,
    /// (market_id, 品种对序号)
    pub markets: Vec<(u32, u16)>,
}

/// 从 REST 基地址推出 WebSocket 地址：`https://api.rh.lighter.xyz` → `wss://api.rh.lighter.xyz/stream`。
pub fn ws_url_from_rest(rest: &str) -> String {
    let r = rest.trim().trim_end_matches('/').replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
    format!("{r}/stream")
}

pub async fn run_feed(cfg: LtFeedCfg, ctl: FeedCtl, mut cmds: mpsc::UnboundedReceiver<FeedCmd>) {
    let mut attempt = 0u32;
    loop {
        let started = std::time::Instant::now();
        match session(&cfg, &ctl, &mut cmds).await {
            Ok(()) => tracing::warn!("Lighter WS 正常结束，准备重连"),
            Err(e) => tracing::warn!(attempt, session_ms = started.elapsed().as_millis() as u64, "Lighter WS 断开: {e:#}"),
        }
        ctl.stats.connected.store(false, Ordering::Relaxed);
        ctl.stats.reconnects.fetch_add(1, Ordering::Relaxed);
        ctl.emit(PAIR_NONE, moi_core::now_wall_ms(), None, Payload::Link(LinkState::Down)).await;
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        }
        tokio::time::sleep(backoff(attempt)).await;
        attempt = attempt.saturating_add(1);
    }
}

fn sub_msg(kind: &str, channel: &str) -> Message {
    Message::text(serde_json::json!({"type": kind, "channel": channel}).to_string())
}

async fn session(cfg: &LtFeedCfg, ctl: &FeedCtl, cmds: &mut mpsc::UnboundedReceiver<FeedCmd>) -> Result<()> {
    let ws = moi_venue_api::ws_connect(&cfg.ws_url).await?;
    let (mut tx, mut rx) = ws.split();
    let by_market: HashMap<u32, u16> = cfg.markets.iter().copied().collect();
    let by_pair: HashMap<u16, u32> = cfg.markets.iter().map(|(m, p)| (*p, *m)).collect();
    for (m, _) in &cfg.markets {
        tx.send(sub_msg("subscribe", &format!("order_book/{m}"))).await?;
        tx.send(sub_msg("subscribe", &format!("market_stats/{m}"))).await?;
    }
    ctl.stats.connected.store(true, Ordering::Relaxed);
    ctl.emit(PAIR_NONE, moi_core::now_wall_ms(), None, Payload::Link(LinkState::Up)).await;
    tracing::info!("Lighter WS 已连接，订阅 {} 个市场", cfg.markets.len());

    let mut ping = tokio::time::interval(Duration::from_secs(30));
    let mut last_rx = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_rx.elapsed() > Duration::from_secs(60) { bail!("60 秒无数据，重连"); }
                tx.send(Message::text(r#"{"type":"ping"}"#)).await?;
            }
            Some(cmd) = cmds.recv() => {
                match cmd {
                    FeedCmd::Resync { pair } => {
                        if let Some(m) = by_pair.get(&pair) {
                            ctl.stats.resyncs.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!("Lighter market {m} 订单簿重新订阅（nonce 断档）");
                            let ch = format!("order_book/{m}");
                            tx.send(sub_msg("unsubscribe", &ch)).await?;
                            tx.send(sub_msg("subscribe", &ch)).await?;
                        }
                    }
                }
            }
            msg = rx.next() => {
                let Some(msg) = msg else { bail!("对端关闭") };
                match msg? {
                    Message::Text(t) => {
                        last_rx = std::time::Instant::now();
                        let now = ctl.on_frame(&t);
                        if handle(&t, now, &by_market, ctl, &mut tx).await.is_err() {
                            ctl.stats.parse_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Message::Ping(p) => { tx.send(Message::Pong(p)).await?; }
                    Message::Close(_) => bail!("收到 Close"),
                    _ => {}
                }
            }
        }
    }
}

type WsTx = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

/// 解析出的一条行情事件（与连接无关，回放与实盘共用）。
#[derive(Debug, Clone)]
pub struct Parsed {
    pub pair: u16,
    pub ts_exch_ms: Option<i64>,
    pub payload: Payload,
}

#[derive(Debug, Clone)]
pub enum LtParsed {
    Event(Parsed),
    /// 服务端的心跳，需要回 pong
    Ping,
    /// 新会话开始（回放用它识别重连）
    Connected,
    ErrorFrame(String),
    Ignore,
}

pub fn parse_frame(text: &str, by_market: &HashMap<u32, u16>) -> Result<LtParsed> {
    let head: Head = serde_json::from_str(text)?;
    let market_of = |ch: &str| -> Option<u32> { ch.rsplit(':').next()?.parse().ok() };
    Ok(match head.ty {
        "ping" => LtParsed::Ping,
        "connected" => LtParsed::Connected,
        "subscribed/order_book" | "update/order_book" => {
            let Some(&pair) = market_of(head.channel).and_then(|m| by_market.get(&m)) else { return Ok(LtParsed::Ignore) };
            let m: BookMsg = serde_json::from_str(text)?;
            let ob = m.order_book;
            let payload = if head.ty.starts_with("subscribed") {
                Payload::BookSnapshot { bids: levels(&ob.bids), asks: levels(&ob.asks), nonce: Some(ob.nonce) }
            } else {
                Payload::BookDelta { bids: levels(&ob.bids), asks: levels(&ob.asks), begin_nonce: ob.begin_nonce, nonce: ob.nonce }
            };
            LtParsed::Event(Parsed { pair, ts_exch_ms: head.timestamp, payload })
        }
        "subscribed/market_stats" | "update/market_stats" => {
            let Some(&pair) = market_of(head.channel).and_then(|m| by_market.get(&m)) else { return Ok(LtParsed::Ignore) };
            let m: StatsMsg = serde_json::from_str(text)?;
            let s = m.market_stats;
            LtParsed::Event(Parsed {
                pair,
                ts_exch_ms: head.timestamp,
                payload: Payload::Ctx(CtxUpdate {
                    index: f(s.index_price),
                    mark: f(s.mark_price),
                    // current_funding_rate 是百分比/小时（与 REST funding-rates 的 8 小时费率核对过），×100 = bp/小时
                    funding_bp_h: f(s.current_funding_rate).map(|x| x * 100.0),
                    premium: f(s.premium),
                    open_interest: f(s.open_interest),
                    oracle: None,
                }),
            })
        }
        "error" => LtParsed::ErrorFrame(text.chars().take(200).collect()),
        _ => LtParsed::Ignore,
    })
}

async fn handle(text: &str, now: i64, by_market: &HashMap<u32, u16>, ctl: &FeedCtl, tx: &mut WsTx) -> Result<()> {
    match parse_frame(text, by_market)? {
        LtParsed::Event(p) => ctl.emit(p.pair, now, p.ts_exch_ms, p.payload).await,
        LtParsed::Ping => tx.send(Message::text(r#"{"type":"pong"}"#)).await?,
        LtParsed::ErrorFrame(e) => tracing::warn!("Lighter 错误帧: {e}"),
        LtParsed::Connected | LtParsed::Ignore => {}
    }
    Ok(())
}

#[cfg(test)]
mod market_tests {
    use super::*;
    use serde_json::json;

    /// 取自 2026-11 对 api.rh.lighter.xyz 的实测（NVDA），加一个现货和一个缺字段的市场
    fn fixture() -> serde_json::Value {
        json!({"code": 200, "order_book_details": [
            {"symbol": "NVDA", "market_id": 15, "market_type": "perp", "status": "active", "taker_fee": "0.0000", "maker_fee": "0.0000",
             "min_base_amount": "0.0400", "min_quote_amount": "10.000000", "supported_size_decimals": 4, "supported_price_decimals": 2, "size_decimals": 4, "price_decimals": 2,
             "min_initial_margin_fraction": 500, "maintenance_margin_fraction": 300, "mark_price": "187.89", "index_price": "187.94", "last_trade_price": 187.83,
             "open_interest": 51589.3319, "daily_quote_token_volume": 23473907.213527, "is_frozen": false},
            {"symbol": "AAPL/USDG", "market_id": 2049, "market_type": "spot", "status": "active", "supported_size_decimals": 4, "supported_price_decimals": 2},
            {"symbol": "NEW", "market_id": 4200, "status": "frozen", "is_frozen": true, "min_base_amount": "1.5", "supported_size_decimals": 1, "supported_price_decimals": 5, "mark_price": "0", "min_initial_margin_fraction": 0},
            {"market_id": 1}
        ]})
    }

    #[test]
    fn perp_details_parse_prices_leverage_and_skip_spot() {
        let d = parse_perp_details(&fixture()).unwrap();
        assert_eq!(d.iter().map(|m| m.symbol.as_str()).collect::<Vec<_>>(), vec!["NVDA", "NEW"], "现货与没有 symbol 的条目被丢掉");
        let n = &d[0];
        assert_eq!((n.market_id, n.size_decimals, n.price_decimals, n.min_base_amount, n.min_quote_amount), (15, 4, 2, 0.04, 10.0));
        assert_eq!((n.mark_px, n.index_px, n.last_trade_px), (Some(187.89), Some(187.94), Some(187.83)));
        assert_eq!(n.max_leverage, Some(20.0), "500 = 5% → 20 倍");
        assert_eq!(n.maintenance_margin, Some(0.03), "300 = 3%");
        assert_eq!(d[1].maintenance_margin, None, "没给就是 None");
        assert_eq!((n.open_interest, n.daily_quote_volume.map(|v| v.round())), (Some(51589.3319), Some(23473907.0)));
        assert_eq!((n.taker_fee, n.maker_fee, n.is_frozen), (0.0, 0.0, false));
    }

    #[test]
    fn ws_url_follows_the_rest_url() {
        assert_eq!(ws_url_from_rest("https://api.rh.lighter.xyz"), "wss://api.rh.lighter.xyz/stream");
        assert_eq!(ws_url_from_rest("https://mainnet.zklighter.elliot.ai/"), "wss://mainnet.zklighter.elliot.ai/stream");
        assert_eq!(ws_url_from_rest("http://localhost:1/x"), "ws://localhost:1/x/stream");
    }

    #[test]
    fn missing_or_zero_fields_degrade_to_none() {
        let d = parse_perp_details(&fixture()).unwrap();
        let x = &d[1];
        assert_eq!((x.status.as_str(), x.is_frozen, x.mark_px, x.max_leverage), ("frozen", true, None, None), "价格 0 和杠杆分数 0 都不当真");
        assert!(parse_perp_details(&json!({"code": 200})).is_err());
    }
}
