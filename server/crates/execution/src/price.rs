//! 价格取整：永远朝“更保守”的一侧（买价向下、卖价向上）。

use moi_core::trade::Side;
use moi_core::{Px, SCALE};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PriceRule {
    /// Hyperliquid：最多 5 位有效数字，且小数位 ≤ `6 − szDecimals`；整数价格总是合法
    Hl { sz_decimals: u32 },
    /// Lighter：价格是整数 `price × 10^price_decimals`
    Lt { price_decimals: u32 },
    /// 通用固定步长（例如 tick_size = 0.05 → Px(5_000_000)）
    TickSize(Px),
}

impl PriceRule {
    /// 允许的小数位数
    pub fn decimals(&self, px: f64) -> u32 {
        match *self {
            PriceRule::Lt { price_decimals } => price_decimals,
            PriceRule::Hl { sz_decimals } => {
                let max_dec = 6u32.saturating_sub(sz_decimals) as i32;
                // 5 位有效数字：整数部分位数 d，则小数位 ≤ 5 − d（价格 < 1 时从第一个非零数字起算）
                let mag = px.abs().max(1e-12).log10().floor() as i32; // 187.5 → 2
                let sig_dec = 5 - 1 - mag;
                sig_dec.clamp(0, max_dec) as u32
            }
            PriceRule::TickSize(tick) => {
                let mut t = tick.0.unsigned_abs();
                if t == 0 {
                    return 8;
                }
                let mut dec = 8u32;
                while dec > 0 && t % 10 == 0 {
                    t /= 10;
                    dec -= 1;
                }
                dec
            }
        }
    }

    /// 取整到合法价格；买价向下取整、卖价向上取整
    pub fn round(&self, px: f64, side: Side) -> Px {
        if let PriceRule::TickSize(tick) = *self {
            if tick.0 <= 0 {
                return Px((px * SCALE as f64).round() as i64);
            }
            let t = tick.0 as f64 / SCALE as f64;
            let eps = 1e-9;
            let steps = px / t;
            let n = match side {
                Side::Buy => (steps + eps).floor(),
                Side::Sell => (steps - eps).ceil(),
            };
            return Px((n * tick.0 as f64).round() as i64);
        }
        let d = self.decimals(px);
        let scale = 10f64.powi(d as i32);
        let eps = 1e-9;
        let v = px * scale;
        let r = match side {
            Side::Buy => (v + eps).floor(),
            Side::Sell => (v - eps).ceil(),
        } / scale;
        // HL 的整数价格总是合法：对于 5 位有效数字不足以表达小数的大价格，d=0 即整数
        Px((r * SCALE as f64).round() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hl_rounding_rules() {
        let r = PriceRule::Hl { sz_decimals: 3 };
        // 187.4567：整数位 3 → 小数 ≤ 2（5 位有效数字），且 ≤ 6−3=3 → 2 位
        assert_eq!(r.decimals(187.4567), 2);
        assert_eq!(r.round(187.4567, Side::Buy).to_string(), "187.45");
        assert_eq!(r.round(187.4567, Side::Sell).to_string(), "187.46");
        // 837.351（SNDK，szDecimals=4 → 小数 ≤ 2）
        let r4 = PriceRule::Hl { sz_decimals: 4 };
        assert_eq!(r4.decimals(837.351), 2);
        // 67.2143：整数位 2 → 小数 3；szDecimals=3 → ≤ 3
        assert_eq!(r.decimals(67.2143), 3);
        assert_eq!(r.round(67.2143, Side::Buy).to_string(), "67.214");
        assert_eq!(r.round(67.2143, Side::Sell).to_string(), "67.215");
        // 已经合法的价格不变（买卖都不动）
        assert_eq!(r.round(187.45, Side::Buy).to_string(), "187.45");
        assert_eq!(r.round(187.45, Side::Sell).to_string(), "187.45");
        // 大价格：5 位有效数字 → 整数
        assert_eq!(r.decimals(123_456.7), 0);
        assert_eq!(r.round(123_456.7, Side::Buy).to_string(), "123456");
        // 小于 1 的价格
        assert_eq!(PriceRule::Hl { sz_decimals: 0 }.decimals(0.123456), 5);
    }

    #[test]
    fn lighter_rounding() {
        let r = PriceRule::Lt { price_decimals: 2 };
        assert_eq!(r.round(187.456, Side::Buy).to_string(), "187.45");
        assert_eq!(r.round(187.451, Side::Sell).to_string(), "187.46");
        assert_eq!(r.round(187.45, Side::Sell).to_string(), "187.45");
        let r3 = PriceRule::Lt { price_decimals: 3 };
        assert_eq!(r3.round(67.2143, Side::Buy).to_string(), "67.214");
    }
}
