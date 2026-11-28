//! 行情录制：把交易所的**原始 WebSocket 帧**按 feed 分目录录下来，之后可以拿它做回测（和实盘走同一条解析路径）。
//!
//! 约定：
//! - 帧格式沿用 Top（`[u32 长度][i64 时间][u8 交易所][原文]` + zstd，按小时滚动），所以 Top 录的文件可以直接读；
//! - **一个 feed 一个目录**（`hyperliquid_api.hyperliquid.xyz`、`lighter_api.rh.lighter.xyz` …）：帧里只有交易所，
//!   没有“哪个实例”，分目录之后回放才知道一批帧属于哪个 REST 地址；
//! - 默认不录，要手动打开（写磁盘是有成本的）；保留天数到期的日期目录每小时清理一次；
//! - 录制写失败只计数（`write_errors`），绝不影响行情路径。

use crate::hub::{FeedKey, RawFactory};
use chrono::{NaiveDate, TimeZone, Utc};
use moi_recorder::{spawn_recorder, RecorderStats, RecorderView};
use moi_venue_api::RawFrame;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

pub struct Recorder {
    dir: PathBuf,
    retention_days: u32,
    /// 录制目录总大小上限（字节，0 = 不限）。超了就从最老的日期目录删起（今天的不删：正在写）
    max_bytes: u64,
    stats: Arc<RecorderStats>,
    /// 每个 feed 的写入通道。清空它们 = 录制线程写完手上的帧后退出
    senders: Mutex<HashMap<FeedKey, mpsc::Sender<RawFrame>>>,
}

/// 一个 feed 的录制目录名：交易所 + REST 主机名（只留字母数字和 `.` `-`）
pub fn feed_dir_name(key: &FeedKey) -> String {
    let host = key.rest_url.trim_start_matches("https://").trim_start_matches("http://");
    let clean: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    format!("{}_{}", key.venue.as_str(), clean.trim_matches('_'))
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingInfo {
    /// 目录名，回测时用它指定数据来源
    pub feed: String,
    pub venue: String,
    /// 这个目录里最早 / 最晚的小时（毫秒，UTC 整点；最晚那个小时可能只录了一部分）
    pub first_ms: i64,
    pub last_ms: i64,
    pub files: usize,
    pub bytes: u64,
}

impl Recorder {
    pub fn new(dir: PathBuf, retention_days: u32, max_bytes: u64) -> Arc<Recorder> {
        Arc::new(Recorder { dir, retention_days: retention_days.max(1), max_bytes, stats: Arc::new(RecorderStats::default()), senders: Mutex::new(HashMap::new()) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn retention_days(&self) -> u32 {
        self.retention_days
    }

    pub fn feed_dir(&self, key: &FeedKey) -> PathBuf {
        self.dir.join(feed_dir_name(key))
    }

    /// 给 hub 用的出口工厂：第一次见到某个 feed 时为它起一个录制线程
    pub fn factory(self: &Arc<Self>) -> RawFactory {
        let me = self.clone();
        Arc::new(move |key: &FeedKey| {
            let mut g = me.senders.lock();
            let tx = g.entry(key.clone()).or_insert_with(|| {
                let dir = me.feed_dir(key);
                let _ = moi_recorder::write_feed_meta(&dir, &moi_recorder::FeedMeta { venue: key.venue.as_str().into(), endpoint: key.rest_url.clone(), scope: String::new() });
                let (tx, rx) = mpsc::channel(8192);
                spawn_recorder(dir, rx, me.stats.clone());
                tx
            });
            Some(tx.clone())
        })
    }

    /// 停止录制：丢掉所有通道，录制线程写完队列里剩下的帧就退出（文件始终是可解的）
    pub fn stop(&self) {
        self.senders.lock().clear();
    }

    pub fn view(&self) -> RecorderView {
        self.stats.view(&self.dir)
    }

    /// 已录制的数据：每个 feed 目录一条
    pub fn list(&self) -> Vec<RecordingInfo> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return vec![] };
        let mut out = Vec::new();
        for feed in rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
            let name = feed.file_name().to_string_lossy().to_string();
            let venue = if let Some(meta) = moi_recorder::read_feed_meta(&feed.path()) {
                meta.venue
            } else if let Some((prefix, _)) = name.split_once('_') {
                if moi_core::VenueId::is_valid(prefix) {
                    prefix.to_string()
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let (mut first, mut last, mut files, mut bytes) = (i64::MAX, i64::MIN, 0usize, 0u64);
            for day in std::fs::read_dir(feed.path()).into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                let Some(date) = NaiveDate::parse_from_str(&day.file_name().to_string_lossy(), "%Y%m%d").ok() else { continue };
                for f in std::fs::read_dir(day.path()).into_iter().flatten().filter_map(|e| e.ok()) {
                    let fname = f.file_name().to_string_lossy().to_string();
                    let Some(hour) = fname.strip_suffix(".rec.zst").and_then(|h| h.parse::<u32>().ok()).filter(|h| *h < 24) else { continue };
                    let start = Utc.from_utc_datetime(&date.and_hms_opt(hour, 0, 0).unwrap()).timestamp_millis();
                    first = first.min(start);
                    last = last.max(start + 3_600_000);
                    files += 1;
                    bytes += f.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
            if files > 0 {
                out.push(RecordingInfo { feed: name, venue, first_ms: first, last_ms: last, files, bytes });
            }
        }
        out.sort_by(|a, b| a.feed.cmp(&b.feed));
        out
    }

    /// 目录总大小超过上限时，从最老的日期目录删起，直到不超（今天的日期目录永远不删）。返回删除的目录数
    pub fn trim_to_size(&self, now_ms: i64) -> usize {
        if self.max_bytes == 0 {
            return 0;
        }
        let today = Utc.timestamp_millis_opt(now_ms).single().unwrap_or_else(Utc::now).date_naive();
        let dir_bytes = |p: &Path| -> u64 { std::fs::read_dir(p).into_iter().flatten().filter_map(|e| e.ok()).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum() };
        // (日期, 目录, 大小)
        let mut days: Vec<(NaiveDate, PathBuf, u64)> = Vec::new();
        for feed in std::fs::read_dir(&self.dir).into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
            for day in std::fs::read_dir(feed.path()).into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                let Some(d) = NaiveDate::parse_from_str(&day.file_name().to_string_lossy(), "%Y%m%d").ok() else { continue };
                days.push((d, day.path(), dir_bytes(&day.path())));
            }
        }
        let mut total: u64 = days.iter().map(|d| d.2).sum();
        days.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut n = 0;
        for (d, path, bytes) in days {
            if total <= self.max_bytes || d >= today {
                break;
            }
            if std::fs::remove_dir_all(&path).is_ok() {
                total = total.saturating_sub(bytes);
                n += 1;
            }
        }
        n
    }

    /// 删除保留期之前的日期目录，返回删除的目录数
    pub fn prune(&self, now_ms: i64) -> usize {
        let cutoff = (Utc.timestamp_millis_opt(now_ms).single().unwrap_or_else(Utc::now) - chrono::Duration::days(self.retention_days as i64)).date_naive();
        let mut n = 0;
        for feed in std::fs::read_dir(&self.dir).into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
            for day in std::fs::read_dir(feed.path()).into_iter().flatten().filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
                let old = NaiveDate::parse_from_str(&day.file_name().to_string_lossy(), "%Y%m%d").ok().is_some_and(|d| d < cutoff);
                if old && std::fs::remove_dir_all(day.path()).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::Venue;

    #[test]
    fn feed_dirs_are_named_after_venue_and_host() {
        assert_eq!(feed_dir_name(&FeedKey::new(Venue::Hyperliquid, "https://api.hyperliquid.xyz/")), "hyperliquid_api.hyperliquid.xyz");
        assert_eq!(feed_dir_name(&FeedKey::new(Venue::Lighter, "https://api.rh.lighter.xyz")), "lighter_api.rh.lighter.xyz");
        // 自定义地址里的端口、路径不能变成目录分隔符
        assert_eq!(feed_dir_name(&FeedKey::new(Venue::Lighter, "http://127.0.0.1:9000/x/y")), "lighter_127.0.0.1_9000_x_y");
    }

    #[test]
    fn the_size_cap_deletes_the_oldest_days_first_and_never_today() {
        let tmp = tempfile::tempdir().unwrap();
        let ms = |y, m, d| Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap().timestamp_millis();
        let put = |feed: &str, day: &str, bytes: usize| {
            let d = tmp.path().join(feed).join(day);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("10.rec.zst"), vec![0u8; bytes]).unwrap();
        };
        // 两个 feed、四个日期，每个目录 1000 字节：总共 5000
        for (f, d) in [("hyperliquid_a", "20261101"), ("lighter_b", "20261101"), ("hyperliquid_a", "20261102"), ("lighter_b", "20261103"), ("hyperliquid_a", "20261105")] {
            put(f, d, 1000);
        }
        // 上限 3500：要删到 ≤ 3500，从最老的开始（两个 11-01 目录），删完 3000 就停
        let rec = Recorder::new(tmp.path().to_path_buf(), 30, 3500);
        assert_eq!(rec.trim_to_size(ms(2026, 11, 5)), 2);
        assert!(!tmp.path().join("hyperliquid_a").join("20261101").exists() && !tmp.path().join("lighter_b").join("20261101").exists());
        assert!(tmp.path().join("hyperliquid_a").join("20261102").exists(), "够了就停，不多删");
        // 上限小得离谱：今天（11-05）的目录也不能删，因为正在写
        let rec = Recorder::new(tmp.path().to_path_buf(), 30, 1);
        rec.trim_to_size(ms(2026, 11, 5));
        assert!(tmp.path().join("hyperliquid_a").join("20261105").exists());
        assert!(!tmp.path().join("hyperliquid_a").join("20261102").exists() && !tmp.path().join("lighter_b").join("20261103").exists());
        // 0 = 不限
        let rec = Recorder::new(tmp.path().to_path_buf(), 30, 0);
        assert_eq!(rec.trim_to_size(ms(2026, 11, 5)), 0);
    }

    #[test]
    fn recordings_are_listed_and_old_days_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recorder::new(tmp.path().to_path_buf(), 7, 0);
        let touch = |feed: &str, day: &str, hour: &str| {
            let d = tmp.path().join(feed).join(day);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(format!("{hour}.rec.zst")), b"x").unwrap();
        };
        touch("hyperliquid_a", "20261101", "10");
        touch("hyperliquid_a", "20261101", "11");
        touch("hyperliquid_a", "20261105", "03");
        touch("lighter_b", "20261105", "03");
        std::fs::create_dir_all(tmp.path().join("junk")).unwrap(); // 不认识的目录忽略
        let l = rec.list();
        assert_eq!(l.iter().map(|r| (r.feed.as_str(), r.venue.as_str(), r.files)).collect::<Vec<_>>(), vec![("hyperliquid_a", "hyperliquid", 3), ("lighter_b", "lighter", 1)]);
        let ms = |y, m, d, h| Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap().timestamp_millis();
        assert_eq!((l[0].first_ms, l[0].last_ms), (ms(2026, 11, 1, 10), ms(2026, 11, 5, 4)));
        assert_eq!(l[0].bytes, 3);
        // 保留 7 天：2026-11-10 12:00 之前 7 天 = 11-03，11-01 的目录被删，11-05 的留下
        assert_eq!(rec.prune(ms(2026, 11, 10, 12)), 1);
        assert!(!tmp.path().join("hyperliquid_a").join("20261101").exists());
        assert!(tmp.path().join("hyperliquid_a").join("20261105").exists());
        assert_eq!(rec.list()[0].files, 1);
    }
}
