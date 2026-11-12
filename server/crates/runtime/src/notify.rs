//! 对外告警：把 Bot 的告警级事件（P0 / P1 告警、未对冲冻结、引擎崩溃）推到 Telegram，没人盯着界面也能知道。
//!
//! 为什么需要：对冲守护补腿失败的设计是“冻结 + P0 告警，等人处理”，可告警以前只写进 Bot 自己的事件列表和界面右上角的铃铛——
//! 没打开页面就谁也不知道，裸敞口会一直挂在交易所上。
//!
//! 数据流：Bot 的事件经 `Persist::bot_events` 落库时，`level = alert` 的那几条同时被送进这里（`AlertSink`，不阻塞、满了就丢并计数）。
//! **只推实盘 Bot 的告警**：纸面 Bot 没有真实持仓，它的告警（包括模拟里的冻结、熔断）只留在界面里，不推送、也不占每小时的条数。
//! 查不到这个 Bot（已删除、或这一刻读库失败）时无法确认它是纸面，按实盘处理——宁可多发一条，也不漏掉一条。
//! 一个后台任务把短时间内的一阵告警**合并**成一条消息（同一个 Bot 的相同内容折叠成 `×N`），并按**每小时条数上限**限流：
//! 拒单风暴、重连抖动不会把 Telegram 的频率限制打满，也不会把真正要紧的那条淹没。超限被压掉的条数会在下一条里说明。
//!
//! 安全：
//! - bot token 在 URL 路径里，所以**任何错误信息、日志、`Debug` 输出里都不能带它**：reqwest 的错误先去掉 URL，再把 token 文本整体抹掉；
//! - 消息是纯文本（不开 Markdown / HTML 解析），事件内容里的任何字符都不会变成格式或链接；
//! - 发出去的内容只有 Bot 名称、品种名、告警文字和时间，不含任何密钥、账户地址或持仓数量。

use crate::persist::SharedStore;
use moi_store::NewBotEvent;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";
/// 待发送队列的长度。满了（Telegram 长时间不通 + 告警风暴）就丢并计数；界面里的告警不受影响
const QUEUE: usize = 1024;
/// 一条合并消息里最多收这么多个事件，再多的留给下一条
const MAX_BATCH: usize = 200;
/// Telegram 单条消息上限是 4096 个字符；留一点余量给页脚
const MAX_CHARS: usize = 3800;

/// Telegram 配置。`Debug` 不会打印 token。
#[derive(Clone)]
pub struct TelegramCfg {
    bot_token: String,
    chat_id: String,
    api_base: String,
}

impl std::fmt::Debug for TelegramCfg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramCfg").field("bot_token", &"<redacted>").field("chat_id", &self.chat_id).field("api_base", &self.api_base).finish()
    }
}

impl TelegramCfg {
    /// 校验并创建。token 形如 `123456:ABC-def_…`（会被拼进 URL 路径，所以只放行字母数字和 `: _ -`）；
    /// chat id 是数字（群 / 频道是负数）或 `@频道名`
    pub fn new(bot_token: &str, chat_id: &str) -> Result<Self, String> {
        let (token, chat) = (bot_token.trim(), chat_id.trim());
        let token_ok = token.contains(':') && token.len() >= 8 && token.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-'));
        if !token_ok {
            return Err("bot_token 的格式不对：应当形如 123456789:AAxxxxxxxx（BotFather 给的那串）".into());
        }
        let chat_ok = !chat.is_empty() && chat.len() <= 64 && chat.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@'));
        if !chat_ok {
            return Err("chat_id 的格式不对：应当是数字（群 / 频道是负数，如 -1001234567890）或 @频道名".into());
        }
        Ok(Self { bot_token: token.into(), chat_id: chat.into(), api_base: DEFAULT_API_BASE.into() })
    }

    /// 换 API 地址（测试里指向本地 mock；正式运行不用）
    pub fn with_api_base(mut self, base: &str) -> Self {
        self.api_base = base.trim_end_matches('/').to_string();
        self
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// 收到第一条之后再等这么久，把这段时间里的告警合并成一条消息
    pub coalesce: Duration,
    /// 限流窗口内（默认滚动一小时）最多推送这么多条消息
    pub max_per_hour: usize,
    /// 限流窗口的长度（默认一小时；测试里缩短）
    pub window: Duration,
    /// 发送失败（网络错误 / 5xx / 429）后的重试间隔；用完就放弃这一条
    pub retry_delays: [Duration; 2],
}

impl Default for Limits {
    fn default() -> Self {
        Self { coalesce: Duration::from_secs(3), max_per_hour: 20, window: Duration::from_secs(3600), retry_delays: [Duration::from_secs(2), Duration::from_secs(6)] }
    }
}

#[derive(Default)]
struct Stats {
    sent: AtomicU64,
    failed: AtomicU64,
    /// 因为每小时上限被压掉的告警条数
    suppressed: AtomicU64,
    /// 队列满了丢掉的告警条数
    dropped: Arc<AtomicU64>,
    last_error: Mutex<Option<String>>,
    last_sent_ms: AtomicI64,
}

/// 给界面看的通道状态（`GET /api/runtime` 里的 `alerts`）。不含 token 和 chat id。
#[derive(Clone, Debug, Serialize)]
pub struct AlertStatus {
    pub configured: bool,
    pub channel: Option<&'static str>,
    pub sent: u64,
    pub failed: u64,
    pub suppressed: u64,
    pub dropped: u64,
    pub last_error: Option<String>,
    pub last_sent_at: Option<i64>,
    pub max_per_hour: usize,
}

impl AlertStatus {
    pub fn none() -> Self {
        Self { configured: false, channel: None, sent: 0, failed: 0, suppressed: 0, dropped: 0, last_error: None, last_sent_at: None, max_per_hour: 0 }
    }
}

/// `Persist` 持有的出口：把告警级事件送进通知队列。不阻塞；队列满了丢掉并计数
#[derive(Clone)]
pub struct AlertSink {
    tx: mpsc::Sender<NewBotEvent>,
    dropped: Arc<AtomicU64>,
}

impl AlertSink {
    pub fn offer(&self, e: &NewBotEvent) {
        if self.tx.try_send(e.clone()).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Inner {
    cfg: TelegramCfg,
    http: reqwest::Client,
    limits: Limits,
    stats: Stats,
}

#[derive(Clone)]
pub struct Notifier {
    inner: Arc<Inner>,
    sink: AlertSink,
}

/// 一次发送失败：能重试的（网络 / 5xx / 429）还是不用试了的（token 错、chat 不对、被拉黑……）
enum Fail {
    Retry(String, Option<Duration>),
    Permanent(String),
}

impl Notifier {
    /// 启动通知任务（必须在 tokio 运行时里调用）。`store` 用来查 Bot 名称和品种名
    pub fn spawn(cfg: TelegramCfg, store: SharedStore, limits: Limits) -> Notifier {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).user_agent("moid-alert/0.1").build().expect("构造 HTTP 客户端");
        let stats = Stats::default();
        let (tx, rx) = mpsc::channel(QUEUE);
        let sink = AlertSink { tx, dropped: stats.dropped.clone() };
        let inner = Arc::new(Inner { cfg, http, limits, stats });
        tokio::spawn(run(inner.clone(), store, rx));
        Notifier { inner, sink }
    }

    /// 不起后台任务、不要数据库：只发一条文字就走（`moid test-alert` 用）
    pub async fn send_once(cfg: TelegramCfg, text: &str) -> Result<(), String> {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).user_agent("moid-alert/0.1").build().map_err(|e| e.to_string())?;
        Inner { cfg, http, limits: Limits::default(), stats: Stats::default() }.send(text).await
    }

    pub fn sink(&self) -> AlertSink {
        self.sink.clone()
    }

    pub fn status(&self) -> AlertStatus {
        let s = &self.inner.stats;
        let last = s.last_sent_ms.load(Ordering::Relaxed);
        AlertStatus {
            configured: true,
            channel: Some("telegram"),
            sent: s.sent.load(Ordering::Relaxed),
            failed: s.failed.load(Ordering::Relaxed),
            suppressed: s.suppressed.load(Ordering::Relaxed),
            dropped: s.dropped.load(Ordering::Relaxed),
            last_error: s.last_error.lock().clone(),
            last_sent_at: (last > 0).then_some(last),
            max_per_hour: self.inner.limits.max_per_hour,
        }
    }

    /// 立刻发一条文字（不合并、不受每小时上限约束），等发送结果。启动 / 退出通知和 `moid test-alert` 用
    pub async fn announce(&self, text: &str) -> Result<(), String> {
        self.inner.send(text).await
    }
}

impl Inner {
    /// 发一条消息，失败按 `retry_delays` 重试。成败都记进统计；错误文字里没有 token
    async fn send(&self, text: &str) -> Result<(), String> {
        let mut last = String::new();
        let mut delay = None;
        for attempt in 0..=self.limits.retry_delays.len() {
            if attempt > 0 {
                tokio::time::sleep(delay.take().unwrap_or(self.limits.retry_delays[attempt - 1])).await;
            }
            match self.post(text).await {
                Ok(()) => {
                    self.stats.sent.fetch_add(1, Ordering::Relaxed);
                    self.stats.last_sent_ms.store(moi_core::now_wall_ms(), Ordering::Relaxed);
                    *self.stats.last_error.lock() = None;
                    return Ok(());
                }
                Err(Fail::Permanent(m)) => {
                    last = m;
                    break;
                }
                Err(Fail::Retry(m, after)) => {
                    last = m;
                    delay = after;
                }
            }
        }
        self.stats.failed.fetch_add(1, Ordering::Relaxed);
        *self.stats.last_error.lock() = Some(format!("{} UTC：{last}", utc_clock(moi_core::now_wall_ms())));
        tracing::warn!("告警推送失败：{last}");
        Err(last)
    }

    /// 把 token 从任何文字里抹掉（reqwest 的错误链有可能带上 URL）
    fn scrub(&self, s: String) -> String {
        s.replace(&self.cfg.bot_token, "<token>")
    }

    async fn post(&self, text: &str) -> Result<(), Fail> {
        let url = format!("{}/bot{}/sendMessage", self.cfg.api_base, self.cfg.bot_token);
        let body = json!({ "chat_id": self.cfg.chat_id, "text": text, "disable_web_page_preview": true });
        let resp = self.http.post(&url).json(&body).send().await.map_err(|e| Fail::Retry(self.scrub(format!("网络错误：{}", e.without_url())), None))?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if status.is_success() && v["ok"].as_bool() == Some(true) {
            return Ok(());
        }
        let desc = v["description"].as_str().map_or_else(|| format!("HTTP {}", status.as_u16()), |d| format!("HTTP {}：{d}", status.as_u16()));
        let msg = self.scrub(format!("Telegram 拒绝了请求（{desc}）"));
        if status.as_u16() == 429 {
            let after = v["parameters"]["retry_after"].as_u64().map(|s| Duration::from_secs(s.min(30)));
            return Err(Fail::Retry(msg, after));
        }
        if status.is_server_error() {
            return Err(Fail::Retry(msg, None));
        }
        Err(Fail::Permanent(msg))
    }
}

/// `HH:MM:SS`（UTC）。服务器和你不一定在同一个时区，所以消息里明说 UTC
fn utc_clock(ms: i64) -> String {
    let s = ms.div_euclid(1000).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

/// 一条告警事件的一句话描述。`symbol` 是事件里的品种下标对应的品种名（查不到就是 `None`）
pub(crate) fn describe(kind: &str, json: &str, symbol: Option<&str>) -> String {
    let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
    let body = &v[kind];
    match kind {
        "Alert" => format!("{} {}", body["level"].as_str().unwrap_or(""), body["msg"].as_str().unwrap_or("")).trim().to_string(),
        "GuardFreeze" => {
            let what = symbol.map(str::to_string).or_else(|| body["pair"].as_u64().map(|p| format!("品种 #{p}"))).unwrap_or_else(|| "某个品种".into());
            format!("{what} 已冻结：{}", body["reason"].as_str().unwrap_or(""))
        }
        other => other.to_string(),
    }
}

/// Bot 名称 / 模式 / 匹配对品种名（按 Bot 里的下标排好）
#[derive(Default)]
pub(crate) struct Names {
    bots: HashMap<i64, (String, bool)>,
    symbols: HashMap<i64, Vec<String>>,
}

impl Names {
    /// 明确是纸面 Bot。查不到的 Bot 不算（宁可多推，不可漏推）
    fn is_paper(&self, bot_id: i64) -> bool {
        matches!(self.bots.get(&bot_id), Some((_, false)))
    }
    fn symbol(&self, bot_id: i64, idx: u64) -> Option<&str> {
        self.symbols.get(&bot_id)?.get(usize::try_from(idx).ok()?).map(String::as_str)
    }
}

async fn resolve(store: &SharedStore) -> Names {
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        let s = store.lock();
        let (Ok(bots), Ok(bps), Ok(pairs)) = (s.list_bots(), s.all_bot_pairs(), s.list_pairs()) else { return Names::default() };
        let mut n = Names::default();
        for b in bots {
            n.bots.insert(b.id, (b.name, b.mode == "live"));
        }
        for bp in bps {
            let sym = pairs.iter().find(|p| p.pair.id == bp.market_pair_id).map_or_else(|| format!("匹配对 #{}", bp.market_pair_id), |p| p.pair.symbol.clone());
            n.symbols.entry(bp.bot_id).or_default().push(sym);
        }
        n
    })
    .await
    .unwrap_or_default()
}

/// 去掉纸面 Bot 的告警：对外只推实盘
pub(crate) fn live_only(events: Vec<NewBotEvent>, names: &Names) -> Vec<NewBotEvent> {
    events.into_iter().filter(|e| !names.is_paper(e.bot_id)).collect()
}

/// 把一批告警排成一条消息：按 Bot 分组（先出现的在前），同一个 Bot 里相同内容折叠成 `×N`。
/// 超过 Telegram 的长度上限就截断并说明还有多少没列出来。
pub(crate) fn format_batch(events: &[NewBotEvent], names: &Names) -> String {
    let mut groups: Vec<(i64, Vec<(String, usize)>)> = Vec::new();
    for e in events {
        let sym = serde_json::from_str::<Value>(&e.json).ok().and_then(|v| v[&e.kind]["pair"].as_u64()).and_then(|i| names.symbol(e.bot_id, i));
        let line = describe(&e.kind, &e.json, sym);
        let gi = match groups.iter().position(|(id, _)| *id == e.bot_id) {
            Some(i) => i,
            None => {
                groups.push((e.bot_id, Vec::new()));
                groups.len() - 1
            }
        };
        match groups[gi].1.iter_mut().find(|(l, _)| *l == line) {
            Some((_, n)) => *n += 1,
            None => groups[gi].1.push((line, 1)),
        }
    }
    let mut lines = vec![format!("🚨 Moi 告警（{} 条）", events.len())];
    for (id, items) in &groups {
        lines.push(match names.bots.get(id) {
            Some((name, true)) => format!("[实盘] {name}"),
            Some((name, false)) => format!("[纸面] {name}"),
            None => format!("Bot #{id}（已删除）"),
        });
        for (l, n) in items {
            lines.push(if *n > 1 { format!("  {l} ×{n}") } else { format!("  {l}") });
        }
    }
    let newest = events.iter().map(|e| e.ts).max().unwrap_or(0);
    let footer = format!("UTC {} · 完整记录在界面右上角的告警里", utc_clock(newest));
    // 截断：按字符数算，整行整行地砍
    let mut out = String::new();
    let mut shown = 0;
    for l in &lines {
        if out.chars().count() + l.chars().count() + 1 > MAX_CHARS {
            break;
        }
        out.push_str(l);
        out.push('\n');
        shown += 1;
    }
    if shown < lines.len() {
        out.push_str(&format!("…还有 {} 行放不下，见界面\n", lines.len() - shown));
    }
    out.push_str(&footer);
    out
}

/// 滚动一小时的发送计数。所有时间由调用方传入，方便测试
#[derive(Default)]
pub(crate) struct RateWindow {
    sent: VecDeque<Instant>,
}

impl RateWindow {
    /// 现在还能不能发。能就记一次
    pub(crate) fn try_take(&mut self, now: Instant, max_per_hour: usize, window: Duration) -> bool {
        while self.sent.front().is_some_and(|t| now.saturating_duration_since(*t) >= window) {
            self.sent.pop_front();
        }
        if self.sent.len() >= max_per_hour {
            return false;
        }
        self.sent.push_back(now);
        true
    }
}

async fn run(inner: Arc<Inner>, store: SharedStore, mut rx: mpsc::Receiver<NewBotEvent>) {
    let mut window = RateWindow::default();
    let mut held_back = 0usize;
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let until = tokio::time::Instant::now() + inner.limits.coalesce;
        while batch.len() < MAX_BATCH {
            match tokio::time::timeout_at(until, rx.recv()).await {
                Ok(Some(e)) => batch.push(e),
                _ => break,
            }
        }
        // 先去掉纸面 Bot 的告警，再占每小时的名额：纸面告警既不推送，也不挤掉实盘的名额
        let names = resolve(&store).await;
        let batch = live_only(batch, &names);
        if batch.is_empty() {
            continue;
        }
        if !window.try_take(Instant::now(), inner.limits.max_per_hour, inner.limits.window) {
            held_back += batch.len();
            inner.stats.suppressed.fetch_add(batch.len() as u64, Ordering::Relaxed);
            continue;
        }
        let mut text = format_batch(&batch, &names);
        if held_back > 0 {
            text = format!("（此前有 {held_back} 条告警因“每小时最多 {} 条消息”的限制没有推送，界面右上角的告警里都有）\n\n{text}", inner.limits.max_per_hour);
        }
        if inner.send(&text).await.is_ok() {
            held_back = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(bot_id: i64, ts: i64, kind: &str, body: Value) -> NewBotEvent {
        NewBotEvent { bot_id, ts, kind: kind.into(), level: "alert".into(), json: json!({ kind: body }).to_string() }
    }
    fn alert(bot_id: i64, ts: i64, level: &str, msg: &str) -> NewBotEvent {
        ev(bot_id, ts, "Alert", json!({"level": level, "msg": msg}))
    }
    fn names() -> Names {
        let mut n = Names::default();
        n.bots.insert(1, ("实盘一号".into(), true));
        n.bots.insert(2, ("纸面一号".into(), false));
        n.symbols.insert(1, vec!["NVDA".into(), "AAPL".into()]);
        n
    }

    #[test]
    fn paper_alerts_are_not_pushed_but_unknown_bots_are() {
        let evs = vec![alert(1, 1, "P0", "实盘出事"), alert(2, 2, "P1", "纸面的假警报"), alert(99, 3, "P0", "已删除的 Bot"), alert(2, 4, "P0", "纸面又来一条")];
        let kept = live_only(evs, &names());
        assert_eq!(kept.iter().map(|e| e.bot_id).collect::<Vec<_>>(), vec![1, 99]);
        assert!(live_only(vec![alert(2, 1, "P0", "x")], &names()).is_empty());
        // 一个 Bot 都查不到（读库失败）：全部照推
        assert_eq!(live_only(vec![alert(2, 1, "P0", "x")], &Names::default()).len(), 1);
    }

    #[test]
    fn config_is_validated_and_never_prints_the_token() {
        let ok = TelegramCfg::new(" 123456789:AAE-xyz_123 ", " -1001234567890 ").unwrap();
        assert_eq!((ok.bot_token.as_str(), ok.chat_id.as_str()), ("123456789:AAE-xyz_123", "-1001234567890"));
        assert!(TelegramCfg::new("123456789:AAE", "@my_channel").is_ok());
        for bad in ["", "no-colon-token", "123:ab", "123456789:AAE/../x", "123456789:AA E", "123456789:AA?x=1"] {
            assert!(TelegramCfg::new(bad, "1").is_err(), "{bad}");
        }
        for bad in ["", "   ", "12 34", "1/2", "-1001;drop"] {
            assert!(TelegramCfg::new("123456789:AAE", bad).is_err(), "{bad}");
        }
        let shown = format!("{ok:?} {:?}", ok.clone().with_api_base("http://x/"));
        assert!(!shown.contains("AAE-xyz_123"), "{shown}");
        assert_eq!(ok.with_api_base("http://127.0.0.1:9/").api_base, "http://127.0.0.1:9");
    }

    #[test]
    fn events_are_described_in_one_line() {
        assert_eq!(describe("Alert", r#"{"Alert":{"level":"P0","msg":"UNHEDGED：lane 0 冻结"}}"#, None), "P0 UNHEDGED：lane 0 冻结");
        assert_eq!(describe("GuardFreeze", r#"{"GuardFreeze":{"lane":0,"pair":1,"reason":"重试用尽"}}"#, Some("AAPL")), "AAPL 已冻结：重试用尽");
        assert_eq!(describe("GuardFreeze", r#"{"GuardFreeze":{"lane":0,"pair":1,"reason":"重试用尽"}}"#, None), "品种 #1 已冻结：重试用尽");
        // 坏数据不 panic
        assert_eq!(describe("Alert", "not json", None), "");
        assert_eq!(describe("Whatever", "{}", None), "Whatever");
    }

    #[test]
    fn a_burst_becomes_one_message_grouped_by_bot_with_repeats_folded() {
        let batch = vec![
            alert(1, 1_000, "P1", "HL 拒单：Insufficient margin"),
            alert(2, 2_000, "P0", "单日亏损熔断：转 reduce-only"),
            alert(1, 3_000, "P1", "HL 拒单：Insufficient margin"),
            ev(1, 4_000, "GuardFreeze", json!({"lane": 0, "pair": 1, "reason": "重试用尽"})),
            alert(1, 5_000, "P1", "HL 拒单：Insufficient margin"),
            alert(99, 6_000, "P0", "引擎 panic"),
        ];
        let text = format_batch(&batch, &names());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "🚨 Moi 告警（6 条）");
        assert_eq!(&lines[1..9], &["[实盘] 实盘一号", "  P1 HL 拒单：Insufficient margin ×3", "  AAPL 已冻结：重试用尽", "[纸面] 纸面一号", "  P0 单日亏损熔断：转 reduce-only", "Bot #99（已删除）", "  P0 引擎 panic", lines[8]]);
        assert!(lines[8].starts_with("UTC 00:00:06"), "页脚是最新一条的时间（UTC）：{}", lines[8]);
        assert_eq!(lines.len(), 9);
    }

    #[test]
    fn a_huge_batch_is_cut_to_telegrams_limit_and_says_how_much_was_left_out() {
        let batch: Vec<NewBotEvent> = (0..300).map(|i| alert(1, i, "P1", &format!("第 {i} 条各不相同的告警内容，故意写得长一点以便凑够长度")) ).collect();
        let text = format_batch(&batch, &names());
        assert!(text.chars().count() <= 4096, "{}", text.chars().count());
        assert!(text.contains("放不下"), "{text}");
        assert!(text.contains("UTC "), "页脚还在");
    }

    #[test]
    fn the_hourly_window_counts_a_rolling_hour() {
        let t0 = Instant::now();
        let mut w = RateWindow::default();
        let hour = Duration::from_secs(3600);
        assert!(w.try_take(t0, 2, hour) && w.try_take(t0 + Duration::from_secs(60), 2, hour));
        assert!(!w.try_take(t0 + Duration::from_secs(120), 2, hour), "一小时内已经发了 2 条");
        assert!(!w.try_take(t0 + Duration::from_secs(3599), 2, hour));
        // 最早那条滑出窗口：又能发一条（第二条还在窗口里）
        assert!(w.try_take(t0 + Duration::from_secs(3600), 2, hour));
        assert!(!w.try_take(t0 + Duration::from_secs(3601), 2, hour));
        assert!(w.try_take(t0 + Duration::from_secs(3660), 2, hour));
    }

    #[test]
    fn the_clock_is_utc_and_wraps_the_day() {
        assert_eq!(utc_clock(0), "00:00:00");
        assert_eq!(utc_clock((13 * 3600 + 5 * 60 + 9) * 1000), "13:05:09");
        assert_eq!(utc_clock((86_400 + 59) * 1000), "00:00:59");
    }
}
