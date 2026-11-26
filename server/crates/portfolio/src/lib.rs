//! moi-portfolio：lot、持仓账本、PnL（收敛 / 手续费 / 资金费）、冷却。
//!
//! 持仓以交易所持仓流为真相（`set_position`）；成交只是即时的估计（`apply_fill`），随后被持仓流校正。

use moi_core::trade::{Dir, LaneId, PositionUpdate, Side};
use moi_core::{bp_ln, Px, Qty, Venue};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// 持仓账本的一项：以交易所持仓流（带状态时间戳）为真相，成交只是在两次快照之间的增量估计。
#[derive(Default, Clone, Debug)]
struct PosState {
    size: i64,
    /// 最近一次持仓快照对应的交易所状态时间
    truth_ts: i64,
    /// 快照之后已累计的成交增量（时间, 带符号数量），用于快照到达时重放
    recent: VecDeque<(i64, i64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lot {
    pub id: u64,
    pub lane: LaneId,
    pub pair: u16,
    /// 持久化用的稳定匹配对主键（重排/调整 Bot 匹配对列表时用于还原 `pair` 下标；旧存档缺省为 None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_pair_id: Option<i64>,
    pub dir: Dir,
    pub layer: usize,
    /// 剩余数量（部分平仓后减少）
    pub qty: Qty,
    pub qty_open: Qty,
    pub open_ts: i64,
    /// 由实际成交算出的入场毛价差（bp）：Plus = ln(pxA/pxB)，Minus = ln(pxB/pxA)
    pub entry_edge_bp: f64,
    /// 决策时预期的开仓边际 M 与入场 μ
    pub expected_margin_bp: f64,
    pub entry_mu_bp: f64,
    pub px_a_open: f64,
    pub px_b_open: f64,
    pub fees_usd: f64,
    /// 累计资金费（bp，按开仓名义额），有利为正
    pub funding_bp: f64,
    pub notional_open_usd: f64,
    pub last_funding_ts: i64,
    /// 已有一个平仓意图在途
    pub closing: bool,
    /// 部分平仓累计：A / B 平仓成交的加权和与数量
    pub close_qty: f64,
    pub close_a_cost: f64,
    pub close_b_cost: f64,
    pub close_fees_usd: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClosedLot {
    pub id: u64,
    pub lane: LaneId,
    pub pair: u16,
    pub dir: Dir,
    pub qty: f64,
    pub open_ts: i64,
    pub close_ts: i64,
    pub entry_edge_bp: f64,
    pub close_cost_bp: f64,
    pub gross_bp: f64,
    pub fees_bp: f64,
    pub funding_bp: f64,
    pub net_bp: f64,
    pub net_usd: f64,
    pub expected_margin_bp: f64,
    pub realized_margin_bp: f64,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct OpenFill {
    pub lane: LaneId,
    pub pair: u16,
    pub dir: Dir,
    pub layer: usize,
    pub qty: Qty,
    pub px_a: f64,
    pub px_b: f64,
    pub fees_usd: f64,
    pub ts: i64,
    pub expected_margin_bp: f64,
    pub mu_bp: f64,
}

#[derive(Default)]
pub struct Portfolio {
    lots: BTreeMap<u64, Lot>,
    next_lot: u64,
    closed: VecDeque<ClosedLot>,
    pos: HashMap<(LaneId, Venue, u16), PosState>,
    /// 止损后的冷却：(品种, 方向) → 截止时间
    cooldown: HashMap<(u16, Dir), i64>,
    pub realized_usd_today: f64,
    pub realized_usd_total: f64,
    /// 是否用成交回报即时估计持仓。实盘里成交回报与持仓快照的先后顺序不可靠，关闭它后持仓只取交易所持仓流（真相）。
    pub estimate_from_fills: bool,
    /// 资金费按整点结算记（跨所对冲）；false = 按时间连续估算（价差套利）。见 `accrue_funding`
    pub hourly_funding: bool,
    version: u64,
}

const CLOSED_KEEP: usize = 2000;

impl Portfolio {
    pub fn new() -> Self {
        Self { next_lot: 1, estimate_from_fills: true, ..Default::default() }
    }

    // ---------------------------------------------------------------- lot

    /// lot 集合每次变化（开仓/平仓/部分平仓）加一，用于判断是否需要持久化
    pub fn version(&self) -> u64 {
        self.version
    }
    pub fn lots_snapshot(&self) -> Vec<Lot> {
        self.lots.values().cloned().collect()
    }
    /// 启动时从持久化的快照恢复未平 lot
    pub fn restore_lots(&mut self, lots: Vec<Lot>) {
        for mut l in lots {
            l.closing = false; // 重启后没有在途意图
            self.next_lot = self.next_lot.max(l.id + 1);
            self.lots.insert(l.id, l);
        }
        self.version += 1;
    }

    pub fn open_lot(&mut self, f: OpenFill) -> u64 {
        self.version += 1;
        let id = self.next_lot;
        self.next_lot += 1;
        let entry_edge = match f.dir {
            Dir::Plus => bp_ln(f.px_a, f.px_b),
            Dir::Minus => bp_ln(f.px_b, f.px_a),
        };
        let notional = f.qty.to_f64() * (f.px_a + f.px_b) / 2.0;
        self.lots.insert(
            id,
            Lot {
                id,
                lane: f.lane,
                pair: f.pair,
                market_pair_id: None,
                dir: f.dir,
                layer: f.layer,
                qty: f.qty,
                qty_open: f.qty,
                open_ts: f.ts,
                entry_edge_bp: entry_edge,
                expected_margin_bp: f.expected_margin_bp,
                entry_mu_bp: f.mu_bp,
                px_a_open: f.px_a,
                px_b_open: f.px_b,
                fees_usd: f.fees_usd,
                funding_bp: 0.0,
                notional_open_usd: notional,
                last_funding_ts: f.ts,
                closing: false,
                close_qty: 0.0,
                close_a_cost: 0.0,
                close_b_cost: 0.0,
                close_fees_usd: 0.0,
            },
        );
        id
    }

    pub fn lot(&self, id: u64) -> Option<&Lot> {
        self.lots.get(&id)
    }
    pub fn lot_mut(&mut self, id: u64) -> Option<&mut Lot> {
        self.lots.get_mut(&id)
    }

    /// 异步成交明细到达后校正未平 lot 的精确手续费与入场均价（仅影响金额口径，不改变数量）。
    pub fn adjust_open_lot_fill(&mut self, id: u64, venue: Venue, fee_delta_usd: f64, cost_delta_usd: f64) -> bool {
        let Some(l) = self.lots.get_mut(&id) else {
            return false;
        };
        l.fees_usd += fee_delta_usd;
        let q = l.qty_open.to_f64();
        if q > 0.0 && cost_delta_usd != 0.0 {
            let dpx = cost_delta_usd / q;
            match venue {
                Venue::Hyperliquid => l.px_a_open = (l.px_a_open + dpx).max(1e-9),
                Venue::Lighter => l.px_b_open = (l.px_b_open + dpx).max(1e-9),
            }
            l.entry_edge_bp = match l.dir {
                Dir::Plus => bp_ln(l.px_a_open, l.px_b_open),
                Dir::Minus => bp_ln(l.px_b_open, l.px_a_open),
            };
            l.notional_open_usd = q * (l.px_a_open + l.px_b_open) / 2.0;
        }
        self.version += 1;
        true
    }
    pub fn lots(&self) -> impl Iterator<Item = &Lot> {
        self.lots.values()
    }
    pub fn lots_of(&self, pair: u16, dir: Dir) -> impl Iterator<Item = &Lot> {
        self.lots.values().filter(move |l| l.pair == pair && l.dir == dir)
    }
    /// 某品种某方向已开的层数（= 该方向的未平 lot 数）
    pub fn layer_count(&self, pair: u16, dir: Dir) -> usize {
        self.lots_of(pair, dir).count()
    }
    pub fn lot_count(&self) -> usize {
        self.lots.len()
    }
    pub fn closed(&self) -> impl Iterator<Item = &ClosedLot> {
        self.closed.iter()
    }

    /// 一次平仓成交（两腿的加权均价）。lot 数量归零时结算并返回 `ClosedLot`。
    #[allow(clippy::too_many_arguments)]
    pub fn close_fill(&mut self, id: u64, qty: Qty, px_a: f64, px_b: f64, fees_usd: f64, ts: i64, reason: &str) -> Option<ClosedLot> {
        self.version += 1;
        let l = self.lots.get_mut(&id)?;
        let q = qty.to_f64().min(l.qty.to_f64());
        l.close_qty += q;
        l.close_a_cost += px_a * q;
        l.close_b_cost += px_b * q;
        l.close_fees_usd += fees_usd;
        l.qty = Qty((l.qty.0 - qty.0).max(0));
        if l.qty.0 > 0 {
            return None;
        }
        let l = self.lots.remove(&id)?;
        let (ca, cb) = (l.close_a_cost / l.close_qty, l.close_b_cost / l.close_qty);
        let close_cost = match l.dir {
            Dir::Plus => bp_ln(ca, cb),  // 买回 A、卖出 B
            Dir::Minus => bp_ln(cb, ca), // 卖出 A、买回 B：ε⁻ = ln(B_ask/A_bid)
        };
        let gross = l.entry_edge_bp - close_cost;
        let fees_usd_total = l.fees_usd + l.close_fees_usd;
        let fees_bp = fees_usd_total / l.notional_open_usd.max(1e-9) * 1e4;
        let net_bp = gross + l.funding_bp - fees_bp;
        let q_open = l.qty_open.to_f64();
        // USD 盈亏：各腿价差 × 数量，减手续费，加资金费
        let leg_a = match l.dir {
            Dir::Plus => (l.px_a_open - ca) * q_open,
            Dir::Minus => (ca - l.px_a_open) * q_open,
        };
        let leg_b = match l.dir {
            Dir::Plus => (cb - l.px_b_open) * q_open,
            Dir::Minus => (l.px_b_open - cb) * q_open,
        };
        let funding_usd = l.funding_bp / 1e4 * l.notional_open_usd;
        let net_usd = leg_a + leg_b - fees_usd_total + funding_usd;
        self.realized_usd_today += net_usd;
        self.realized_usd_total += net_usd;
        let closed = ClosedLot {
            id: l.id,
            lane: l.lane,
            pair: l.pair,
            dir: l.dir,
            qty: q_open,
            open_ts: l.open_ts,
            close_ts: ts,
            entry_edge_bp: l.entry_edge_bp,
            close_cost_bp: close_cost,
            gross_bp: gross,
            fees_bp,
            funding_bp: l.funding_bp,
            net_bp,
            net_usd,
            expected_margin_bp: l.expected_margin_bp,
            // 实际实现的往返毛边际（含资金费，与开仓预期 expected_margin_bp 同属毛边际口径），
            // 用于风控边际衰减检测：开/平仓滑点、均值漂移或止损都会直接拉低实现/预期比。
            realized_margin_bp: gross + l.funding_bp,
            reason: reason.to_string(),
        };
        self.closed.push_back(closed.clone());
        while self.closed.len() > CLOSED_KEEP {
            self.closed.pop_front();
        }
        Some(closed)
    }

    /// 资金费累计：Plus（空 A 多 B）每小时净收入 fA − fB；Minus 为 fB − fA（bp/h，正=收入）。
    /// `hourly_funding` 打开时（跨所对冲）按交易所的方式记：持仓跨过整点才记一次、按那一刻的费率记一整小时；
    /// 关着时（价差套利，原来的口径）按 费率 × 持有时间 连续估算。
    pub fn accrue_funding(&mut self, now_ms: i64, rates: impl Fn(u16) -> (f64, f64)) {
        if self.hourly_funding {
            for l in self.lots.values_mut() {
                let crossed = now_ms.div_euclid(3_600_000) - l.last_funding_ts.div_euclid(3_600_000);
                if crossed <= 0 {
                    continue;
                }
                let (fa, fb) = rates(l.pair);
                let r = match l.dir {
                    Dir::Plus => fa - fb,
                    Dir::Minus => fb - fa,
                };
                // 部分平仓以后，只剩的数量跨过整点；`funding_bp` 最终按原始名义额换算成美元。
                let remaining = l.qty.0 as f64 / l.qty_open.0.max(1) as f64;
                l.funding_bp += r * crossed as f64 * remaining;
                l.last_funding_ts = now_ms;
            }
            return;
        }
        for l in self.lots.values_mut() {
            let dt_h = (now_ms - l.last_funding_ts).max(0) as f64 / 3_600_000.0;
            if dt_h <= 0.0 {
                continue;
            }
            let (fa, fb) = rates(l.pair);
            let r = match l.dir {
                Dir::Plus => fa - fb,
                Dir::Minus => fb - fa,
            };
            let remaining = l.qty.0 as f64 / l.qty_open.0.max(1) as f64;
            l.funding_bp += r * dt_h * remaining;
            l.last_funding_ts = now_ms;
        }
    }

    // ---------------------------------------------------------------- 冷却

    pub fn set_cooldown(&mut self, pair: u16, dir: Dir, until_ms: i64) {
        self.cooldown.insert((pair, dir), until_ms);
    }
    pub fn in_cooldown(&self, pair: u16, dir: Dir, now_ms: i64) -> bool {
        self.cooldown.get(&(pair, dir)).map_or(false, |t| now_ms < *t)
    }

    // ---------------------------------------------------------------- 持仓账本

    /// 成交的即时估计。`ts_ms` 是成交在交易所发生的时间：早于（或等于）最近一次持仓快照的成交已经包含在快照里，
    /// 不能再叠加——否则回报迟到（例如对账补回）时会把同一笔成交算两次。
    pub fn apply_fill(&mut self, lane: LaneId, venue: Venue, pair: u16, side: Side, qty: Qty, ts_ms: i64) {
        if !self.estimate_from_fills {
            return;
        }
        let st = self.pos.entry((lane, venue, pair)).or_default();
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
    /// 交易所持仓流（真相）：覆盖估计，并把快照时刻之后已发生的成交重新叠上去
    pub fn set_position(&mut self, u: &PositionUpdate) {
        let st = self.pos.entry((u.lane, u.venue, u.pair)).or_default();
        if u.ts_ms < st.truth_ts {
            return; // 乱序到达的旧快照
        }
        st.truth_ts = u.ts_ms;
        st.recent.retain(|(t, _)| *t > u.ts_ms);
        st.size = u.size.0 + st.recent.iter().map(|(_, d)| *d).sum::<i64>();
    }
    /// 是否收到过这个持仓的交易所快照（没收到之前不能据此判断“已平”）
    pub fn has_truth(&self, lane: LaneId, venue: Venue, pair: u16) -> bool {
        self.pos.get(&(lane, venue, pair)).map_or(false, |s| s.truth_ts > 0)
    }
    pub fn pos(&self, lane: LaneId, venue: Venue, pair: u16) -> Qty {
        Qty(self.pos.get(&(lane, venue, pair)).map_or(0, |s| s.size))
    }
    /// 净敞口 = posA + posB（带符号的基础币数量）
    pub fn net(&self, lane: LaneId, pair: u16) -> Qty {
        Qty(self.pos(lane, Venue::Hyperliquid, pair).0 + self.pos(lane, Venue::Lighter, pair).0)
    }
    pub fn tracked(&self) -> Vec<(LaneId, u16)> {
        let mut v: Vec<(LaneId, u16)> = self.pos.keys().map(|(l, _, p)| (*l, *p)).collect();
        v.sort();
        v.dedup();
        v
    }

    // ---------------------------------------------------------------- 汇总

    /// 某 lane（None = 全部）某品种（None = 全部）的未平 lot 名义额（按开仓名义额与剩余比例）
    pub fn notional_usd(&self, lane: Option<LaneId>, pair: Option<u16>) -> f64 {
        self.lots
            .values()
            .filter(|l| lane.map_or(true, |x| x == l.lane) && pair.map_or(true, |p| p == l.pair))
            .map(|l| l.notional_open_usd * l.qty.0 as f64 / l.qty_open.0.max(1) as f64)
            .sum()
    }
    pub fn reset_day(&mut self) {
        self.realized_usd_today = 0.0;
    }
    /// 与 lot 一致的“预期持仓”：Plus 的 A 为空 B 为多
    pub fn expected_pos_from_lots(&self, lane: LaneId, venue: Venue, pair: u16) -> i64 {
        self.lots
            .values()
            .filter(|l| l.lane == lane && l.pair == pair)
            .map(|l| {
                let (sa, sb) = l.dir.open_sides();
                let side = if venue == Venue::Hyperliquid { sa } else { sb };
                side.sign() * l.qty.0
            })
            .sum()
    }
}

/// 价格转字符串（日志用）
pub fn fmt_px(p: Px) -> String {
    p.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(dir: Dir, px_a: f64, px_b: f64) -> OpenFill {
        OpenFill { lane: LaneId(0), pair: 0, dir, layer: 0, qty: Qty::from_f64(2.0), px_a, px_b, fees_usd: 0.0, ts: 1_000, expected_margin_bp: 10.0, mu_bp: 0.0 }
    }

    #[test]
    fn plus_lot_pnl_matches_leg_math() {
        let mut p = Portfolio::new();
        // Plus：开仓卖 A@100.10、买 B@100.00；平仓买回 A@100.02、卖出 B@100.00
        let id = p.open_lot(fill(Dir::Plus, 100.10, 100.00));
        assert_eq!(p.layer_count(0, Dir::Plus), 1);
        let c = p.close_fill(id, Qty::from_f64(2.0), 100.02, 100.00, 0.0, 5_000, "tp").unwrap();
        // 美元：A 腿赚 0.08×2 = 0.16，B 腿 0
        assert!((c.net_usd - 0.16).abs() < 1e-9, "{}", c.net_usd);
        // bp：入场 ln(100.10/100.00)=9.995bp，平仓成本 ln(100.02/100.00)=1.9998bp，毛 ≈ 8.0bp
        assert!((c.gross_bp - (1e4 * (100.10f64 / 100.0).ln() - 1e4 * (100.02f64 / 100.0).ln())).abs() < 1e-9);
        assert!((c.net_bp - c.gross_bp).abs() < 1e-9);
        assert_eq!(p.layer_count(0, Dir::Plus), 0);
        assert!((p.realized_usd_total - 0.16).abs() < 1e-9);
    }

    #[test]
    fn hourly_funding_books_a_full_hour_only_when_a_lot_is_held_across_the_hour() {
        let mut p = Portfolio::new();
        p.hourly_funding = true;
        // 10:59:00 开仓
        let t0 = 10 * 3_600_000 + 59 * 60_000;
        let id = p.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.0), px_a: 100.0, px_b: 100.0, fees_usd: 0.0, ts: t0, expected_margin_bp: 0.0, mu_bp: 0.0 });
        p.accrue_funding(t0 + 30_000, |_| (0.7, 0.2));
        assert_eq!(p.lot(id).unwrap().funding_bp, 0.0, "还没到整点：不记");
        // 11:00:00.2 过了整点：按那一刻的费率记满一小时（Plus = fA − fB = 0.5bp）
        p.accrue_funding(11 * 3_600_000 + 200, |_| (0.7, 0.2));
        assert!((p.lot(id).unwrap().funding_bp - 0.5).abs() < 1e-12);
        // 同一个小时里再算也不重复记
        p.accrue_funding(11 * 3_600_000 + 50 * 60_000, |_| (5.0, 0.0));
        assert!((p.lot(id).unwrap().funding_bp - 0.5).abs() < 1e-12);
        // 一下子跨过两个整点（比如中间没有 tick）：记两次
        p.accrue_funding(13 * 3_600_000 + 1, |_| (0.0, 1.0));
        assert!((p.lot(id).unwrap().funding_bp - (0.5 - 2.0)).abs() < 1e-12, "Minus 方向收入 fB − fA，这里是 Plus 所以 −1 × 2");
    }

    #[test]
    fn minus_lot_pnl_with_fees_and_funding() {
        let mut p = Portfolio::new();
        // Minus：开仓买 A@100.00、卖 B@100.10；平仓卖出 A@100.04、买回 B@100.06
        let mut f = fill(Dir::Minus, 100.00, 100.10);
        f.fees_usd = 0.02;
        let id = p.open_lot(f);
        p.accrue_funding(3_600_000 + 1_000, |_| (0.2, 0.7)); // Minus：fB − fA = +0.5 bp/h，持有 1 小时
        assert!((p.lot(id).unwrap().funding_bp - 0.5).abs() < 1e-9);
        let c = p.close_fill(id, Qty::from_f64(2.0), 100.04, 100.06, 0.03, 9_000_000, "tp").unwrap();
        // A 腿 (100.04−100.00)×2 = 0.08；B 腿 (100.10−100.06)×2 = 0.08；手续费 0.05；资金费 0.5bp×名义额
        let funding_usd = 0.5 / 1e4 * (2.0 * 100.05);
        assert!((c.net_usd - (0.16 - 0.05 + funding_usd)).abs() < 1e-9, "{}", c.net_usd);
        assert!(c.funding_bp > 0.0);
    }

    #[test]
    fn partial_close_then_finish() {
        let mut p = Portfolio::new();
        let id = p.open_lot(fill(Dir::Plus, 100.10, 100.00));
        assert!(p.close_fill(id, Qty::from_f64(0.5), 100.02, 100.00, 0.0, 2_000, "tp").is_none());
        assert!((p.lot(id).unwrap().qty.to_f64() - 1.5).abs() < 1e-9);
        let c = p.close_fill(id, Qty::from_f64(1.5), 100.02, 100.00, 0.0, 3_000, "tp").unwrap();
        assert!((c.net_usd - 0.16).abs() < 1e-9);
    }

    #[test]
    fn funding_after_partial_close_uses_only_the_remaining_quantity() {
        let mut p = Portfolio::new();
        p.hourly_funding = true;
        let id = p.open_lot(fill(Dir::Plus, 100.0, 100.0));
        p.accrue_funding(3_600_000 + 1, |_| (1.0, 0.0));
        assert!(p.close_fill(id, Qty::from_f64(1.0), 100.0, 100.0, 0.0, 3_600_000 + 2, "hedge-reduce").is_none());
        p.accrue_funding(7_200_000 + 1, |_| (1.0, 0.0));
        assert!((p.lot(id).unwrap().funding_bp - 1.5).abs() < 1e-12);
        let c = p.close_fill(id, Qty::from_f64(1.0), 100.0, 100.0, 0.0, 7_200_000 + 2, "hedge-due").unwrap();
        assert!((c.net_usd - 1.5 / 1e4 * 200.0).abs() < 1e-12);
    }

    #[test]
    fn positions_and_net() {
        let mut p = Portfolio::new();
        p.apply_fill(LaneId(0), Venue::Hyperliquid, 0, Side::Sell, Qty::from_f64(2.0), 100);
        assert_eq!(p.net(LaneId(0), 0), Qty::from_f64(-2.0));
        p.apply_fill(LaneId(0), Venue::Lighter, 0, Side::Buy, Qty::from_f64(2.0), 100);
        assert_eq!(p.net(LaneId(0), 0), Qty::ZERO);
        // 持仓流是真相：覆盖估计
        p.set_position(&PositionUpdate { ts_ms: 200, lane: LaneId(0), venue: Venue::Lighter, pair: 0, size: Qty::from_f64(1.5) });
        assert_eq!(p.net(LaneId(0), 0), Qty::from_f64(-0.5));
        let id = p.open_lot(fill(Dir::Plus, 100.1, 100.0));
        assert_eq!(p.expected_pos_from_lots(LaneId(0), Venue::Hyperliquid, 0), -Qty::from_f64(2.0).0);
        assert_eq!(p.expected_pos_from_lots(LaneId(0), Venue::Lighter, 0), Qty::from_f64(2.0).0);
        assert!((p.notional_usd(None, None) - 200.1).abs() < 1e-6);
        let _ = id;
    }

    #[test]
    fn late_fill_report_is_not_double_counted_and_fresh_fills_survive_snapshots() {
        let mut p = Portfolio::new();
        let key = (LaneId(0), Venue::Hyperliquid, 0u16);
        // 持仓快照先到：状态时间 1000，size = -2
        p.set_position(&PositionUpdate { ts_ms: 1_000, lane: key.0, venue: key.1, pair: key.2, size: Qty::from_f64(-2.0) });
        // 同一笔成交（发生在 900ms）的回报迟到：已包含在快照里，不能再算
        p.apply_fill(key.0, key.1, key.2, Side::Sell, Qty::from_f64(2.0), 900);
        assert_eq!(p.pos(key.0, key.1, key.2), Qty::from_f64(-2.0));
        // 快照之后发生的新成交（1200ms）要叠上
        p.apply_fill(key.0, key.1, key.2, Side::Sell, Qty::from_f64(1.0), 1_200);
        assert_eq!(p.pos(key.0, key.1, key.2), Qty::from_f64(-3.0));
        // 旧快照（状态时间 1100，不含 1200ms 的成交）晚到：重放 1200ms 的成交，结果仍是 -3
        p.set_position(&PositionUpdate { ts_ms: 1_100, lane: key.0, venue: key.1, pair: key.2, size: Qty::from_f64(-2.0) });
        assert_eq!(p.pos(key.0, key.1, key.2), Qty::from_f64(-3.0));
        // 包含该成交的新快照到达：以快照为准
        p.set_position(&PositionUpdate { ts_ms: 1_300, lane: key.0, venue: key.1, pair: key.2, size: Qty::from_f64(-3.0) });
        assert_eq!(p.pos(key.0, key.1, key.2), Qty::from_f64(-3.0));
        // 更旧的快照被丢弃
        p.set_position(&PositionUpdate { ts_ms: 500, lane: key.0, venue: key.1, pair: key.2, size: Qty::from_f64(9.0) });
        assert_eq!(p.pos(key.0, key.1, key.2), Qty::from_f64(-3.0));
    }

    #[test]
    fn lots_snapshot_restore_roundtrip() {
        let mut p = Portfolio::new();
        let a = p.open_lot(fill(Dir::Plus, 100.10, 100.00));
        let b = p.open_lot(fill(Dir::Minus, 100.00, 100.10));
        p.lot_mut(a).unwrap().closing = true;
        let v = p.version();
        let json = serde_json::to_string(&p.lots_snapshot()).unwrap();
        let mut q = Portfolio::new();
        q.restore_lots(serde_json::from_str(&json).unwrap());
        assert_eq!(q.lot_count(), 2);
        assert!(!q.lot(a).unwrap().closing, "重启后没有在途意图");
        // 新 lot 的 id 不会与恢复的冲突
        let c = q.open_lot(fill(Dir::Plus, 100.1, 100.0));
        assert!(c > a.max(b));
        assert!(p.version() >= v);
    }

    #[test]
    fn truth_only_mode_ignores_fill_estimates() {
        let mut p = Portfolio::new();
        p.estimate_from_fills = false;
        p.apply_fill(LaneId(0), Venue::Hyperliquid, 0, Side::Sell, Qty::from_f64(2.0), 100);
        assert_eq!(p.pos(LaneId(0), Venue::Hyperliquid, 0), Qty::ZERO);
        p.set_position(&PositionUpdate { ts_ms: 200, lane: LaneId(0), venue: Venue::Hyperliquid, pair: 0, size: Qty::from_f64(-2.0) });
        assert_eq!(p.pos(LaneId(0), Venue::Hyperliquid, 0), Qty::from_f64(-2.0));
    }

    #[test]
    fn cooldown() {
        let mut p = Portfolio::new();
        p.set_cooldown(0, Dir::Plus, 10_000);
        assert!(p.in_cooldown(0, Dir::Plus, 9_999));
        assert!(!p.in_cooldown(0, Dir::Plus, 10_000));
        assert!(!p.in_cooldown(0, Dir::Minus, 0));
    }

    #[test]
    fn realized_margin_reflects_actual_exit_outcome_and_fill_adjust_updates_open_lot() {
        let mut p = Portfolio::new();
        // 预期开仓边际 10bp，但平仓止损亏掉（买回 A@100.30、卖 B@100.00，close_cost ≈ 30bp）
        let id = p.open_lot(fill(Dir::Plus, 100.10, 100.00));
        assert!(p.adjust_open_lot_fill(id, Venue::Hyperliquid, 0.05, 0.02));
        let l = p.lot(id).unwrap();
        assert!((l.fees_usd - 0.05).abs() < 1e-9);
        assert!((l.px_a_open - 100.11).abs() < 1e-9);
        let c = p.close_fill(id, Qty::from_f64(2.0), 100.30, 100.00, 0.0, 5_000, "stop").unwrap();
        assert!(c.realized_margin_bp < 0.0, "止损亏单的 realized_margin_bp 必须为负，才能触发边际衰减风控：{}", c.realized_margin_bp);
        assert!((c.realized_margin_bp - (c.gross_bp + c.funding_bp)).abs() < 1e-9);
    }
}
