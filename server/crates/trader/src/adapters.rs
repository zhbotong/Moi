//! 适配器：把 `Engine` 与交易核心的状态包装成执行层要求的只读接口。

use crate::params::TradeParams;
use moi_accounts::LaneCfg;
use moi_core::trade::LaneId;
use moi_core::{Qty, Venue};
use moi_execution::{Exec, GuardView, PriceRule, Quotes};
use moi_portfolio::Portfolio;
use moi_strategy::{Engine, LighterTier};

pub struct EngQuotes<'a>(pub &'a Engine);

impl Quotes for EngQuotes<'_> {
    fn vwap(&self, pair: u16, venue: Venue, buy: bool, q: Qty) -> Option<f64> {
        self.0.vwap(pair as usize, venue, buy, q)
    }
    fn best(&self, pair: u16, venue: Venue) -> Option<(f64, f64)> {
        self.0.best_bid_ask(pair as usize, venue)
    }
    fn sigma_1s(&self, pair: u16) -> f64 {
        self.0.sigma_1s(pair as usize)
    }
    fn rule(&self, pair: u16, venue: Venue) -> PriceRule {
        let m = self.0.pair_meta(pair as usize);
        match venue {
            Venue::Hyperliquid => PriceRule::Hl { sz_decimals: m.hl_sz_decimals },
            Venue::Lighter => PriceRule::Lt { price_decimals: m.lighter_price_decimals },
        }
    }
    fn qty_step(&self, pair: u16) -> Qty {
        self.0.qty_step(pair as usize)
    }
}

pub struct GView<'a> {
    pub eng: &'a Engine,
    pub port: &'a Portfolio,
    pub exec: &'a Exec,
    pub lanes: &'a [LaneCfg],
    pub p: &'a TradeParams,
    pub now_ms: i64,
}

impl GuardView for GView<'_> {
    fn watch(&self) -> Vec<(LaneId, u16)> {
        self.port.tracked()
    }
    fn pos(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty {
        self.port.pos(lane, venue, pair)
    }
    fn expected_pos(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty {
        Qty(self.port.expected_pos_from_lots(lane, venue, pair))
    }
    fn lead_venue(&self, lane: LaneId, pair: u16) -> Option<Venue> {
        self.exec.handover_lead(lane, pair)
    }
    fn mid_px(&self, pair: u16) -> Option<f64> {
        self.eng.mid(pair as usize, Venue::Hyperliquid).or_else(|| self.eng.mid(pair as usize, Venue::Lighter))
    }
    fn step(&self, pair: u16) -> Qty {
        self.eng.qty_step(pair as usize)
    }
    fn covered(&self, lane: LaneId, pair: u16, now_ms: i64) -> bool {
        self.exec.covered(lane, pair, now_ms)
    }
    fn guard_inflight(&self, lane: LaneId, pair: u16) -> bool {
        self.exec.guard_inflight(lane, pair)
    }
    fn tradable(&self, venue: Venue, pair: u16) -> bool {
        self.eng.venue_ok(pair as usize, venue, self.now_ms)
    }
    fn cost_bp(&self, venue: Venue, pair: u16, buy: bool, qty: Qty) -> Option<f64> {
        let mid = self.eng.mid(pair as usize, venue)?;
        let v = self.eng.vwap(pair as usize, venue, buy, qty)?;
        Some(if buy { (v - mid) / mid } else { (mid - v) / mid } * 1e4)
    }
    fn latency_ms(&self, venue: Venue) -> i64 {
        match venue {
            Venue::Hyperliquid => self.p.latency_hl_ms,
            Venue::Lighter => self.p.latency_lighter_ms,
        }
    }
    fn sigma_1s(&self, pair: u16) -> f64 {
        self.eng.sigma_1s(pair as usize)
    }
    fn t_grace_ms(&self, lane: LaneId) -> i64 {
        match self.lanes.iter().find(|l| l.id == lane).map(|l| l.tier) {
            Some(LighterTier::Premium) => self.p.t_grace_premium_ms,
            _ => self.p.t_grace_standard_ms,
        }
    }
}
