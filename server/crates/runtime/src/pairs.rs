//! 从 Moi 里已确认的匹配对（`market_pairs` + 两边的 `markets`）构造引擎要的品种映射。
//!
//! Top 的品种映射是手写在配置里的白名单，启动时再和交易所元数据核对；在 Moi 里这份白名单就是「市场目录」里
//! 用户逐个确认过的匹配对，元数据（精度、最小量、杠杆）来自最近一次目录同步，所以这里只做转换，不再重新匹配。
//! 铁律不变：**永远不按名字自动匹配**——能进引擎的只有 `market_pairs` 里存在的对。

use crate::hub::PairSub;
use moi_catalog::{hl_asset_id, hl_cross_supported, pair_limits};
use moi_core::PairCfg;
use moi_store::PairView;
use moi_strategy::{PairMeta, SessionKind};

/// 一个匹配对的默认时段类型：HL 侧是 HIP-3 dex（美股永续等）→ 按美股时段；主 dex（币种）→ 全天候。
pub fn default_session_kind(p: &PairView) -> SessionKind {
    if p.hl.dex.is_empty() && !p.hl.ext_id.contains(':') {
        SessionKind::Continuous
    } else {
        SessionKind::Nyse
    }
}

/// 构造好的、可以交给引擎和 hub 的一对
#[derive(Clone, Debug)]
pub struct BuiltPair {
    pub market_pair_id: i64,
    pub cfg: PairCfg,
    pub meta: PairMeta,
    pub hl_rest: String,
    pub lt_rest: String,
    pub lt_market: u32,
}

impl BuiltPair {
    /// 给 hub 的订阅描述；`local` 是它在引擎里的下标
    pub fn sub(&self, local: u16) -> PairSub {
        PairSub { local, hl_rest: self.hl_rest.clone(), hl_coin: self.cfg.hl_coin.clone(), lt_rest: self.lt_rest.clone(), lt_market: self.lt_market }
    }
}

/// 交易所没给维持保证金率时的估计：最大杠杆下初始保证金的一半（Hyperliquid 的规则：维持保证金 = 1 / (2 × 最大杠杆)）
fn half_initial(max_leverage: Option<f64>) -> Option<f64> {
    max_leverage.filter(|l| *l > 0.0).map(|l| 0.5 / l)
}

pub fn build_pair(p: &PairView, kind: SessionKind) -> Result<BuiltPair, String> {
    let lt_market: u32 = p.lt.ext_id.parse().map_err(|_| format!("Lighter 市场编号「{}」不是数字", p.lt.ext_id))?;
    let limits = pair_limits(&p.hl, &p.lt, None);
    let hl_extra = serde_json::from_str::<serde_json::Value>(&p.hl.extra_json).unwrap_or_default();
    let growth = hl_extra.get("growth_mode").and_then(|v| v.as_bool()).unwrap_or(false);
    // 能不能交易：匹配对本身要启用，两边都要是“可交易”。不满足不是错误——页面上看得到原因，引擎的 MAPPING 检查会挡住开仓。
    let mut why: Vec<String> = Vec::new();
    if p.pair.state != "active" {
        let state = match p.pair.state.as_str() {
            "paused" => "暂缓",
            "blacklisted" => "黑名单",
            other => other,
        };
        why.push(format!("匹配对状态是「{state}」"));
    }
    if !p.hl.tradable() {
        why.push("Hyperliquid 市场不可交易（已下架 / 消失 / 冻结）".into());
    }
    if !p.lt.tradable() {
        why.push("Lighter 市场不可交易（已下架 / 消失 / 冻结）".into());
    }
    let step_text = format!("{:.*}", limits.step_decimals as usize, limits.qty_step);
    let meta = PairMeta {
        hl_asset_id: hl_asset_id(&p.hl),
        hl_growth: growth,
        hl_main_dex: p.hl.dex.is_empty(),
        hl_sz_decimals: p.hl.size_decimals,
        // LULD 带宽 = ±1/杠杆；0 表示未知（引擎在非交易时段会因此不让开仓，而不是猜一个带宽）
        hl_max_leverage: p.hl.max_leverage.map_or(0, |l| l.round().max(0.0) as u32),
        hl_cross_supported: hl_cross_supported(&p.hl),
        lighter_size_decimals: p.lt.size_decimals,
        lighter_price_decimals: p.lt.price_decimals.unwrap_or(0),
        lighter_min_base: p.lt.min_base.unwrap_or(0.0),
        qty_step: limits.qty_step,
        mapping_ok: why.is_empty(),
        mapping_note: why.join("；"),
        session_kind: kind,
        lighter_max_leverage: p.lt.max_leverage.unwrap_or(0.0),
        hl_mmr: half_initial(p.hl.max_leverage),
        lighter_mmr: serde_json::from_str::<serde_json::Value>(&p.lt.extra_json).ok().and_then(|v| v.get("maintenance_margin")?.as_f64()).filter(|x| *x > 0.0).or_else(|| half_initial(p.lt.max_leverage)),
        overrides: Default::default(),
    };
    let cfg = PairCfg { symbol: p.pair.symbol.clone(), hl_coin: p.hl.ext_id.clone(), lighter_market_id: lt_market, enabled: true, qty_step: step_text };
    Ok(BuiltPair { market_pair_id: p.pair.id, cfg, meta, hl_rest: p.hl.rest_url.clone(), lt_rest: p.lt.rest_url.clone(), lt_market })
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_store::{MarketView, PairRow};

    fn mv(exchange: &str, ext: &str, dex: &str, size_dec: u32, extra: &str) -> MarketView {
        MarketView {
            id: 1, source_id: 1, ext_id: ext.into(), symbol: ext.into(), base: "NVDA".into(), kind: "perp".into(), status: "active".into(), active: true, size_decimals: size_dec, price_decimals: Some(2),
            min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0), mark_px: Some(187.9), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: extra.into(),
            first_seen: 1, last_seen: 1, updated_at: 1, exchange: exchange.into(), network: "n".into(), dex: dex.into(), source_label: "s".into(), source_enabled: true, source_last_sync_at: Some(1),
            pair_count: 1, rest_url: format!("https://{exchange}.example/"),
        }
    }

    fn pair(hl: MarketView, lt: MarketView, state: &str) -> PairView {
        PairView {
            pair: PairRow { id: 7, symbol: "NVDA".into(), hl_market_id: 1, lt_market_id: 2, state: state.into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false, created_at: 1, updated_at: 1 },
            hl,
            lt,
        }
    }

    #[test]
    fn hip3_pair_maps_to_engine_inputs_and_defaults_to_nyse() {
        let p = pair(mv("hyperliquid", "io:NVDA", "io", 3, r#"{"asset_id":200014,"growth_mode":true}"#), mv("lighter", "15", "", 4, "{}"), "active");
        assert_eq!(default_session_kind(&p), SessionKind::Nyse);
        let b = build_pair(&p, SessionKind::Nyse).unwrap();
        assert_eq!((b.market_pair_id, b.lt_market, b.cfg.hl_coin.as_str(), b.cfg.lighter_market_id), (7, 15, "io:NVDA", 15));
        assert_eq!(b.cfg.qty_step, "0.001", "数量步长 = 两边较粗者（HL 3 位 / Lighter 4 位 → 3 位）");
        let m = &b.meta;
        assert_eq!((m.hl_asset_id, m.hl_growth, m.hl_main_dex, m.hl_sz_decimals, m.hl_max_leverage), (Some(200014), true, false, 3, 20));
        assert_eq!((m.lighter_size_decimals, m.lighter_price_decimals, m.lighter_min_base), (4, 2, 0.04));
        assert!(m.mapping_ok && m.mapping_note.is_empty());
        // 给 hub 的订阅：REST 地址原样带上（hub 内部会规整）
        let s = b.sub(3);
        assert_eq!((s.local, s.hl_coin.as_str(), s.lt_market), (3, "io:NVDA", 15));
    }

    #[test]
    fn main_dex_pair_is_24x7_and_a_paused_or_delisted_pair_is_flagged_not_dropped() {
        let p = pair(mv("hyperliquid", "BTC", "", 5, r#"{"asset_id":0}"#), mv("lighter", "1", "", 5, "{}"), "active");
        assert_eq!(default_session_kind(&p), SessionKind::Continuous);
        let b = build_pair(&p, SessionKind::Continuous).unwrap();
        assert!(b.meta.hl_main_dex && !b.meta.hl_growth);
        assert_eq!(b.meta.hl_asset_id, Some(0), "BTC 的资产 ID 是 0，不能被当成“没有”");
        // 暂缓的对、下架的市场：照样构造出来（页面要能看到它），但 mapping_ok=false 并说明原因，引擎的 MAPPING 检查会挡开仓
        let mut hl = mv("hyperliquid", "io:OLD", "io", 3, "{}");
        hl.status = "delisted".into();
        let b = build_pair(&pair(hl, mv("lighter", "9", "", 4, "{}"), "paused"), SessionKind::Nyse).unwrap();
        assert!(!b.meta.mapping_ok);
        assert!(b.meta.mapping_note.contains("暂缓") && b.meta.mapping_note.contains("Hyperliquid 市场不可交易"), "{}", b.meta.mapping_note);
        // Lighter 的市场编号必须是数字
        assert!(build_pair(&pair(mv("hyperliquid", "io:X", "io", 3, "{}"), mv("lighter", "abc", "", 4, "{}"), "active"), SessionKind::Nyse).is_err());
    }
}
