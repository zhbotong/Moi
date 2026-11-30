//! L3 价差套利策略自管理：边际衰减（edge EWMA）与单笔大亏停用品种。
//!
//! 这些规则依赖 `ClosedLot` 的 `expected_margin_bp / realized_margin_bp` 与价差波动 `sigma_x`，
//! 属于价差套利专属的策略退出与自衰减逻辑，不再混入全局硬风控（`moi-risk`）。

use crate::params::SpreadExitParams;
use moi_core::trade::AlertLevel;
use moi_portfolio::ClosedLot;
use moi_risk::RiskEvent;
use std::collections::HashMap;

#[derive(Clone, Debug)]
struct EdgeDecay {
    ratio: f64,
    n: u32,
}

#[derive(Clone, Debug, Default)]
pub struct EdgeTracker {
    edge: HashMap<u16, EdgeDecay>,
}

impl EdgeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear_pair(&mut self, pair: u16) {
        self.edge.remove(&pair);
    }

    /// 边际衰减：阈值乘数（近期实现边际 / 预期边际 < `edge_degrade_below` 时 × `edge_degrade_mult`）
    pub fn threshold_mult(&self, pair: u16, p: &SpreadExitParams) -> f64 {
        match self.edge.get(&pair) {
            Some(e) if e.n >= p.edge_min_samples && e.ratio < p.edge_degrade_below => p.edge_degrade_mult,
            _ => 1.0,
        }
    }

    pub fn edge_ratio(&self, pair: u16) -> Option<f64> {
        self.edge.get(&pair).map(|e| e.ratio)
    }

    /// 一个 lot 平仓结算后：更新边际衰减与单笔大亏检查。
    /// 返回 `(是否需要停用该品种, 产生的风控事件)`。
    pub fn on_closed(&mut self, c: &ClosedLot, sigma_x: f64, p: &SpreadExitParams, already_disabled: bool) -> (bool, Vec<RiskEvent>) {
        let mut ev = Vec::new();
        let mut disable = false;

        if c.expected_margin_bp > 0.0 {
            let ratio = (c.realized_margin_bp / c.expected_margin_bp).clamp(-1.0, 2.0);
            let a = 2.0 / (p.edge_ewma_window + 1.0);
            let e = self.edge.entry(c.pair).or_insert(EdgeDecay { ratio: 1.0, n: 0 });
            e.ratio += a * (ratio - e.ratio);
            e.n += 1;
            if e.n >= p.edge_min_samples && e.ratio < p.edge_disable_below && !already_disabled && !disable {
                disable = true;
                ev.push(RiskEvent::PairDisabled(
                    c.pair,
                    format!("边际衰减：实现/预期 EWMA = {:.2} < {}", e.ratio, p.edge_disable_below),
                ));
                ev.push(RiskEvent::Alert(AlertLevel::P1, format!("品种 {} 因边际衰减被停用", c.pair)));
            }
        }

        let stop = p.s_stop(sigma_x);
        if c.net_bp <= -p.trade_loss_mult * stop && !already_disabled && !disable {
            disable = true;
            ev.push(RiskEvent::PairDisabled(
                c.pair,
                format!("单笔亏损 {:.1}bp 超过 {}×S_stop", c.net_bp, p.trade_loss_mult),
            ));
            ev.push(RiskEvent::Alert(AlertLevel::P0, format!("品种 {} 单笔亏损 {:.1}bp，已停用", c.pair, c.net_bp)));
        }

        (disable, ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::{Dir, LaneId};

    fn closed(pair: u16, net_bp: f64, exp: f64, real: f64) -> ClosedLot {
        ClosedLot {
            id: 1,
            lane: LaneId(0),
            pair,
            dir: Dir::Plus,
            qty: 1.0,
            open_ts: 0,
            close_ts: 1,
            entry_edge_bp: 0.0,
            close_cost_bp: 0.0,
            gross_bp: net_bp,
            fees_bp: 0.0,
            funding_bp: 0.0,
            net_bp,
            net_usd: net_bp / 100.0,
            expected_margin_bp: exp,
            realized_margin_bp: real,
            reason: "t".into(),
        }
    }

    #[test]
    fn edge_decay_degrades_threshold_and_disables_pair() {
        let mut t = EdgeTracker::new();
        let p = SpreadExitParams { edge_min_samples: 3, edge_ewma_window: 3.0, ..Default::default() };
        for _ in 0..3 {
            let (dis, _) = t.on_closed(&closed(0, 1.0, 10.0, 2.0), 2.0, &p, false);
            assert!(!dis);
        }
        assert!(t.threshold_mult(0, &p) > 1.0);
        let mut disabled = false;
        for _ in 0..20 {
            let (dis, _) = t.on_closed(&closed(0, 0.0, 10.0, 0.0), 2.0, &p, disabled);
            if dis {
                disabled = true;
                break;
            }
        }
        assert!(disabled);
    }

    #[test]
    fn large_single_trade_loss_disables_pair() {
        let mut t = EdgeTracker::new();
        let p = SpreadExitParams::default();
        let (dis, ev) = t.on_closed(&closed(1, -50.0, 10.0, 0.0), 2.0, &p, false);
        assert!(dis);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::PairDisabled(1, _))));
    }
}
