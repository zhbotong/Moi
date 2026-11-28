//! moi-catalog：市场目录的逻辑层。
//!
//! - 从两个交易所抓市场并映射成统一记录（`fetch_source`）；
//! - 归一化标的名、生成**匹配建议**（`suggest`）、算价差与共同下单限制、判断匹配对的健康状态。
//!
//! 铁律（沿用 Top）：**严禁按名字自动匹配**。这里的建议只是候选，是否成对永远由用户确认；
//! 实测同名但不是同一标的的很多（HL 主 dex 的 `AI` 比 Lighter 贵 3.5 倍），所以价差校验是必须的。

use anyhow::{anyhow, Result};
use moi_store::{MarketView, NewMarket, PairView, SourceRow};
use moi_venue_api::{VenueMarket, VenueRegistry};
use moi_venue_hl::HlMarketInfo;
use moi_venue_lighter::LtMarketDetail;
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// 两边价差默认阈值（bp）：Top 的启动校验用 300bp（3%）
pub const DEFAULT_DEVIATION_BP: f64 = 300.0;
/// Hyperliquid 的最小下单名义额（美元，设计文档 A.2）
pub const MIN_NOTIONAL_USD: f64 = 10.0;

// ---------------------------------------------------------------- 归一化

/// 只用来生成**建议**的别名（HL 的名字 → Lighter 的名字）。实测核对过价格（2026-11）：
/// `xyz:GOLD` ≈ Lighter `XAU`、`xyz:SILVER` ≈ `XAG`。
/// 注意 `xyz:SP500`（指数，约 7382）**不是** Lighter 的 `SPY`（ETF，约 737），所以不能当别名。
const ALIASES: &[(&str, &str)] = &[("GOLD", "XAU"), ("SILVER", "XAG")];

/// 去掉 `dex:` 前缀与 `/USDG` 之类的计价后缀，转大写（不查别名）
pub fn bare_name(name: &str) -> String {
    let n = name.rsplit(':').next().unwrap_or(name);
    let n = n.split('/').next().unwrap_or(n);
    n.trim().to_uppercase()
}

/// 归一化后的标的名：`io:NVDA` → `NVDA`，`xyz:GOLD` → `XAU`
pub fn normalize_base(name: &str) -> String {
    let u = bare_name(name);
    ALIASES.iter().find(|(a, _)| *a == u).map(|(_, b)| b.to_string()).unwrap_or(u)
}

// ---------------------------------------------------------------- 价差

/// `1e4 · ln(a / b)`：正值表示 a 比 b 贵。任一价格非正返回 None。
pub fn deviation_bp(a: f64, b: f64) -> Option<f64> {
    (a > 0.0 && b > 0.0 && a.is_finite() && b.is_finite()).then(|| 1e4 * (a / b).ln())
}

/// 最近一次同步的标记价算出的价差（HL 相对 Lighter）
pub fn current_deviation_bp(hl: &MarketView, lt: &MarketView) -> Option<f64> {
    deviation_bp(hl.mark_px?, lt.mark_px?)
}

/// 一次价差校验用到的价格
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DeviationCheck {
    pub dev_bp: f64,
    /// `mid`（两边实时中间价）或 `mark`（最近一次同步的标记价）
    pub basis: &'static str,
    pub hl_px: f64,
    pub lt_px: f64,
}

/// 优先用两边的实时中间价；任何一边取不到就整体退回标记价（不混用）；都没有则 None。
pub fn choose_prices(live_hl: Option<f64>, live_lt: Option<f64>, hl: &MarketView, lt: &MarketView) -> Option<DeviationCheck> {
    let pick = |a: Option<f64>, b: Option<f64>, basis: &'static str| -> Option<DeviationCheck> {
        let (a, b) = (a.filter(|v| *v > 0.0)?, b.filter(|v| *v > 0.0)?);
        Some(DeviationCheck { dev_bp: deviation_bp(a, b)?, basis, hl_px: a, lt_px: b })
    };
    pick(live_hl, live_lt, "mid").or_else(|| pick(hl.mark_px, lt.mark_px, "mark"))
}

async fn fetch_mid_one(registry: &VenueRegistry, http: &reqwest::Client, m: &MarketView, t: Duration) -> Option<f64> {
    let plugin = registry.get(&m.exchange)?;
    tokio::time::timeout(t, plugin.fetch_mid(http, &m.rest_url, &m.ext_id, &m.symbol)).await.ok().and_then(|r| r.ok())
}

/// 通过插件注册表实时取两腿的中间价（各 8 秒超时，失败为 None）。
pub async fn live_mids_via(registry: &VenueRegistry, http: &reqwest::Client, leg_a: &MarketView, leg_b: &MarketView) -> (Option<f64>, Option<f64>) {
    let t = Duration::from_secs(8);
    tokio::join!(fetch_mid_one(registry, http, leg_a, t), fetch_mid_one(registry, http, leg_b, t))
}

/// 实时取两边的中间价（各 8 秒超时，失败为 None）。HL 用 `l2Book`，Lighter 用 `orderBookOrders`。
pub async fn live_mids(http: &reqwest::Client, hl: &MarketView, lt: &MarketView) -> (Option<f64>, Option<f64>) {
    let t = Duration::from_secs(8);
    let hl_fut = async { tokio::time::timeout(t, moi_venue_hl::fetch_mid(http, &hl.rest_url, &hl.symbol)).await.ok().and_then(|r| r.ok()) };
    let lt_fut = async {
        let id: u32 = lt.ext_id.parse().ok()?;
        tokio::time::timeout(t, moi_venue_lighter::fetch_mid(http, &lt.rest_url, id)).await.ok().and_then(|r| r.ok())
    };
    tokio::join!(hl_fut, lt_fut)
}

// ---------------------------------------------------------------- 共同下单限制

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairLimits {
    /// 共同数量步长 = 两边精度中较粗者
    pub qty_step: f64,
    /// 步长对应的小数位数
    pub step_decimals: u32,
    /// 有效最小数量（向上取到步长）；缺少价格又没有最小基础数量时为 None
    pub min_qty: Option<f64>,
    pub min_notional_usd: f64,
    /// 杠杆上限 = 两边较小者
    pub max_leverage: Option<f64>,
}

fn round_to(x: f64, decimals: u32) -> f64 {
    let k = 10f64.powi(decimals as i32);
    (x * k).round() / k
}

/// 设计文档 A.2：有效最小数量 = `max(两边 min_base, 最小名义额 / 价格)`，再向上取到共同步长。
/// `ref_px` 是估算用的参考价（没给就用 Lighter / HL 的标记价）。
pub fn pair_limits(hl: &MarketView, lt: &MarketView, ref_px: Option<f64>) -> PairLimits {
    let step_decimals = hl.size_decimals.min(lt.size_decimals);
    let qty_step = 10f64.powi(-(step_decimals as i32));
    let min_notional = MIN_NOTIONAL_USD.max(hl.min_quote.unwrap_or(0.0)).max(lt.min_quote.unwrap_or(0.0));
    let px = ref_px.or(lt.mark_px).or(hl.mark_px).filter(|p| *p > 0.0);
    let need = hl.min_base.unwrap_or(0.0).max(lt.min_base.unwrap_or(0.0)).max(px.map_or(0.0, |p| min_notional / p));
    let min_qty = (need > 0.0).then(|| round_to(((need / qty_step) - 1e-9).ceil().max(1.0) * qty_step, step_decimals));
    let max_leverage = match (hl.max_leverage, lt.max_leverage) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    PairLimits { qty_step, step_decimals, min_qty, min_notional_usd: min_notional, max_leverage }
}

// ---------------------------------------------------------------- 匹配建议

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// 去掉 dex 前缀后名字相同
    SameName,
    /// 经别名表对上（例如 GOLD ↔ XAU）
    Alias,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub lt_market_id: i64,
    pub hl_market_id: i64,
    pub reason: Reason,
    /// HL 相对 Lighter 的价差（标记价）；缺价格时为 None
    pub dev_bp: Option<f64>,
    /// 价差在阈值内；缺价格时为 None
    pub price_ok: Option<bool>,
    pub already_paired: bool,
}

/// 为每个 Lighter 市场找候选 HL 市场。只考虑**可交易**的市场；同名的多个 dex 并列给出，按 |价差| 升序（缺价格的排最后）。
pub fn suggest(hl: &[MarketView], lt: &[MarketView], paired: &HashSet<(i64, i64)>, threshold_bp: f64) -> Vec<Suggestion> {
    let mut by_base: HashMap<&str, Vec<&MarketView>> = HashMap::new();
    for m in hl.iter().filter(|m| m.tradable()) {
        by_base.entry(m.base.as_str()).or_default().push(m);
    }
    let mut lts: Vec<&MarketView> = lt.iter().filter(|m| m.tradable()).collect();
    lts.sort_by(|a, b| a.symbol.cmp(&b.symbol).then(a.id.cmp(&b.id)));
    let mut out = Vec::new();
    for l in lts {
        let Some(cands) = by_base.get(l.base.as_str()) else { continue };
        let mut rows: Vec<Suggestion> = cands
            .iter()
            .map(|h| {
                let dev = current_deviation_bp(h, l);
                Suggestion {
                    lt_market_id: l.id,
                    hl_market_id: h.id,
                    reason: if bare_name(&h.symbol) == bare_name(&l.symbol) { Reason::SameName } else { Reason::Alias },
                    dev_bp: dev,
                    price_ok: dev.map(|d| d.abs() <= threshold_bp),
                    already_paired: paired.contains(&(h.id, l.id)),
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            let key = |s: &Suggestion| s.dev_bp.map_or(f64::INFINITY, f64::abs);
            key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal).then(a.hl_market_id.cmp(&b.hl_market_id))
        });
        out.extend(rows);
    }
    out
}

// ---------------------------------------------------------------- 健康状态

#[derive(Debug, Clone, Copy)]
pub struct HealthCfg {
    pub deviation_bp: f64,
    /// 数据源超过这么久没同步成功就提示
    pub stale_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Health {
    /// `ok` / `warn` / `bad`
    pub level: &'static str,
    pub reasons: Vec<String>,
}

fn market_problem(side: &str, m: &MarketView) -> Option<String> {
    if !m.active {
        Some(format!("{side} 市场已从最新同步里消失"))
    } else if m.status == "delisted" {
        Some(format!("{side} 市场已下架"))
    } else if m.status != "active" {
        Some(format!("{side} 市场状态为 {}", m.status))
    } else {
        None
    }
}

fn venue_display_name(exchange: &str) -> &str {
    match exchange {
        "hyperliquid" => "Hyperliquid",
        "lighter" => "Lighter",
        other => other,
    }
}

/// 一对的健康状态：两边任何一个不可交易 → `bad`；价差超阈值、数据源停用 / 太久没同步 → `warn`。
pub fn health(p: &PairView, now_ms: i64, cfg: &HealthCfg) -> Health {
    let mut bad = Vec::new();
    let mut warn = Vec::new();
    let name_a = venue_display_name(&p.hl.exchange);
    let name_b = venue_display_name(&p.lt.exchange);
    bad.extend(market_problem(name_a, &p.hl));
    bad.extend(market_problem(name_b, &p.lt));
    if let Some(d) = current_deviation_bp(&p.hl, &p.lt) {
        if d.abs() > cfg.deviation_bp {
            warn.push(format!("两边标记价相差 {:.0}bp，超过 {:.0}bp 阈值", d.abs(), cfg.deviation_bp));
        }
    }
    for (side, m) in [(name_a, &p.hl), (name_b, &p.lt)] {
        if !m.source_enabled {
            warn.push(format!("{side} 数据源已停用，价格不再更新"));
        } else {
            match m.source_last_sync_at {
                None => warn.push(format!("{side} 数据源还没有同步过")),
                Some(t) if now_ms - t > cfg.stale_ms => warn.push(format!("{side} 数据源已 {} 分钟没有同步", (now_ms - t) / 60_000)),
                _ => {}
            }
        }
    }
    let level = if !bad.is_empty() {
        "bad"
    } else if !warn.is_empty() {
        "warn"
    } else {
        "ok"
    };
    bad.extend(warn);
    Health { level, reasons: bad }
}

// ---------------------------------------------------------------- 抓取

/// Hyperliquid 的最小下单名义额没有 `min_base`，只有这条全局规则
fn map_hl(m: &HlMarketInfo, dex: &str) -> NewMarket {
    NewMarket {
        ext_id: m.coin.clone(),
        symbol: m.coin.clone(),
        base: normalize_base(&m.coin),
        status: if m.is_delisted { "delisted".into() } else { "active".into() },
        size_decimals: m.sz_decimals,
        price_decimals: None,
        min_base: None,
        min_quote: Some(MIN_NOTIONAL_USD),
        max_leverage: (m.max_leverage > 0).then_some(m.max_leverage as f64),
        mark_px: m.mark_px,
        index_px: m.oracle_px,
        funding_bp_h: m.funding_bp_h,
        open_interest: m.open_interest,
        day_ntl_vlm: m.day_ntl_vlm,
        extra_json: json!({
            "asset_id": m.asset_id, "meta_index": m.meta_index, "dex": dex, "margin_mode": m.margin_mode,
            "only_isolated": m.only_isolated, "growth_mode": m.growth_mode, "mid_px": m.mid_px,
        })
        .to_string(),
    }
}

fn map_lt(m: &LtMarketDetail) -> NewMarket {
    let status = if m.is_frozen && m.status == "active" { "frozen".to_string() } else { m.status.clone() };
    NewMarket {
        ext_id: m.market_id.to_string(),
        symbol: m.symbol.clone(),
        base: normalize_base(&m.symbol),
        status,
        size_decimals: m.size_decimals,
        price_decimals: Some(m.price_decimals),
        min_base: Some(m.min_base_amount).filter(|v| *v > 0.0),
        min_quote: Some(m.min_quote_amount).filter(|v| *v > 0.0),
        max_leverage: m.max_leverage,
        mark_px: m.mark_px,
        index_px: m.index_px,
        funding_bp_h: None,
        open_interest: m.open_interest,
        day_ntl_vlm: m.daily_quote_volume,
        extra_json: json!({ "market_id": m.market_id, "taker_fee": m.taker_fee, "maker_fee": m.maker_fee, "last_trade_px": m.last_trade_px, "maintenance_margin": m.maintenance_margin }).to_string(),
    }
}

fn map_venue_market(m: VenueMarket) -> NewMarket {
    let base = normalize_base(&m.symbol);
    NewMarket {
        ext_id: m.ext_id,
        symbol: m.symbol,
        base,
        status: m.status,
        size_decimals: m.size_decimals,
        price_decimals: m.price_decimals,
        min_base: m.min_base,
        min_quote: m.min_quote,
        max_leverage: m.max_leverage,
        mark_px: m.mark_px,
        index_px: m.index_px,
        funding_bp_h: m.funding_bp_h,
        open_interest: m.open_interest,
        day_ntl_vlm: m.day_ntl_vlm,
        extra_json: m.extra_json,
    }
}

/// 通过插件注册表抓一个数据源的全部永续市场（只读、公开接口）
pub async fn fetch_source_via(registry: &VenueRegistry, http: &reqwest::Client, s: &SourceRow) -> Result<Vec<NewMarket>> {
    let plugin = registry.get(&s.exchange).ok_or_else(|| anyhow!("不支持的交易所 {}", s.exchange))?;
    let markets = plugin.fetch_markets(http, &s.rest_url, &s.dex).await?;
    Ok(markets.into_iter().map(map_venue_market).collect())
}

/// 抓一个数据源的全部永续市场（只读、公开接口，兼容无注册表调用方）
pub async fn fetch_source(http: &reqwest::Client, s: &SourceRow) -> Result<Vec<NewMarket>> {
    match s.exchange.as_str() {
        "hyperliquid" => {
            let set = moi_venue_hl::fetch_markets(http, &s.rest_url, &s.dex).await?;
            Ok(set.markets.iter().map(|m| map_hl(m, &s.dex)).collect())
        }
        "lighter" => Ok(moi_venue_lighter::fetch_perp_details(http, &s.rest_url).await?.iter().map(map_lt).collect()),
        other => Err(anyhow!("不支持的交易所 {other}")),
    }
}

/// 从 `extra_json` 里取 Hyperliquid 的资产 ID
pub fn hl_asset_id(m: &MarketView) -> Option<u32> {
    serde_json::from_str::<serde_json::Value>(&m.extra_json).ok()?.get("asset_id")?.as_u64().map(|v| v as u32)
}

/// 只有目录明确给出 `onlyIsolated = false`，且没有 `noCross` / `strictIsolated`，才允许向 HIP-3 发全仓设置。
pub fn hl_cross_supported(m: &MarketView) -> bool {
    let Ok(extra) = serde_json::from_str::<serde_json::Value>(&m.extra_json) else { return false };
    extra.get("only_isolated").and_then(|v| v.as_bool()) == Some(false)
        && !matches!(extra.get("margin_mode").and_then(|v| v.as_str()), Some("strictIsolated" | "noCross"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_store::PairRow;

    #[allow(clippy::too_many_arguments)]
    fn mv(id: i64, exchange: &str, symbol: &str, size_dec: u32, mark: Option<f64>) -> MarketView {
        MarketView {
            id,
            source_id: if exchange == "hyperliquid" { 1 } else { 2 },
            ext_id: symbol.to_string(),
            symbol: symbol.to_string(),
            base: normalize_base(symbol),
            kind: "perp".into(),
            status: "active".into(),
            active: true,
            size_decimals: size_dec,
            price_decimals: None,
            min_base: None,
            min_quote: None,
            max_leverage: None,
            mark_px: mark,
            index_px: None,
            funding_bp_h: None,
            open_interest: None,
            day_ntl_vlm: None,
            extra_json: "{}".into(),
            first_seen: 1,
            last_seen: 1,
            updated_at: 1,
            exchange: exchange.into(),
            network: "mainnet".into(),
            dex: String::new(),
            source_label: "s".into(),
            source_enabled: true,
            source_last_sync_at: Some(1_000_000),
            pair_count: 0,
            rest_url: "http://x".into(),
        }
    }
    fn hl(id: i64, sym: &str, mark: f64) -> MarketView {
        mv(id, "hyperliquid", sym, 3, Some(mark))
    }
    fn lt(id: i64, sym: &str, mark: f64) -> MarketView {
        mv(id, "lighter", sym, 4, Some(mark))
    }

    #[test]
    fn hip3_cross_requires_explicit_catalog_support() {
        let mut m = hl(1, "io:SNDK", 100.0);
        assert!(!hl_cross_supported(&m));
        m.extra_json = r#"{"only_isolated":true,"margin_mode":"noCross"}"#.into();
        assert!(!hl_cross_supported(&m));
        m.extra_json = r#"{"only_isolated":false,"margin_mode":"strictIsolated"}"#.into();
        assert!(!hl_cross_supported(&m));
        m.extra_json = r#"{"only_isolated":false}"#.into();
        assert!(hl_cross_supported(&m));
        m.extra_json = r#"{"only_isolated":false,"margin_mode":"normal"}"#.into();
        assert!(hl_cross_supported(&m));
    }

    #[test]
    fn normalize_strips_dex_quote_and_applies_only_the_two_known_aliases() {
        assert_eq!(normalize_base("io:NVDA"), "NVDA");
        assert_eq!(normalize_base("xyz:nvda"), "NVDA");
        assert_eq!(normalize_base("BTC"), "BTC");
        assert_eq!(normalize_base("AAPL/USDG"), "AAPL");
        assert_eq!(normalize_base("xyz:GOLD"), "XAU");
        assert_eq!(normalize_base("km:SILVER"), "XAG");
        assert_eq!(bare_name("xyz:GOLD"), "GOLD", "bare_name 不查别名");
        // 名字像但不是同一标的：不能被归一化成同一个（设计文档的 SKHX / SKHY 例子）
        assert_ne!(normalize_base("io:SKHX"), normalize_base("SKHY"));
        assert_ne!(normalize_base("xyz:SP500"), normalize_base("SPY"), "指数不是 ETF");
    }

    #[test]
    fn deviation_is_signed_log_bp_and_rejects_bad_prices() {
        assert!((deviation_bp(187.73, 187.91).unwrap() - (-9.58)).abs() < 0.01);
        assert!(deviation_bp(110.0, 100.0).unwrap() > 0.0, "正值 = 第一个更贵");
        assert_eq!(deviation_bp(100.0, 100.0), Some(0.0));
        assert_eq!(deviation_bp(0.0, 1.0), None);
        assert_eq!(deviation_bp(1.0, -1.0), None);
        assert_eq!(deviation_bp(f64::NAN, 1.0), None);
        // 实测：主 dex 的 AI 比 Lighter 贵 3.47 倍 ≈ 12400bp，远超 300bp
        assert!(deviation_bp(0.12555, 0.03619).unwrap() > 10_000.0);
    }

    #[test]
    fn choose_prices_prefers_live_mids_and_never_mixes_bases() {
        let (h, l) = (hl(1, "io:NVDA", 187.7), lt(2, "NVDA", 187.9));
        let c = choose_prices(Some(188.0), Some(187.9), &h, &l).unwrap();
        assert_eq!((c.basis, c.hl_px, c.lt_px), ("mid", 188.0, 187.9));
        let c = choose_prices(Some(188.0), None, &h, &l).unwrap();
        assert_eq!((c.basis, c.hl_px, c.lt_px), ("mark", 187.7, 187.9), "只有一边有实时价：整体退回标记价，不混用");
        let c = choose_prices(None, None, &h, &l).unwrap();
        assert_eq!(c.basis, "mark");
        let no_px = mv(3, "lighter", "X", 3, None);
        assert!(choose_prices(None, None, &h, &no_px).is_none());
        assert!(choose_prices(Some(0.0), Some(1.0), &h, &no_px).is_none(), "0 不是有效价格");
    }

    #[test]
    fn pair_limits_follow_the_design_doc_nvda_example() {
        // 设计文档 A.2：NVDA 两边精度 3 / 4 位 → 共同步长 0.001；Lighter min_base 0.04、最小名义额 $10
        let h = hl(1, "io:NVDA", 187.7);
        let mut l = lt(2, "NVDA", 187.9);
        l.min_base = Some(0.04);
        l.min_quote = Some(10.0);
        l.max_leverage = Some(20.0);
        let mut h2 = h.clone();
        h2.max_leverage = Some(25.0);
        let p = pair_limits(&h2, &l, None);
        assert_eq!((p.qty_step, p.step_decimals, p.min_notional_usd, p.max_leverage), (0.001, 3, 10.0, Some(20.0)));
        assert_eq!(p.min_qty, Some(0.054), "max(0.04, 10/187.9=0.0532) 向上取到 0.001");
        // 价格很高：名义额约束不起作用，用 min_base
        let mut l2 = l.clone();
        l2.mark_px = Some(1000.0);
        assert_eq!(pair_limits(&h2, &l2, None).min_qty, Some(0.04));
        // 显式参考价优先
        assert_eq!(pair_limits(&h2, &l, Some(10.0)).min_qty, Some(1.0));
        // 什么约束都没有 → None
        let (a, b) = (mv(1, "hyperliquid", "A", 2, None), mv(2, "lighter", "A", 2, None));
        let p = pair_limits(&a, &b, None);
        assert_eq!((p.min_qty, p.qty_step, p.max_leverage), (None, 0.01, None));
    }

    #[test]
    fn suggestions_list_same_name_across_dexes_sorted_by_deviation() {
        let hls = vec![hl(1, "io:NVDA", 187.7), hl(2, "km:NVDA", 211.0), hl(3, "xyz:NVDA", 187.72), hl(4, "io:AAPL", 342.4), hl(5, "xyz:GOLD", 4074.2), hl(6, "AI", 0.1255), hl(7, "xyz:SP500", 7382.0)];
        let lts = vec![lt(10, "NVDA", 187.91), lt(11, "AAPL", 342.48), lt(12, "XAU", 4072.9), lt(13, "AI", 0.03619), lt(14, "SPY", 736.9), lt(15, "NOPE", 1.0)];
        let paired: HashSet<(i64, i64)> = [(1, 10)].into_iter().collect();
        let s = suggest(&hls, &lts, &paired, 300.0);

        let nv: Vec<(i64, Option<bool>, bool)> = s.iter().filter(|x| x.lt_market_id == 10).map(|x| (x.hl_market_id, x.price_ok, x.already_paired)).collect();
        assert_eq!(nv, vec![(3, Some(true), false), (1, Some(true), true), (2, Some(false), false)], "xyz 最接近，已配过的标出，km 偏差大排最后");
        assert!(s.iter().all(|x| x.lt_market_id != 14 && x.lt_market_id != 15), "SPY 与 SP500 不是同名，没有候选");
        let gold = s.iter().find(|x| x.lt_market_id == 12).unwrap();
        assert_eq!((gold.hl_market_id, gold.reason, gold.price_ok), (5, Reason::Alias, Some(true)), "GOLD ↔ XAU 是别名建议");
        let ai = s.iter().find(|x| x.lt_market_id == 13).unwrap();
        assert_eq!((ai.reason, ai.price_ok), (Reason::SameName, Some(false)), "同名但价差巨大：仍然列出，但标记为价差异常");
        assert!(ai.dev_bp.unwrap() > 10_000.0);
        let aapl = s.iter().find(|x| x.lt_market_id == 11).unwrap();
        assert_eq!(aapl.reason, Reason::SameName);
    }

    #[test]
    fn suggestions_skip_untradable_markets_and_tolerate_missing_prices() {
        let mut dead = hl(1, "io:NVDA", 187.7);
        dead.status = "delisted".into();
        let mut gone = hl(2, "xyz:NVDA", 187.7);
        gone.active = false;
        let no_px = mv(3, "hyperliquid", "km:NVDA", 3, None);
        let ok = hl(4, "cash:NVDA", 188.0);
        let s = suggest(&[dead, gone, no_px, ok], &[lt(10, "NVDA", 187.9)], &HashSet::new(), 300.0);
        assert_eq!(s.iter().map(|x| (x.hl_market_id, x.price_ok)).collect::<Vec<_>>(), vec![(4, Some(true)), (3, None)], "已下架 / 已消失的不出建议；缺价格的排最后且 price_ok = None");
    }

    fn pair_of(hl: MarketView, lt: MarketView) -> PairView {
        PairView {
            pair: PairRow { id: 1, symbol: "NVDA".into(), hl_market_id: hl.id, lt_market_id: lt.id, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false, created_at: 1, updated_at: 1 },
            hl,
            lt,
        }
    }
    const CFG: HealthCfg = HealthCfg { deviation_bp: 300.0, stale_ms: 2 * 3_600_000 };
    const NOW: i64 = 1_000_000 + 60_000;

    #[test]
    fn health_levels_and_reasons() {
        let p = pair_of(hl(1, "io:NVDA", 187.7), lt(2, "NVDA", 187.9));
        assert_eq!(health(&p, NOW, &CFG), Health { level: "ok", reasons: vec![] });

        // 价差超阈值 → warn
        let p = pair_of(hl(1, "km:NVDA", 211.0), lt(2, "NVDA", 187.9));
        let h = health(&p, NOW, &CFG);
        assert_eq!(h.level, "warn");
        assert!(h.reasons[0].contains("超过 300bp"), "{:?}", h.reasons);

        // 数据源太久没同步 / 被停用 → warn
        let p = pair_of(hl(1, "io:NVDA", 187.7), lt(2, "NVDA", 187.9));
        let h = health(&p, 1_000_000 + 3 * 3_600_000, &CFG);
        assert_eq!(h.level, "warn");
        assert!(h.reasons.iter().any(|r| r.contains("分钟没有同步")));
        let mut off = p.clone();
        off.lt.source_enabled = false;
        assert!(health(&off, NOW, &CFG).reasons[0].contains("数据源已停用"));
        let mut never = p.clone();
        never.hl.source_last_sync_at = None;
        assert!(health(&never, NOW, &CFG).reasons[0].contains("还没有同步过"));

        // 下架 / 消失 / 冻结 → bad，且排在 warn 原因前面
        let mut d = p.clone();
        d.hl.status = "delisted".into();
        d.lt.source_enabled = false;
        let h = health(&d, NOW, &CFG);
        assert_eq!(h.level, "bad");
        assert!(h.reasons[0].contains("Hyperliquid 市场已下架") && h.reasons.len() == 2);
        let mut g = p.clone();
        g.lt.active = false;
        assert!(health(&g, NOW, &CFG).reasons[0].contains("Lighter 市场已从最新同步里消失"));
        let mut f = p;
        f.lt.status = "frozen".into();
        assert!(health(&f, NOW, &CFG).reasons[0].contains("状态为 frozen"));
    }

    #[test]
    fn sdk_records_map_to_unified_markets() {
        let h = map_hl(
            &HlMarketInfo {
                coin: "io:NVDA".into(),
                meta_index: 14,
                asset_id: 210014,
                sz_decimals: 3,
                max_leverage: 25,
                only_isolated: true,
                margin_mode: Some("strictIsolated".into()),
                growth_mode: true,
                is_delisted: false,
                mark_px: Some(187.7),
                oracle_px: Some(187.8),
                mid_px: Some(187.75),
                funding_bp_h: Some(0.5),
                open_interest: Some(1000.0),
                day_ntl_vlm: Some(1e6),
            },
            "io",
        );
        assert_eq!((h.ext_id.as_str(), h.base.as_str(), h.status.as_str(), h.size_decimals, h.max_leverage), ("io:NVDA", "NVDA", "active", 3, Some(25.0)));
        assert_eq!((h.min_quote, h.index_px, h.price_decimals, h.min_base), (Some(10.0), Some(187.8), None, None));
        let extra: serde_json::Value = serde_json::from_str(&h.extra_json).unwrap();
        assert_eq!((extra["asset_id"].as_u64(), extra["growth_mode"].as_bool(), extra["dex"].as_str()), (Some(210014), Some(true), Some("io")));

        let delisted = HlMarketInfo { coin: "MATIC".into(), is_delisted: true, ..dummy_hl() };
        assert_eq!(map_hl(&delisted, "").status, "delisted");

        let l = map_lt(&LtMarketDetail {
            symbol: "NVDA".into(),
            market_id: 15,
            status: "active".into(),
            is_frozen: false,
            size_decimals: 4,
            price_decimals: 2,
            min_base_amount: 0.04,
            min_quote_amount: 10.0,
            taker_fee: 0.0,
            maker_fee: 0.0,
            max_leverage: Some(20.0),
            maintenance_margin: Some(0.03),
            mark_px: Some(187.9),
            index_px: Some(187.94),
            last_trade_px: Some(187.8),
            open_interest: Some(5.0),
            daily_quote_volume: Some(2.3e7),
        });
        assert_eq!((l.ext_id.as_str(), l.base.as_str(), l.price_decimals, l.min_base, l.min_quote), ("15", "NVDA", Some(2), Some(0.04), Some(10.0)));
        let mut fr = LtMarketDetail { is_frozen: true, ..dummy_lt() };
        assert_eq!(map_lt(&fr).status, "frozen");
        fr.status = "inactive".into();
        assert_eq!(map_lt(&fr).status, "inactive", "交易所自己给的状态原样保留");
    }

    fn dummy_hl() -> HlMarketInfo {
        HlMarketInfo { coin: "X".into(), meta_index: 0, asset_id: 0, sz_decimals: 0, max_leverage: 0, only_isolated: false, margin_mode: None, growth_mode: false, is_delisted: false, mark_px: None, oracle_px: None, mid_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None }
    }
    fn dummy_lt() -> LtMarketDetail {
        LtMarketDetail { symbol: "X".into(), market_id: 1, status: "active".into(), is_frozen: false, size_decimals: 0, price_decimals: 0, min_base_amount: 0.0, min_quote_amount: 0.0, taker_fee: 0.0, maker_fee: 0.0, max_leverage: None, maintenance_margin: None, mark_px: None, index_px: None, last_trade_px: None, open_interest: None, daily_quote_volume: None }
    }

    #[test]
    fn asset_id_comes_from_extra_json() {
        let mut m = hl(1, "io:NVDA", 1.0);
        assert_eq!(hl_asset_id(&m), None);
        m.extra_json = r#"{"asset_id":210014}"#.into();
        assert_eq!(hl_asset_id(&m), Some(210014));
    }
}
