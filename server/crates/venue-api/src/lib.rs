//! moi-venue-api：行情源公共设施 + 多交易所插件与注册表抽象。

pub mod plugin;
pub mod registry;
mod ws;

pub use plugin::*;
pub use registry::VenueRegistry;
pub use ws::ws_connect;

use moi_core::{Event, Payload, Venue};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// 一帧原始 WebSocket 文本，用于录制与回放。
#[derive(Debug)]
pub struct RawFrame {
    pub ts_wall_ms: i64,
    pub venue: Venue,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct FeedStats {
    pub connected: AtomicBool,
    pub msgs: AtomicU64,
    pub bytes: AtomicU64,
    pub reconnects: AtomicU64,
    pub parse_errors: AtomicU64,
    pub resyncs: AtomicU64,
    pub raw_dropped: AtomicU64,
    pub last_msg_wall_ms: AtomicI64,
}

impl FeedStats {
    pub fn snapshot(&self) -> FeedStatsView {
        FeedStatsView {
            connected: self.connected.load(Ordering::Relaxed),
            msgs: self.msgs.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            parse_errors: self.parse_errors.load(Ordering::Relaxed),
            resyncs: self.resyncs.load(Ordering::Relaxed),
            raw_dropped: self.raw_dropped.load(Ordering::Relaxed),
            last_msg_wall_ms: self.last_msg_wall_ms.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct FeedStatsView {
    pub connected: bool,
    pub msgs: u64,
    pub bytes: u64,
    pub reconnects: u64,
    pub parse_errors: u64,
    pub resyncs: u64,
    pub raw_dropped: u64,
    pub last_msg_wall_ms: i64,
}

/// 每个行情源持有一份：事件出口 + 原始帧出口 + 统计。
#[derive(Clone)]
pub struct FeedCtl {
    pub venue: Venue,
    pub tx: mpsc::Sender<Event>,
    pub raw: Option<mpsc::Sender<RawFrame>>,
    pub stats: Arc<FeedStats>,
    mono0: Instant,
}

impl FeedCtl {
    pub fn new(venue: Venue, tx: mpsc::Sender<Event>, raw: Option<mpsc::Sender<RawFrame>>, mono0: Instant) -> Self {
        Self { venue, tx, raw, stats: Arc::new(FeedStats::default()), mono0 }
    }

    /// 记录收到的一帧：统计 + 录制（录制队列满则丢弃并计数，绝不阻塞行情）。
    pub fn on_frame(&self, text: &str) -> i64 {
        let now = moi_core::now_wall_ms();
        self.stats.msgs.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(text.len() as u64, Ordering::Relaxed);
        self.stats.last_msg_wall_ms.store(now, Ordering::Relaxed);
        if let Some(raw) = &self.raw {
            if raw.try_send(RawFrame { ts_wall_ms: now, venue: self.venue, text: text.to_owned() }).is_err() {
                self.stats.raw_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        now
    }

    pub async fn emit(&self, pair: u16, ts_wall_ms: i64, ts_exch_ms: Option<i64>, payload: Payload) {
        let ev = Event {
            ts_mono_ns: self.mono0.elapsed().as_nanos() as u64,
            ts_wall_ms,
            ts_exch_ms,
            venue: self.venue,
            pair,
            payload,
        };
        // 引擎宕机则无需继续；通道满时背压到读循环（行情不丢，宁可慢）
        let _ = self.tx.send(ev).await;
    }
}

/// 指数退避 + 抖动：0.5s, 1s, 2s … 上限 15s。
pub fn backoff(attempt: u32) -> Duration {
    let base = 500u64.saturating_mul(1u64 << attempt.min(5)).min(15_000);
    let jitter = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) as u64) % (base / 4 + 1);
    Duration::from_millis(base + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backoff_grows_and_caps() {
        assert!(backoff(0) >= Duration::from_millis(500));
        assert!(backoff(10) <= Duration::from_millis(15_000 + 15_000 / 4 + 1));
        assert!(backoff(3) > backoff(0));
    }
}
