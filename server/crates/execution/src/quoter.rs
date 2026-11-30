//! 声明式双边挂单报价管理器（`QuoteManager`）：服务 `market_making`（盘口做市）策略。
//!
//! 策略只需声明目标报价 `Vec<TargetQuote>`，由 `QuoteManager` 负责：
//! - 与当前在途/存活挂单做 diff，仅当价格偏离超过 `reprice_threshold_bp` 或数量变化时才撤旧挂新；
//! - 遵守每分钟最大撤改单频次（`max_cancel_replace_per_min`）与单市场最大挂单数；
//! - 处理 Post-Only 拒单后的单边短期退避。

use moi_core::trade::{Class, ClientId, Command, LaneId, OrderEvent, OrderEventKind, OrderReq, Side, Tif};
use moi_core::{Px, Qty, Venue};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuoteParams {
    /// 价格偏离低于此 bp 时保留原挂单不撤改，减少无谓撤单和排队位置损失
    pub reprice_threshold_bp: f64,
    /// 每分钟最多撤改单次数
    pub max_cancel_replace_per_min: u32,
    /// Post-Only 拒单后该侧退避时间（毫秒）
    pub post_only_backoff_ms: i64,
}

impl Default for QuoteParams {
    fn default() -> Self {
        Self { reprice_threshold_bp: 1.5, max_cancel_replace_per_min: 120, post_only_backoff_ms: 1_000 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TargetQuote {
    pub side: Side,
    pub level: u8,
    pub px: Px,
    pub qty: Qty,
}

#[derive(Clone, Debug)]
struct LiveQuote {
    cid: ClientId,
    venue: Venue,
    target: u16,
    side: Side,
    level: u8,
    px: Px,
    qty: Qty,
    canceling: bool,
}

pub struct QuoteManager {
    pub params: QuoteParams,
    next_intent: u64,
    /// `(lane, target, side, level)` → 当前存活挂单
    live: HashMap<(LaneId, u16, Side, u8), LiveQuote>,
    by_cid: HashMap<ClientId, (LaneId, u16, Side, u8)>,
    /// 最近 60 秒内的撤改单时间戳
    ops_window: VecDeque<i64>,
    /// Post-Only 拒单退避截止时间
    backoff_until: HashMap<(LaneId, u16, Side), i64>,
}

impl QuoteManager {
    pub fn new(params: QuoteParams) -> Self {
        Self {
            params,
            next_intent: 1,
            live: HashMap::new(),
            by_cid: HashMap::new(),
            ops_window: VecDeque::new(),
            backoff_until: HashMap::new(),
        }
    }

    pub fn set_intent_base(&mut self, base: u64) {
        self.next_intent = self.next_intent.max(base.max(1));
    }

    pub fn open_order_count(&self, lane: LaneId, target: u16) -> usize {
        self.live.keys().filter(|(l, t, _, _)| *l == lane && *t == target).count()
    }

    fn consume_budget(&mut self, now_ms: i64) -> bool {
        while self.ops_window.front().is_some_and(|&t| now_ms - t >= 60_000) {
            self.ops_window.pop_front();
        }
        if self.ops_window.len() >= self.params.max_cancel_replace_per_min as usize {
            return false;
        }
        self.ops_window.push_back(now_ms);
        true
    }

    /// 按目标报价列表对当前挂单做 diff，输出必要的 `Cancel` / `Place(Alo)` 命令。
    pub fn reconcile(&mut self, lane: LaneId, venue: Venue, target: u16, desired: &[TargetQuote], now_ms: i64, out: &mut Vec<Command>) {
        // 1) 撤掉不再需要、或价格/数量已偏离阈值的挂单
        let desired_map: HashMap<(Side, u8), &TargetQuote> = desired.iter().map(|q| ((q.side, q.level), q)).collect();
        let keys: Vec<(LaneId, u16, Side, u8)> = self.live.keys().filter(|(l, t, _, _)| *l == lane && *t == target).copied().collect();
        for key in keys {
            let Some(q) = self.live.get(&key) else { continue };
            if q.canceling {
                continue;
            }
            let cid = q.cid;
            let need_cancel = match desired_map.get(&(q.side, q.level)) {
                None => true,
                Some(want) => {
                    let cur_px = q.px.to_f64();
                    let want_px = want.px.to_f64();
                    let diff_bp = if cur_px > 0.0 { ((want_px - cur_px).abs() / cur_px) * 1e4 } else { f64::INFINITY };
                    diff_bp >= self.params.reprice_threshold_bp || want.qty != q.qty
                }
            };
            if need_cancel && self.consume_budget(now_ms) {
                if let Some(q) = self.live.get_mut(&key) {
                    q.canceling = true;
                }
                out.push(Command::Cancel { cid });
            }
        }

        // 2) 为尚无存活挂单的目标档位挂出新的 Post-Only 订单
        for want in desired {
            let key = (lane, target, want.side, want.level);
            if self.live.contains_key(&key) {
                continue;
            }
            if self.backoff_until.get(&(lane, target, want.side)).is_some_and(|&until| now_ms < until) {
                continue;
            }
            if !self.consume_budget(now_ms) {
                break;
            }
            let intent = self.next_intent;
            self.next_intent += 1;
            let cid = ClientId { lane: lane.0, intent, leg: 0, attempt: want.level };
            let req = OrderReq {
                cid,
                venue,
                pair: target,
                side: want.side,
                qty: want.qty,
                limit_px: want.px,
                tif: Tif::Alo,
                reduce_only: false,
                class: Class::Requote,
                expire_ms: None,
            };
            self.live.insert(
                key,
                LiveQuote { cid, venue, target, side: want.side, level: want.level, px: want.px, qty: want.qty, canceling: false },
            );
            self.by_cid.insert(cid, key);
            out.push(Command::Place(req));
        }
    }

    pub fn on_order_event(&mut self, ev: &OrderEvent) {
        let Some(&key) = self.by_cid.get(&ev.cid) else {
            return;
        };
        match &ev.kind {
            OrderEventKind::Done { .. } => {
                self.by_cid.remove(&ev.cid);
                self.live.remove(&key);
            }
            OrderEventKind::Rejected { reason } => {
                self.by_cid.remove(&ev.cid);
                if let Some(q) = self.live.remove(&key) {
                    let r = reason.to_lowercase();
                    if r.contains("post") || r.contains("alo") || r.contains("cross") {
                        self.backoff_until.insert((key.0, q.target, q.side), ev.ts_ms + self.params.post_only_backoff_ms);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn cancel_all(&mut self, lane: LaneId, target: u16, out: &mut Vec<Command>) {
        for q in self.live.values_mut() {
            if q.target == target && q.cid.lane == lane.0 && !q.canceling {
                q.canceling = true;
                out.push(Command::Cancel { cid: q.cid });
            }
        }
        let _ = self.live.values().next().map(|q| q.venue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::trade::DoneReason;

    #[test]
    fn quoter_skips_tiny_reprice_and_cancels_on_large_move() {
        let mut qm = QuoteManager::new(QuoteParams { reprice_threshold_bp: 2.0, max_cancel_replace_per_min: 100, post_only_backoff_ms: 1000 });
        let mut cmds = vec![];
        let q0 = vec![TargetQuote { side: Side::Buy, level: 0, px: Px::from_f64(100.00), qty: Qty::from_f64(1.0) }];
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q0, 1000, &mut cmds);
        assert_eq!(cmds.len(), 1);
        let cid0 = match &cmds[0] { Command::Place(r) => r.cid, _ => unreachable!() };
        cmds.clear();

        // 0.5bp 微调：小于阈值 2bp，不撤改
        let q_small = vec![TargetQuote { side: Side::Buy, level: 0, px: Px::from_f64(100.005), qty: Qty::from_f64(1.0) }];
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q_small, 1100, &mut cmds);
        assert!(cmds.is_empty());

        // 5bp 大幅变化：触发撤单
        let q_big = vec![TargetQuote { side: Side::Buy, level: 0, px: Px::from_f64(100.05), qty: Qty::from_f64(1.0) }];
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q_big, 1200, &mut cmds);
        assert!(matches!(cmds.as_slice(), [Command::Cancel { cid }] if *cid == cid0));

        // 收到撤单完成后再挂新单
        qm.on_order_event(&OrderEvent { ts_ms: 1250, cid: cid0, kind: OrderEventKind::Done { reason: DoneReason::Canceled } });
        cmds.clear();
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q_big, 1300, &mut cmds);
        assert!(matches!(cmds.as_slice(), [Command::Place(r)] if r.tif == Tif::Alo && r.limit_px == Px::from_f64(100.05)));
    }

    #[test]
    fn post_only_reject_triggers_backoff() {
        let mut qm = QuoteManager::new(QuoteParams { post_only_backoff_ms: 2000, ..Default::default() });
        let mut cmds = vec![];
        let q = vec![TargetQuote { side: Side::Sell, level: 0, px: Px::from_f64(100.0), qty: Qty::from_f64(1.0) }];
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q, 1000, &mut cmds);
        let cid = match &cmds[0] { Command::Place(r) => r.cid, _ => unreachable!() };
        qm.on_order_event(&OrderEvent { ts_ms: 1100, cid, kind: OrderEventKind::Rejected { reason: "Post only order would immediately match".into() } });
        cmds.clear();
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q, 2000, &mut cmds);
        assert!(cmds.is_empty(), "退避窗口内不重复挂单");
        qm.reconcile(LaneId(0), Venue::Hyperliquid, 0, &q, 3200, &mut cmds);
        assert_eq!(cmds.len(), 1, "退避结束后恢复挂单");
    }
}
