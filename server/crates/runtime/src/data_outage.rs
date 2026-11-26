//! Debounced public-market-data alerts, independent of private order-stream health.
use moi_trader::TradeEvent;
use std::collections::HashMap;

#[derive(Default)]
struct Episode {
    since: i64,
    last_alert: Option<i64>,
    healthy_since: Option<i64>,
}

#[derive(Default)]
pub(crate) struct DataOutages {
    pairs: HashMap<i64, Episode>,
}

impl DataOutages {
    pub fn clear(&mut self, pair: i64) {
        self.pairs.remove(&pair);
    }
    #[cfg(test)]
    pub fn observe(&mut self, pair: i64, symbol: &str, issue: Option<&str>, now: i64) -> Option<TradeEvent> {
        self.observe_after(pair, symbol, issue, now, 30_000)
    }
    pub fn observe_after(&mut self, pair: i64, symbol: &str, issue: Option<&str>, now: i64, alert_after_ms: i64) -> Option<TradeEvent> {
        if let Some(issue) = issue {
            let e = self.pairs.entry(pair).or_insert(Episode {
                since: now,
                ..Default::default()
            });
            e.healthy_since = None;
            if now - e.since >= alert_after_ms && e.last_alert.map_or(true, |t| now - t >= 300_000) {
                e.last_alert = Some(now);
                return Some(TradeEvent::Alert {
                    level: "P1",
                    msg: format!(
                        "{symbol} 行情异常持续 {} 秒：{issue}。等待新鲜、完整的盘口；请检查数据连接",
                        (now - e.since) / 1000
                    ),
                });
            }
        } else if let Some(e) = self.pairs.get_mut(&pair) {
            let healthy = *e.healthy_since.get_or_insert(now);
            if now - healthy >= 5000 {
                let e = self.pairs.remove(&pair).unwrap();
                if e.last_alert.is_some() {
                    return Some(TradeEvent::Control(format!(
                        "{symbol} 行情已恢复并稳定 5 秒，本次异常持续 {} 秒；交易仍遵守暂停、冻结和风控状态",
                        (healthy - e.since) / 1000
                    )));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_staleness_alerts_once_and_flapping_does_not_fake_recovery() {
        let mut m = DataOutages::default();
        assert!(m.observe(1, "SNDK", Some("盘口过期"), 0).is_none());
        assert!(m.observe(1, "SNDK", Some("盘口过期"), 29_999).is_none());
        assert!(matches!(
            m.observe(1, "SNDK", Some("盘口过期"), 30_000),
            Some(TradeEvent::Alert { level: "P1", .. })
        ));
        assert!(m.observe(1, "SNDK", Some("盘口过期"), 31_000).is_none());
        assert!(m.observe(1, "SNDK", None, 32_000).is_none());
        assert!(m.observe(1, "SNDK", Some("断线"), 36_000).is_none());
        assert!(m.observe(1, "SNDK", None, 37_000).is_none());
        assert!(m.observe(1, "SNDK", None, 41_999).is_none());
        assert!(matches!(m.observe(1, "SNDK", None, 42_000), Some(TradeEvent::Control(_))));
        assert!(m.observe(1, "SNDK", None, 43_000).is_none());
    }
    #[test]
    fn outage_uses_the_persisted_alert_contract_and_recovery_stays_informational() {
        let mut m = DataOutages::default();
        m.observe(1, "NVDA", Some("FRESH_B 盘口过期"), 0);
        let alert = m.observe(1, "NVDA", Some("FRESH_B 盘口过期"), 30_000).unwrap();
        let row = crate::bot::to_event(6, 30_000, &alert);
        assert_eq!(row.kind, "Alert");
        assert_eq!(row.level, "alert");
        assert!(moi_store::ALERT_EVENT_KINDS.contains(&row.kind.as_str()));
        assert!(row.json.contains("FRESH_B"));
        m.observe(1, "NVDA", None, 31_000);
        let recovered = m.observe(1, "NVDA", None, 36_000).unwrap();
        assert_eq!(crate::bot::to_event(6, 36_000, &recovered).level, "info");
    }
    #[test]
    fn short_gaps_are_quiet_and_long_gaps_have_bounded_reminders() {
        let mut m = DataOutages::default();
        m.observe(1, "A", Some("断线"), 0);
        m.observe(1, "A", None, 1000);
        assert!(m.observe(1, "A", None, 6000).is_none());
        assert!(m.pairs.is_empty());
        m.observe(2, "B", Some("断线"), 10_000);
        assert!(m.observe(2, "B", Some("断线"), 40_000).is_some());
        assert!(m.observe(2, "B", Some("断线"), 339_999).is_none());
        assert!(m.observe(2, "B", Some("断线"), 340_000).is_some());
        m.clear(2);
        assert!(m.observe(2, "B", Some("断线"), 350_000).is_none(), "re-enabled pairs start a new episode");
    }
    #[test]
    fn quiet_market_uses_longer_threshold_while_dead_feed_escalates_immediately() {
        let mut m = DataOutages::default();
        assert!(m.observe_after(1, "NVDA", Some("FRESH_A 盘口暂无变动"), 0, 180_000).is_none());
        assert!(m.observe_after(1, "NVDA", Some("FRESH_A 盘口暂无变动"), 60_000, 180_000).is_none());
        // 连接真正停流后阈值切回 30s，立即触发告警
        assert!(matches!(
            m.observe_after(1, "NVDA", Some("FRESH_A 断流"), 61_000, 30_000),
            Some(TradeEvent::Alert { level: "P1", .. })
        ));
    }
}
