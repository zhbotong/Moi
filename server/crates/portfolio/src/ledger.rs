//! 通用底层持仓账本（策略无关）：按 `(LaneId, VenueId, target)` 维护交易所真实持仓快照与成交增量估计。
//!
//! 所有策略（`spread_arb`、`funding_arb`、`directional`、`market_making`）共用同一套
//! “交易所持仓流为真相 + 快照后成交重放”的底座，各自在其上维护业务视图（Lot / 方向性仓位 / 做市库存）。

use moi_core::trade::{LaneId, Side};
use moi_core::{Qty, VenueId};
use std::collections::{HashMap, VecDeque};

#[derive(Default, Clone, Debug)]
struct PosState {
    size: i64,
    /// 最近一次持仓快照对应的交易所状态时间
    truth_ts: i64,
    /// 快照之后已累计的成交增量（时间, 带符号数量），用于快照到达时重放
    recent: VecDeque<(i64, i64)>,
}

/// 通用底层持仓账本：支持任意交易所（`VenueId`）与任意标的下标（`target: u16`）。
#[derive(Clone, Debug)]
pub struct PositionLedger {
    pos: HashMap<(LaneId, VenueId, u16), PosState>,
    /// 是否用成交回报即时估计持仓。实盘里成交回报与持仓快照先后顺序不可靠，关闭后只信交易所持仓流。
    pub estimate_from_fills: bool,
}

impl Default for PositionLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl PositionLedger {
    pub fn new() -> Self {
        Self { pos: HashMap::new(), estimate_from_fills: true }
    }

    /// 成交的即时估计：`ts_ms <= truth_ts` 的迟到回报不会重复叠加。
    pub fn apply_fill(&mut self, lane: LaneId, venue: VenueId, target: u16, side: Side, qty: Qty, ts_ms: i64) {
        if !self.estimate_from_fills {
            return;
        }
        let st = self.pos.entry((lane, venue, target)).or_default();
        if ts_ms <= st.truth_ts {
            return;
        }
        let d = side.sign() * qty.0;
        st.size += d;
        st.recent.push_back((ts_ms, d));
        while st.recent.len() > 256 || st.recent.front().map_or(false, |(t, _)| ts_ms - *t > 120_000) {
            st.recent.pop_front();
        }
    }

    /// 交易所持仓流（真相）：覆盖估计，并重放快照时刻之后已发生的成交增量。
    pub fn set_position(&mut self, lane: LaneId, venue: VenueId, target: u16, size: Qty, ts_ms: i64) {
        let st = self.pos.entry((lane, venue, target)).or_default();
        if ts_ms < st.truth_ts {
            return;
        }
        st.truth_ts = ts_ms;
        st.recent.retain(|(t, _)| *t > ts_ms);
        st.size = size.0 + st.recent.iter().map(|(_, d)| *d).sum::<i64>();
    }

    pub fn has_truth(&self, lane: LaneId, venue: &VenueId, target: u16) -> bool {
        self.pos.get(&(lane, venue.clone(), target)).map_or(false, |s| s.truth_ts > 0)
    }

    pub fn pos(&self, lane: LaneId, venue: &VenueId, target: u16) -> Qty {
        Qty(self.pos.get(&(lane, venue.clone(), target)).map_or(0, |s| s.size))
    }

    pub fn tracked_targets(&self) -> Vec<(LaneId, u16)> {
        let mut v: Vec<(LaneId, u16)> = self.pos.keys().map(|(l, _, p)| (*l, *p)).collect();
        v.sort();
        v.dedup();
        v
    }

    pub fn all_entries(&self) -> impl Iterator<Item = (&LaneId, &VenueId, u16, Qty)> {
        self.pos.iter().map(|((l, v, t), s)| (l, v, *t, Qty(s.size)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_reconciles_truth_and_fills_for_arbitrary_venue() {
        let mut l = PositionLedger::new();
        let v = VenueId::new("binance");
        l.apply_fill(LaneId(0), v.clone(), 0, Side::Buy, Qty::from_f64(2.0), 1000);
        assert_eq!(l.pos(LaneId(0), &v, 0), Qty::from_f64(2.0));
        assert!(!l.has_truth(LaneId(0), &v, 0));

        // 快照在 t=1000 包含该笔成交，随后 t=1500 又来一笔卖单
        l.apply_fill(LaneId(0), v.clone(), 0, Side::Sell, Qty::from_f64(0.5), 1500);
        l.set_position(LaneId(0), v.clone(), 0, Qty::from_f64(2.0), 1000);
        assert!(l.has_truth(LaneId(0), &v, 0));
        assert_eq!(l.pos(LaneId(0), &v, 0), Qty::from_f64(1.5));

        // 乱序旧快照被忽略
        l.set_position(LaneId(0), v.clone(), 0, Qty::from_f64(99.0), 900);
        assert_eq!(l.pos(LaneId(0), &v, 0), Qty::from_f64(1.5));
    }
}
