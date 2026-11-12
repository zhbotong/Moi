//! 成本模型 C（2.3）与分层阈值（2.4）。单位全部为 bp。

use crate::params::Params;
use serde::Serialize;

/// 一家交易所一个市场上的手续费（bp，负数 = 返佣）。取值来自 `Params::fees`（`FeeTable`），这里不写任何数字。
#[derive(Copy, Clone, Debug, Serialize)]
pub struct Fees {
    pub maker_bp: f64,
    pub taker_bp: f64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Mode {
    /// 顺序吃单（先打慢腿）
    E1,
    /// Hyperliquid 挂单 + Lighter 吃单对冲
    E3,
    /// Lighter 挂单 + Hyperliquid 吃单对冲（Premium）
    E3b,
}

/// 开 + 平共四次执行的手续费合计。
pub fn fee_roundtrip(mode: Mode, a: Fees, b: Fees) -> f64 {
    match mode {
        Mode::E1 => 2.0 * (a.taker_bp + b.taker_bp),
        Mode::E3 => 2.0 * (a.maker_bp + b.taker_bp),
        Mode::E3b => 2.0 * (a.taker_bp + b.maker_bp),
    }
}

#[derive(Copy, Clone, Debug, Serialize, Default)]
pub struct CostBreakdown {
    pub fee: f64,
    pub s_exit: f64,
    pub l_lat: f64,
    pub r_fail: f64,
    pub a_sel: f64,
    /// 预期持有期的净资金费（有利为正，在总成本里被减去）
    pub carry: f64,
    pub m_min: f64,
    pub total: f64,
}

pub struct CostInputs {
    pub mode: Mode,
    pub fees_a: Fees,
    pub fees_b: Fees,
    /// 该方向的预期平仓摩擦 ŝ_exit（bp）
    pub s_exit: f64,
    pub sigma_1s: f64,
    /// 该方向每小时净资金费收入（bp/h，正=收入）
    pub carry_rate_bp_h: f64,
}

pub fn cost(p: &Params, i: &CostInputs) -> CostBreakdown {
    let fee = fee_roundtrip(i.mode, i.fees_a, i.fees_b);
    let l_lat = p.z_l * i.sigma_1s * p.tau_s.sqrt();
    let r_fail = p.p_fail * p.l_fail_bp;
    let a_sel = if matches!(i.mode, Mode::E3 | Mode::E3b) { p.a_sel_bp } else { 0.0 };
    let eta = if i.carry_rate_bp_h > 0.0 { p.eta_pos } else { p.eta_neg };
    let carry = eta * p.h_hold * i.carry_rate_bp_h;
    let total = fee + i.s_exit + l_lat + r_fail + a_sel - carry + p.m_min;
    CostBreakdown { fee, s_exit: i.s_exit, l_lat, r_fail, a_sel, carry, m_min: p.m_min, total }
}

/// 层间距 Δ
pub fn delta(p: &Params, sigma_x: f64) -> f64 {
    p.delta_floor.max(p.delta_sigma_coef * sigma_x)
}

/// `E_k = (C + k·Δ) × 时段倍数`，k = 0..K−1
pub fn thresholds(p: &Params, total: f64, sigma_x: f64, session_mult: f64) -> Vec<f64> {
    let d = delta(p, sigma_x);
    (0..p.layers).map(|k| (total + k as f64 * d) * session_mult).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{FeeTable, LighterTier};

    fn hl(growth: bool) -> Fees {
        FeeTable::default().hl(growth, false)
    }
    fn lt(t: LighterTier) -> Fees {
        FeeTable::default().lighter(t)
    }

    #[test]
    fn fee_table_matches_design() {
        let a = hl(true);
        // 2.3 手续费速查表（默认费率表就是设计文档里的数）
        assert!((fee_roundtrip(Mode::E1, a, lt(LighterTier::Standard)) - 1.8).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E1, a, lt(LighterTier::Plus)) - 4.8).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E1, a, lt(LighterTier::Premium)) - 8.8).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E3b, a, lt(LighterTier::Premium)) - 4.2).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E3, a, lt(LighterTier::Standard)) - 0.6).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E3, a, lt(LighterTier::Plus)) - 3.6).abs() < 1e-9);
        assert!((fee_roundtrip(Mode::E3, a, lt(LighterTier::Premium)) - 7.6).abs() < 1e-9);
        // 非 growth 市场：Hyperliquid 项变为 9×2
        assert!((fee_roundtrip(Mode::E1, hl(false), lt(LighterTier::Standard)) - 18.0).abs() < 1e-9);
    }

    #[test]
    fn cost_and_thresholds() {
        let p = Params::default();
        let c = cost(
            &p,
            &CostInputs { mode: Mode::E1, fees_a: hl(true), fees_b: lt(LighterTier::Standard), s_exit: 5.0, sigma_1s: 2.0, carry_rate_bp_h: 0.0 },
        );
        // 1.8 + 5 + 2·√1.5 + 0.15 + 0 − 0 + 3
        assert!((c.total - (1.8 + 5.0 + 2.0 * 1.5f64.sqrt() + 0.15 + 3.0)).abs() < 1e-9);
        let th = thresholds(&p, c.total, 4.0, 1.5);
        assert_eq!(th.len(), 4);
        assert!((th[1] - th[0] - 4.5).abs() < 1e-9); // Δ=3 × 1.5
        assert!(th.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn carry_discount_asymmetry() {
        let p = Params::default();
        let base = CostInputs { mode: Mode::E1, fees_a: hl(true), fees_b: lt(LighterTier::Standard), s_exit: 0.0, sigma_1s: 0.0, carry_rate_bp_h: 1.0 };
        let pos = cost(&p, &base);
        let neg = cost(&p, &CostInputs { carry_rate_bp_h: -1.0, ..base });
        assert!((pos.carry - 0.5 * 2.0 * 1.0).abs() < 1e-9); // η=0.5
        assert!((neg.carry - (-1.0 * 2.0 * 1.0)).abs() < 1e-9); // η=1.0
        assert!(neg.total > pos.total);
    }

    #[test]
    fn hyperliquid_has_three_fee_classes() {
        let t = FeeTable::default();
        let f = |g, m| {
            let x = t.hl(g, m);
            (x.maker_bp, x.taker_bp)
        };
        assert_eq!(f(true, false), (0.3, 0.9), "HIP-3 growth");
        assert_eq!(f(false, false), (3.0, 9.0), "HIP-3 非 growth");
        assert_eq!(f(false, true), (1.5, 4.5), "主 dex");
        assert_eq!(f(true, true), (1.5, 4.5), "主 dex 没有 growth 模式，标志位不影响费率档");
    }

    #[test]
    fn every_fee_class_reads_its_own_configured_value() {
        // 12 个数各不相同：任何一档取错了字段，这里都会对不上
        let t = FeeTable {
            hl_growth_maker_bp: 1.0,
            hl_growth_taker_bp: 2.0,
            hl_hip3_maker_bp: 3.0,
            hl_hip3_taker_bp: 4.0,
            hl_main_maker_bp: 5.0,
            hl_main_taker_bp: 6.0,
            lt_standard_maker_bp: 7.0,
            lt_standard_taker_bp: 8.0,
            lt_plus_maker_bp: 9.0,
            lt_plus_taker_bp: 10.0,
            lt_premium_maker_bp: 11.0,
            lt_premium_taker_bp: 12.0,
        };
        let pair = |f: Fees| (f.maker_bp, f.taker_bp);
        assert_eq!(pair(t.hl(true, false)), (1.0, 2.0));
        assert_eq!(pair(t.hl(false, false)), (3.0, 4.0));
        assert_eq!(pair(t.hl(false, true)), (5.0, 6.0));
        assert_eq!(pair(t.hl(true, true)), (5.0, 6.0));
        assert_eq!(pair(t.lighter(LighterTier::Standard)), (7.0, 8.0));
        assert_eq!(pair(t.lighter(LighterTier::Plus)), (9.0, 10.0));
        assert_eq!(pair(t.lighter(LighterTier::Premium)), (11.0, 12.0));
    }

    #[test]
    fn rebates_lower_the_cost_and_inverted_tables_are_reported() {
        // 返佣（maker 为负）：往返手续费变小，成本里的 fee 项跟着变小
        let t = FeeTable { hl_growth_maker_bp: -0.5, ..FeeTable::default() };
        assert!((fee_roundtrip(Mode::E3, t.hl(true, false), t.lighter(LighterTier::Standard)) - (-1.0)).abs() < 1e-9);
        assert!(t.inverted().is_empty(), "负的 maker 低于 taker，是正常的返佣");
        // maker 高于 taker：几乎一定是填反了
        let t = FeeTable { lt_plus_maker_bp: 4.0, hl_main_maker_bp: 5.0, ..t };
        assert_eq!(t.inverted(), ["Hyperliquid 主 dex", "Lighter Plus"]);
    }
}
