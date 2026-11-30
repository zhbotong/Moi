//! 单所方向性策略业务持仓账本（建立在 `PositionLedger` 之上）。

use crate::PositionLedger;
use moi_core::trade::{LaneId, Side};
use moi_core::{Qty, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectionalPos {
    pub target: u16,
    pub side: Side,
    pub qty: Qty,
    pub entry_px: f64,
    pub open_ts: i64,
    /// 追踪止损用：持仓期间最有利价格（多头取最高价，空头取最低价）
    pub best_px: f64,
    pub fees_usd: f64,
}

impl DirectionalPos {
    pub fn notional_usd(&self, mark_px: f64) -> f64 {
        self.qty.to_f64().abs() * mark_px
    }

    pub fn unrealized_usd(&self, mark_px: f64) -> f64 {
        let q = self.qty.to_f64();
        let raw = match self.side {
            Side::Buy => (mark_px - self.entry_px) * q,
            Side::Sell => (self.entry_px - mark_px) * q,
        };
        raw - self.fees_usd
    }

    pub fn unrealized_bp(&self, mark_px: f64) -> f64 {
        if self.entry_px <= 0.0 || mark_px <= 0.0 {
            return 0.0;
        }
        let raw_bp = match self.side {
            Side::Buy => 1e4 * (mark_px / self.entry_px).ln(),
            Side::Sell => 1e4 * (self.entry_px / mark_px).ln(),
        };
        let open_notional = (self.qty.to_f64() * self.entry_px).max(1e-9);
        raw_bp - self.fees_usd / open_notional * 1e4
    }

    pub fn update_best(&mut self, mark_px: f64) {
        if mark_px <= 0.0 {
            return;
        }
        match self.side {
            Side::Buy => self.best_px = self.best_px.max(mark_px),
            Side::Sell => {
                if self.best_px <= 0.0 || mark_px < self.best_px {
                    self.best_px = mark_px;
                }
            }
        }
    }

    /// 相对最有利价格的回撤（bp，非负）
    pub fn pullback_bp(&self, mark_px: f64) -> f64 {
        if self.best_px <= 0.0 || mark_px <= 0.0 {
            return 0.0;
        }
        match self.side {
            Side::Buy => 1e4 * (self.best_px / mark_px).ln().max(0.0),
            Side::Sell => 1e4 * (mark_px / self.best_px).ln().max(0.0),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClosedDirectionalTrade {
    pub target: u16,
    pub side: Side,
    pub qty: f64,
    pub entry_px: f64,
    pub exit_px: f64,
    pub open_ts: i64,
    pub close_ts: i64,
    pub fees_usd: f64,
    pub net_usd: f64,
    pub net_bp: f64,
    pub reason: String,
}

const CLOSED_KEEP: usize = 2000;

#[derive(Clone, Debug, Default)]
pub struct DirectionalBook {
    pub ledger: PositionLedger,
    positions: BTreeMap<u16, DirectionalPos>,
    closed: VecDeque<ClosedDirectionalTrade>,
    pub realized_usd_today: f64,
    pub realized_usd_total: f64,
}

impl DirectionalBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pos(&self, target: u16) -> Option<&DirectionalPos> {
        self.positions.get(&target)
    }

    pub fn pos_mut(&mut self, target: u16) -> Option<&mut DirectionalPos> {
        self.positions.get_mut(&target)
    }

    pub fn positions(&self) -> impl Iterator<Item = &DirectionalPos> {
        self.positions.values()
    }

    pub fn closed(&self) -> impl Iterator<Item = &ClosedDirectionalTrade> {
        self.closed.iter()
    }

    pub fn snapshot_positions(&self) -> Vec<DirectionalPos> {
        self.positions.values().cloned().collect()
    }

    pub fn restore_positions(&mut self, list: Vec<DirectionalPos>) {
        self.positions.clear();
        for p in list {
            if p.qty.0 > 0 {
                self.positions.insert(p.target, p);
            }
        }
    }

    pub fn on_open_fill(&mut self, lane: LaneId, venue: VenueId, target: u16, side: Side, qty: Qty, px: f64, fee_usd: f64, ts_ms: i64) {
        self.ledger.apply_fill(lane, venue, target, side, qty, ts_ms);
        if qty.0 <= 0 {
            return;
        }
        match self.positions.get_mut(&target) {
            Some(p) if p.side == side => {
                let old_q = p.qty.to_f64();
                let add_q = qty.to_f64();
                let new_q = old_q + add_q;
                if new_q > 0.0 {
                    p.entry_px = (p.entry_px * old_q + px * add_q) / new_q;
                }
                p.qty = Qty(p.qty.0 + qty.0);
                p.fees_usd += fee_usd;
                p.update_best(px);
            }
            _ => {
                self.positions.insert(
                    target,
                    DirectionalPos { target, side, qty, entry_px: px, open_ts: ts_ms, best_px: px, fees_usd: fee_usd },
                );
            }
        }
    }

    pub fn on_close_fill(
        &mut self,
        lane: LaneId,
        venue: VenueId,
        target: u16,
        qty: Qty,
        px: f64,
        fee_usd: f64,
        ts_ms: i64,
        reason: &str,
    ) -> Option<ClosedDirectionalTrade> {
        let pos = self.positions.get_mut(&target)?;
        let close_side = pos.side.opposite();
        self.ledger.apply_fill(lane, venue, target, close_side, qty, ts_ms);
        let q_close = qty.0.min(pos.qty.0);
        if q_close <= 0 {
            return None;
        }
        let frac = q_close as f64 / pos.qty.0.max(1) as f64;
        let open_fee_part = pos.fees_usd * frac;
        pos.fees_usd -= open_fee_part;
        pos.qty = Qty(pos.qty.0 - q_close);

        let qf = Qty(q_close).to_f64();
        let gross_usd = match pos.side {
            Side::Buy => (px - pos.entry_px) * qf,
            Side::Sell => (pos.entry_px - px) * qf,
        };
        let total_fees = open_fee_part + fee_usd;
        let net_usd = gross_usd - total_fees;
        let open_notional = (qf * pos.entry_px).max(1e-9);
        let net_bp = net_usd / open_notional * 1e4;

        let trade = ClosedDirectionalTrade {
            target,
            side: pos.side,
            qty: qf,
            entry_px: pos.entry_px,
            exit_px: px,
            open_ts: pos.open_ts,
            close_ts: ts_ms,
            fees_usd: total_fees,
            net_usd,
            net_bp,
            reason: reason.to_string(),
        };
        if pos.qty.0 == 0 {
            self.positions.remove(&target);
        }
        self.realized_usd_today += net_usd;
        self.realized_usd_total += net_usd;
        self.closed.push_back(trade.clone());
        while self.closed.len() > CLOSED_KEEP {
            self.closed.pop_front();
        }
        Some(trade)
    }

    pub fn total_notional_usd(&self, mark_px: impl Fn(u16) -> f64) -> f64 {
        self.positions.values().map(|p| p.notional_usd(mark_px(p.target))).sum()
    }

    pub fn total_unrealized_usd(&self, mark_px: impl Fn(u16) -> f64) -> f64 {
        self.positions.values().map(|p| p.unrealized_usd(mark_px(p.target))).sum()
    }

    pub fn reset_day(&mut self) {
        self.realized_usd_today = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_open_close_and_trailing_pullback() {
        let mut b = DirectionalBook::new();
        let v = VenueId::new("hyperliquid");
        b.on_open_fill(LaneId(0), v.clone(), 0, Side::Buy, Qty::from_f64(2.0), 100.0, 0.05, 1000);
        {
            let p = b.pos_mut(0).unwrap();
            p.update_best(105.0);
            assert!((p.pullback_bp(104.0) - 1e4 * (105.0f64 / 104.0).ln()).abs() < 1e-6);
        }
        let tr = b.on_close_fill(LaneId(0), v, 0, Qty::from_f64(2.0), 104.0, 0.05, 5000, "take-profit").unwrap();
        assert!((tr.net_usd - (8.0 - 0.10)).abs() < 1e-9);
        assert!(b.pos(0).is_none());
        assert!((b.realized_usd_total - 7.90).abs() < 1e-9);
    }
}
