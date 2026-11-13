//! 策略层公共类型：价差方向、lane、持仓流、交易核心对运行时发出的命令、品种对映射、bp 数学。
//!
//! 交易所 SDK 不依赖这里的东西（SDK 只用 `trade.rs` 的订单类型）。
//! 为了让各策略 crate 的调用点简短，`trade` 模块会把这里的类型重新导出，
//! 所以 `moi_core::trade::{Dir, Command, …}` 和 `moi_core::strat::*` 是同一批类型。

use crate::trade::{ClientId, OrderReq, Side};
use crate::{Qty, Venue, SCALE};
use serde::{Deserialize, Serialize};

/// bp：`1e4 * ln(a / b)`。
#[inline]
pub fn bp_ln(a: f64, b: f64) -> f64 {
    1e4 * (a / b).ln()
}

/// 名义额（美元）
pub fn notional_usd(q: Qty, px: f64) -> f64 {
    q.0 as f64 / SCALE as f64 * px
}

/// Lighter 账户等级，决定费率与每分钟请求额度。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighterTier {
    Standard,
    Plus,
    Premium,
}

/// 价差方向：`Plus` = 空 A（Hyperliquid）多 B（Lighter）；`Minus` = 多 A 空 B。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Dir {
    Plus,
    Minus,
}
impl Dir {
    pub const ALL: [Dir; 2] = [Dir::Plus, Dir::Minus];
    pub fn sign(self) -> i64 {
        match self {
            Dir::Plus => 1,
            Dir::Minus => -1,
        }
    }
    pub fn opposite(self) -> Dir {
        match self {
            Dir::Plus => Dir::Minus,
            Dir::Minus => Dir::Plus,
        }
    }
    /// 开仓时（A 侧, B 侧）的买卖方向
    pub fn open_sides(self) -> (Side, Side) {
        match self {
            Dir::Plus => (Side::Sell, Side::Buy),
            Dir::Minus => (Side::Buy, Side::Sell),
        }
    }
    /// 平仓时（A 侧, B 侧）的买卖方向
    pub fn close_sides(self) -> (Side, Side) {
        let (a, b) = self.open_sides();
        (a.opposite(), b.opposite())
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Dir::Plus => "+",
            Dir::Minus => "-",
        }
    }
}

/// 交易通道（lane）编号。Lighter 的 client_order_index 只给它留了 8 位，所以必须 < 256。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LaneId(pub u16);

/// 交易所持仓流的更新：带符号的基础币数量（多头为正）。这是对冲守护的“真相”。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PositionUpdate {
    pub ts_ms: i64,
    pub lane: LaneId,
    pub venue: Venue,
    pub pair: u16,
    pub size: Qty,
}

/// 交易所给出的某个持仓的爆仓价（没有持仓或交易所不给 = None）。爆仓保护按它和标记价算距离。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiqUpdate {
    pub ts_ms: i64,
    pub lane: LaneId,
    pub venue: Venue,
    pub pair: u16,
    pub liq_px: Option<f64>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlertLevel {
    P0,
    P1,
    P2,
}

/// 交易核心对运行时发出的命令（核心本身不做 I/O）。
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Place(OrderReq),
    Cancel { cid: ClientId },
    /// 撤掉某 lane 某交易所（可选某品种对）的全部挂单
    CancelAll { lane: LaneId, venue: Venue, pair: Option<u16> },
    /// 在 `at_ms` 把 `token` 作为定时事件还回来
    Timer { at_ms: i64, token: u64 },
    /// 订单状态未知：运行时应立即查询交易所（HL `orderStatus` / Lighter 订单流），并把结果作为 OrderEvent 还回来
    Reconcile { cid: ClientId },
    Alert { level: AlertLevel, msg: String },
    /// 把某个品种在某所的杠杆设成 `leverage` 倍（跨所对冲每轮开仓前按标的设；这时该品种上没有仓位）
    SetLeverage { lane: LaneId, venue: Venue, pair: u16, leverage: u32, round: u64 },
}

/// 品种对映射（白名单；严禁按名字自动匹配）。在 Moi 里它由「市场目录」里已确认的匹配对生成。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairCfg {
    pub symbol: String,
    /// Hyperliquid 侧的币名，例如 `io:NVDA`
    pub hl_coin: String,
    pub lighter_market_id: u32,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// 数量步长（两边中较粗者），例如 "0.001"
    pub qty_step: String,
}
fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bp_math() {
        assert!((bp_ln(1.0001, 1.0) - 0.99995).abs() < 1e-3);
        assert_eq!(bp_ln(2.0, 2.0), 0.0);
    }

    #[test]
    fn dir_sides() {
        assert_eq!(Dir::Plus.open_sides(), (Side::Sell, Side::Buy));
        assert_eq!(Dir::Minus.open_sides(), (Side::Buy, Side::Sell));
        assert_eq!(Dir::Plus.close_sides(), (Side::Buy, Side::Sell));
        assert_eq!(Dir::Plus.opposite(), Dir::Minus);
    }
}
