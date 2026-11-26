//! 交易相关的公共类型：买卖方向、订单请求/事件、客户端 ID 编码。
//! 交易所 SDK（签名、下单、账户查询）共用这一套类型；这里定义的东西与具体策略无关。
//! 策略层的类型（`Dir / Command / LaneId …`）定义在 `strat.rs`，这里只重新导出，方便调用点引用。

use crate::{Px, Qty, Venue};
use serde::{Deserialize, Serialize};

pub use crate::strat::{notional_usd, AlertLevel, Command, Dir, LaneId, LiqUpdate, PositionUpdate};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}
impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
    /// 买为 +1，卖为 −1
    pub fn sign(self) -> i64 {
        match self {
            Side::Buy => 1,
            Side::Sell => -1,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tif {
    /// 立即成交否则取消
    Ioc,
    /// 只挂单（post-only）
    Alo,
    Gtc,
}

/// 请求的优先级（令牌桶抢占顺序：对冲/守护 > 平仓 > 撤单 > 开仓 > 改价）。
/// 令牌桶用它决定保留额度，Lighter 网关用它在两把 API key 之间分流。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Class {
    Guard = 0,
    Close = 1,
    Cancel = 2,
    Open = 3,
    Requote = 4,
}

/// 订单的唯一身份，也是客户端 ID 的内容：`(lane, 意图序号, 腿, 尝试次数)`。
/// 交易所回报只带客户端 ID，凭它还原本地订单。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClientId {
    pub lane: u16,
    pub intent: u64,
    pub leg: u8,
    pub attempt: u8,
}

pub const CLOID_VERSION: u8 = 1;

impl ClientId {
    /// Hyperliquid cloid（128 位）：`版本(1B) | lane(2B) | 意图序号(6B) | 腿(1B) | 尝试次数(1B) | 随机(5B)`
    pub fn to_hl(self, rand5: [u8; 5]) -> u128 {
        let mut b = [0u8; 16];
        b[0] = CLOID_VERSION;
        b[1..3].copy_from_slice(&self.lane.to_be_bytes());
        b[3..9].copy_from_slice(&self.intent.to_be_bytes()[2..8]);
        b[9] = self.leg;
        b[10] = self.attempt;
        b[11..16].copy_from_slice(&rand5);
        u128::from_be_bytes(b)
    }
    pub fn from_hl(v: u128) -> Option<Self> {
        let b = v.to_be_bytes();
        if b[0] != CLOID_VERSION {
            return None;
        }
        let mut i = [0u8; 8];
        i[2..8].copy_from_slice(&b[3..9]);
        Some(Self { lane: u16::from_be_bytes([b[1], b[2]]), intent: u64::from_be_bytes(i), leg: b[9], attempt: b[10] })
    }
    pub fn hl_hex(self, rand5: [u8; 5]) -> String {
        format!("0x{:032x}", self.to_hl(rand5))
    }
    /// Lighter `client_order_index`（48 位，须跨市场唯一）：`lane(8 位) | 意图序号(32 位) | 腿(2 位) | 尝试次数(6 位)`
    pub fn to_lt(self) -> u64 {
        ((self.lane as u64 & 0xFF) << 40) | ((self.intent & 0xFFFF_FFFF) << 8) | ((self.leg as u64 & 0x3) << 6) | (self.attempt as u64 & 0x3F)
    }
    pub fn from_lt(v: u64) -> Self {
        Self { lane: ((v >> 40) & 0xFF) as u16, intent: (v >> 8) & 0xFFFF_FFFF, leg: ((v >> 6) & 0x3) as u8, attempt: (v & 0x3F) as u8 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderReq {
    pub cid: ClientId,
    pub venue: Venue,
    /// 调用方自己的品种序号（SDK 不解释它，下单时另外传交易所侧的资产 / 市场编号）
    pub pair: u16,
    pub side: Side,
    pub qty: Qty,
    /// 限价（IOC 时是保护价）
    pub limit_px: Px,
    pub tif: Tif,
    pub reduce_only: bool,
    pub class: Class,
    /// 订单自带的过期时间（死人开关兜底；IOC 不用）
    pub expire_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OrderEventKind {
    /// 已发往交易所
    Sent,
    /// 交易所已接受
    Acked,
    /// 成交（可多次、可部分）
    Fill { qty: Qty, px: Px, fee_usd: f64 },
    /// 异步成交明细到达后，对先用 HTTP 均价/估算费率确认的成交做精确金额校正（不改变数量）
    FillAdjust { fee_delta_usd: f64, cost_delta_usd: f64 },
    /// 订单终结：已取消 / 已过期（IOC 未成交部分）
    Done { reason: DoneReason },
    Rejected { reason: String },
    /// 超时或回执缺失，需要对账
    Unknown,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DoneReason {
    Filled,
    Canceled,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderEvent {
    pub ts_ms: i64,
    pub cid: ClientId,
    pub kind: OrderEventKind,
}

/// 账户保证金视图（来自交易所账户查询）
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MarginView {
    pub equity_usd: f64,
    pub margin_used_usd: f64,
    pub available_usd: f64,
}
impl MarginView {
    pub fn utilization(&self) -> f64 {
        if self.equity_usd <= 0.0 {
            1.0
        } else {
            self.margin_used_usd / self.equity_usd
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloid_roundtrip_hl_and_lighter() {
        let c = ClientId { lane: 3, intent: 123_456_789, leg: 1, attempt: 2 };
        assert_eq!(ClientId::from_hl(c.to_hl([1, 2, 3, 4, 5])), Some(c));
        assert_eq!(ClientId::from_lt(c.to_lt()), c);
        assert!(c.to_lt() < (1u64 << 48));
        assert_eq!(c.hl_hex([0; 5]).len(), 34);
        // 不同随机后缀得到不同 cloid，但还原结果一致
        assert_ne!(c.to_hl([1; 5]), c.to_hl([2; 5]));
        assert_eq!(ClientId::from_hl(c.to_hl([9; 5])), ClientId::from_hl(c.to_hl([1; 5])));
        // 版本不符不接管（不是本程序的订单）
        assert_eq!(ClientId::from_hl(0), None);
    }

    #[test]
    fn side_helpers() {
        assert_eq!(Side::Buy.opposite(), Side::Sell);
        assert_eq!(Side::Sell.sign(), -1);
    }
}
