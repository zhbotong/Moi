//! 单腿执行器（`SingleLegExec`）：服务 `directional` 等单腿策略及 `funding_arb` 单腿调整。
//!
//! 职责：
//! - 为每个 `(lane, target)` 维护至多一笔在途意图，防止重复并发下单；
//! - 接收 `OrderEvent`，累计成交均价与手续费，处理超时对账（`Command::Reconcile`）；
//! - 产出 `SingleExecOut`（成交、完成、拒单、未知状态）。

use moi_core::trade::{Class, ClientId, Command, LaneId, OrderEvent, OrderEventKind, OrderReq, Side, Tif};
use moi_core::{Px, Qty, Venue};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct SingleOrderSpec {
    pub lane: LaneId,
    pub venue: Venue,
    pub target: u16,
    pub side: Side,
    pub qty: Qty,
    pub limit_px: Px,
    pub tif: Tif,
    pub reduce_only: bool,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub enum SingleExecOut {
    Fill {
        intent: u64,
        lane: LaneId,
        venue: Venue,
        target: u16,
        side: Side,
        qty: Qty,
        px: Px,
        fee_usd: f64,
        ts_ms: i64,
        reduce_only: bool,
        reason: String,
    },
    Completed {
        intent: u64,
        lane: LaneId,
        target: u16,
        filled_qty: Qty,
        avg_px: f64,
        fees_usd: f64,
        reduce_only: bool,
        reason: String,
    },
    Rejected {
        intent: u64,
        lane: LaneId,
        target: u16,
        reason: String,
    },
}

#[derive(Clone, Debug)]
struct Inflight {
    intent: u64,
    cid: ClientId,
    spec: SingleOrderSpec,
    sent_ms: i64,
    filled_qty: Qty,
    fill_notional: f64,
    fees_usd: f64,
    reconciled: bool,
}

pub struct SingleLegExec {
    next_intent: u64,
    timeout_ms: i64,
    active: HashMap<ClientId, Inflight>,
    busy: HashMap<(LaneId, u16), ClientId>,
}

impl Default for SingleLegExec {
    fn default() -> Self {
        Self::new(5_000)
    }
}

impl SingleLegExec {
    pub fn new(timeout_ms: i64) -> Self {
        Self { next_intent: 1, timeout_ms: timeout_ms.max(500), active: HashMap::new(), busy: HashMap::new() }
    }

    pub fn set_intent_base(&mut self, base: u64) {
        self.next_intent = self.next_intent.max(base.max(1));
    }

    pub fn next_intent_id(&self) -> u64 {
        self.next_intent
    }

    pub fn is_busy(&self, lane: LaneId, target: u16) -> bool {
        self.busy.contains_key(&(lane, target))
    }

    pub fn has_inflight(&self) -> bool {
        !self.active.is_empty()
    }

    /// 发起一笔单腿订单；同一 `(lane, target)` 已有在途订单时返回 `None`。
    pub fn submit(&mut self, spec: SingleOrderSpec, now_ms: i64, out: &mut Vec<Command>) -> Option<u64> {
        let key = (spec.lane, spec.target);
        if self.busy.contains_key(&key) {
            return None;
        }
        let intent = self.next_intent;
        self.next_intent += 1;
        let cid = ClientId { lane: spec.lane.0, intent, leg: 0, attempt: 0 };
        let req = OrderReq {
            cid,
            venue: spec.venue,
            pair: spec.target,
            side: spec.side,
            qty: spec.qty,
            limit_px: spec.limit_px,
            tif: spec.tif,
            reduce_only: spec.reduce_only,
            class: if spec.reduce_only { Class::Close } else { Class::Open },
            expire_ms: None,
        };
        self.active.insert(
            cid,
            Inflight { intent, cid, spec, sent_ms: now_ms, filled_qty: Qty::ZERO, fill_notional: 0.0, fees_usd: 0.0, reconciled: false },
        );
        self.busy.insert(key, cid);
        out.push(Command::Place(req));
        Some(intent)
    }

    pub fn on_order_event(&mut self, ev: &OrderEvent, res: &mut Vec<SingleExecOut>) {
        let Some(inf) = self.active.get_mut(&ev.cid) else {
            return;
        };
        match &ev.kind {
            OrderEventKind::Sent | OrderEventKind::Acked => {}
            OrderEventKind::Fill { qty, px, fee_usd } => {
                inf.filled_qty = Qty(inf.filled_qty.0 + qty.0);
                inf.fill_notional += qty.to_f64() * px.to_f64();
                inf.fees_usd += *fee_usd;
                res.push(SingleExecOut::Fill {
                    intent: inf.intent,
                    lane: inf.spec.lane,
                    venue: inf.spec.venue,
                    target: inf.spec.target,
                    side: inf.spec.side,
                    qty: *qty,
                    px: *px,
                    fee_usd: *fee_usd,
                    ts_ms: ev.ts_ms,
                    reduce_only: inf.spec.reduce_only,
                    reason: inf.spec.reason.clone(),
                });
            }
            OrderEventKind::FillAdjust { fee_delta_usd, cost_delta_usd } => {
                inf.fees_usd += *fee_delta_usd;
                inf.fill_notional += *cost_delta_usd;
            }
            OrderEventKind::Done { .. } => {
                let inf = self.active.remove(&ev.cid).unwrap();
                self.busy.remove(&(inf.spec.lane, inf.spec.target));
                let avg_px = if inf.filled_qty.0 > 0 { inf.fill_notional / inf.filled_qty.to_f64() } else { 0.0 };
                res.push(SingleExecOut::Completed {
                    intent: inf.intent,
                    lane: inf.spec.lane,
                    target: inf.spec.target,
                    filled_qty: inf.filled_qty,
                    avg_px,
                    fees_usd: inf.fees_usd,
                    reduce_only: inf.spec.reduce_only,
                    reason: inf.spec.reason,
                });
            }
            OrderEventKind::Rejected { reason } => {
                let inf = self.active.remove(&ev.cid).unwrap();
                self.busy.remove(&(inf.spec.lane, inf.spec.target));
                res.push(SingleExecOut::Rejected {
                    intent: inf.intent,
                    lane: inf.spec.lane,
                    target: inf.spec.target,
                    reason: reason.clone(),
                });
            }
            OrderEventKind::Unknown => {
                inf.reconciled = false;
            }
        }
    }

    /// 周期检查：超过 `timeout_ms` 仍未收到终态的订单发出 `Reconcile`。
    pub fn on_tick(&mut self, now_ms: i64, out: &mut Vec<Command>) {
        for inf in self.active.values_mut() {
            if !inf.reconciled && now_ms - inf.sent_ms >= self.timeout_ms {
                inf.reconciled = true;
                out.push(Command::Reconcile { cid: inf.cid });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::DoneReason;

    #[test]
    fn single_leg_prevents_duplicate_and_completes_on_fill() {
        let mut ex = SingleLegExec::new(2000);
        let spec = SingleOrderSpec {
            lane: LaneId(0),
            venue: Venue::Hyperliquid,
            target: 0,
            side: Side::Buy,
            qty: Qty::from_f64(1.0),
            limit_px: Px::from_f64(100.0),
            tif: Tif::Ioc,
            reduce_only: false,
            reason: "entry".into(),
        };
        let mut cmds = vec![];
        let id = ex.submit(spec.clone(), 1000, &mut cmds).unwrap();
        assert_eq!(cmds.len(), 1);
        assert!(ex.submit(spec, 1100, &mut cmds).is_none(), "在途时不得重复下单");

        let cid = match &cmds[0] {
            Command::Place(r) => r.cid,
            _ => unreachable!(),
        };
        let mut out = vec![];
        ex.on_order_event(&OrderEvent { ts_ms: 1200, cid, kind: OrderEventKind::Fill { qty: Qty::from_f64(1.0), px: Px::from_f64(99.5), fee_usd: 0.04 } }, &mut out);
        ex.on_order_event(&OrderEvent { ts_ms: 1200, cid, kind: OrderEventKind::Done { reason: DoneReason::Filled } }, &mut out);
        assert!(!ex.is_busy(LaneId(0), 0));
        assert!(matches!(out.last(), Some(SingleExecOut::Completed { intent, avg_px, .. }) if *intent == id && (*avg_px - 99.5).abs() < 1e-9));
    }

    #[test]
    fn single_leg_emits_reconcile_after_timeout() {
        let mut ex = SingleLegExec::new(1000);
        let mut cmds = vec![];
        ex.submit(
            SingleOrderSpec {
                lane: LaneId(0),
                venue: Venue::Hyperliquid,
                target: 1,
                side: Side::Sell,
                qty: Qty::from_f64(2.0),
                limit_px: Px::from_f64(50.0),
                tif: Tif::Ioc,
                reduce_only: true,
                reason: "stop".into(),
            },
            1000,
            &mut cmds,
        );
        cmds.clear();
        ex.on_tick(1500, &mut cmds);
        assert!(cmds.is_empty());
        ex.on_tick(2100, &mut cmds);
        assert!(matches!(cmds.as_slice(), [Command::Reconcile { .. }]));
    }
}
