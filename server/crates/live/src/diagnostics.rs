//! 只记录行情与订单结果，不记录签名、密钥、账户地址或已签名请求体。
use moi_core::{BookTrace, trade::OrderReq};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{collections::{HashMap, VecDeque}, sync::Arc};

const CAP: usize = 2048;

#[derive(Default)]
struct State {
    books: HashMap<u16, [BookTrace; 2]>,
    events: VecDeque<Value>,
    dropped: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Diagnostics(Arc<Mutex<State>>);

impl Diagnostics {
    pub fn update(&self, pair: u16, books: [BookTrace; 2]) { self.0.lock().books.insert(pair, books); }

    pub fn record(&self, req: &OrderReq, decision_ms: i64, now_ms: i64, stage: &str, result: Value) {
        let books = self.0.lock().books.get(&req.pair).cloned().unwrap_or_default();
        let mut row = moi_core::diagnostics::execution_trace(req, &books, decision_ms, now_ms, stage, result);
        row["source"] = json!("live");
        let mut state = self.0.lock();
        if state.events.len() == CAP { state.events.pop_front(); state.dropped += 1; }
        state.events.push_back(row);
    }

    pub fn take(&self) -> Vec<Value> {
        let mut state = self.0.lock();
        let mut rows: Vec<_> = state.events.drain(..).collect();
        if state.dropped > 0 {
            rows.push(json!({"stage": "overflow", "dropped": std::mem::take(&mut state.dropped)}));
        }
        rows
    }
}
