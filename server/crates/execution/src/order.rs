//! 订单状态机：New → Sent → Acked → Open → PartiallyFilled → Filled / Canceled / Rejected / Expired；
//! 超时进入 Unknown（对账前绝不重发）。终态是粘性的；回执可以乱序（先成交后确认）。

use moi_core::trade::{DoneReason, OrderEventKind, OrderReq};
use moi_core::{Px, Qty};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OrderState {
    New,
    Sent,
    Acked,
    Open,
    PartiallyFilled,
    Filled,
    Canceled,
    Rejected,
    Expired,
    Unknown,
}

impl OrderState {
    pub fn is_terminal(self) -> bool {
        matches!(self, OrderState::Filled | OrderState::Canceled | OrderState::Rejected | OrderState::Expired)
    }
}

#[derive(Clone, Debug)]
pub struct OrderRec {
    pub req: OrderReq,
    pub state: OrderState,
    pub filled: Qty,
    /// Σ px × qty（均价 = fill_cost / filled）
    pub fill_cost: f64,
    pub fee_usd: f64,
    pub sent_ms: i64,
    pub ack_ms: Option<i64>,
    pub done_ms: Option<i64>,
    pub reject_reason: Option<String>,
}

impl OrderRec {
    pub fn new(req: OrderReq, now_ms: i64) -> Self {
        Self { req, state: OrderState::Sent, filled: Qty::ZERO, fill_cost: 0.0, fee_usd: 0.0, sent_ms: now_ms, ack_ms: None, done_ms: None, reject_reason: None }
    }
    pub fn avg_px(&self) -> Option<f64> {
        (self.filled.0 > 0).then(|| self.fill_cost / self.filled.to_f64())
    }
    pub fn remaining(&self) -> Qty {
        Qty((self.req.qty.0 - self.filled.0).max(0))
    }

    /// 应用一条回报；返回 `Some((qty, px, fee))` 表示这条回报带来新的成交。
    pub fn apply(&mut self, kind: &OrderEventKind, ts_ms: i64) -> Option<(Qty, Px, f64)> {
        match kind {
            OrderEventKind::Sent => {
                if self.state == OrderState::New {
                    self.state = OrderState::Sent;
                }
                None
            }
            OrderEventKind::Acked => {
                if matches!(self.state, OrderState::New | OrderState::Sent | OrderState::Unknown) {
                    self.state = OrderState::Open;
                    self.ack_ms = Some(ts_ms);
                } else if self.ack_ms.is_none() {
                    self.ack_ms = Some(ts_ms);
                }
                None
            }
            OrderEventKind::Fill { qty, px, fee_usd } => {
                if self.state.is_terminal() && self.state != OrderState::Canceled && self.state != OrderState::Expired {
                    // 已经 Filled/Rejected 之后的重复成交：忽略（防重复回报）
                    if self.state == OrderState::Filled || self.state == OrderState::Rejected {
                        return None;
                    }
                }
                // 终态为 Canceled/Expired 之后又到的成交（回报乱序）也要计入，否则敞口会漏记
                let room = self.req.qty.0 - self.filled.0;
                let q = Qty(qty.0.min(room.max(0)));
                if q.0 <= 0 {
                    return None;
                }
                self.filled.0 += q.0;
                self.fill_cost += px.to_f64() * q.to_f64();
                self.fee_usd += fee_usd;
                if self.filled.0 >= self.req.qty.0 {
                    self.state = OrderState::Filled;
                    self.done_ms = Some(ts_ms);
                } else if !self.state.is_terminal() {
                    self.state = OrderState::PartiallyFilled;
                }
                Some((q, *px, *fee_usd))
            }
            OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd } => {
                self.fill_cost += cost_delta_usd;
                self.fee_usd += fee_delta_usd;
                None
            }
            OrderEventKind::Done { reason } => {
                if self.state != OrderState::Filled && self.state != OrderState::Rejected {
                    self.state = match reason {
                        // “已成交”的终态回报可能先于成交明细到达：数量还没凑够就按 Expired 处理，迟到的成交照样计入
                        DoneReason::Filled if self.filled.0 >= self.req.qty.0 => OrderState::Filled,
                        DoneReason::Filled => OrderState::Expired,
                        DoneReason::Canceled => OrderState::Canceled,
                        DoneReason::Expired => OrderState::Expired,
                    };
                    self.done_ms = Some(ts_ms);
                }
                None
            }
            OrderEventKind::Rejected { reason } => {
                if !self.state.is_terminal() && self.filled.0 == 0 {
                    self.state = OrderState::Rejected;
                    self.reject_reason = Some(reason.clone());
                    self.done_ms = Some(ts_ms);
                }
                None
            }
            OrderEventKind::Unknown => {
                if !self.state.is_terminal() {
                    self.state = OrderState::Unknown;
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::{Class, ClientId, Side, Tif};
    use moi_core::Venue;

    fn rec(qty: f64) -> OrderRec {
        OrderRec::new(
            OrderReq {
                cid: ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 }, venue: Venue::Hyperliquid, pair: 0, side: Side::Sell, qty: Qty::from_f64(qty),
                limit_px: Px::from_f64(100.0), tif: Tif::Ioc, reduce_only: false, class: Class::Open, expire_ms: None,
            },
            1000,
        )
    }
    fn fill(q: f64, p: f64) -> OrderEventKind {
        OrderEventKind::Fill { qty: Qty::from_f64(q), px: Px::from_f64(p), fee_usd: 0.01 }
    }

    #[test]
    fn happy_path_partial_then_filled() {
        let mut o = rec(2.0);
        o.apply(&OrderEventKind::Acked, 1010);
        assert_eq!(o.state, OrderState::Open);
        assert!(o.apply(&fill(0.5, 100.0), 1020).is_some());
        assert_eq!(o.state, OrderState::PartiallyFilled);
        assert!(o.apply(&fill(1.5, 100.2), 1030).is_some());
        assert_eq!(o.state, OrderState::Filled);
        assert!((o.avg_px().unwrap() - (0.5 * 100.0 + 1.5 * 100.2) / 2.0).abs() < 1e-9);
        assert!((o.fee_usd - 0.02).abs() < 1e-12);
    }

    #[test]
    fn fill_before_ack_and_duplicate_fill_after_filled() {
        let mut o = rec(1.0);
        assert!(o.apply(&fill(1.0, 100.0), 1005).is_some());
        assert_eq!(o.state, OrderState::Filled);
        o.apply(&OrderEventKind::Acked, 1010); // 迟到的确认不改变终态
        assert_eq!(o.state, OrderState::Filled);
        // 重复成交回报：超出数量的部分被忽略
        assert!(o.apply(&fill(1.0, 100.0), 1011).is_none());
        assert_eq!(o.filled, Qty::from_f64(1.0));
    }

    #[test]
    fn ioc_expires_with_partial_fill_and_late_fill_is_counted() {
        let mut o = rec(2.0);
        o.apply(&fill(0.5, 100.0), 1010);
        o.apply(&OrderEventKind::Done { reason: DoneReason::Expired }, 1020);
        assert_eq!(o.state, OrderState::Expired);
        // 回报乱序：Done 之后才到的成交也要计入
        assert!(o.apply(&fill(0.25, 100.1), 1030).is_some());
        assert_eq!(o.filled, Qty::from_f64(0.75));
        assert_eq!(o.state, OrderState::Expired);
    }

    #[test]
    fn done_filled_before_fill_details_still_counts_late_fills() {
        let mut o = rec(2.0);
        o.apply(&OrderEventKind::Done { reason: DoneReason::Filled }, 1010); // 状态先到，成交明细还没到
        assert!(o.state.is_terminal());
        assert!(o.apply(&fill(1.5, 100.0), 1011).is_some());
        assert!(o.apply(&fill(0.5, 100.0), 1012).is_some());
        assert_eq!(o.filled, Qty::from_f64(2.0));
        assert_eq!(o.state, OrderState::Filled);
        // 之后重复的成交回报被忽略
        assert!(o.apply(&fill(0.5, 100.0), 1013).is_none());
    }

    #[test]
    fn unknown_recovers_and_reject_is_terminal() {
        let mut o = rec(1.0);
        o.apply(&OrderEventKind::Unknown, 3000);
        assert_eq!(o.state, OrderState::Unknown);
        o.apply(&OrderEventKind::Acked, 3100);
        assert_eq!(o.state, OrderState::Open);
        o.apply(&OrderEventKind::Rejected { reason: "x".into() }, 3200);
        assert_eq!(o.state, OrderState::Rejected);
        o.apply(&OrderEventKind::Unknown, 3300);
        assert_eq!(o.state, OrderState::Rejected);
        assert_eq!(o.reject_reason.as_deref(), Some("x"));
    }
}
