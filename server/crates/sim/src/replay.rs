//! 回放：录制文件 → 原始帧 → 事件 → Engine。确定性：同一份数据回放两次，输出逐字节一致。

use anyhow::Result;
use moi_core::{Event, LinkState, PairCfg, Payload, Venue, PAIR_NONE};
use moi_recorder::{read_frames, FrameRec};
use moi_strategy::{Bar, Engine, EngineOut};
use moi_venue_lighter::LtParsed;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 读取目录下 `YYYYMMDD/HH.rec.zst`（UTC 小时）里落在 `[from_ms, to_ms]` 的帧，按时间合并成一条帧流。
///
/// **只读和范围有交集的小时文件**：文件名就是它里面帧的 UTC 小时（录制按帧的时间分文件）。保留期里可能有几天、
/// 几个 GB 的录制，回测一小时只需要读一两个文件；不看文件名全读再过滤，内存和时间都和保留期成正比。
/// 文件名认不出来的（不是 `YYYYMMDD/HH.rec.zst`）照常读，再按时间戳过滤。
pub fn load_frames(dir: &Path, from_ms: Option<i64>, to_ms: Option<i64>) -> Result<Vec<FrameRec>> {
    let mut files: Vec<PathBuf> = Vec::new();
    for day in std::fs::read_dir(dir)? {
        let day = day?.path();
        if !day.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&day)? {
            let f = f?.path();
            if f.extension().and_then(|e| e.to_str()) != Some("zst") {
                continue;
            }
            if !overlaps(&f, from_ms, to_ms) {
                continue; // 这个小时和要的范围没有交集
            }
            files.push(f);
        }
    }
    files.sort();
    let mut out = Vec::new();
    for f in files {
        out.extend(read_frames(&f)?);
    }
    out.retain(|fr| from_ms.map_or(true, |t| fr.ts_ms >= t) && to_ms.map_or(true, |t| fr.ts_ms <= t));
    out.sort_by_key(|f| f.ts_ms); // 稳定排序：同一毫秒内保持录制顺序
    Ok(out)
}

/// 回放这个范围要读的录制文件的磁盘总大小（压缩后，字节）。回测前用它估算内存：帧要全部读进内存，
/// 压缩比大约 8–15 倍，所以几百 MB 的压缩文件就是几个 GB 的内存。目录不存在返回 0。
pub fn frames_disk_bytes(dir: &Path, from_ms: Option<i64>, to_ms: Option<i64>) -> u64 {
    let mut total = 0u64;
    for day in std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()) {
        for f in std::fs::read_dir(&day).into_iter().flatten().filter_map(|e| e.ok()).map(|e| e.path()) {
            if f.extension().and_then(|e| e.to_str()) == Some("zst") && overlaps(&f, from_ms, to_ms) {
                total += std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// 这个文件的小时和 `[from_ms, to_ms]` 有没有交集（认不出小时的文件算有）
fn overlaps(path: &Path, from_ms: Option<i64>, to_ms: Option<i64>) -> bool {
    match hour_span_of(path) {
        Some((start, end)) => !(from_ms.is_some_and(|t| end <= t) || to_ms.is_some_and(|t| start > t)),
        None => true,
    }
}

/// `.../YYYYMMDD/HH.rec.zst` → 这个文件覆盖的 UTC 时间段 `[开始, 结束)`（毫秒）；认不出来返回 None
fn hour_span_of(path: &Path) -> Option<(i64, i64)> {
    let hour: u32 = path.file_name()?.to_str()?.strip_suffix(".rec.zst")?.parse().ok().filter(|h| *h < 24)?;
    let day = chrono::NaiveDate::parse_from_str(path.parent()?.file_name()?.to_str()?, "%Y%m%d").ok()?;
    let start = chrono::TimeZone::from_utc_datetime(&chrono::Utc, &day.and_hms_opt(hour, 0, 0)?).timestamp_millis();
    Some((start, start + 3_600_000))
}

/// 原始帧 → 事件。带有“会话边界”识别：Lighter 的 `connected` 帧、Hyperliquid 重新订阅，
/// 会产生 `Link(Down)` + `Link(Up)`，与实盘断线重连时引擎看到的一致。
pub struct Replayer {
    hl_idx: HashMap<String, u16>,
    lt_idx: HashMap<u32, u16>,
    seen_a: bool,
    seen_b: bool,
    hl_first_coin: Option<String>,
    mono: u64,
}

impl Replayer {
    pub fn new(pairs: &[PairCfg]) -> Self {
        let mut hl_idx = HashMap::new();
        let mut lt_idx = HashMap::new();
        for (i, p) in pairs.iter().enumerate().filter(|(_, p)| p.enabled) {
            hl_idx.insert(p.hl_coin.clone(), i as u16);
            lt_idx.insert(p.lighter_market_id, i as u16);
        }
        let hl_first_coin = pairs.iter().find(|p| p.enabled).map(|p| p.hl_coin.clone());
        Self { hl_idx, lt_idx, seen_a: false, seen_b: false, hl_first_coin, mono: 0 }
    }

    fn ev(&mut self, venue: Venue, ts: i64, ts_exch: Option<i64>, pair: u16, payload: Payload) -> Event {
        self.mono += 1;
        Event { ts_mono_ns: self.mono, ts_wall_ms: ts, ts_exch_ms: ts_exch, venue, pair, payload }
    }

    pub fn ingest(&mut self, f: &FrameRec) -> Vec<Event> {
        let mut out = Vec::new();
        match f.venue {
            Venue::Hyperliquid => {
                // 重新订阅 = 新会话：第一个币的 l2Book 订阅回执在已有数据后再次出现
                if f.text.contains("\"channel\":\"subscriptionResponse\"")
                    && self.hl_first_coin.as_deref().map_or(false, |c| f.text.contains("\"type\":\"l2Book\"") && f.text.contains(&format!("\"coin\":\"{c}\"")))
                {
                    if self.seen_a {
                        out.push(self.ev(Venue::Hyperliquid, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Down)));
                    }
                    out.push(self.ev(Venue::Hyperliquid, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Up)));
                    self.seen_a = true;
                    return out;
                }
                let idx: HashMap<&str, u16> = self.hl_idx.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                if let Ok(Some(p)) = moi_venue_hl::parse_frame(&f.text, &idx) {
                    if !self.seen_a {
                        out.push(self.ev(Venue::Hyperliquid, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Up)));
                        self.seen_a = true;
                    }
                    out.push(self.ev(Venue::Hyperliquid, f.ts_ms, p.ts_exch_ms, p.pair, p.payload));
                }
            }
            Venue::Lighter => match moi_venue_lighter::parse_frame(&f.text, &self.lt_idx) {
                Ok(LtParsed::Connected) => {
                    if self.seen_b {
                        out.push(self.ev(Venue::Lighter, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Down)));
                    }
                    out.push(self.ev(Venue::Lighter, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Up)));
                    self.seen_b = true;
                }
                Ok(LtParsed::Event(p)) => {
                    if !self.seen_b {
                        out.push(self.ev(Venue::Lighter, f.ts_ms, None, PAIR_NONE, Payload::Link(LinkState::Up)));
                        self.seen_b = true;
                    }
                    out.push(self.ev(Venue::Lighter, f.ts_ms, p.ts_exch_ms, p.pair, p.payload));
                }
                _ => {}
            },
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct ReplayOut {
    pub bars: Vec<Bar>,
    pub resyncs: u64,
    pub events: u64,
    pub last_ts_ms: i64,
}

/// 把帧流喂给引擎：事件到达前，按 `tick_ms` 补齐定时器（与实盘 200ms 一致）。
/// `on_out` 可接收引擎的每条输出（bar、命令、状态、时段切换）。
pub fn run_replay(engine: &mut Engine, pairs: &[PairCfg], frames: &[FrameRec], tick_ms: i64, mut on_out: impl FnMut(&EngineOut)) -> ReplayOut {
    let mut rp = Replayer::new(pairs);
    let mut out_buf: Vec<EngineOut> = Vec::new();
    let mut res = ReplayOut::default();
    let mut next_tick: Option<i64> = None;
    for f in frames {
        let evs = rp.ingest(f);
        if evs.is_empty() {
            continue;
        }
        // 先补定时器，再处理事件（与实盘 select 的先后一致：定时器按事件时间排序）
        let nt = next_tick.get_or_insert((f.ts_ms / tick_ms + 1) * tick_ms);
        while *nt <= f.ts_ms {
            engine.on_tick(*nt, &mut out_buf);
            flush(&mut out_buf, &mut res, &mut on_out);
            *nt += tick_ms;
        }
        for ev in &evs {
            engine.on_event(ev, &mut out_buf);
            res.events += 1;
        }
        flush(&mut out_buf, &mut res, &mut on_out);
        res.last_ts_ms = f.ts_ms;
    }
    res
}

fn flush(buf: &mut Vec<EngineOut>, res: &mut ReplayOut, on_out: &mut impl FnMut(&EngineOut)) {
    for o in buf.drain(..) {
        on_out(&o);
        match o {
            EngineOut::Bar(b) => res.bars.push(b),
            EngineOut::Feed(_) => res.resyncs += 1,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_hour_files_that_overlap_the_range_are_read() {
        use super::*;
        use chrono::TimeZone;
        let ms = |h: u32| chrono::Utc.with_ymd_and_hms(2026, 11, 6, h, 0, 0).unwrap().timestamp_millis();
        let f = |h: u32| PathBuf::from(format!("/rec/hl/20261106/{h:02}.rec.zst"));
        assert_eq!(hour_span_of(&f(10)), Some((ms(10), ms(11))));
        assert!(hour_span_of(Path::new("/rec/hl/notadate/10.rec.zst")).is_none() && hour_span_of(Path::new("/rec/hl/20261106/25.rec.zst")).is_none() && hour_span_of(Path::new("/rec/hl/20261106/x.rec.zst")).is_none());
        // 范围 10:30–11:30：只和 10、11 点两个文件有交集
        let (from, to) = (Some(ms(10) + 1_800_000), Some(ms(11) + 1_800_000));
        let hit: Vec<u32> = (0..24).filter(|h| overlaps(&f(*h), from, to)).collect();
        assert_eq!(hit, vec![10, 11]);
        // 边界：范围恰好从整点开始 / 恰好在下一个整点结束，不会多读前一个 / 后一个小时之外的文件
        assert!(!overlaps(&f(9), Some(ms(10)), Some(ms(11))), "9 点文件覆盖 [9,10)，范围从 10:00 起，没有交集");
        assert!(overlaps(&f(11), Some(ms(10)), Some(ms(11))), "to 是闭区间，11:00 整的帧属于 11 点文件");
        assert!(!overlaps(&f(12), Some(ms(10)), Some(ms(11))));
        // 不设范围：全读；认不出的文件名：照读
        assert!((0..24).all(|h| overlaps(&f(h), None, None)));
        assert!(overlaps(Path::new("/x/foo.zst"), from, to));
    }

    #[test]
    fn disk_bytes_only_count_the_files_in_range() {
        use super::*;
        use chrono::TimeZone;
        let tmp = tempfile::tempdir().unwrap();
        let day = tmp.path().join("20261106");
        std::fs::create_dir_all(&day).unwrap();
        for (h, n) in [(9, 100usize), (10, 1000), (11, 10_000)] {
            std::fs::write(day.join(format!("{h:02}.rec.zst")), vec![0u8; n]).unwrap();
        }
        let ms = |h: u32| chrono::Utc.with_ymd_and_hms(2026, 11, 6, h, 0, 0).unwrap().timestamp_millis();
        assert_eq!(frames_disk_bytes(tmp.path(), Some(ms(10)), Some(ms(10) + 60_000)), 1000);
        assert_eq!(frames_disk_bytes(tmp.path(), Some(ms(9)), Some(ms(11))), 11_100);
        assert_eq!(frames_disk_bytes(tmp.path(), None, None), 11_100);
        assert_eq!(frames_disk_bytes(&tmp.path().join("nope"), None, None), 0);
    }

    #[test]
    fn out_of_range_files_are_never_opened() {
        use super::*;
        use chrono::TimeZone;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let day = tmp.path().join("20261106");
        std::fs::create_dir_all(&day).unwrap();
        // 10 点的文件被设成不可读：如果回测一个 11 点范围时还去打开它，就会报错
        std::fs::write(day.join("10.rec.zst"), b"x").unwrap();
        std::fs::set_permissions(day.join("10.rec.zst"), std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(day.join("11.rec.zst"), b"").unwrap();
        let from = chrono::Utc.with_ymd_and_hms(2026, 11, 6, 11, 5, 0).unwrap().timestamp_millis();
        let r = load_frames(tmp.path(), Some(from), Some(from + 60_000));
        std::fs::set_permissions(day.join("10.rec.zst"), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(r.is_ok(), "{:?}", r.err());
    }

    use super::*;
    use moi_strategy::{Calendar, PairMeta, Params};

    fn pair() -> PairCfg {
        PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() }
    }
    fn engine() -> Engine {
        let meta = PairMeta { hl_growth: true, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        Engine::new(vec![(pair(), meta)], Params::default(), Calendar::nyse_default())
    }
    fn fr(ts: i64, venue: Venue, text: &str) -> FrameRec {
        FrameRec { ts_ms: ts, venue, text: text.to_string() }
    }

    /// 2026-11-06 16:00 UTC（美东 11:00，RTH）
    const T0: i64 = 1_793_980_800_000;

    fn synthetic() -> Vec<FrameRec> {
        let mut v = vec![fr(T0, Venue::Lighter, r#"{"session_id":"s","type":"connected"}"#)];
        v.push(fr(T0 + 1, Venue::Lighter, r#"{"channel":"order_book:15","offset":1,"order_book":{"code":0,"asks":[{"price":"100.02","size":"50.0"}],"bids":[{"price":"100.00","size":"50.0"}],"offset":1,"nonce":10,"begin_nonce":0},"timestamp":1793980800001,"type":"subscribed/order_book"}"#));
        v.push(fr(T0 + 2, Venue::Hyperliquid, r#"{"channel":"l2Book","data":{"coin":"io:NVDA","time":1793980800002,"levels":[[{"px":"100.10","sz":"50","n":1}],[{"px":"100.12","sz":"50","n":1}]]}}"#));
        v.push(fr(T0 + 3, Venue::Hyperliquid, r#"{"channel":"activeAssetCtx","data":{"coin":"io:NVDA","ctx":{"funding":"0.00005","oraclePx":"100.0","markPx":"100.0","premium":"0.0","openInterest":"1"}}}"#));
        v.push(fr(T0 + 4, Venue::Lighter, r#"{"channel":"market_stats:15","market_stats":{"index_price":"100.0","mark_price":"100.0","current_funding_rate":"0.001","premium":"0.0","open_interest":"1"},"timestamp":1793980800004,"type":"update/market_stats"}"#));
        // 增量：每秒一条，nonce 连续
        let mut nonce = 10u64;
        for i in 1..=120 {
            let ts = T0 + 1000 * i;
            v.push(fr(ts, Venue::Lighter, &format!(r#"{{"channel":"order_book:15","offset":{},"order_book":{{"code":0,"asks":[{{"price":"100.02","size":"{}.0"}}],"bids":[],"offset":{},"nonce":{},"begin_nonce":{}}},"timestamp":{},"type":"update/order_book"}}"#, 2 + i, 50 + i % 3, 2 + i, nonce + 5, nonce, ts)));
            nonce += 5;
            v.push(fr(ts + 1, Venue::Hyperliquid, &format!(r#"{{"channel":"activeAssetCtx","data":{{"coin":"io:NVDA","ctx":{{"funding":"0.00005","oraclePx":"100.0","markPx":"100.0","premium":"0.0","openInterest":"{}"}}}}}}"#, i)));
            v.push(fr(ts + 2, Venue::Lighter, &format!(r#"{{"channel":"market_stats:15","market_stats":{{"index_price":"100.0","mark_price":"100.0","current_funding_rate":"0.001","premium":"0.0","open_interest":"{}"}},"timestamp":{},"type":"update/market_stats"}}"#, i, ts + 2)));
        }
        v
    }

    #[test]
    fn replay_is_deterministic_and_produces_bars() {
        let frames = synthetic();
        let run = || {
            let mut e = engine();
            let mut jsons = Vec::new();
            let res = run_replay(&mut e, &[pair()], &frames, 200, |o| {
                if let EngineOut::Bar(b) = o {
                    jsons.push(serde_json::to_string(b).unwrap());
                }
            });
            (res, jsons, serde_json::to_string(&e.views(frames.last().unwrap().ts_ms)).unwrap())
        };
        let (r1, j1, v1) = run();
        let (_r2, j2, v2) = run();
        assert!(r1.bars.len() > 15, "bars={}", r1.bars.len());
        assert_eq!(r1.resyncs, 0);
        assert_eq!(j1, j2, "同一数据两次回放的 bar 必须逐字节一致");
        assert_eq!(v1, v2);
        // x = ln(100.11/100.01)
        let x = r1.bars.last().unwrap().x_mid_bp.unwrap();
        assert!((x - 1e4 * (100.11f64 / 100.01f64).ln()).abs() < 1e-6, "x={x}");
    }

    #[test]
    fn gap_in_recording_triggers_resync_request() {
        let mut frames = synthetic();
        // 在中间制造一个 nonce 断档
        let i = frames.iter().position(|f| f.ts_ms == T0 + 30_000 && f.venue == Venue::Lighter && f.text.contains("update/order_book")).unwrap();
        frames[i].text = frames[i].text.replace("\"begin_nonce\":", "\"begin_nonce\":9");
        let mut e = engine();
        let res = run_replay(&mut e, &[pair()], &frames, 200, |_| {});
        assert!(res.resyncs >= 1);
        assert!(e.health().lighter_gaps >= 1);
    }

    #[test]
    fn real_recording_roundtrip_if_present() {
        // 有真实录制数据时，确认能整段回放且无解析丢失。录制文件不进仓库：
        // 用环境变量 MOI_REC_FIXTURE 指向一个 `<日期>/<小时>.rec.zst` 目录（Top 的 data-smoke-m1/rec 可以直接用），没设置就跳过。
        let Some(dir) = std::env::var_os("MOI_REC_FIXTURE").map(std::path::PathBuf::from) else {
            return;
        };
        assert!(dir.exists(), "MOI_REC_FIXTURE 指向的目录不存在：{}", dir.display());
        let frames = load_frames(&dir, None, None).unwrap();
        if frames.is_empty() {
            return;
        }
        let pairs: Vec<PairCfg> = [("NVDA", "io:NVDA", 15), ("AAPL", "io:AAPL", 10), ("SNDK", "io:SNDK", 32), ("CRCL", "io:CRCL", 24)]
            .iter()
            .map(|(s, c, m)| PairCfg { symbol: s.to_string(), hl_coin: c.to_string(), lighter_market_id: *m, enabled: true, qty_step: "0.001".into() })
            .collect();
        let metas: Vec<_> = pairs.iter().map(|p| (p.clone(), PairMeta { hl_growth: true, lighter_min_base: 0.01, qty_step: 0.001, mapping_ok: true, ..Default::default() })).collect();
        let mut e = Engine::new(metas, Params::default(), Calendar::nyse_default());
        let res = run_replay(&mut e, &pairs, &frames, 200, |_| {});
        assert!(res.events > 1000, "events={}", res.events);
        assert_eq!(res.resyncs, 0, "真实录制里不应出现 nonce 断档");
        assert!(res.bars.len() > 100);
    }
}
