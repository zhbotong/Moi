//! 做市策略库存账本（建立在 `PositionLedger` 之上）：追踪净库存、均价成本与已实现/未实现盈亏。

use crate::PositionLedger;
use moi_core::trade::{LaneId, Side};
use moi_core::{Qty, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InventoryPos {
    pub target: u16,
    /// 带符号净库存（多头为正，空头为负）
    pub net_qty: Qty,
    pub avg_px: f64,
    pub realized_usd: f64,
    pub fees_usd: f64,
}

impl InventoryPos {
    pub fn inventory_usd(&self, mid_px: f64) -> f64 {
        self.net_qty.to_f64() * mid_px
    }

    pub fn unrealized_usd(&self, mid_px: f64) -> f64 {
        self.net_qty.to_f64() * (mid_px - self.avg_px)
    }
}

#[derive(Clone, Debug, Default)]
pub struct InventoryBook {
    pub ledger: PositionLedger,
    items: BTreeMap<u16, InventoryPos>,
    pub realized_usd_today: f64,
    pub realized_usd_total: f64,
}

impl InventoryBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, target: u16) -> Option<&InventoryPos> {
        self.items.get(&target)
    }

    pub fn on_fill(&mut self, lane: LaneId, venue: VenueId, target: u16, side: Side, qty: Qty, px: f64, fee_usd: f64, ts_ms: i64) {
        self.ledger.apply_fill(lane, venue, target, side, qty, ts_ms);
        let e = self.items.entry(target).or_insert_with(|| InventoryPos { target, ..Default::default() });
        let signed = side.sign() * qty.0;
        let old = e.net_qty.0;
        let new = old + signed;
        if old == 0 || old.signum() == signed.signum() {
            // 同向加仓：更新加权均价
            let old_abs = (old.abs() as f64) / moi_core::SCALE as f64;
            let add_abs = qty.to_f64();
            let tot = old_abs + add_abs;
            if tot > 0.0 {
                e.avg_px = (e.avg_px * old_abs + px * add_abs) / tot;
            }
        } else {
            // 反向减仓或反手：结算已平部分
            let closed_raw = old.abs().min(signed.abs());
            let closed_f = closed_raw as f64 / moi_core::SCALE as f64;
            let pnl = if old > 0 { (px - e.avg_px) * closed_f } else { (e.avg_px - px) * closed_f };
            e.realized_usd += pnl;
            self.realized_usd_today += pnl;
            self.realized_usd_total += pnl;
            if new == 0 {
                e.avg_px = 0.0;
            } else if new.signum() != old.signum() {
                e.avg_px = px;
            }
        }
        e.net_qty = Qty(new);
        e.fees_usd += fee_usd;
        self.realized_usd_today -= fee_usd;
        self.realized_usd_total -= fee_usd;
    }

    pub fn gross_notional_usd(&self, mid_px: impl Fn(u16) -> f64) -> f64 {
        self.items.values().map(|p| p.inventory_usd(mid_px(p.target)).abs()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_tracks_avg_cost_and_flip() {
        let mut b = InventoryBook::new();
        let v = VenueId::new("hyperliquid");
        b.on_fill(LaneId(0), v.clone(), 0, Side::Buy, Qty::from_f64(1.0), 100.0, 0.0, 1);
        b.on_fill(LaneId(0), v.clone(), 0, Side::Buy, Qty::from_f64(1.0), 102.0, 0.0, 2);
        let p = b.get(0).unwrap();
        assert_eq!(p.net_qty, Qty::from_f64(2.0));
        assert!((p.avg_px - 101.0).abs() < 1e-9);
        // 卖出 3 张 @ 103：平 2 张赚 $4，反手空 1 张均价 103
        b.on_fill(LaneId(0), v, 0, Side::Sell, Qty::from_f64(3.0), 103.0, 0.1, 3);
        let p = b.get(0).unwrap();
        assert_eq!(p.net_qty, Qty::from_f64(-1.0));
        assert!((p.avg_px - 103.0).abs() < 1e-9);
        assert!((b.realized_usd_total - 3.9).abs() < 1e-9);
    }
}
