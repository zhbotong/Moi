//! 行情原始帧录制：v1 `[u32 len][i64 ts_ms][u8 venue][payload]` 帧流 + zstd，按小时滚动；
//! 同时支持 v2 扩展帧（`venue_code = 0xFF` + `[u16 venue_len][venue_utf8]`）与目录级 `feed.meta.json`，
//! 完全兼容既有 v1 录制文件的读取。

use anyhow::Result;
use moi_core::{Venue, VenueId};
use moi_venue_api::RawFrame;
use chrono::{Datelike, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// v2 扩展帧标记：紧跟 `[u16 venue_len][venue_utf8]`，允许录制任意 `VenueId`
const VENUE_EXT_CODE: u8 = 0xFF;

/// 每个录制 feed 目录下的元数据文件（`feed.meta.json`），让回放无需猜测目录前缀。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedMeta {
    pub venue: String,
    pub endpoint: String,
    #[serde(default)]
    pub scope: String,
}

pub fn write_feed_meta(dir: &Path, meta: &FeedMeta) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("feed.meta.json");
    let json = serde_json::to_string_pretty(meta)?;
    std::fs::write(path, json)?;
    Ok(())
}

pub fn read_feed_meta(dir: &Path) -> Option<FeedMeta> {
    let raw = std::fs::read_to_string(dir.join("feed.meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

#[derive(Debug, Default)]
pub struct RecorderStats {
    pub frames: AtomicU64,
    pub raw_bytes: AtomicU64,
    pub files: AtomicU64,
    pub write_errors: AtomicU64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RecorderView {
    pub frames: u64,
    pub raw_bytes: u64,
    pub files: u64,
    pub write_errors: u64,
    pub disk_bytes: u64,
}

impl RecorderStats {
    pub fn view(&self, dir: &Path) -> RecorderView {
        RecorderView {
            frames: self.frames.load(Ordering::Relaxed),
            raw_bytes: self.raw_bytes.load(Ordering::Relaxed),
            files: self.files.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            disk_bytes: dir_size(dir),
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.filter_map(|e| e.ok())
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            _ => 0,
        })
        .sum()
}

fn hour_path(dir: &Path, ts_ms: i64) -> (i64, PathBuf) {
    let dt = Utc.timestamp_millis_opt(ts_ms).single().unwrap_or_else(Utc::now);
    let hour_key = ts_ms.div_euclid(3_600_000);
    (hour_key, dir.join(format!("{:04}{:02}{:02}", dt.year(), dt.month(), dt.day())).join(format!("{:02}.rec.zst", dt.hour())))
}

/// 启动录制线程；`rx` 关闭后收尾退出。
pub fn spawn_recorder(dir: PathBuf, mut rx: mpsc::Receiver<RawFrame>, stats: Arc<RecorderStats>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("recorder".into())
        .spawn(move || {
            let mut cur: Option<(i64, zstd::stream::write::Encoder<'static, File>)> = None;
            let mut last_flush = Instant::now();
            let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
            loop {
                let Some(f) = rx.blocking_recv() else { break };
                let (hk, path) = hour_path(&dir, f.ts_wall_ms);
                if cur.as_ref().map(|c| c.0) != Some(hk) {
                    if let Some((_, enc)) = cur.take() {
                        let _ = enc.finish();
                    }
                    let open = || -> Result<_> {
                        std::fs::create_dir_all(path.parent().unwrap())?;
                        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
                        Ok(zstd::stream::write::Encoder::new(file, 3)?)
                    };
                    match open() {
                        Ok(enc) => {
                            stats.files.fetch_add(1, Ordering::Relaxed);
                            cur = Some((hk, enc));
                        }
                        Err(e) => {
                            stats.write_errors.fetch_add(1, Ordering::Relaxed);
                            tracing::error!("录制文件打开失败 {}: {e:#}", path.display());
                            continue;
                        }
                    }
                }
                let enc = &mut cur.as_mut().unwrap().1;
                buf.clear();
                buf.extend_from_slice(&(f.text.len() as u32).to_le_bytes());
                buf.extend_from_slice(&f.ts_wall_ms.to_le_bytes());
                buf.push(f.venue.code());
                buf.extend_from_slice(f.text.as_bytes());
                if enc.write_all(&buf).is_err() {
                    stats.write_errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                stats.frames.fetch_add(1, Ordering::Relaxed);
                stats.raw_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
                // 每 5 秒冲刷一次：崩溃时最多丢最近几秒，且文件始终可解
                if last_flush.elapsed() >= Duration::from_secs(5) {
                    let _ = enc.flush();
                    last_flush = Instant::now();
                }
            }
            if let Some((_, enc)) = cur.take() {
                let _ = enc.finish();
            }
        })
        .expect("spawn recorder")
}

#[derive(Debug, PartialEq, Eq)]
pub struct FrameRec {
    pub ts_ms: i64,
    pub venue: Venue,
    pub text: String,
}

/// v2 通用帧记录：支持任意 `VenueId`（读取 v1 文件时自动将 `0/1` 映射为 `"hyperliquid"`/`"lighter"`）。
#[derive(Debug, PartialEq, Eq)]
pub struct FrameRecV2 {
    pub ts_ms: i64,
    pub venue: VenueId,
    pub text: String,
}

/// 编码一条 v2 帧：对于 HL/Lighter 仍写紧凑的 v1 格式，其它交易所写 `0xFF + [u16 len][utf8]` 扩展头。
pub fn encode_frame_v2(buf: &mut Vec<u8>, ts_ms: i64, venue: &VenueId, text: &str) {
    buf.clear();
    if let Some(legacy) = venue.to_legacy() {
        buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
        buf.extend_from_slice(&ts_ms.to_le_bytes());
        buf.push(legacy.code());
        buf.extend_from_slice(text.as_bytes());
    } else {
        let vb = venue.as_str().as_bytes();
        let vlen = (vb.len().min(u16::MAX as usize)) as u16;
        buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
        buf.extend_from_slice(&ts_ms.to_le_bytes());
        buf.push(VENUE_EXT_CODE);
        buf.extend_from_slice(&vlen.to_le_bytes());
        buf.extend_from_slice(&vb[..vlen as usize]);
        buf.extend_from_slice(text.as_bytes());
    }
}

/// 读取一个录制文件的全部帧（同时兼容 v1 和 v2 格式，尾部截断则停止不报错）。
pub fn read_frames_v2(path: &Path) -> Result<Vec<FrameRecV2>> {
    let mut dec = zstd::stream::read::Decoder::new(BufReader::new(File::open(path)?))?;
    let mut data = Vec::new();
    let _ = dec.read_to_end(&mut data);
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 13 <= data.len() {
        let len = u32::from_le_bytes(data[i..i + 4].try_into().unwrap()) as usize;
        let ts = i64::from_le_bytes(data[i + 4..i + 12].try_into().unwrap());
        let code = data[i + 12];
        let (venue, payload_start) = if code == VENUE_EXT_CODE {
            if i + 15 > data.len() {
                break;
            }
            let vlen = u16::from_le_bytes(data[i + 13..i + 15].try_into().unwrap()) as usize;
            let vstart = i + 15;
            if vstart + vlen > data.len() {
                break;
            }
            let vstr = String::from_utf8_lossy(&data[vstart..vstart + vlen]).into_owned();
            (VenueId::new(vstr), vstart + vlen)
        } else {
            let Some(v) = Venue::from_code(code) else { break };
            (VenueId::from(v), i + 13)
        };
        if payload_start + len > data.len() {
            break;
        }
        out.push(FrameRecV2 { ts_ms: ts, venue, text: String::from_utf8_lossy(&data[payload_start..payload_start + len]).into_owned() });
        i = payload_start + len;
    }
    Ok(out)
}

/// 读取一个录制文件的全部帧（v1 兼容入口：过滤并转换为 `Venue`）。
pub fn read_frames(path: &Path) -> Result<Vec<FrameRec>> {
    let v2 = read_frames_v2(path)?;
    Ok(v2.into_iter().filter_map(|f| Some(FrameRec { ts_ms: f.ts_ms, venue: f.venue.to_legacy()?, text: f.text })).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn record_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel(100);
        let stats = Arc::new(RecorderStats::default());
        let h = spawn_recorder(dir.path().to_path_buf(), rx, stats.clone());
        let t0 = 1_793_980_800_000i64; // 2026-11-06 16:00 UTC
        for i in 0..50 {
            let v = if i % 2 == 0 { Venue::Hyperliquid } else { Venue::Lighter };
            tx.send(RawFrame { ts_wall_ms: t0 + i, venue: v, text: format!("{{\"n\":{i}}}") }).await.unwrap();
        }
        // 跨小时：新文件
        tx.send(RawFrame { ts_wall_ms: t0 + 3_600_000, venue: Venue::Lighter, text: "{\"late\":1}".into() }).await.unwrap();
        drop(tx);
        tokio::task::spawn_blocking(move || h.join().unwrap()).await.unwrap();
        assert_eq!(stats.frames.load(Ordering::Relaxed), 51);
        assert_eq!(stats.files.load(Ordering::Relaxed), 2);
        let f1 = dir.path().join("20261106").join("16.rec.zst");
        let frames = read_frames(&f1).unwrap();
        assert_eq!(frames.len(), 50);
        assert_eq!(frames[3], FrameRec { ts_ms: t0 + 3, venue: Venue::Lighter, text: "{\"n\":3}".into() });
        let f2 = dir.path().join("20261106").join("17.rec.zst");
        assert_eq!(read_frames(&f2).unwrap().len(), 1);
    }
}
