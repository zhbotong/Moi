//! 引擎对外的只读视图（给 API / 前端 / 落库）。字段名即 JSON 键名。

use crate::cost::CostBreakdown;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub code: &'static str,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct VenueView {
    pub connected: bool,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub spread_bp: Option<f64>,
    pub depth_bid_usd: f64,
    pub depth_ask_usd: f64,
    /// 距最近一条消息（任意类型）的毫秒数
    pub age_ms: Option<i64>,
    /// Hyperliquid：预言机价；Lighter：指数价
    pub ref_px: Option<f64>,
    pub mark: Option<f64>,
    pub funding_bp_h: Option<f64>,
    pub premium_raw: Option<f64>,
    /// 本地收到时刻 − 交易所时间戳（EWMA，毫秒；含时钟偏差）
    pub lag_ms: Option<f64>,
    pub top_bids: Vec<[f64; 2]>,
    pub top_asks: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DirView {
    /// 可执行毛价差 e@U（bp）
    pub e_bp: Option<f64>,
    /// 开仓边际 M = e ∓ μ
    pub margin_bp: Option<f64>,
    pub s_exit_bp: Option<f64>,
    pub cost: Option<CostBreakdown>,
    /// E3（Hyperliquid 挂单 + Lighter 吃单）模式的总成本，作对照
    pub cost_e3_total_bp: Option<f64>,
    /// 分层阈值 E_k（已含时段倍数）
    pub thresholds_bp: Vec<f64>,
    pub layers_open: usize,
    /// 深度上限对应的单笔容量（美元）
    pub capacity_usd: f64,
    pub depth_ok: bool,
    /// 仅按价差与成本判断（不含其他风控），M ≥ E_0
    pub edge_ok: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PairMetaView {
    pub hl_coin: String,
    pub hl_asset_id: Option<u32>,
    pub hl_growth: bool,
    pub hl_main_dex: bool,
    /// `nyse` / `24x7`
    pub session_kind: &'static str,
    pub lighter_market_id: u32,
    pub lighter_size_decimals: u32,
    pub lighter_price_decimals: u32,
    pub qty_step: f64,
    pub mapping_ok: bool,
    pub mapping_note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PairView {
    pub idx: u16,
    pub symbol: String,
    pub enabled: bool,
    pub meta: PairMetaView,
    pub session: &'static str,
    pub opens_allowed: bool,
    pub close_only_window: bool,
    pub x_mid_bp: Option<f64>,
    pub mu_bp: f64,
    pub sigma_x_bp: f64,
    pub sigma_1s_bp: f64,
    pub a_hat_bp: f64,
    pub pi_fast_bp: f64,
    pub pi_slow_bp: f64,
    /// 瞬时预言机基差 a = ln(OA/IB)
    pub oracle_basis_bp: Option<f64>,
    /// 瞬时 premium 差 pA − pB
    pub premium_diff_bp: Option<f64>,
    pub warmed: bool,
    pub samples: u64,
    pub rth_minutes: f64,
    pub qty: f64,
    pub notional_usd: f64,
    pub a: VenueView,
    pub b: VenueView,
    pub plus: DirView,
    pub minus: DirView,
    pub phi_close_plus_ewma_bp: Option<f64>,
    pub phi_close_minus_ewma_bp: Option<f64>,
    pub checks: Vec<Check>,
    pub tradable_plus: bool,
    pub tradable_minus: bool,
}

/// 5 秒聚合 bar（落 `spread_bars`）
#[derive(Clone, Debug, Serialize)]
pub struct Bar {
    pub ts_bucket: i64,
    pub pair: u16,
    pub x_mid_bp: Option<f64>,
    pub mu_bp: f64,
    pub sigma_bp: f64,
    pub e_plus_bp: Option<f64>,
    pub e_minus_bp: Option<f64>,
    pub m_plus_bp: Option<f64>,
    pub m_minus_bp: Option<f64>,
    pub thr_plus_bp: Option<f64>,
    pub thr_minus_bp: Option<f64>,
    pub a_spread_bp: Option<f64>,
    pub b_spread_bp: Option<f64>,
    pub fund_a_bp_h: Option<f64>,
    pub fund_b_bp_h: Option<f64>,
    pub session: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct EngineHealth {
    pub events: u64,
    pub lighter_gaps: u64,
    pub resync_requests: u64,
}
