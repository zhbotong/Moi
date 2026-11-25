//! Shared bounded-book execution telemetry. Never includes credentials or signed requests.
use crate::{
    trade::{OrderReq, Side},
    BookTrace,
};
use serde_json::{json, Value};

pub fn execution_trace(req: &OrderReq, books: &[BookTrace; 2], decision_ms: i64, now_ms: i64, stage: &str, result: Value) -> Value {
    let book = &books[req.venue.code() as usize];
    let buy = req.side == Side::Buy;
    let levels = if buy { &book.asks } else { &book.bids };
    let limit = req.limit_px.to_f64();
    let mut rem = req.qty.to_f64();
    let mut cost = 0.0;
    let mut at_limit = 0.0;
    for &[px, qty] in levels {
        let take = rem.min(qty);
        rem -= take;
        cost += take * px;
        if (buy && px <= limit) || (!buy && px >= limit) {
            at_limit += qty;
        }
    }
    let touch = levels.first().map(|l| l[0]);
    let age = book.age_ms(now_ms);
    let fresh = age.is_some_and(|a| a <= book.stale_after_ms) && book.connected && book.synced;
    let mut row = json!({
        "schema": 1, "intent": req.cid.intent, "lane": req.cid.lane, "pair": req.pair,
        "leg": req.cid.leg, "attempt": req.cid.attempt, "venue": req.venue.as_str(),
        "side": if buy { "buy" } else { "sell" }, "qty": req.qty.to_f64(),
        "limit_px": limit, "tif": req.tif, "reduce_only": req.reduce_only,
        "decision_ms": decision_ms, "stage_ms": now_ms, "stage": stage,
        "elapsed_ms": now_ms.saturating_sub(decision_ms),
        "book_age_ms": age, "book_fresh": fresh,
        "touch_px": touch,
        "limit_slack_bp": touch.filter(|p| *p > 0.0 && limit > 0.0).map(|p| if buy { 1e4 * (limit/p).ln() } else { 1e4 * (p/limit).ln() }),
        "vwap": if rem <= 1e-9 && req.qty.to_f64() > 0.0 { Some(cost / req.qty.to_f64()) } else { None },
        "qty_at_limit_top20": at_limit,
        "books": {"hyperliquid": books[0], "lighter": books[1]},
    });
    if let Some(extra) = result.as_object() {
        row.as_object_mut().unwrap().extend(extra.clone());
    }
    row
}
