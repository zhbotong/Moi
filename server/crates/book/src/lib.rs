//! moi-book：L2 订单簿、VWAP/冲击价、Lighter 增量的 nonce 连续性检查。

use moi_core::{Level, Px, Qty, SCALE};
use std::collections::BTreeMap;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Side {
    Bid,
    Ask,
}

/// 单个交易所的一本订单簿（价格 → 数量，均为 1e-8 定点）。
#[derive(Clone, Debug, Default)]
pub struct Book {
    bids: BTreeMap<i64, i64>,
    asks: BTreeMap<i64, i64>,
}

impl Book {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
    }
    pub fn replace(&mut self, bids: &[Level], asks: &[Level]) {
        self.clear();
        self.apply(bids, asks);
    }
    /// 应用若干档：`qty <= 0` 删除，否则设置。
    pub fn apply(&mut self, bids: &[Level], asks: &[Level]) {
        for l in bids {
            set(&mut self.bids, l);
        }
        for l in asks {
            set(&mut self.asks, l);
        }
    }
    /// 把最新 BBO 叠加到当前整本盘口上：用 BBO 刷新顶档并裁掉被击穿的旧挂单，保留更深的档位。
    pub fn overlay_bbo(&self, bid: Option<Level>, ask: Option<Level>) -> Book {
        let mut out = self.clone();
        match bid {
            Some(b) => {
                let _ = out.bids.split_off(&b.px.0);
                if b.qty.0 > 0 {
                    out.bids.insert(b.px.0, b.qty.0);
                }
            }
            None => out.bids.clear(),
        }
        match ask {
            Some(a) => {
                out.asks = out.asks.split_off(&a.px.0);
                out.asks.remove(&a.px.0);
                if a.qty.0 > 0 {
                    out.asks.insert(a.px.0, a.qty.0);
                }
            }
            None => out.asks.clear(),
        }
        out
    }
    pub fn best_bid(&self) -> Option<Level> {
        self.bids.iter().next_back().map(|(p, q)| Level { px: Px(*p), qty: Qty(*q) })
    }
    pub fn best_ask(&self) -> Option<Level> {
        self.asks.iter().next().map(|(p, q)| Level { px: Px(*p), qty: Qty(*q) })
    }
    pub fn is_one_sided(&self) -> bool {
        self.bids.is_empty() || self.asks.is_empty()
    }
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => b.px >= a.px,
            _ => false,
        }
    }
    pub fn mid(&self) -> Option<f64> {
        Some((self.best_bid()?.px.to_f64() + self.best_ask()?.px.to_f64()) / 2.0)
    }
    /// 买一卖一价差（bp）。
    pub fn spread_bp(&self) -> Option<f64> {
        let (b, a) = (self.best_bid()?.px.to_f64(), self.best_ask()?.px.to_f64());
        Some(1e4 * (a / b).ln())
    }
    pub fn len(&self) -> (usize, usize) {
        (self.bids.len(), self.asks.len())
    }

    /// 在卖盘上买入数量 `q` 的均价（VWAP）；深度不足返回 `None`。
    pub fn buy_vwap(&self, q: Qty) -> Option<f64> {
        vwap(self.asks.iter(), q)
    }
    /// 在买盘上卖出数量 `q` 的均价（VWAP）；深度不足返回 `None`。
    pub fn sell_vwap(&self, q: Qty) -> Option<f64> {
        vwap(self.bids.iter().rev(), q)
    }
    /// 距离最优价 `bp` 以内的累计名义额（美元）。
    pub fn depth_usd_within_bp(&self, side: Side, bp: f64) -> f64 {
        let f = (bp / 1e4).exp();
        let mut tot = 0f64;
        match side {
            Side::Bid => {
                let Some(b) = self.best_bid() else { return 0.0 };
                let floor = b.px.to_f64() / f;
                for (p, q) in self.bids.iter().rev() {
                    let px = *p as f64 / SCALE as f64;
                    if px < floor {
                        break;
                    }
                    tot += px * (*q as f64 / SCALE as f64);
                }
            }
            Side::Ask => {
                let Some(a) = self.best_ask() else { return 0.0 };
                let cap = a.px.to_f64() * f;
                for (p, q) in self.asks.iter() {
                    let px = *p as f64 / SCALE as f64;
                    if px > cap {
                        break;
                    }
                    tot += px * (*q as f64 / SCALE as f64);
                }
            }
        }
        tot
    }
    /// 前 n 档（最优在前），用于展示。
    pub fn top(&self, side: Side, n: usize) -> Vec<(f64, f64)> {
        let conv = |(p, q): (&i64, &i64)| (*p as f64 / SCALE as f64, *q as f64 / SCALE as f64);
        match side {
            Side::Bid => self.bids.iter().rev().take(n).map(conv).collect(),
            Side::Ask => self.asks.iter().take(n).map(conv).collect(),
        }
    }
}

fn set(m: &mut BTreeMap<i64, i64>, l: &Level) {
    if l.qty.0 <= 0 {
        m.remove(&l.px.0);
    } else {
        m.insert(l.px.0, l.qty.0);
    }
}

fn vwap<'a>(levels: impl Iterator<Item = (&'a i64, &'a i64)>, q: Qty) -> Option<f64> {
    if q.0 <= 0 {
        return None;
    }
    let (mut rem, mut cost): (i128, i128) = (q.0 as i128, 0);
    for (p, sz) in levels {
        let take = rem.min(*sz as i128);
        cost += take * *p as i128;
        rem -= take;
        if rem == 0 {
            break;
        }
    }
    if rem > 0 {
        return None;
    }
    // cost 的标度是 1e-16，除以 q 后回到 1e-8
    Some((cost as f64 / q.0 as f64) / SCALE as f64)
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DeltaError {
    #[error("订单簿未同步（等待快照）")]
    NotSynced,
    #[error("nonce 断档：本地 {have}，增量 begin_nonce={begin}")]
    Gap { have: u64, begin: u64 },
}

/// 增量订单簿：快照 + 增量，每条增量检查 `begin_nonce == 上一条 nonce`。
#[derive(Clone, Debug, Default)]
pub struct IncrementalBook {
    pub book: Book,
    nonce: Option<u64>,
    pub gaps: u64,
}

/// 兼容旧名
pub type LighterBook = IncrementalBook;

impl IncrementalBook {
    pub fn is_synced(&self) -> bool {
        self.nonce.is_some()
    }
    pub fn snapshot(&mut self, bids: &[Level], asks: &[Level], nonce: Option<u64>) {
        self.book.replace(bids, asks);
        self.nonce = nonce.or(Some(0));
    }
    /// 成功返回 `Ok(true)` 表示已应用，`Ok(false)` 表示陈旧增量被忽略。
    pub fn delta(&mut self, begin_nonce: u64, nonce: u64, bids: &[Level], asks: &[Level]) -> Result<bool, DeltaError> {
        let Some(have) = self.nonce else { return Err(DeltaError::NotSynced) };
        if nonce <= have {
            return Ok(false);
        }
        if begin_nonce != have {
            self.gaps += 1;
            self.nonce = None;
            self.book.clear();
            return Err(DeltaError::Gap { have, begin: begin_nonce });
        }
        self.book.apply(bids, asks);
        self.nonce = Some(nonce);
        Ok(true)
    }
    pub fn invalidate(&mut self) {
        self.nonce = None;
        self.book.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn lv(p: &str, q: &str) -> Level {
        Level { px: Px::parse(p).unwrap(), qty: Qty::parse(q).unwrap() }
    }

    #[test]
    fn best_mid_spread() {
        let mut b = Book::new();
        b.replace(&[lv("99", "1"), lv("98", "2")], &[lv("101", "1"), lv("102", "3")]);
        assert_eq!(b.best_bid().unwrap().px, Px::parse("99").unwrap());
        assert_eq!(b.best_ask().unwrap().px, Px::parse("101").unwrap());
        assert!((b.mid().unwrap() - 100.0).abs() < 1e-9);
        assert!(!b.is_crossed());
        assert!((b.spread_bp().unwrap() - 1e4 * (101f64 / 99f64).ln()).abs() < 1e-9);
    }

    #[test]
    fn vwap_walks_levels() {
        let mut b = Book::new();
        b.replace(&[lv("99", "1"), lv("98", "2")], &[lv("101", "1"), lv("102", "3")]);
        // 买 2：1@101 + 1@102 -> 101.5
        assert!((b.buy_vwap(Qty::parse("2").unwrap()).unwrap() - 101.5).abs() < 1e-9);
        // 卖 2：1@99 + 1@98 -> 98.5
        assert!((b.sell_vwap(Qty::parse("2").unwrap()).unwrap() - 98.5).abs() < 1e-9);
        // 深度不足
        assert!(b.buy_vwap(Qty::parse("5").unwrap()).is_none());
        assert!(b.sell_vwap(Qty::parse("3.01").unwrap()).is_none());
    }

    #[test]
    fn overlay_bbo_updates_top_and_preserves_consistent_depth() {
        let mut b = Book::new();
        b.replace(
            &[lv("100", "10"), lv("99", "20"), lv("98", "30")],
            &[lv("101", "10"), lv("102", "20"), lv("103", "30")],
        );
        // 盘口收窄：新顶档插入且保留原有深档
        let m1 = b.overlay_bbo(Some(lv("100.5", "5")), Some(lv("100.8", "6")));
        assert_eq!(m1.top(Side::Bid, 5), vec![(100.5, 5.0), (100.0, 10.0), (99.0, 20.0), (98.0, 30.0)]);
        assert_eq!(m1.top(Side::Ask, 5), vec![(100.8, 6.0), (101.0, 10.0), (102.0, 20.0), (103.0, 30.0)]);
        assert!(!m1.is_crossed());
        // 价格下移击穿旧买一：旧 100 档被裁掉，新买一 99 覆盖旧 99 档，98 保留
        let m2 = b.overlay_bbo(Some(lv("99", "8")), Some(lv("100", "7")));
        assert_eq!(m2.top(Side::Bid, 5), vec![(99.0, 8.0), (98.0, 30.0)]);
        assert_eq!(m2.top(Side::Ask, 5), vec![(100.0, 7.0), (101.0, 10.0), (102.0, 20.0), (103.0, 30.0)]);
        assert!(!m2.is_crossed());
        // 单边空：清空该侧
        let m3 = b.overlay_bbo(None, Some(lv("101", "2")));
        assert!(m3.is_one_sided());
        assert_eq!(m3.top(Side::Ask, 3), vec![(101.0, 2.0), (102.0, 20.0), (103.0, 30.0)]);
    }

    #[test]
    fn depth_within_bp() {
        let mut b = Book::new();
        b.replace(&[lv("100", "1"), lv("99.95", "1"), lv("99", "10")], &[lv("100.1", "2")]);
        // 10bp 以内的买盘：100 与 99.95（5bp），不含 99
        let d = b.depth_usd_within_bp(Side::Bid, 10.0);
        assert!((d - (100.0 + 99.95)).abs() < 1e-6, "{d}");
    }

    #[test]
    fn lighter_delta_continuity() {
        let mut lb = LighterBook::default();
        assert_eq!(lb.delta(1, 2, &[], &[]), Err(DeltaError::NotSynced));
        lb.snapshot(&[lv("99", "1")], &[lv("101", "1")], Some(10));
        assert_eq!(lb.delta(10, 11, &[lv("99", "0")], &[lv("100.5", "2")]), Ok(true));
        assert_eq!(lb.book.best_bid(), None);
        assert_eq!(lb.book.best_ask().unwrap().px, Px::parse("100.5").unwrap());
        // 陈旧增量被忽略
        assert_eq!(lb.delta(9, 10, &[], &[]), Ok(false));
        // 断档
        assert_eq!(lb.delta(20, 21, &[], &[]), Err(DeltaError::Gap { have: 11, begin: 20 }));
        assert!(!lb.is_synced());
        assert_eq!(lb.gaps, 1);
    }

    proptest! {
        // 增量应用后的簿 == 对最终状态直接取快照
        #[test]
        fn deltas_equal_snapshot(ops in proptest::collection::vec((0u8..2, 90i64..110, 0i64..5), 1..60)) {
            let mut lb = LighterBook::default();
            lb.snapshot(&[], &[], Some(0));
            let mut truth_b: BTreeMap<i64,i64> = BTreeMap::new();
            let mut truth_a: BTreeMap<i64,i64> = BTreeMap::new();
            let mut n = 0u64;
            for (side, px, qty) in ops {
                let l = Level { px: Px(px * SCALE), qty: Qty(qty * SCALE) };
                let (bids, asks) = if side == 0 { (vec![l], vec![]) } else { (vec![], vec![l]) };
                lb.delta(n, n + 1, &bids, &asks).unwrap();
                n += 1;
                let m = if side == 0 { &mut truth_b } else { &mut truth_a };
                if qty == 0 { m.remove(&(px * SCALE)); } else { m.insert(px * SCALE, qty * SCALE); }
            }
            let mut snap = Book::new();
            let to_levels = |m: &BTreeMap<i64,i64>| m.iter().map(|(p,q)| Level{px:Px(*p),qty:Qty(*q)}).collect::<Vec<_>>();
            snap.replace(&to_levels(&truth_b), &to_levels(&truth_a));
            prop_assert_eq!(lb.book.top(Side::Bid, 1000), snap.top(Side::Bid, 1000));
            prop_assert_eq!(lb.book.top(Side::Ask, 1000), snap.top(Side::Ask, 1000));
        }
    }
}
