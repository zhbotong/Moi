//! moi-venue-hl：Hyperliquid（含 HIP-3 builder dex，如 Entropy 的 `io`）只读行情。
//!
//! 公有数据：`perpDexs` / `metaAndAssetCtxs`（REST 引导）、WS `l2Book` / `bbo` / `activeAssetCtx`。
//! 每个 `l2Book` 都是整本快照，不需要增量逻辑。

pub mod exchange;
pub mod plugin;
pub mod sign;
pub mod wire;

use anyhow::{anyhow, bail, Result};
use moi_core::{CtxUpdate, Level, LinkState, Payload, Px, Qty, PAIR_NONE};
use moi_venue_api::{backoff, FeedCtl};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_REST: &str = "https://api.hyperliquid.xyz";
pub const DEFAULT_WS: &str = "wss://api.hyperliquid.xyz/ws";

#[derive(Debug, Clone, serde::Serialize)]
pub struct HlMarket {
    pub coin: String,
    pub meta_index: u32,
    pub asset_id: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    pub only_isolated: bool,
    pub margin_mode: Option<String>,
    pub growth_mode: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HlMeta {
    pub dex: String,
    pub dex_index: u32,
    pub markets: Vec<HlMarket>,
}

/// 一个市场的元数据 + 行情快照（来自同一次 `metaAndAssetCtxs`）。价格类字段缺失时为 None。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HlMarketInfo {
    pub coin: String,
    /// 在 `universe` 里的下标（已下架的市场也占着下标）
    pub meta_index: u32,
    pub asset_id: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    pub only_isolated: bool,
    pub margin_mode: Option<String>,
    pub growth_mode: bool,
    pub is_delisted: bool,
    pub mark_px: Option<f64>,
    pub oracle_px: Option<f64>,
    pub mid_px: Option<f64>,
    /// 小时资金费 × 1e4（bp / 小时）
    pub funding_bp_h: Option<f64>,
    /// 未平仓量（币本位）
    pub open_interest: Option<f64>,
    /// 24h 成交额（美元）
    pub day_ntl_vlm: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HlMarketSet {
    /// 主 dex 是空字符串
    pub dex: String,
    pub dex_index: u32,
    pub markets: Vec<HlMarketInfo>,
}

/// HIP-3 builder dex（`perpDexs` 里除主 dex 以外的条目）
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HlDex {
    /// 在 `perpDexs` 数组里的下标（主 dex 是 0，所以这里 ≥ 1）
    pub index: u32,
    pub name: String,
    pub full_name: String,
}

async fn post_info(http: &reqwest::Client, base: &str, body: serde_json::Value) -> Result<serde_json::Value> {
    let r = http.post(format!("{}/info", base.trim_end_matches('/'))).json(&body).send().await?.error_for_status()?;
    Ok(r.json().await?)
}

/// 数值字段可能是字符串也可能是数字
fn jf64(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::String(s) => s.parse().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// 解析 `perpDexs`：数组，下标 0 是 `null`（主 dex），其余是 HIP-3 dex。
pub fn parse_perp_dexs(v: &serde_json::Value) -> Result<Vec<HlDex>> {
    let arr = v.as_array().ok_or_else(|| anyhow!("perpDexs 不是数组"))?;
    Ok(arr
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            Some(HlDex { index: i as u32, name: d.get("name")?.as_str()?.to_owned(), full_name: d.get("fullName").and_then(|n| n.as_str()).unwrap_or_default().to_owned() })
        })
        .collect())
}

pub async fn fetch_perp_dexs(http: &reqwest::Client, base: &str) -> Result<Vec<HlDex>> {
    parse_perp_dexs(&post_info(http, base, serde_json::json!({"type":"perpDexs"})).await?)
}

/// 解析 `metaAndAssetCtxs`（`[meta, ctxs]`，两个数组按下标一一对应）。
/// 资产 ID：主 dex = 下标；HIP-3 dex = `100000 + dex 下标 × 10000 + 下标`。
pub fn parse_meta_and_ctxs(v: &serde_json::Value, dex: &str, dex_index: u32) -> Result<HlMarketSet> {
    let universe = v.get(0).and_then(|m| m.get("universe")).and_then(|u| u.as_array()).ok_or_else(|| anyhow!("metaAndAssetCtxs 缺少 universe"))?;
    let ctxs = v.get(1).and_then(|c| c.as_array());
    let markets = universe
        .iter()
        .enumerate()
        .map(|(i, u)| {
            let c = ctxs.and_then(|c| c.get(i));
            let field = |k: &str| jf64(c.and_then(|c| c.get(k)));
            HlMarketInfo {
                coin: u["name"].as_str().unwrap_or_default().to_owned(),
                meta_index: i as u32,
                asset_id: if dex.is_empty() { i as u32 } else { 100_000 + dex_index * 10_000 + i as u32 },
                sz_decimals: u["szDecimals"].as_u64().unwrap_or(0) as u32,
                max_leverage: u["maxLeverage"].as_u64().unwrap_or(0) as u32,
                only_isolated: u["onlyIsolated"].as_bool().unwrap_or(false),
                margin_mode: u["marginMode"].as_str().map(str::to_owned),
                growth_mode: u["growthMode"].as_str() == Some("enabled"),
                is_delisted: u["isDelisted"].as_bool().unwrap_or(false),
                mark_px: field("markPx"),
                oracle_px: field("oraclePx"),
                mid_px: field("midPx"),
                funding_bp_h: field("funding").map(|x| x * 1e4),
                open_interest: field("openInterest"),
                day_ntl_vlm: field("dayNtlVlm"),
            }
        })
        .collect();
    Ok(HlMarketSet { dex: dex.to_owned(), dex_index, markets })
}

/// 拉一个 dex 的全部永续市场。`dex` 为空字符串表示主 dex（请求体不带 `dex`）；
/// 其他 dex 先在 `perpDexs` 里解析下标（找不到就报错）。
pub async fn fetch_markets(http: &reqwest::Client, base: &str, dex: &str) -> Result<HlMarketSet> {
    let (dex_index, body) = if dex.is_empty() {
        (0, serde_json::json!({"type":"metaAndAssetCtxs"}))
    } else {
        let idx = fetch_perp_dexs(http, base).await?.into_iter().find(|d| d.name == dex).ok_or_else(|| anyhow!("perpDexs 中找不到 dex `{dex}`"))?.index;
        (idx, serde_json::json!({"type":"metaAndAssetCtxs","dex":dex}))
    };
    parse_meta_and_ctxs(&post_info(http, base, body).await?, dex, dex_index)
}

/// 动态解析 dex 下标与各市场元数据（不含行情字段）。需要行情字段用 [`fetch_markets`]。
pub async fn fetch_meta(http: &reqwest::Client, base: &str, dex: &str) -> Result<HlMeta> {
    let set = fetch_markets(http, base, dex).await?;
    let markets = set
        .markets
        .into_iter()
        .map(|m| HlMarket { coin: m.coin, meta_index: m.meta_index, asset_id: m.asset_id, sz_decimals: m.sz_decimals, max_leverage: m.max_leverage, only_isolated: m.only_isolated, margin_mode: m.margin_mode, growth_mode: m.growth_mode })
        .collect();
    Ok(HlMeta { dex: set.dex, dex_index: set.dex_index, markets })
}

/// REST 取一次 `l2Book` 的中间价（用于映射校验）。
pub async fn fetch_mid(http: &reqwest::Client, base: &str, coin: &str) -> Result<f64> {
    let v = post_info(http, base, serde_json::json!({"type":"l2Book","coin":coin})).await?;
    let lv = |side: usize| -> Option<f64> { v["levels"][side][0]["px"].as_str()?.parse().ok() };
    match (lv(0), lv(1)) {
        (Some(b), Some(a)) => Ok((a + b) / 2.0),
        _ => bail!("{coin} 盘口为空"),
    }
}

// ---------------------------------------------------------------- WS

#[derive(Deserialize)]
struct Frame<'a> {
    channel: &'a str,
    #[serde(borrow, default)]
    data: Option<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct L2Book<'a> {
    coin: &'a str,
    time: i64,
    #[serde(borrow)]
    levels: Vec<Vec<Lv<'a>>>,
}
#[derive(Deserialize)]
struct Bbo<'a> {
    coin: &'a str,
    time: i64,
    bbo: Vec<Option<Lv<'a>>>,
}
#[derive(Deserialize)]
struct Lv<'a> {
    px: &'a str,
    sz: &'a str,
}

#[derive(Deserialize)]
struct ActiveCtx<'a> {
    coin: &'a str,
    #[serde(borrow)]
    ctx: Ctx<'a>,
}
#[derive(Deserialize)]
struct Ctx<'a> {
    funding: Option<&'a str>,
    #[serde(rename = "oraclePx")]
    oracle_px: Option<&'a str>,
    #[serde(rename = "markPx")]
    mark_px: Option<&'a str>,
    premium: Option<&'a str>,
    #[serde(rename = "openInterest")]
    open_interest: Option<&'a str>,
}

fn levels(v: &[Lv<'_>]) -> Vec<Level> {
    v.iter()
        .filter_map(|l| Some(Level { px: Px::parse(l.px)?, qty: Qty::parse(l.sz)? }))
        .collect()
}
fn f(s: Option<&str>) -> Option<f64> {
    s?.parse().ok()
}

pub struct HlFeedCfg {
    pub ws_url: String,
    /// (币名, 品种对序号)
    pub coins: Vec<(String, u16)>,
}

/// 从 REST 基地址推出 WebSocket 地址：`https://api.hyperliquid.xyz` → `wss://api.hyperliquid.xyz/ws`。
/// 网络预设里只存了 REST 地址；测试网和自定义网络同样按这个规则推。
pub fn ws_url_from_rest(rest: &str) -> String {
    let r = rest.trim().trim_end_matches('/').replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
    format!("{r}/ws")
}

/// 运行直到进程退出；断线自动重连。
pub async fn run_feed(cfg: HlFeedCfg, ctl: FeedCtl) {
    let mut attempt = 0u32;
    loop {
        let started = std::time::Instant::now();
        match session(&cfg, &ctl).await {
            Ok(()) => tracing::warn!("HL WS 正常结束，准备重连"),
            Err(e) => tracing::warn!(attempt, session_ms = started.elapsed().as_millis() as u64, "HL WS 断开: {e:#}"),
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

async fn session(cfg: &HlFeedCfg, ctl: &FeedCtl) -> Result<()> {
    let ws = moi_venue_api::ws_connect(&cfg.ws_url).await?;
    let (mut tx, mut rx) = ws.split();
    let idx: HashMap<&str, u16> = cfg.coins.iter().map(|(c, i)| (c.as_str(), *i)).collect();
    for (coin, _) in &cfg.coins {
        for sub in [
            serde_json::json!({"type":"l2Book","coin":coin}),
            serde_json::json!({"type":"bbo","coin":coin}),
            serde_json::json!({"type":"activeAssetCtx","coin":coin}),
        ] {
            tx.send(Message::text(serde_json::json!({"method":"subscribe","subscription":sub}).to_string())).await?;
        }
    }
    ctl.stats.connected.store(true, Ordering::Relaxed);
    ctl.emit(PAIR_NONE, moi_core::now_wall_ms(), None, Payload::Link(LinkState::Up)).await;
    tracing::info!("HL WS 已连接，订阅 {} 个币", cfg.coins.len());

    let mut ping = tokio::time::interval(Duration::from_secs(30));
    let mut last_rx = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_rx.elapsed() > Duration::from_secs(45) { bail!("45 秒无数据，重连"); }
                tx.send(Message::text(r#"{"method":"ping"}"#)).await?;
            }
            msg = rx.next() => {
                let Some(msg) = msg else { bail!("对端关闭") };
                match msg? {
                    Message::Text(t) => {
                        last_rx = std::time::Instant::now();
                        let now = ctl.on_frame(&t);
                        if handle(&t, now, &idx, ctl).await.is_err() {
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

/// 解析出的一条行情事件（与连接无关，回放与实盘共用）。
#[derive(Debug, Clone)]
pub struct Parsed {
    pub pair: u16,
    pub ts_exch_ms: Option<i64>,
    pub payload: Payload,
}

/// 把一帧 WebSocket 文本解析成行情事件；与本系统无关的频道返回 `Ok(None)`。
pub fn parse_frame(text: &str, idx: &HashMap<&str, u16>) -> Result<Option<Parsed>> {
    let fr: Frame = serde_json::from_str(text)?;
    match fr.channel {
        "l2Book" => {
            let d: L2Book = serde_json::from_str(fr.data.ok_or_else(|| anyhow!("无 data"))?.get())?;
            let Some(&pair) = idx.get(d.coin) else { return Ok(None) };
            if d.levels.len() != 2 {
                bail!("levels 长度异常");
            }
            Ok(Some(Parsed {
                pair,
                ts_exch_ms: Some(d.time),
                payload: Payload::BookSnapshot { bids: levels(&d.levels[0]), asks: levels(&d.levels[1]), nonce: None },
            }))
        }
        "bbo" => {
            let d: Bbo = serde_json::from_str(fr.data.ok_or_else(|| anyhow!("无 data"))?.get())?;
            let Some(&pair) = idx.get(d.coin) else { return Ok(None) };
            if d.bbo.len() != 2 { bail!("bbo 长度异常"); }
            let level = |v: &Option<Lv<'_>>| v.as_ref().and_then(|l| Some(Level { px: Px::parse(l.px)?, qty: Qty::parse(l.sz)? }));
            Ok(Some(Parsed { pair, ts_exch_ms: Some(d.time), payload: Payload::Bbo { bid: level(&d.bbo[0]), ask: level(&d.bbo[1]) } }))
        }
        "activeAssetCtx" => {
            let d: ActiveCtx = serde_json::from_str(fr.data.ok_or_else(|| anyhow!("无 data"))?.get())?;
            let Some(&pair) = idx.get(d.coin) else { return Ok(None) };
            let c = d.ctx;
            Ok(Some(Parsed {
                pair,
                ts_exch_ms: None,
                payload: Payload::Ctx(CtxUpdate {
                    oracle: f(c.oracle_px),
                    mark: f(c.mark_px),
                    // HL 的 funding 是小时费率（小数），×1e4 = bp/小时
                    funding_bp_h: f(c.funding).map(|x| x * 1e4),
                    premium: f(c.premium),
                    open_interest: f(c.open_interest),
                    index: None,
                }),
            }))
        }
        // pong / subscriptionResponse：只作活性证据与录制，不进引擎
        _ => Ok(None),
    }
}

async fn handle(text: &str, now: i64, idx: &HashMap<&str, u16>, ctl: &FeedCtl) -> Result<()> {
    if let Some(p) = parse_frame(text, idx)? {
        ctl.emit(p.pair, now, p.ts_exch_ms, p.payload).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bbo_frame_preserves_source_time_and_empty_side() {
        let idx = HashMap::from([("io:SNDK", 4)]);
        let v = json!({"channel":"bbo","data":{"coin":"io:SNDK","time":1794567600289_i64,
            "bbo":[{"px":"928.25","sz":"0.7043","n":1},null]}});
        let p = parse_frame(&v.to_string(), &idx).unwrap().unwrap();
        assert_eq!((p.pair, p.ts_exch_ms), (4, Some(1794567600289)));
        match p.payload {
            Payload::Bbo { bid, ask } => {
                assert_eq!(bid.unwrap().px, Px::parse("928.25").unwrap());
                assert_eq!(bid.unwrap().qty, Qty::parse("0.7043").unwrap());
                assert!(ask.is_none());
            }
            _ => panic!("不是 BBO"),
        }
    }

    /// 形状取自 2026-11 对真实接口的实测（主 dex 的 BTC、一个已下架市场、一个只有部分字段的市场）
    fn main_fixture() -> serde_json::Value {
        json!([
            {"universe": [
                {"szDecimals": 5, "name": "BTC", "maxLeverage": 40, "marginTableId": 56},
                {"szDecimals": 0, "name": "MATIC", "maxLeverage": 20, "marginTableId": 20, "isDelisted": true},
                {"szDecimals": 2, "name": "ETH", "maxLeverage": 25, "marginTableId": 55}
            ], "marginTables": []},
            [
                {"funding": "0.0000125", "openInterest": "41129.23344", "prevDayPx": "75794.0", "dayNtlVlm": "838088087.73", "premium": "-0.00025", "oraclePx": "75770.5", "markPx": "75748.7", "midPx": "75750.5", "impactPxs": ["75750.0", "75751.0"], "dayBaseVlm": "11046.4"},
                {"funding": "0.0", "openInterest": "0.0", "dayNtlVlm": "0.0", "oraclePx": "0.1", "markPx": "0.1", "midPx": null},
                {"funding": "-0.00001", "openInterest": "250000", "dayNtlVlm": "500000000", "oraclePx": "2233.9", "markPx": "2233.7", "midPx": "2233.75"}
            ]
        ])
    }

    #[test]
    fn main_dex_asset_ids_are_plain_indexes_and_delisted_is_flagged() {
        let s = parse_meta_and_ctxs(&main_fixture(), "", 0).unwrap();
        assert_eq!((s.dex.as_str(), s.dex_index, s.markets.len()), ("", 0, 3));
        let ids: Vec<(&str, u32, bool)> = s.markets.iter().map(|m| (m.coin.as_str(), m.asset_id, m.is_delisted)).collect();
        assert_eq!(ids, vec![("BTC", 0, false), ("MATIC", 1, true), ("ETH", 2, false)], "已下架的市场照样占着下标，ETH 的资产 ID 是 2");
        let btc = &s.markets[0];
        assert_eq!((btc.sz_decimals, btc.max_leverage), (5, 40));
        assert_eq!((btc.mark_px, btc.oracle_px, btc.mid_px), (Some(75748.7), Some(75770.5), Some(75750.5)));
        assert!((btc.funding_bp_h.unwrap() - 0.125).abs() < 1e-9, "小时资金费 ×1e4 = bp/小时");
        assert_eq!((btc.open_interest, btc.day_ntl_vlm.map(|v| v.round())), (Some(41129.23344), Some(838088088.0)));
        assert_eq!(s.markets[1].mid_px, None, "null 的 midPx 解析为 None");
    }

    #[test]
    fn hip3_dex_asset_ids_use_the_dex_offset() {
        let v = json!([
            {"universe": [
                {"szDecimals": 3, "name": "io:OAI", "maxLeverage": 6, "onlyIsolated": true, "marginMode": "strictIsolated", "growthMode": "enabled"},
                {"szDecimals": 4, "name": "io:SNDK", "maxLeverage": 15, "onlyIsolated": true, "marginMode": "noCross", "growthMode": "enabled"},
                {"szDecimals": 3, "name": "io:GOOGL", "maxLeverage": 25}
            ], "collateralToken": 0},
            [{"markPx": "100"}, {"markPx": "830.78", "oraclePx": "831.29"}, {"markPx": 278.3}]
        ]);
        let s = parse_meta_and_ctxs(&v, "io", 10).unwrap();
        assert_eq!(s.markets.iter().map(|m| m.asset_id).collect::<Vec<_>>(), vec![200_000, 200_001, 200_002]);
        let sndk = &s.markets[1];
        assert_eq!((sndk.margin_mode.as_deref(), sndk.only_isolated, sndk.growth_mode), (Some("noCross"), true, true));
        assert!(!s.markets[2].growth_mode);
        assert_eq!(s.markets[2].mark_px, Some(278.3), "数字形式的价格也能解析");
        assert_eq!(s.markets[2].funding_bp_h, None);
    }

    #[test]
    fn meta_without_ctxs_still_parses() {
        let v = json!([{"universe": [{"szDecimals": 1, "name": "X", "maxLeverage": 3}]}]);
        let s = parse_meta_and_ctxs(&v, "", 0).unwrap();
        assert_eq!((s.markets.len(), s.markets[0].mark_px), (1, None));
        assert!(parse_meta_and_ctxs(&json!({"x": 1}), "", 0).is_err());
    }

    #[test]
    fn ws_url_follows_the_rest_url() {
        assert_eq!(ws_url_from_rest("https://api.hyperliquid.xyz"), "wss://api.hyperliquid.xyz/ws");
        assert_eq!(ws_url_from_rest(" https://api.hyperliquid-testnet.xyz/ "), "wss://api.hyperliquid-testnet.xyz/ws");
        assert_eq!(ws_url_from_rest("http://127.0.0.1:9000"), "ws://127.0.0.1:9000/ws");
    }

    #[test]
    fn perp_dexs_skip_the_null_main_entry_and_keep_array_indexes() {
        let v = json!([null, {"name": "xyz", "fullName": "XYZ", "deployer": "0x1"}, {"name": "flx", "fullName": "Felix Exchange"}, {"name": "io"}]);
        let d = parse_perp_dexs(&v).unwrap();
        assert_eq!(d.iter().map(|x| (x.index, x.name.as_str(), x.full_name.as_str())).collect::<Vec<_>>(), vec![(1, "xyz", "XYZ"), (2, "flx", "Felix Exchange"), (3, "io", "")]);
        assert!(parse_perp_dexs(&json!({})).is_err());
    }
}
