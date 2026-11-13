//! Hyperliquid `/exchange` 动作的线格式。**字段声明顺序就是 msgpack 的键顺序**，必须与官方 SDK 一致，
//! 否则动作哈希不同、签名无效。

use moi_core::trade::Tif;
use moi_core::{Px, Qty};
use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct LimitWire {
    pub tif: &'static str,
}
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct OrderTypeWire {
    pub limit: LimitWire,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct OrderWire {
    pub a: u32,
    pub b: bool,
    pub p: String,
    pub s: String,
    pub r: bool,
    pub t: OrderTypeWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
}

pub fn tif_str(t: Tif) -> &'static str {
    match t {
        Tif::Ioc => "Ioc",
        Tif::Alo => "Alo",
        Tif::Gtc => "Gtc",
    }
}

/// 价格与数量直接用定点数的十进制表示（去掉尾部零），等价于官方的 `float_to_wire`。
pub fn order_wire(asset: u32, is_buy: bool, px: Px, sz: Qty, reduce_only: bool, tif: Tif, cloid: Option<String>) -> OrderWire {
    OrderWire { a: asset, b: is_buy, p: px.to_string(), s: sz.to_string(), r: reduce_only, t: OrderTypeWire { limit: LimitWire { tif: tif_str(tif) } }, c: cloid }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct OrderAction {
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub orders: Vec<OrderWire>,
    pub grouping: &'static str,
}
impl OrderAction {
    pub fn new(orders: Vec<OrderWire>) -> Self {
        Self { ty: "order", orders, grouping: "na" }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CancelByCloidItem {
    pub asset: u32,
    pub cloid: String,
}
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CancelByCloidAction {
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub cancels: Vec<CancelByCloidItem>,
}
impl CancelByCloidAction {
    pub fn new(cancels: Vec<CancelByCloidItem>) -> Self {
        Self { ty: "cancelByCloid", cancels }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct UpdateLeverageAction {
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub asset: u32,
    #[serde(rename = "isCross")]
    pub is_cross: bool,
    pub leverage: u32,
}
impl UpdateLeverageAction {
    pub fn cross(asset: u32, leverage: u32) -> Self {
        Self { ty: "updateLeverage", asset, is_cross: true, leverage }
    }
    pub fn isolated(asset: u32, leverage: u32) -> Self {
        Self { ty: "updateLeverage", asset, is_cross: false, leverage }
    }
}

/// 死人开关：`time` 是毫秒时间戳（须晚于当前时间至少 5 秒）；不带 `time` 则取消已设置的计划撤单
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ScheduleCancelAction {
    #[serde(rename = "type")]
    pub ty: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<u64>,
}
impl ScheduleCancelAction {
    pub fn at(time_ms: u64) -> Self {
        Self { ty: "scheduleCancel", time: Some(time_ms) }
    }
    pub fn clear() -> Self {
        Self { ty: "scheduleCancel", time: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_formats_are_normalised() {
        let w = order_wire(200014, false, Px::parse("187.50").unwrap(), Qty::parse("2.6660").unwrap(), true, Tif::Ioc, None);
        assert_eq!(w.p, "187.5");
        assert_eq!(w.s, "2.666");
        assert!(w.r && !w.b);
        let j = serde_json::to_string(&OrderAction::new(vec![w])).unwrap();
        assert_eq!(j, r#"{"type":"order","orders":[{"a":200014,"b":false,"p":"187.5","s":"2.666","r":true,"t":{"limit":{"tif":"Ioc"}}}],"grouping":"na"}"#);
        let c = serde_json::to_string(&CancelByCloidAction::new(vec![CancelByCloidItem { asset: 1, cloid: "0x01".into() }])).unwrap();
        assert_eq!(c, r#"{"type":"cancelByCloid","cancels":[{"asset":1,"cloid":"0x01"}]}"#);
        assert_eq!(serde_json::to_string(&UpdateLeverageAction::isolated(200014, 3)).unwrap(), r#"{"type":"updateLeverage","asset":200014,"isCross":false,"leverage":3}"#);
        assert_eq!(serde_json::to_string(&UpdateLeverageAction::cross(200014, 3)).unwrap(), r#"{"type":"updateLeverage","asset":200014,"isCross":true,"leverage":3}"#);
        assert_eq!(serde_json::to_string(&ScheduleCancelAction::at(5)).unwrap(), r#"{"type":"scheduleCancel","time":5}"#);
        assert_eq!(serde_json::to_string(&ScheduleCancelAction::clear()).unwrap(), r#"{"type":"scheduleCancel"}"#);
    }
}
