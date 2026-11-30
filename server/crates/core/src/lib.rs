//! moi-core：定点数、行情事件、交易类型。
//!
//! 价格与数量一律用 `i64`、固定标度 1e-8（`Px`/`Qty`）；`ln/exp` 只出现在 bp 计算与估计器里（`f64`）。

pub mod diagnostics;
pub mod strat;
pub mod trade;

pub use strat::{bp_ln, notional_usd, LighterTier, PairCfg};

use serde::{Deserialize, Serialize};
use std::fmt;

pub const SCALE: i64 = 100_000_000;

macro_rules! fixed {
    ($name:ident) => {
        #[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub struct $name(pub i64);
        impl $name {
            pub const ZERO: Self = Self(0);
            /// 解析十进制字符串（不支持科学计数法）；超过 8 位的小数按截断处理。
            pub fn parse(s: &str) -> Option<Self> {
                parse_fixed(s).map(Self)
            }
            #[inline]
            pub fn to_f64(self) -> f64 {
                self.0 as f64 / SCALE as f64
            }
            pub fn from_f64(v: f64) -> Self {
                Self((v * SCALE as f64).round() as i64)
            }
            #[inline]
            pub fn is_zero(self) -> bool {
                self.0 == 0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let neg = self.0 < 0;
                let a = self.0.unsigned_abs();
                let (i, fr) = (a / SCALE as u64, a % SCALE as u64);
                let s = format!("{fr:08}");
                let s = s.trim_end_matches('0');
                match (neg, s.is_empty()) {
                    (true, true) => write!(f, "-{i}"),
                    (true, false) => write!(f, "-{i}.{s}"),
                    (false, true) => write!(f, "{i}"),
                    (false, false) => write!(f, "{i}.{s}"),
                }
            }
        }
    };
}
fixed!(Px);
fixed!(Qty);

fn parse_fixed(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let (neg, mut i) = match b.first()? {
        b'-' => (true, 1),
        b'+' => (false, 1),
        _ => (false, 0),
    };
    let mut int: i128 = 0;
    let mut any = false;
    while i < b.len() && b[i].is_ascii_digit() {
        int = int * 10 + (b[i] - b'0') as i128;
        any = true;
        i += 1;
        if int > i64::MAX as i128 {
            return None;
        }
    }
    let (mut frac, mut nfrac) = (0i128, 0u32);
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            if nfrac < 8 {
                frac = frac * 10 + (b[i] - b'0') as i128;
                nfrac += 1;
            }
            any = true;
            i += 1;
        }
    }
    if i != b.len() || !any {
        return None;
    }
    while nfrac < 8 {
        frac *= 10;
        nfrac += 1;
    }
    let v = int * SCALE as i128 + frac;
    if v > i64::MAX as i128 {
        return None;
    }
    Some(if neg { -(v as i64) } else { v as i64 })
}

/// 规范化的交易所标识（小写 ASCII slug，如 `"hyperliquid"`、`"lighter"`）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VenueId(pub String);

impl VenueId {
    pub const HYPERLIQUID: &'static str = "hyperliquid";
    pub const LIGHTER: &'static str = "lighter";

    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into().trim().to_ascii_lowercase())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_valid(s: &str) -> bool {
        !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    }
    pub fn to_legacy(&self) -> Option<Venue> {
        match self.0.as_str() {
            Self::HYPERLIQUID => Some(Venue::Hyperliquid),
            Self::LIGHTER => Some(Venue::Lighter),
            _ => None,
        }
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<Venue> for VenueId {
    fn from(v: Venue) -> Self {
        Self(v.as_str().to_string())
    }
}

impl From<&str> for VenueId {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

/// 跨所套利中的两条腿（与具体交易所解耦）：`A` = 第一腿（传统为 Hyperliquid），`B` = 第二腿（传统为 Lighter）。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Leg {
    A = 0,
    B = 1,
}

impl Leg {
    pub const ALL: [Leg; 2] = [Leg::A, Leg::B];
    #[inline]
    pub fn idx(self) -> usize {
        self as usize
    }
    #[inline]
    pub fn other(self) -> Self {
        match self {
            Leg::A => Leg::B,
            Leg::B => Leg::A,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Leg::A => "leg_a",
            Leg::B => "leg_b",
        }
    }
}

/// 规范化数据源标识：`(交易所, 端点, 作用域/dex)`。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceKey {
    pub venue: VenueId,
    pub endpoint: String,
    pub scope: String,
}

impl SourceKey {
    pub fn new(venue: impl Into<VenueId>, endpoint: &str, scope: &str) -> Self {
        Self {
            venue: venue.into(),
            endpoint: endpoint.trim().trim_end_matches('/').to_string(),
            scope: scope.trim().to_string(),
        }
    }
}

/// 策略 / Bot 绑定的标的模式：跨所匹配对（双腿）或单个市场（单腿）。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    MarketPair,
    SingleMarket,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TargetKind::MarketPair => "market_pair",
            TargetKind::SingleMarket => "market",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "market_pair" => Some(TargetKind::MarketPair),
            "market" | "single_market" => Some(TargetKind::SingleMarket),
            _ => None,
        }
    }
}

/// 通用标的引用（数据库主键层面）。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum TargetRef {
    MarketPair(i64),
    Market(i64),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Venue {
    /// Hyperliquid（含 HIP-3 builder dex，例如 Entropy 的 dex = io）
    Hyperliquid,
    /// Lighter（含 Robinhood Chain 实例）
    Lighter,
}
impl Venue {
    pub fn as_str(self) -> &'static str {
        match self {
            Venue::Hyperliquid => "hyperliquid",
            Venue::Lighter => "lighter",
        }
    }
    pub fn id(self) -> VenueId {
        VenueId::from(self)
    }
    pub fn leg(self) -> Leg {
        match self {
            Venue::Hyperliquid => Leg::A,
            Venue::Lighter => Leg::B,
        }
    }
    pub fn code(self) -> u8 {
        match self {
            Venue::Hyperliquid => 0,
            Venue::Lighter => 1,
        }
    }
    pub fn from_code(c: u8) -> Option<Self> {
        match c {
            0 => Some(Venue::Hyperliquid),
            1 => Some(Venue::Lighter),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Level {
    pub px: Px,
    pub qty: Qty,
}

/// 非行情量（预言机、标记价、资金费等）。资金费统一换算为 **bp / 小时**，正值表示多头付给空头。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CtxUpdate {
    /// Hyperliquid 预言机价（oraclePx）
    pub oracle: Option<f64>,
    /// Lighter 指数价
    pub index: Option<f64>,
    pub mark: Option<f64>,
    pub funding_bp_h: Option<f64>,
    /// 交易所自己报告的 premium（原始值，仅展示）
    pub premium: Option<f64>,
    pub open_interest: Option<f64>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Up,
    Down,
}

#[derive(Clone, Debug)]
pub enum Payload {
    /// 整本替换（HL 每次推送；Lighter 订阅后的第一帧）。`nonce` 仅 Lighter 有。
    BookSnapshot { bids: Vec<Level>, asks: Vec<Level>, nonce: Option<u64> },
    /// Hyperliquid 的最优买卖价与对应数量；`None` 表示该侧为空。
    Bbo { bid: Option<Level>, ask: Option<Level> },
    /// Lighter 增量。`qty == 0` 表示删除该档。
    BookDelta { bids: Vec<Level>, asks: Vec<Level>, begin_nonce: u64, nonce: u64 },
    Ctx(CtxUpdate),
    Link(LinkState),
}

/// 所有进入引擎的输入。引擎只消费这一种有序事件流（回放与实盘共用）。
#[derive(Clone, Debug)]
pub struct Event {
    /// 本进程内单调时钟（纳秒）
    pub ts_mono_ns: u64,
    /// 本机收到的墙钟（毫秒）
    pub ts_wall_ms: i64,
    /// 交易所时间戳（毫秒），若帧里有
    pub ts_exch_ms: Option<i64>,
    pub venue: Venue,
    /// 品种对序号；`PAIR_NONE` 表示整个连接
    pub pair: u16,
    pub payload: Payload,
}
pub const PAIR_NONE: u16 = u16::MAX;

/// 下单诊断用的本地盘口副本。时间只随成功应用的盘口更新，不随资金费/标记价更新。
/// 最多保留前 20 档；它描述本机看到的行情，不代表交易所撮合时的盘口。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BookTrace {
    pub received_ms: Option<i64>,
    pub exchange_ms: Option<i64>,
    pub connected: bool,
    pub synced: bool,
    pub stale_after_ms: i64,
    pub bids: Vec<[f64; 2]>,
    pub asks: Vec<[f64; 2]>,
}

impl BookTrace {
    pub fn age_ms(&self, now_ms: i64) -> Option<i64> {
        self.received_ms.map(|r| now_ms.saturating_sub(self.exchange_ms.map_or(r, |e| e.min(r))).max(0))
    }
}

/// 引擎对行情层发出的命令（引擎本身不做 I/O）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedCmd {
    /// 本地簿失同步，请重新订阅该品种对的订单簿
    Resync { pair: u16 },
}

pub fn now_wall_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_display() {
        assert_eq!(Px::parse("187.65").unwrap().0, 18_765_000_000);
        assert_eq!(Px::parse("0.0000").unwrap().0, 0);
        assert_eq!(Qty::parse("-1.5").unwrap().0, -150_000_000);
        assert_eq!(Px::parse("1.123456789").unwrap().0, 112_345_678);
        assert!(Px::parse("1e3").is_none());
        assert!(Px::parse("").is_none());
        assert!(Px::parse("abc").is_none());
        assert_eq!(Px::parse("187.65").unwrap().to_string(), "187.65");
        assert_eq!(Qty::parse("12").unwrap().to_string(), "12");
        assert_eq!(Qty::parse("-0.5").unwrap().to_string(), "-0.5");
    }
}
