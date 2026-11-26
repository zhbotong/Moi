//! 引擎：消费有序事件流，维护两所本地簿、上下文与估计器，输出视图 / 聚合 bar / 命令。
//!
//! 纯逻辑、无 I/O：`on_event` 与 `on_tick(now_ms)` 是仅有的入口，时间只来自参数。

use crate::cost::{self, CostBreakdown, CostInputs, Fees};
use crate::estimator::{Estimator, Sample};
use crate::ewma::Ewma;
use crate::micro::{MicroSample, MicroStats, MicroView};
use crate::params::Params;
use crate::session::{Calendar, SessionInfo, SessionKind, SessionState};
use crate::view::*;
use moi_book::{Book, DeltaError, LighterBook, Side};
use moi_core::trade::Dir;
use moi_core::{bp_ln, BookTrace, CtxUpdate, Event, FeedCmd, LinkState, PairCfg, Payload, Qty, Venue, SCALE};

/// HL 整本快照新鲜度的下限（15 秒）；实际阈值按 `max(15s, 3 × stale_a_ms)` 随参数放宽，
/// 避免用户调大 `stale_a_ms` 后仍被写死的 15 秒卡住。
/// 较新的 BBO 会叠加到最近一次整本快照上刷新顶档并保留一致的深档，但整本快照超龄仍拦截交易。
const HL_DEPTH_STALE_MS: i64 = 15_000;
/// 交易所公有行情 WS 整所判活窗口：任一品种收到盘口或上下文帧即视为连接活跃。
const VENUE_FEED_ALIVE_MS: i64 = 30_000;

/// 启动引导阶段从两所元数据得到的静态信息
#[derive(Clone, Debug, Default)]
pub struct PairMeta {
    pub hl_asset_id: Option<u32>,
    pub hl_growth: bool,
    /// 主 dex（原生永续，BTC/ETH…）而不是 HIP-3 builder dex：决定 Hyperliquid 这一腿的费率档
    pub hl_main_dex: bool,
    pub hl_sz_decimals: u32,
    /// Hyperliquid 该市场的最大杠杆 Λ：LULD 带宽 = ±1/Λ；0 表示未知（不做带边检测）
    pub hl_max_leverage: u32,
    /// HIP-3 该标的是否明确支持 Hyperliquid 全仓（目录元数据缺失时为 false）
    pub hl_cross_supported: bool,
    pub lighter_size_decimals: u32,
    pub lighter_price_decimals: u32,
    pub lighter_min_base: f64,
    pub qty_step: f64,
    pub mapping_ok: bool,
    pub mapping_note: String,
    /// 这一对按哪种交易时段规则运行（默认美股）。同一个引擎里可以混着放 NYSE 和 24x7 的对。
    pub session_kind: SessionKind,
    /// Lighter 该市场的最大杠杆（10000 ÷ `min_initial_margin_fraction`）；0 = 未知
    pub lighter_max_leverage: f64,
    /// 维持保证金率（比例）：交易所给了就用，没给按“最大杠杆下初始保证金的一半”估（Hyperliquid 的规则）；都不知道 = None
    pub hl_mmr: Option<f64>,
    pub lighter_mmr: Option<f64>,
}

#[derive(Default, Clone)]
struct CtxState {
    oracle: Option<f64>,
    index: Option<f64>,
    mark: Option<f64>,
    funding: Option<f64>,
    premium: Option<f64>,
}

struct PairRt {
    cfg: PairCfg,
    meta: PairMeta,
    qty_step: Qty,
    a: Book,
    a_bbo: Option<Book>,
    b: LighterBook,
    ctx_a: CtxState,
    ctx_b: CtxState,
    alive_a: Option<i64>,
    alive_b: Option<i64>,
    book_recv_a: Option<i64>,
    book_recv_b: Option<i64>,
    book_exch_a: Option<i64>,
    bbo_recv_a: Option<i64>,
    bbo_exch_a: Option<i64>,
    book_exch_b: Option<i64>,
    lag_a: Ewma,
    lag_b: Ewma,
    est: Estimator,
    micro: MicroStats,
    last_sample_ms: i64,
    last_bar_bucket: i64,
    last_state_ms: i64,
    last_session: Option<SessionState>,
}

impl PairRt {
    fn use_bbo(&self) -> bool {
        self.a_bbo.is_some() && self.bbo_exch_a >= self.book_exch_a
    }

    /// 较新的 BBO 叠加在最近整本快照之上：顶档实时更新，同时保留未被击穿的深档流动性。
    fn a_quote(&self) -> &Book {
        if self.use_bbo() { self.a_bbo.as_ref().unwrap() } else { &self.a }
    }

    fn a_quote_times(&self) -> (Option<i64>, Option<i64>) {
        if self.use_bbo() { (self.bbo_recv_a, self.bbo_exch_a) } else { (self.book_recv_a, self.book_exch_a) }
    }

    fn a_depth_age(&self, now_ms: i64) -> Option<i64> {
        self.book_recv_a.map(|r| now_ms.saturating_sub(self.book_exch_a.map_or(r, |e| e.min(r))).max(0))
    }
}

#[derive(Debug)]
pub enum EngineOut {
    Feed(FeedCmd),
    Bar(Bar),
    /// 估计器状态（JSON），用于每分钟持久化
    State { pair: u16, ts_ms: i64, json: String },
    Session { ts_ms: i64, pair: u16, from: Option<SessionState>, to: SessionState },
}

pub struct Engine {
    pairs: Vec<PairRt>,
    p: Params,
    cal: Calendar,
    link_a: bool,
    link_b: bool,
    venue_rx_a: Option<i64>,
    venue_rx_b: Option<i64>,
    health: EngineHealth,
}

struct Quote {
    mid_a: f64,
    mid_b: f64,
    x: f64,
    qty: Qty,
    notional: f64,
    e_plus: Option<f64>,
    e_minus: Option<f64>,
}

impl Engine {
    pub fn new(pairs: Vec<(PairCfg, PairMeta)>, p: Params, cal: Calendar) -> Self {
        let pairs = pairs
            .into_iter()
            .map(|(cfg, meta)| {
                let step = moi_core::Qty::parse(&cfg.qty_step).unwrap_or(Qty(SCALE / 1000));
                PairRt {
                    est: Estimator::new(&p),
                    micro: MicroStats::default(),
                    cfg,
                    meta,
                    qty_step: step,
                    a: Book::new(),
                    a_bbo: None,
                    b: LighterBook::default(),
                    ctx_a: CtxState::default(),
                    ctx_b: CtxState::default(),
                    alive_a: None,
                    alive_b: None,
                    book_recv_a: None,
                    book_recv_b: None,
                    book_exch_a: None,
                    bbo_recv_a: None,
                    bbo_exch_a: None,
                    book_exch_b: None,
                    lag_a: Ewma::new(30.0),
                    lag_b: Ewma::new(30.0),
                    last_sample_ms: 0,
                    last_bar_bucket: 0,
                    last_state_ms: 0,
                    last_session: None,
                }
            })
            .collect();
        Self { pairs, p, cal, link_a: false, link_b: false, venue_rx_a: None, venue_rx_b: None, health: EngineHealth::default() }
    }

    pub fn params(&self) -> &Params {
        &self.p
    }
    /// Hyperliquid 整本快照的新鲜度上限（毫秒）：至少 15 秒，并随 `stale_a_ms` 按 3 倍放宽。
    pub fn hl_depth_stale_ms(&self) -> i64 {
        HL_DEPTH_STALE_MS.max(self.p.stale_a_ms.saturating_mul(3))
    }
    /// 某所公有行情 WS 最近是否仍在收帧（任意品种的盘口或上下文均计入）。
    /// 用于区分“连接断流”与“连接正常但单品种清淡暂无盘口变动”。
    pub fn venue_feed_alive(&self, venue: Venue, now_ms: i64) -> bool {
        let (link, rx, stale) = match venue {
            Venue::Hyperliquid => (self.link_a, self.venue_rx_a, self.p.stale_a_ms),
            Venue::Lighter => (self.link_b, self.venue_rx_b, self.p.stale_b_ms),
        };
        let limit = VENUE_FEED_ALIVE_MS.max(stale);
        link && rx.is_some_and(|t| now_ms - t <= limit)
    }
    pub fn health(&self) -> EngineHealth {
        let mut h = self.health.clone();
        h.lighter_gaps = self.pairs.iter().map(|p| p.b.gaps).sum();
        h
    }
    pub fn pair_count(&self) -> usize {
        self.pairs.len()
    }
    /// 热更新策略参数（调用方已校验过只改了白名单内的字段；估计器半衰期等不在其中）
    pub fn set_params(&mut self, p: Params) {
        self.p = p;
    }

    /// 第 `i` 对在 `now_ms` 的时段信息：美股对走 NYSE 日历，全天候对恒为 `Continuous`。
    /// 注意：没有“全局时段”——不同的对可以处在不同的时段里。
    pub fn session_info_of(&self, i: usize, now_ms: i64) -> SessionInfo {
        match self.pairs[i].meta.session_kind {
            SessionKind::Nyse => self.cal.classify(now_ms, self.p.open_close_window_min),
            SessionKind::Continuous => SessionInfo::continuous(),
        }
    }

    pub fn session_kind(&self, i: usize) -> SessionKind {
        self.pairs[i].meta.session_kind
    }
    /// 结合策略配置判断该时段是否允许开仓（保留 LULD 保护与盘外估计器）。
    pub fn session_opens_allowed(&self, info: SessionInfo) -> bool {
        info.opens_allowed_with(self.p.weekend_opens.allows())
    }
    /// 结合策略配置返回该时段的单笔规模倍数。
    pub fn session_size_mult(&self, info: SessionInfo) -> f64 {
        info.state.size_mult_with(self.p.off_hours_size_mult, self.p.weekend_opens.allows())
    }

    /// Hyperliquid 在非交易时段的 LULD 带：基准是收盘时最后一个预言机值，带宽 ±1/Λ；会穿过边界的订单被拒绝。
    fn luld_state(&self, pr: &PairRt, mid_a: f64, info: SessionInfo) -> LuldState {
        let lev = pr.meta.hl_max_leverage;
        if info.state.is_rth() || lev == 0 || mid_a <= 0.0 {
            return LuldState::Off;
        }
        let Some(r) = pr.est.close_ref else { return LuldState::Unknown };
        let w = 1.0 / lev as f64;
        let (lo, hi) = (r * (1.0 - w), r * (1.0 + w));
        LuldState::Band { lo, hi, dist_lo: (mid_a - lo) / mid_a, dist_hi: (hi - mid_a) / mid_a }
    }

    /// 某方向开仓时 Hyperliquid 一腿离 LULD 带边的距离是否足够：Plus 卖 A（顶着下沿），Minus 买 A（顶着上沿）
    fn luld_dir_ok(&self, st: LuldState, dir: Dir) -> bool {
        match st {
            LuldState::Off => true,
            LuldState::Unknown => false,
            LuldState::Band { dist_lo, dist_hi, .. } => (if dir == Dir::Plus { dist_lo } else { dist_hi }) >= self.p.luld_edge_frac,
        }
    }

    /// 从持久化的 JSON 恢复估计器（失败则保持冷启动）
    pub fn restore_estimator(&mut self, pair: usize, json: &str) -> bool {
        match (serde_json::from_str::<Estimator>(json), self.pairs.get_mut(pair)) {
            (Ok(e), Some(pr)) => {
                pr.est = e;
                true
            }
            _ => false,
        }
    }

    pub fn on_event(&mut self, ev: &Event, out: &mut Vec<EngineOut>) {
        self.health.events += 1;
        match (&ev.payload, ev.venue) {
            (Payload::Link(st), venue) => {
                match venue {
                    Venue::Hyperliquid => self.link_a = *st == LinkState::Up,
                    Venue::Lighter => self.link_b = *st == LinkState::Up,
                }
                if *st == LinkState::Down {
                    match venue {
                        Venue::Hyperliquid => self.venue_rx_a = None,
                        Venue::Lighter => self.venue_rx_b = None,
                    }
                    for pr in &mut self.pairs {
                        match venue {
                            Venue::Hyperliquid => { pr.a.clear(); pr.a_bbo = None; pr.alive_a = None; pr.book_recv_a = None; pr.book_exch_a = None; pr.bbo_recv_a = None; pr.bbo_exch_a = None; }
                            Venue::Lighter => { pr.b.invalidate(); pr.alive_b = None; pr.book_recv_b = None; pr.book_exch_b = None; }
                        }
                    }
                }
            }
            (payload, venue) => {
                match venue {
                    Venue::Hyperliquid => self.venue_rx_a = Some(ev.ts_wall_ms),
                    Venue::Lighter => self.venue_rx_b = Some(ev.ts_wall_ms),
                }
                let Some(pr) = self.pairs.get_mut(ev.pair as usize) else { return };
                let applied = match (payload, venue) {
                    (Payload::BookSnapshot { bids, asks, .. }, Venue::Hyperliquid) => {
                        // 不让迟到/乱序快照覆盖更新的盘口，也不刷新其新鲜度。
                        if ev.ts_exch_ms.zip(pr.book_exch_a).is_some_and(|(new, old)| new < old) { return; }
                        pr.a.replace(bids, asks);
                        pr.book_recv_a = Some(ev.ts_wall_ms);
                        pr.book_exch_a = ev.ts_exch_ms;
                        ev.ts_exch_ms.map_or(true, |t| pr.bbo_exch_a.is_none_or(|b| t >= b))
                    }
                    (Payload::Bbo { bid, ask }, Venue::Hyperliquid) => {
                        if ev.ts_exch_ms.zip(pr.bbo_exch_a).is_some_and(|(new, old)| new < old) { return; }
                        pr.a_bbo = Some(pr.a.overlay_bbo(*bid, *ask));
                        pr.bbo_recv_a = Some(ev.ts_wall_ms);
                        pr.bbo_exch_a = ev.ts_exch_ms;
                        ev.ts_exch_ms.map_or(true, |t| pr.book_exch_a.is_none_or(|b| t >= b))
                    }
                    (Payload::BookSnapshot { bids, asks, nonce }, Venue::Lighter) => {
                        pr.b.snapshot(bids, asks, *nonce);
                        true
                    }
                    (Payload::BookDelta { bids, asks, begin_nonce, nonce }, Venue::Lighter) => {
                        match pr.b.delta(*begin_nonce, *nonce, bids, asks) {
                            Ok(applied) => applied,
                            Err(DeltaError::NotSynced) => false,
                            Err(DeltaError::Gap { .. }) => {
                                pr.alive_b = None; pr.book_recv_b = None; pr.book_exch_b = None;
                                self.health.resync_requests += 1;
                                out.push(EngineOut::Feed(FeedCmd::Resync { pair: ev.pair }));
                                false
                            }
                        }
                    }
                    (Payload::Ctx(c), Venue::Hyperliquid) => { merge(&mut pr.ctx_a, c, true); false }
                    (Payload::Ctx(c), Venue::Lighter) => { merge(&mut pr.ctx_b, c, false); false }
                    _ => false,
                };
                if applied {
                    // 同时检查接收年龄和源数据年龄。无交易所时间戳时只用接收时间。
                    let effective = ev.ts_exch_ms.map_or(ev.ts_wall_ms, |t| t.min(ev.ts_wall_ms));
                    match venue {
                        Venue::Hyperliquid => {
                            pr.alive_a = Some(effective);
                            if let Some(t) = ev.ts_exch_ms { pr.lag_a.update((ev.ts_wall_ms - t) as f64, 1.0); }
                        }
                        Venue::Lighter => {
                            pr.alive_b = Some(effective);
                            pr.book_recv_b = Some(ev.ts_wall_ms);
                            pr.book_exch_b = ev.ts_exch_ms;
                            if let Some(t) = ev.ts_exch_ms { pr.lag_b.update((ev.ts_wall_ms - t) as f64, 1.0); }
                        }
                    }
                }
            }
        }
    }

    /// 定时驱动：时段切换、1Hz 估计器采样、5 秒 bar、每分钟状态持久化。
    pub fn on_tick(&mut self, now_ms: i64, out: &mut Vec<EngineOut>) {
        for i in 0..self.pairs.len() {
            if !self.pairs[i].cfg.enabled {
                continue;
            }
            let info = self.session_info_of(i, now_ms);
            if info.state.is_rth() {
                if let Some(o) = self.pairs[i].ctx_a.oracle {
                    self.pairs[i].est.close_ref = Some(o);
                }
            }
            if self.pairs[i].last_session != Some(info.state) {
                out.push(EngineOut::Session { ts_ms: now_ms, pair: i as u16, from: self.pairs[i].last_session, to: info.state });
                self.pairs[i].last_session = Some(info.state);
            }
            if now_ms - self.pairs[i].last_sample_ms >= 1000 {
                self.pairs[i].last_sample_ms = now_ms;
                self.sample_micro(i, now_ms);
                if let Some(s) = self.sample_inputs(i, now_ms, info) {
                    let p = self.p.clone();
                    self.pairs[i].est.sample(s, &p);
                }
            }
            let bucket = now_ms / 5000;
            if bucket != self.pairs[i].last_bar_bucket {
                self.pairs[i].last_bar_bucket = bucket;
                let v = self.build_view(i, now_ms, info);
                if v.x_mid_bp.is_some() {
                    out.push(EngineOut::Bar(Bar {
                        ts_bucket: bucket * 5,
                        pair: i as u16,
                        x_mid_bp: v.x_mid_bp,
                        mu_bp: v.mu_bp,
                        sigma_bp: v.sigma_x_bp,
                        e_plus_bp: v.plus.e_bp,
                        e_minus_bp: v.minus.e_bp,
                        m_plus_bp: v.plus.margin_bp,
                        m_minus_bp: v.minus.margin_bp,
                        thr_plus_bp: v.plus.thresholds_bp.first().copied(),
                        thr_minus_bp: v.minus.thresholds_bp.first().copied(),
                        a_spread_bp: v.a.spread_bp,
                        b_spread_bp: v.b.spread_bp,
                        fund_a_bp_h: v.a.funding_bp_h,
                        fund_b_bp_h: v.b.funding_bp_h,
                        session: v.session.to_owned(),
                    }));
                }
            }
            if now_ms - self.pairs[i].last_state_ms >= 60_000 {
                self.pairs[i].last_state_ms = now_ms;
                if let Ok(json) = serde_json::to_string(&self.pairs[i].est) {
                    out.push(EngineOut::State { pair: i as u16, ts_ms: now_ms, json });
                }
            }
        }
    }

    pub fn views(&self, now_ms: i64) -> Vec<PairView> {
        (0..self.pairs.len()).map(|i| self.build_view(i, now_ms, self.session_info_of(i, now_ms))).collect()
    }

    // ------------------------------------------------------------ 内部

    fn fresh(&self, last: Option<i64>, now_ms: i64, limit: i64) -> bool {
        last.map_or(false, |t| now_ms - t <= limit)
    }

    fn books_ok(pr: &PairRt, min_levels: usize) -> bool {
        let deep = |b: &Book| {
            let (nb, na) = b.len();
            nb >= min_levels && na >= min_levels
        };
        !pr.a_quote().is_one_sided() && !pr.a_quote().is_crossed() && pr.b.is_synced() && !pr.b.book.is_one_sided() && !pr.b.book.is_crossed() && deep(&pr.a) && deep(&pr.b.book)
    }

    /// 以 U（单层名义额）折算的数量
    fn u_qty(&self, pr: &PairRt) -> Option<Qty> {
        let (mid_a, mid_b) = (pr.a_quote().mid()?, pr.b.book.mid()?);
        let mid_ref = (mid_a + mid_b) / 2.0;
        let step = pr.qty_step.0.max(1);
        let raw = ((self.p.u_usd / mid_ref) * SCALE as f64).floor() as i64;
        Some(Qty((raw / step).max(1) * step))
    }

    fn quote(&self, pr: &PairRt) -> Option<Quote> {
        self.quote_q(pr, self.u_qty(pr)?)
    }

    /// 在指定数量上沿双边订单簿报价
    fn quote_q(&self, pr: &PairRt, q: Qty) -> Option<Quote> {
        let (mid_a, mid_b) = (pr.a_quote().mid()?, pr.b.book.mid()?);
        let mid_ref = (mid_a + mid_b) / 2.0;
        let (a_bid, a_ask) = (pr.a_quote().sell_vwap(q), pr.a_quote().buy_vwap(q));
        let (b_bid, b_ask) = (pr.b.book.sell_vwap(q), pr.b.book.buy_vwap(q));
        let e_plus = a_bid.zip(b_ask).map(|(a, b)| bp_ln(a, b));
        let e_minus = b_bid.zip(a_ask).map(|(b, a)| bp_ln(b, a));
        Some(Quote {
            mid_a,
            mid_b,
            x: bp_ln(mid_a, mid_b),
            qty: q,
            notional: q.to_f64() * mid_ref,
            e_plus,
            e_minus,
        })
    }

    fn sample_inputs(&self, i: usize, now_ms: i64, info: SessionInfo) -> Option<Sample> {
        let pr = &self.pairs[i];
        if !(self.link_a && self.link_b)
            || !self.fresh(pr.alive_a, now_ms, self.p.stale_a_ms)
            || pr.a_depth_age(now_ms).is_none_or(|age| age > self.hl_depth_stale_ms())
            || !self.fresh(pr.alive_b, now_ms, self.p.stale_b_ms)
            || !Self::books_ok(pr, self.p.min_book_levels)
        {
            return None;
        }
        let (oracle_a, index_b) = (pr.ctx_a.oracle?, pr.ctx_b.index?);
        let q = self.quote(pr)?;
        // 贴着 LULD 带边时 Hyperliquid 的价格是被夹住的，不代表真实价差：丢弃这个采样
        if let LuldState::Band { dist_lo, dist_hi, .. } = self.luld_state(pr, q.mid_a, info) {
            if dist_lo < self.p.luld_edge_frac || dist_hi < self.p.luld_edge_frac {
                return None;
            }
        }
        Some(Sample {
            now_ms,
            mid_a: q.mid_a,
            mid_b: q.mid_b,
            oracle_a,
            index_b,
            rth: info.state.is_rth(),
            phi_close_plus: q.e_minus.map(|e| -e - q.x),
            phi_close_minus: q.e_plus.map(|e| -e + q.x),
        })
    }

    fn venue_view(pr: &PairRt, a_side: bool, now_ms: i64, connected: bool, slip_bp: f64) -> VenueView {
        let (book, ctx, alive, lag) = if a_side { (pr.a_quote(), &pr.ctx_a, pr.alive_a, &pr.lag_a) } else { (&pr.b.book, &pr.ctx_b, pr.alive_b, &pr.lag_b) };
        VenueView {
            connected,
            bid: book.best_bid().map(|l| l.px.to_f64()),
            ask: book.best_ask().map(|l| l.px.to_f64()),
            spread_bp: book.spread_bp(),
            depth_bid_usd: book.depth_usd_within_bp(Side::Bid, slip_bp),
            depth_ask_usd: book.depth_usd_within_bp(Side::Ask, slip_bp),
            age_ms: alive.map(|t| now_ms - t),
            ref_px: if a_side { ctx.oracle } else { ctx.index },
            mark: ctx.mark,
            funding_bp_h: ctx.funding,
            premium_raw: ctx.premium,
            lag_ms: lag.init.then_some(lag.v),
            top_bids: book.top(Side::Bid, 5).into_iter().map(|(p, q)| [p, q]).collect(),
            top_asks: book.top(Side::Ask, 5).into_iter().map(|(p, q)| [p, q]).collect(),
        }
    }

    /// 短周期统计采样（每秒一次）：两所的中间价与点差都有、行情新鲜时才记，资金费有就记
    fn sample_micro(&mut self, i: usize, now_ms: i64) {
        let (fa, fb) = (self.pairs[i].ctx_a.funding, self.pairs[i].ctx_b.funding);
        let ok = self.venue_ok(i, Venue::Hyperliquid, now_ms) && self.venue_ok(i, Venue::Lighter, now_ms);
        let quotes = (self.best_bid_ask(i, Venue::Hyperliquid), self.best_bid_ask(i, Venue::Lighter));
        let pr = &mut self.pairs[i];
        pr.micro.push_funding(now_ms, fa, fb);
        if let (true, (Some((ba, aa)), Some((bb, ab)))) = (ok, quotes) {
            let (ma, mb) = ((ba + aa) / 2.0, (bb + ab) / 2.0);
            if ma > 0.0 && mb > 0.0 {
                pr.micro.push(MicroSample { ts_ms: now_ms, mid_a: ma, mid_b: mb, spread_a_bp: (aa - ba) / ma * 1e4, spread_b_bp: (ab - bb) / mb * 1e4 });
            }
        }
    }

    // ------------------------------------------------------------ 给决策层用的只读接口

    /// 标记价：交易所推了就用，没有就用盘口中间价
    pub fn mark(&self, i: usize, venue: Venue) -> Option<f64> {
        let pr = &self.pairs[i];
        let m = match venue {
            Venue::Hyperliquid => pr.ctx_a.mark,
            Venue::Lighter => pr.ctx_b.mark,
        };
        m.filter(|x| *x > 0.0).or_else(|| self.mid(i, venue))
    }
    /// 当前点差（bp，相对中间价）
    pub fn spread_bp(&self, i: usize, venue: Venue) -> Option<f64> {
        let (b, a) = self.best_bid_ask(i, venue)?;
        let m = (a + b) / 2.0;
        (m > 0.0).then(|| (a - b) / m * 1e4)
    }
    /// 最近 `window_ms` 内这一所点差的中位数（bp）
    pub fn spread_median_bp(&self, i: usize, venue: Venue, now_ms: i64, window_ms: i64) -> Option<f64> {
        self.pairs[i].micro.spread_median_bp(venue == Venue::Hyperliquid, now_ms, window_ms)
    }
    /// 最近 `window_ms` 内价格振幅（两所较大者，bp）
    pub fn move_bp(&self, i: usize, now_ms: i64, window_ms: i64) -> Option<f64> {
        self.pairs[i].micro.move_bp(now_ms, window_ms)
    }
    /// 资金费近期平均（Hyperliquid, Lighter），bp/h
    pub fn funding_avg_bp_h(&self, i: usize) -> (Option<f64>, Option<f64>) {
        self.pairs[i].micro.funding_avg()
    }
    /// 短周期统计的摘要（界面用）
    pub fn micro_view(&self, i: usize, now_ms: i64) -> MicroView {
        let (fa, fb) = self.funding_avg_bp_h(i);
        MicroView {
            spread_a_bp: self.spread_bp(i, Venue::Hyperliquid),
            spread_b_bp: self.spread_bp(i, Venue::Lighter),
            spread_a_median_bp: self.spread_median_bp(i, Venue::Hyperliquid, now_ms, 10 * 60_000),
            spread_b_median_bp: self.spread_median_bp(i, Venue::Lighter, now_ms, 10 * 60_000),
            move_1m_bp: self.move_bp(i, now_ms, 60_000),
            funding_avg_a_bp_h: fa,
            funding_avg_b_bp_h: fb,
        }
    }
    /// 跨所对冲要的数据检查：连接、两所行情新鲜、HL 整本盘口年龄、盘口档数、映射。不看预热、价差合理性、时段、LULD（对冲按全天候处理）。
    /// 返回没通过的检查（空 = 都通过）
    pub fn hedge_gate_failures(&self, i: usize, now_ms: i64) -> Vec<Check> {
        const HEDGE_GATES: &[&str] = &["LINK", "FRESH_A", "DEPTH_A_FRESH", "FRESH_B", "BOOK", "MAPPING"];
        self.pair_gates(i, now_ms).into_iter().filter(|c| HEDGE_GATES.contains(&c.code) && !c.ok).collect()
    }

    pub fn mu(&self, i: usize) -> f64 {
        self.pairs[i].est.mu
    }
    pub fn sigma_x(&self, i: usize) -> f64 {
        self.pairs[i].est.sigma_x(&self.p)
    }
    pub fn sigma_1s(&self, i: usize) -> f64 {
        self.pairs[i].est.sigma_1s()
    }
    pub fn symbol(&self, i: usize) -> &str {
        &self.pairs[i].cfg.symbol
    }
    pub fn pair_enabled(&self, i: usize) -> bool {
        self.pairs[i].cfg.enabled
    }
    pub fn qty_step(&self, i: usize) -> Qty {
        self.pairs[i].qty_step
    }
    pub fn pair_meta(&self, i: usize) -> &PairMeta {
        &self.pairs[i].meta
    }
    /// 两边（Hyperliquid, Lighter）当前小时资金费 bp/h（缺失按 0）
    pub fn funding_bp_h(&self, i: usize) -> (f64, f64) {
        let pr = &self.pairs[i];
        (pr.ctx_a.funding.unwrap_or(0.0), pr.ctx_b.funding.unwrap_or(0.0))
    }
    pub fn mid(&self, i: usize, venue: Venue) -> Option<f64> {
        let pr = &self.pairs[i];
        match venue {
            Venue::Hyperliquid => pr.a_quote().mid(),
            Venue::Lighter => pr.b.book.mid(),
        }
    }
    pub fn best_bid_ask(&self, i: usize, venue: Venue) -> Option<(f64, f64)> {
        let pr = &self.pairs[i];
        let b = match venue {
            Venue::Hyperliquid => pr.a_quote(),
            Venue::Lighter => &pr.b.book,
        };
        Some((b.best_bid()?.px.to_f64(), b.best_ask()?.px.to_f64()))
    }
    /// 下单前/发送时的盘口诊断；只复制前 20 档，不额外请求交易所。
    pub fn execution_books(&self, i: usize) -> [BookTrace; 2] {
        let pr = &self.pairs[i];
        let make = |book: &Book, received_ms, exchange_ms, connected, synced, stale_after_ms| BookTrace {
            received_ms, exchange_ms, connected, synced, stale_after_ms,
            bids: book.top(Side::Bid, 20).into_iter().map(|(p, q)| [p, q]).collect(),
            asks: book.top(Side::Ask, 20).into_iter().map(|(p, q)| [p, q]).collect(),
        };
        let (a_recv, a_exch) = pr.a_quote_times();
        [make(pr.a_quote(), a_recv, a_exch, self.link_a, !pr.a_quote().is_one_sided() && !pr.a_quote().is_crossed(), self.p.stale_a_ms),
         make(&pr.b.book, pr.book_recv_b, pr.book_exch_b, self.link_b, pr.b.is_synced() && !pr.b.book.is_one_sided() && !pr.b.book.is_crossed(), self.p.stale_b_ms)]
    }

    /// 在某所按买/卖方向吃掉数量 `q` 的均价（深度不足返回 None）
    pub fn vwap(&self, i: usize, venue: Venue, buy: bool, q: Qty) -> Option<f64> {
        let pr = &self.pairs[i];
        let b = match venue {
            Venue::Hyperliquid => pr.a_quote(),
            Venue::Lighter => &pr.b.book,
        };
        if buy { b.buy_vwap(q) } else { b.sell_vwap(q) }
    }
    /// 订单簿前 n 档（价格, 数量）：买入方向取卖盘（升序），卖出方向取买盘（降序）。模拟交易所按它撮合。
    pub fn levels(&self, i: usize, venue: Venue, buy: bool, n: usize) -> Vec<(f64, f64)> {
        let pr = &self.pairs[i];
        let b = match venue {
            Venue::Hyperliquid => pr.a_quote(),
            Venue::Lighter => &pr.b.book,
        };
        b.top(if buy { Side::Ask } else { Side::Bid }, n)
    }
    /// Taker 手续费（bp）
    pub fn taker_fee_bp(&self, i: usize, venue: Venue) -> f64 {
        let (a, b) = self.pair_fees(i);
        if venue == Venue::Hyperliquid { a.taker_bp } else { b.taker_bp }
    }
    /// Maker 手续费（bp）
    pub fn maker_fee_bp(&self, i: usize, venue: Venue) -> f64 {
        let (a, b) = self.pair_fees(i);
        if venue == Venue::Hyperliquid { a.maker_bp } else { b.maker_bp }
    }
    /// 距最优价 `bp` 以内的累计名义额
    pub fn depth_usd(&self, i: usize, venue: Venue, bid_side: bool, bp: f64) -> f64 {
        let pr = &self.pairs[i];
        let b = match venue {
            Venue::Hyperliquid => pr.a_quote(),
            Venue::Lighter => &pr.b.book,
        };
        b.depth_usd_within_bp(if bid_side { Side::Bid } else { Side::Ask }, bp)
    }
    /// U 对应的基础币数量
    pub fn u_quantity(&self, i: usize) -> Option<Qty> {
        self.u_qty(&self.pairs[i])
    }
    /// 平仓毛成本 ε（bp）：`Plus` 平仓 = 买回 A 卖出 B；`Minus` 平仓 = 卖出 A 买回 B
    pub fn close_cost_bp(&self, i: usize, dir: Dir, q: Qty) -> Option<f64> {
        let pr = &self.pairs[i];
        match dir {
            Dir::Plus => Some(bp_ln(pr.a_quote().buy_vwap(q)?, pr.b.book.sell_vwap(q)?)),
            Dir::Minus => Some(bp_ln(pr.b.book.buy_vwap(q)?, pr.a_quote().sell_vwap(q)?)),
        }
    }
    /// 该所当前能否交易：连接在线、行情新鲜、盘口双边非空且未交叉
    pub fn venue_ok(&self, i: usize, venue: Venue, now_ms: i64) -> bool {
        let pr = &self.pairs[i];
        match venue {
            Venue::Hyperliquid => self.link_a && self.fresh(pr.alive_a, now_ms, self.p.stale_a_ms) && pr.a_depth_age(now_ms).is_some_and(|age| age <= self.hl_depth_stale_ms()) && !pr.a_quote().is_one_sided() && !pr.a_quote().is_crossed(),
            Venue::Lighter => self.link_b && self.fresh(pr.alive_b, now_ms, self.p.stale_b_ms) && pr.b.is_synced() && !pr.b.book.is_one_sided() && !pr.b.book.is_crossed(),
        }
    }
    /// 这一对两家交易所的手续费（Hyperliquid, Lighter），取自模板里的费率表 `Params::fees`
    pub fn pair_fees(&self, i: usize) -> (Fees, Fees) {
        let m = &self.pairs[i].meta;
        (self.p.fees.hl(m.hl_growth, m.hl_main_dex), self.p.fees.lighter(self.p.lighter_tier))
    }

    /// 与方向无关的硬性检查（连接、新鲜度、盘口、预言机、预热、合理性、时段、最小数量、映射）
    pub fn pair_gates(&self, i: usize, now_ms: i64) -> Vec<Check> {
        let info = self.session_info_of(i, now_ms);
        self.gates(&self.pairs[i], self.quote(&self.pairs[i]).as_ref(), now_ms, info)
    }

    /// 在数量 `q` 上评估一个方向：可执行毛价差、边际、成本、分层阈值、容量。
    pub fn eval_dir(&self, i: usize, dir: Dir, q: Qty, now_ms: i64) -> Option<DirEval> {
        let pr = &self.pairs[i];
        let quote = self.quote_q(pr, q)?;
        let info = self.session_info_of(i, now_ms);
        self.eval_quote(pr, &quote, dir, info)
    }

    fn eval_quote(&self, pr: &PairRt, q: &Quote, dir: Dir, info: SessionInfo) -> Option<DirEval> {
        let p = &self.p;
        let (e, phi_close, carry_rate) = {
            let (fa, fb) = (pr.ctx_a.funding.unwrap_or(0.0), pr.ctx_b.funding.unwrap_or(0.0));
            match dir {
                Dir::Plus => (q.e_plus?, -q.e_minus? - q.x, fa - fb),
                Dir::Minus => (q.e_minus?, -q.e_plus? + q.x, fb - fa),
            }
        };
        let (fees_a, fees_b) = (p.fees.hl(pr.meta.hl_growth, pr.meta.hl_main_dex), p.fees.lighter(p.lighter_tier));
        // phi_close 已包含两所平仓半点差与冲击成本；与估计器平滑值取较大者，避免瞬时假窄点差，且不再重复加半点差。
        let est_phi = match dir {
            Dir::Plus => pr.est.phi_close_plus.get_or(phi_close),
            Dir::Minus => pr.est.phi_close_minus.get_or(phi_close),
        };
        let s_exit = phi_close.max(est_phi).max(0.0);
        let sigma_x = pr.est.sigma_x(p);
        let sigma_1s = pr.est.sigma_1s();
        let c = cost::cost(p, &CostInputs { fees_a, fees_b, s_exit, sigma_1s, carry_rate_bp_h: carry_rate });
        let mult = info.state.threshold_mult_with(p.off_hours_threshold_mult);
        let th = cost::thresholds(p, c.total, sigma_x, mult);
        let mu = pr.est.mu;
        // 开仓边际：M⁺ = e⁺ − μ，M⁻ = e⁻ + μ
        let margin = if dir == Dir::Plus { e - mu } else { e + mu };
        let (depth_a, depth_b) = match dir {
            Dir::Plus => (pr.a_quote().depth_usd_within_bp(Side::Bid, p.depth_slip_bp), pr.b.book.depth_usd_within_bp(Side::Ask, p.depth_slip_bp)),
            Dir::Minus => (pr.a_quote().depth_usd_within_bp(Side::Ask, p.depth_slip_bp), pr.b.book.depth_usd_within_bp(Side::Bid, p.depth_slip_bp)),
        };
        let capacity = p.depth_frac * depth_a.min(depth_b);
        let luld = self.luld_state(pr, q.mid_a, info);
        Some(DirEval {
            luld_ok: self.luld_dir_ok(luld, dir),
            qty: q.qty,
            notional_usd: q.notional,
            e_bp: e,
            margin_bp: margin,
            s_exit_bp: s_exit,
            layers_open: th.iter().filter(|t| margin >= **t).count(),
            cost: c,
            session_mult: mult,
            thresholds_bp: th,
            capacity_usd: capacity,
            depth_ok: q.notional <= capacity,
        })
    }

    fn gates(&self, pr: &PairRt, q: Option<&Quote>, now_ms: i64, info: SessionInfo) -> Vec<Check> {
        let p = &self.p;
        let est = &pr.est;
        let (age_a, age_b) = (pr.alive_a.map(|t| now_ms - t), pr.alive_b.map(|t| now_ms - t));
        let mut checks = Vec::with_capacity(12);
        macro_rules! push {
            ($code:expr, $ok:expr, $detail:expr $(,)?) => {
                checks.push(Check { code: $code, ok: $ok, detail: $detail })
            };
        }
        let hl_alive = self.venue_feed_alive(Venue::Hyperliquid, now_ms);
        let lt_alive = self.venue_feed_alive(Venue::Lighter, now_ms);
        let fresh_a = self.fresh(pr.alive_a, now_ms, p.stale_a_ms);
        let depth_limit = self.hl_depth_stale_ms();
        let depth_age = pr.a_depth_age(now_ms);
        let depth_a_fresh = depth_age.is_some_and(|age| age <= depth_limit);
        let fresh_b = self.fresh(pr.alive_b, now_ms, p.stale_b_ms);
        let quiet_note = |ok: bool, feed_alive: bool, what: &str| {
            if !ok && feed_alive { format!("（连接活跃，{what}暂无变动）") } else { String::new() }
        };
        push!("LINK", self.link_a && self.link_b, format!("Hyperliquid={} Lighter={}", self.link_a, self.link_b));
        push!("FRESH_A", fresh_a, format!("{:?}ms / 上限 {}ms{}", age_a, p.stale_a_ms, quiet_note(fresh_a, hl_alive, "盘口")));
        push!("DEPTH_A_FRESH", depth_a_fresh, format!("{:?}ms / 上限 {}ms{}", depth_age, depth_limit, quiet_note(depth_a_fresh, hl_alive, "整本盘口")));
        push!("FRESH_B", fresh_b, format!("{:?}ms / 上限 {}ms{}", age_b, p.stale_b_ms, quiet_note(fresh_b, lt_alive, "盘口")));
        let (ba, bb) = (pr.a.len(), pr.b.book.len());
        push!(
            "BOOK",
            Self::books_ok(pr, p.min_book_levels),
            format!("A 买{}卖{} B 买{}卖{}（整本每边至少 {} 档） B同步={} 交叉A={} B={}", ba.0, ba.1, bb.0, bb.1, p.min_book_levels, pr.b.is_synced(), pr.a_quote().is_crossed(), pr.b.book.is_crossed()),
        );
        push!("ORACLE", pr.ctx_a.oracle.is_some() && pr.ctx_b.index.is_some(), format!("OA={:?} IB={:?}", pr.ctx_a.oracle, pr.ctx_b.index));
        push!(
            "WARMUP",
            est.warmed(p),
            format!("样本 {}/{}，RTH {:.0}/{:.0} 分钟", est.samples, p.warmup_samples, est.rth_secs / 60.0, p.warmup_rth_secs / 60.0),
        );
        let x_mid = q.map(|q| q.x);
        let dev = x_mid.map(|x| (x - est.mu).abs());
        push!("SANITY", dev.map_or(false, |d| d <= p.sanity_bp), format!("abs(x−μ)={} / 上限 {}bp", fmt1(dev), p.sanity_bp));
        let sess_ok = self.session_opens_allowed(info);
        let sess_note = if info.close_only_window {
            "（开收盘窗口，只平不开）"
        } else if matches!(info.state, SessionState::Weekend | SessionState::Holiday) && p.weekend_opens.allows() {
            "（允许周末开仓，保留 LULD 保护）"
        } else {
            ""
        };
        push!("SESSION", sess_ok, format!("{}{}", info.state.as_str(), sess_note));
        let min_ok = q.map_or(false, |q| q.qty.to_f64() >= pr.meta.lighter_min_base && q.notional >= p.min_notional_usd);
        push!(
            "MIN_SIZE",
            min_ok,
            format!("数量 {:.6}，名义额 ${:.2}，Lighter 最小 {}", q.map_or(0.0, |q| q.qty.to_f64()), q.map_or(0.0, |q| q.notional), pr.meta.lighter_min_base),
        );
        let luld = q.map_or(LuldState::Off, |q| self.luld_state(pr, q.mid_a, info));
        match luld {
            LuldState::Off => push!("LULD", true, "不适用（正常交易时段或杠杆未知）".to_string()),
            LuldState::Unknown => push!("LULD", false, "非交易时段但没有收盘预言机价（等下一个 RTH 观测）".to_string()),
            LuldState::Band { lo, hi, dist_lo, dist_hi } => push!(
                "LULD",
                dist_lo > 0.0 && dist_hi > 0.0,
                format!("带 [{lo:.2}, {hi:.2}]，距下沿 {:.2}% 距上沿 {:.2}%（方向性禁开阈值 {:.1}%）", dist_lo * 100.0, dist_hi * 100.0, self.p.luld_edge_frac * 100.0),
            ),
        }
        push!("MAPPING", pr.meta.mapping_ok, pr.meta.mapping_note.clone());
        checks
    }

    fn dir_view(&self, pr: &PairRt, q: Option<&Quote>, dir: Dir, info: SessionInfo) -> DirView {
        let Some(qq) = q else { return DirView::default() };
        match self.eval_quote(pr, qq, dir, info) {
            None => {
                let (da, db) = match dir {
                    Dir::Plus => (pr.a_quote().depth_usd_within_bp(Side::Bid, self.p.depth_slip_bp), pr.b.book.depth_usd_within_bp(Side::Ask, self.p.depth_slip_bp)),
                    Dir::Minus => (pr.a_quote().depth_usd_within_bp(Side::Ask, self.p.depth_slip_bp), pr.b.book.depth_usd_within_bp(Side::Bid, self.p.depth_slip_bp)),
                };
                DirView { capacity_usd: self.p.depth_frac * da.min(db), depth_ok: false, ..Default::default() }
            }
            Some(d) => DirView {
                e_bp: Some(d.e_bp),
                margin_bp: Some(d.margin_bp),
                s_exit_bp: Some(d.s_exit_bp),
                cost: Some(d.cost),
                edge_ok: d.thresholds_bp.first().map_or(false, |t0| d.margin_bp >= *t0),
                layers_open: d.layers_open,
                thresholds_bp: d.thresholds_bp,
                capacity_usd: d.capacity_usd,
                depth_ok: d.depth_ok,
            },
        }
    }

    fn build_view(&self, i: usize, now_ms: i64, info: SessionInfo) -> PairView {
        let pr = &self.pairs[i];
        let p = &self.p;
        let est = &pr.est;
        let q = self.quote(pr);
        let a = Self::venue_view(pr, true, now_ms, self.link_a, p.depth_slip_bp);
        let b = Self::venue_view(pr, false, now_ms, self.link_b, p.depth_slip_bp);
        let plus = self.dir_view(pr, q.as_ref(), Dir::Plus, info);
        let minus = self.dir_view(pr, q.as_ref(), Dir::Minus, info);

        let mut checks = self.gates(pr, q.as_ref(), now_ms, info);
        let base_ok = checks.iter().all(|c| c.ok);
        for (tag, d) in [("+", &plus), ("−", &minus)] {
            let ok_depth = d.e_bp.is_some() && d.depth_ok;
            checks.push(Check {
                code: if tag == "+" { "DEPTH+" } else { "DEPTH−" },
                ok: ok_depth,
                detail: format!("名义额 ${:.0} / 容量 ${:.0}（距最优价 {}bp 内深度的 {:.0}%）", q.as_ref().map_or(0.0, |q| q.notional), d.capacity_usd, p.depth_slip_bp, p.depth_frac * 100.0),
            });
            let detail = match (d.margin_bp, d.thresholds_bp.first()) {
                (Some(m), Some(t)) => format!("边际 M={m:.2}bp / 首层阈值 E0={t:.2}bp"),
                _ => "无法计算（盘口深度不足或缺数据）".into(),
            };
            checks.push(Check { code: if tag == "+" { "EDGE+" } else { "EDGE−" }, ok: d.edge_ok, detail });
        }
        let n = checks.len();
        let (dp, ep, dm, em) = (checks[n - 4].ok, checks[n - 3].ok, checks[n - 2].ok, checks[n - 1].ok);
        let x_mid = q.as_ref().map(|q| q.x);

        PairView {
            idx: i as u16,
            symbol: pr.cfg.symbol.clone(),
            enabled: pr.cfg.enabled,
            meta: PairMetaView {
                hl_coin: pr.cfg.hl_coin.clone(),
                hl_asset_id: pr.meta.hl_asset_id,
                hl_growth: pr.meta.hl_growth,
                hl_main_dex: pr.meta.hl_main_dex,
                session_kind: pr.meta.session_kind.as_str(),
                lighter_market_id: pr.cfg.lighter_market_id,
                lighter_size_decimals: pr.meta.lighter_size_decimals,
                lighter_price_decimals: pr.meta.lighter_price_decimals,
                qty_step: pr.qty_step.to_f64(),
                mapping_ok: pr.meta.mapping_ok,
                mapping_note: pr.meta.mapping_note.clone(),
            },
            session: info.state.as_str(),
            opens_allowed: self.session_opens_allowed(info),
            close_only_window: info.close_only_window,
            x_mid_bp: x_mid,
            mu_bp: est.mu,
            sigma_x_bp: est.sigma_x(p),
            sigma_1s_bp: est.sigma_1s(),
            a_hat_bp: est.a_hat_v(),
            pi_fast_bp: est.pi_fast.get_or(0.0),
            pi_slow_bp: est.pi_slow.get_or(0.0),
            oracle_basis_bp: pr.ctx_a.oracle.zip(pr.ctx_b.index).map(|(o, i)| bp_ln(o, i)),
            premium_diff_bp: match (&q, pr.ctx_a.oracle, pr.ctx_b.index) {
                (Some(q), Some(o), Some(ix)) => Some(bp_ln(q.mid_a, o) - bp_ln(q.mid_b, ix)),
                _ => None,
            },
            warmed: est.warmed(p),
            samples: est.samples,
            rth_minutes: est.rth_secs / 60.0,
            qty: q.as_ref().map_or(0.0, |q| q.qty.to_f64()),
            notional_usd: q.as_ref().map_or(0.0, |q| q.notional),
            a,
            b,
            plus,
            minus,
            phi_close_plus_ewma_bp: est.phi_close_plus.init.then_some(est.phi_close_plus.v),
            phi_close_minus_ewma_bp: est.phi_close_minus.init.then_some(est.phi_close_minus.v),
            tradable_plus: base_ok && dp && ep,
            tradable_minus: base_ok && dm && em,
            checks,
        }
    }
}

/// 一个方向在某个数量上的评估结果（决策层用）
#[derive(Clone, Debug)]
pub struct DirEval {
    pub qty: Qty,
    pub notional_usd: f64,
    pub e_bp: f64,
    pub margin_bp: f64,
    pub s_exit_bp: f64,
    pub cost: CostBreakdown,
    pub session_mult: f64,
    /// 分层阈值 E_k（已含时段倍数）
    pub thresholds_bp: Vec<f64>,
    pub layers_open: usize,
    pub capacity_usd: f64,
    pub depth_ok: bool,
    /// 非交易时段：Hyperliquid 一腿离 LULD 带边足够远（RTH 恒为 true；没有收盘参考价时为 false）
    pub luld_ok: bool,
}

/// Hyperliquid 的 LULD 带状态
#[derive(Copy, Clone, Debug)]
enum LuldState {
    /// 正常交易时段，或最大杠杆未知：不适用
    Off,
    /// 非交易时段但还没观测到收盘预言机价
    Unknown,
    Band { lo: f64, hi: f64, dist_lo: f64, dist_hi: f64 },
}

fn merge(dst: &mut CtxState, c: &CtxUpdate, is_hl: bool) {
    if is_hl {
        if c.oracle.is_some() {
            dst.oracle = c.oracle;
        }
    } else if c.index.is_some() {
        dst.index = c.index;
    }
    if c.mark.is_some() {
        dst.mark = c.mark;
    }
    if c.funding_bp_h.is_some() {
        dst.funding = c.funding_bp_h;
    }
    if c.premium.is_some() {
        dst.premium = c.premium;
    }
}

fn fmt1(v: Option<f64>) -> String {
    v.map_or("—".into(), |v| format!("{v:.1}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_core::{Level, Px};

    fn lv(p: &str, q: &str) -> Level {
        Level { px: Px::parse(p).unwrap(), qty: Qty::parse(q).unwrap() }
    }
    fn ev(venue: Venue, ts: i64, payload: Payload) -> Event {
        Event { ts_mono_ns: 0, ts_wall_ms: ts, ts_exch_ms: Some(ts - 5), venue, pair: 0, payload }
    }
    fn engine() -> Engine {
        let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default())
    }
    fn fresh_gate(e: &Engine, venue: Venue, now: i64) -> bool {
        let code = if venue == Venue::Hyperliquid { "FRESH_A" } else { "FRESH_B" };
        e.pair_gates(0, now).iter().find(|c| c.code == code).unwrap().ok
    }

    #[test]
    fn fresh_bbo_overlays_top_level_onto_fresh_full_depth_and_old_full_depth_still_blocks_trading() {
        let mut e = engine(); let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        // 整本盘口有 100.10 买 50；较新的 BBO 抬高买一到 101（量 0.5），叠加后既能吃到新顶档也能用到下方深档
        let bbo = |ts| ev(Venue::Hyperliquid, ts, Payload::Bbo { bid: Some(lv("101", "0.5")), ask: Some(lv("102", "0.6")) });
        e.on_event(&bbo(T0 + 8_000), &mut out);
        assert!(fresh_gate(&e, Venue::Hyperliquid, T0 + 8_000));
        assert_eq!(e.best_bid_ask(0, Venue::Hyperliquid), Some((101.0, 102.0)));
        assert_eq!(e.levels(0, Venue::Hyperliquid, false, 20), vec![(101.0, 0.5), (100.10, 50.0)]);
        // 卖 1.0：0.5@101 + 0.5@100.10 = 100.55
        let vwap = e.vwap(0, Venue::Hyperliquid, false, Qty::parse("1.0").unwrap()).unwrap();
        assert!((vwap - 100.55).abs() < 1e-6, "vwap={vwap}");
        assert!(e.pair_gates(0, T0 + 8_000).iter().find(|c| c.code == "DEPTH_A_FRESH").unwrap().ok);
        let newer_full = ev(Venue::Hyperliquid, T0 + 9_000, Payload::BookSnapshot {
            bids: vec![lv("103", "2"), lv("102", "2"), lv("101", "2")],
            asks: vec![lv("104", "2"), lv("105", "2"), lv("106", "2")], nonce: None,
        });
        e.on_event(&newer_full, &mut out);
        assert_eq!(e.best_bid_ask(0, Venue::Hyperliquid), Some((103.0, 104.0)));
        e.on_event(&bbo(T0 + 8_500), &mut out);
        assert_eq!(e.best_bid_ask(0, Venue::Hyperliquid), Some((103.0, 104.0)), "旧 BBO 不覆盖更新的整本快照");
        e.on_event(&bbo(T0 + 16_000), &mut out);
        assert!(fresh_gate(&e, Venue::Hyperliquid, T0 + 16_000));
        assert!(e.pair_gates(0, T0 + 16_000).iter().find(|c| c.code == "DEPTH_A_FRESH").unwrap().ok);
        // 新 BBO 把买一降到 101 时，旧快照里高于 101 的 103/102 档被裁掉，不产生交叉
        assert_eq!(e.levels(0, Venue::Hyperliquid, false, 20), vec![(101.0, 0.5)]);
        e.on_event(&bbo(T0 + 25_000), &mut out);
        assert!(!e.pair_gates(0, T0 + 25_000).iter().find(|c| c.code == "DEPTH_A_FRESH").unwrap().ok);
        assert!(!e.venue_ok(0, Venue::Hyperliquid, T0 + 25_000));
    }

    #[test]
    fn context_updates_cannot_refresh_an_old_book() {
        let mut e = engine(); let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            assert!(!fresh_gate(&e, venue, T0 + 60_000));
            e.on_event(&ev(venue, T0 + 60_000, Payload::Ctx(CtxUpdate { mark: Some(101.0), ..Default::default() })), &mut out);
            assert!(!fresh_gate(&e, venue, T0 + 60_000), "标记价不能给旧盘口续命");
        }
    }

    #[test]
    fn depth_freshness_scales_with_stale_a_ms_and_venue_feed_tracks_quiet_books() {
        let mut p = Params::default();
        p.stale_a_ms = 12_000;
        let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        let mut e = Engine::new(vec![(cfg, meta)], p, Calendar::nyse_default());
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        assert_eq!(e.hl_depth_stale_ms(), 36_000);
        // 25s 后仍有新 BBO，放宽后的 DEPTH_A_FRESH（36s）应放行；超过 36s 后仍应拦截
        let bbo = |ts| ev(Venue::Hyperliquid, ts, Payload::Bbo { bid: Some(lv("100.10", "10")), ask: Some(lv("100.12", "10")) });
        e.on_event(&bbo(T0 + 25_000), &mut out);
        assert!(e.pair_gates(0, T0 + 25_000).iter().find(|c| c.code == "DEPTH_A_FRESH").unwrap().ok);
        assert!(e.venue_ok(0, Venue::Hyperliquid, T0 + 25_000));
        e.on_event(&bbo(T0 + 37_000), &mut out);
        let depth = e.pair_gates(0, T0 + 37_000).into_iter().find(|c| c.code == "DEPTH_A_FRESH").unwrap();
        assert!(!depth.ok);
        assert!(depth.detail.contains("上限 36000ms") && depth.detail.contains("连接活跃"), "{}", depth.detail);
        assert!(e.venue_feed_alive(Venue::Hyperliquid, T0 + 37_000));
        // 整所持续无任何帧超过 30s 后判定连接不再活跃
        assert!(!e.venue_feed_alive(Venue::Hyperliquid, T0 + 70_000));
        // 仅收到上下文帧时：整所仍判活，但旧盘口仍不放行交易
        e.on_event(&ev(Venue::Hyperliquid, T0 + 70_000, Payload::Ctx(CtxUpdate { mark: Some(100.1), ..Default::default() })), &mut out);
        assert!(e.venue_feed_alive(Venue::Hyperliquid, T0 + 70_000));
        let fresh_a = e.pair_gates(0, T0 + 70_000).into_iter().find(|c| c.code == "FRESH_A").unwrap();
        assert!(!fresh_a.ok && fresh_a.detail.contains("连接活跃，盘口暂无变动"), "{}", fresh_a.detail);
    }

    #[test]
    fn source_age_and_receive_age_both_limit_freshness() {
        let mut e = engine(); let mut out = vec![];
        let snapshot = || Payload::BookSnapshot { bids: vec![lv("100", "1")], asks: vec![lv("101", "1")], nonce: Some(1) };
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            let mut event = ev(venue, T0, snapshot());
            event.ts_exch_ms = Some(T0 - 120_000);
            e.on_event(&event, &mut out);
            assert!(!fresh_gate(&e, venue, T0), "新收到的旧数据仍过期");
            event.ts_exch_ms = None;
            e.on_event(&event, &mut out);
            assert!(fresh_gate(&e, venue, T0));
            assert!(!fresh_gate(&e, venue, T0 + 4000));
        }
    }

    #[test]
    fn reconnect_needs_a_new_book_and_old_updates_do_not_refresh_it() {
        let mut e = engine(); let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        let delayed = Event { ts_exch_ms: Some(T0 - 1000), ..ev(Venue::Hyperliquid, T0 + 5000,
            Payload::BookSnapshot { bids: vec![lv("200", "1")], asks: vec![lv("201", "1")], nonce: None }) };
        e.on_event(&delayed, &mut out);
        assert_eq!(e.best_bid_ask(0, Venue::Hyperliquid).unwrap().0, 100.10);
        assert!(!fresh_gate(&e, Venue::Hyperliquid, T0 + 5000));
        e.on_event(&ev(Venue::Lighter, T0 + 5000, Payload::BookDelta { bids: vec![], asks: vec![], begin_nonce: 0, nonce: 1 }), &mut out);
        assert!(!fresh_gate(&e, Venue::Lighter, T0 + 5000), "重复 nonce 不能刷新盘口");
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            e.on_event(&ev(venue, T0 + 6000, Payload::Link(LinkState::Down)), &mut out);
            e.on_event(&ev(venue, T0 + 6001, Payload::Link(LinkState::Up)), &mut out);
            e.on_event(&ev(venue, T0 + 6002, Payload::Ctx(CtxUpdate::default())), &mut out);
            assert!(!fresh_gate(&e, venue, T0 + 6002));
            assert!(e.best_bid_ask(0, venue).is_none());
        }
        feed_books(&mut e, T0 + 7000, &mut out);
        assert!(fresh_gate(&e, Venue::Hyperliquid, T0 + 7000));
        assert!(fresh_gate(&e, Venue::Lighter, T0 + 7000));
    }

    /// 2026-11-06 16:00 UTC = 11:00 美东，RTH
    const T0: i64 = 1793980800000;

    fn feed_books(e: &mut Engine, ts: i64, out: &mut Vec<EngineOut>) {
        e.on_event(&ev(Venue::Hyperliquid, ts, Payload::Link(LinkState::Up)), out);
        e.on_event(&ev(Venue::Lighter, ts, Payload::Link(LinkState::Up)), out);
        // A：买 100.10 / 卖 100.12；B：买 100.00 / 卖 100.02
        e.on_event(&ev(Venue::Hyperliquid, ts, Payload::BookSnapshot { bids: vec![lv("100.10", "50")], asks: vec![lv("100.12", "50")], nonce: None }), out);
        e.on_event(&ev(Venue::Lighter, ts, Payload::BookSnapshot { bids: vec![lv("100.00", "50")], asks: vec![lv("100.02", "50")], nonce: Some(1) }), out);
        e.on_event(&ev(Venue::Hyperliquid, ts, Payload::Ctx(CtxUpdate { oracle: Some(100.0), funding_bp_h: Some(0.5), ..Default::default() })), out);
        e.on_event(&ev(Venue::Lighter, ts, Payload::Ctx(CtxUpdate { index: Some(100.0), funding_bp_h: Some(0.1), ..Default::default() })), out);
    }

    fn engine_lev(lev: u32) -> Engine {
        let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, hl_max_leverage: lev, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default())
    }

    /// 同一交易日 17:00 美东（盘后）
    const T_POST: i64 = T0 + 6 * 3_600_000;

    fn set_hl(e: &mut Engine, ts: i64, bid: &str, ask: &str, out: &mut Vec<EngineOut>) {
        e.on_event(&ev(Venue::Hyperliquid, ts, Payload::BookSnapshot { bids: vec![lv(bid, "50")], asks: vec![lv(ask, "50")], nonce: None }), out);
    }

    #[test]
    fn luld_band_blocks_the_direction_that_runs_into_the_edge() {
        let mut e = engine_lev(25); // 带宽 ±4%
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        e.on_tick(T0 + 1000, &mut out); // RTH：记下收盘预言机价 100.0
        assert_eq!(e.pairs[0].est.close_ref, Some(100.0));
        // RTH 内不适用
        let q = Qty::parse("5").unwrap();
        assert!(e.eval_dir(0, Dir::Plus, q, T0 + 1000).unwrap().luld_ok);

        // 盘后：带 [96, 104]，Hyperliquid 中间价 100.11 → 两个方向都离带边很远
        feed_books(&mut e, T_POST, &mut out);
        assert!(e.eval_dir(0, Dir::Plus, q, T_POST).unwrap().luld_ok);
        assert!(e.eval_dir(0, Dir::Minus, q, T_POST).unwrap().luld_ok);
        let g = e.pair_gates(0, T_POST);
        let luld = g.iter().find(|c| c.code == "LULD").unwrap();
        assert!(luld.ok && luld.detail.contains("96.00") && luld.detail.contains("104.00"), "{}", luld.detail);

        // Hyperliquid 被夹到下沿附近（96.5，距下沿约 0.5%）：卖 A 的方向（Plus）禁开，买 A 的方向（Minus）不受影响
        set_hl(&mut e, T_POST + 10, "96.50", "96.52", &mut out);
        assert!(!e.eval_dir(0, Dir::Plus, q, T_POST + 10).unwrap().luld_ok);
        assert!(e.eval_dir(0, Dir::Minus, q, T_POST + 10).unwrap().luld_ok);
        // 对称：贴着上沿
        set_hl(&mut e, T_POST + 20, "103.60", "103.62", &mut out);
        assert!(e.eval_dir(0, Dir::Plus, q, T_POST + 20).unwrap().luld_ok);
        assert!(!e.eval_dir(0, Dir::Minus, q, T_POST + 20).unwrap().luld_ok);

        // 贴边时估计器不采样（价格被夹住，不代表真实价差）
        let before = e.pairs[0].est.samples;
        e.on_event(&ev(Venue::Hyperliquid, T_POST + 30, Payload::Ctx(CtxUpdate { oracle: Some(100.0), ..Default::default() })), &mut out);
        e.on_event(&ev(Venue::Lighter, T_POST + 30, Payload::Ctx(CtxUpdate { index: Some(100.0), ..Default::default() })), &mut out);
        e.on_tick(T_POST + 1000, &mut out);
        assert_eq!(e.pairs[0].est.samples, before, "贴着带边的采样应当丢弃");
    }

    #[test]
    fn luld_without_a_close_reference_blocks_off_hours_opens_and_unknown_leverage_disables_the_check() {
        // 启动时已在盘后，没有观测过 RTH：不知道带在哪，保守地不开
        let mut e = engine_lev(25);
        let mut out = vec![];
        feed_books(&mut e, T_POST, &mut out);
        let q = Qty::parse("5").unwrap();
        assert!(!e.eval_dir(0, Dir::Plus, q, T_POST).unwrap().luld_ok);
        let g = e.pair_gates(0, T_POST);
        assert!(!g.iter().find(|c| c.code == "LULD").unwrap().ok);
        // 收盘价可以随估计器状态恢复
        let json = serde_json::to_string(&e.pairs[0].est).unwrap();
        let mut e2 = engine_lev(25);
        let mut est: Estimator = serde_json::from_str(&json).unwrap();
        est.close_ref = Some(100.0);
        assert!(e2.restore_estimator(0, &serde_json::to_string(&est).unwrap()));
        feed_books(&mut e2, T_POST, &mut out);
        assert!(e2.eval_dir(0, Dir::Plus, q, T_POST).unwrap().luld_ok);
        // 杠杆未知（0）：不做检查
        let mut e3 = engine_lev(0);
        feed_books(&mut e3, T_POST, &mut out);
        assert!(e3.eval_dir(0, Dir::Plus, q, T_POST).unwrap().luld_ok);
    }

    #[test]
    fn configured_fees_drive_the_cost_model_and_the_fill_fees() {
        let engine_with = |growth: bool, main_dex: bool, p: Params| {
            let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
            let meta = PairMeta { hl_growth: growth, hl_main_dex: main_dex, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
            Engine::new(vec![(cfg, meta)], p, Calendar::nyse_default())
        };
        let mut p = Params::default();
        p.fees.hl_main_taker_bp = 7.0;
        p.fees.hl_main_maker_bp = 2.0;
        p.fees.hl_growth_taker_bp = 1.1;
        p.fees.lt_standard_taker_bp = 0.4;
        let q = Qty::parse("5").unwrap();
        let mut out = vec![];

        // 主 dex 的对：取主 dex 一档，不取 growth 一档
        let mut main = engine_with(false, true, p.clone());
        feed_books(&mut main, T0, &mut out);
        assert_eq!((main.taker_fee_bp(0, Venue::Hyperliquid), main.maker_fee_bp(0, Venue::Hyperliquid)), (7.0, 2.0));
        assert_eq!(main.taker_fee_bp(0, Venue::Lighter), 0.4, "Lighter 取当前档位（Standard）的配置值");
        // 成本模型里的往返手续费 = 2 × (HL taker + Lighter taker)
        let fee = main.eval_dir(0, Dir::Plus, q, T0).unwrap().cost.fee;
        assert!((fee - 2.0 * (7.0 + 0.4)).abs() < 1e-9, "fee={fee}");

        // HIP-3 growth 的对用 growth 一档
        let mut growth = engine_with(true, false, p.clone());
        feed_books(&mut growth, T0, &mut out);
        assert_eq!(growth.taker_fee_bp(0, Venue::Hyperliquid), 1.1);
        let fee = growth.eval_dir(0, Dir::Minus, q, T0).unwrap().cost.fee;
        assert!((fee - 2.0 * (1.1 + 0.4)).abs() < 1e-9, "fee={fee}");

        // 费率越高，开仓阈值越高（同一个盘口、同一个方向）
        let thr = |e: &Engine| e.eval_dir(0, Dir::Plus, q, T0).unwrap().thresholds_bp[0];
        let mut dear = p.clone();
        dear.fees.hl_main_taker_bp = 12.0;
        let mut dear_e = engine_with(false, true, dear.clone());
        feed_books(&mut dear_e, T0, &mut out);
        assert!((thr(&dear_e) - thr(&main) - 2.0 * 5.0).abs() < 1e-9, "taker 多 5bp，往返多 10bp");

        // 热换参数：引擎立刻按新费率算（不需要重建）
        main.set_params(dear);
        assert_eq!(main.taker_fee_bp(0, Venue::Hyperliquid), 12.0);
        assert!((thr(&main) - thr(&dear_e)).abs() < 1e-9);
    }

    #[test]
    fn executable_edges_and_close_friction() {
        let mut e = engine();
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        let v = &e.views(T0)[0];
        let (a_bid, a_ask, b_bid, b_ask) = (100.10f64, 100.12f64, 100.00f64, 100.02f64);
        let e_plus = 1e4 * (a_bid / b_ask).ln();
        let e_minus = 1e4 * (b_bid / a_ask).ln();
        assert!((v.plus.e_bp.unwrap() - e_plus).abs() < 1e-6);
        assert!((v.minus.e_bp.unwrap() - e_minus).abs() < 1e-6);
        // 恒等式：ε⁺ = −e⁻，所以 φ_close⁺ = −e⁻ − x ≥ 0（已含两所半点差与冲击成本，不再重复加半点差）
        let x = 1e4 * (100.11f64 / 100.01f64).ln();
        assert!((v.x_mid_bp.unwrap() - x).abs() < 1e-6);
        let phi_plus = -e_minus - x;
        assert!(phi_plus > 0.0);
        assert!((v.plus.s_exit_bp.unwrap() - phi_plus).abs() < 1e-6);
        // 资金费：方向 +（空 A 多 B）净收入 fa − fb = 0.4bp/h，η=0.5，H=2 → carry=0.4
        assert!((v.plus.cost.unwrap().carry - 0.4).abs() < 1e-9);
        assert!(v.minus.cost.unwrap().carry < 0.0);
        // 方向 + 的边际 = e⁺ − μ（μ 此刻为 0）
        assert!((v.plus.margin_bp.unwrap() - e_plus).abs() < 1e-6);
        assert!((v.minus.margin_bp.unwrap() - e_minus).abs() < 1e-6);
    }

    #[test]
    fn gap_requests_resync_and_invalidates() {
        let mut e = engine();
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        e.on_event(&ev(Venue::Lighter, T0 + 10, Payload::BookDelta { bids: vec![lv("100.00", "0")], asks: vec![], begin_nonce: 1, nonce: 2 }), &mut out);
        assert!(out.is_empty());
        e.on_event(&ev(Venue::Lighter, T0 + 20, Payload::BookDelta { bids: vec![], asks: vec![], begin_nonce: 99, nonce: 100 }), &mut out);
        assert!(matches!(out.as_slice(), [EngineOut::Feed(FeedCmd::Resync { pair: 0 })]));
        assert_eq!(e.health().lighter_gaps, 1);
        assert_eq!(e.health().resync_requests, 1);
        // 失同步期间的增量被忽略，视图里 BOOK 检查失败
        let v = &e.views(T0 + 30)[0];
        assert!(!v.checks.iter().find(|c| c.code == "BOOK").unwrap().ok);
        assert!(!v.tradable_plus && !v.tradable_minus);
    }

    #[test]
    fn warmup_gate_and_bars() {
        let mut e = engine();
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        // 跑 40 分钟（RTH 内），每秒收到新盘口并 tick
        for s in 0..2400 {
            let ts = T0 + s * 1000;
            feed_books(&mut e, ts, &mut out);
            e.on_tick(ts, &mut out);
        }
        let bars = out.iter().filter(|o| matches!(o, EngineOut::Bar(_))).count();
        assert!(bars > 400, "bars={bars}");
        assert!(out.iter().any(|o| matches!(o, EngineOut::State { .. })));
        let v = &e.views(T0 + 2399 * 1000)[0];
        assert!(v.warmed, "samples={} rth={}", v.samples, v.rth_minutes);
        assert_eq!(v.session, "RTH");
        // 簿口价差很小，但 e⁺ ≈ 8bp 是否过阈值取决于成本；这里只验证检查项齐全
        for code in ["LINK", "FRESH_A", "FRESH_B", "BOOK", "ORACLE", "WARMUP", "SANITY", "SESSION", "MIN_SIZE", "MAPPING", "DEPTH+", "EDGE+", "DEPTH−", "EDGE−"] {
            assert!(v.checks.iter().any(|c| c.code == code), "缺少检查项 {code}");
        }
        // 估计器状态可恢复
        let json = out.iter().rev().find_map(|o| if let EngineOut::State { json, .. } = o { Some(json.clone()) } else { None }).unwrap();
        let mut e2 = engine();
        assert!(e2.restore_estimator(0, &json));
    }

    #[test]
    fn stale_data_blocks_trading() {
        let mut e = engine();
        let mut out = vec![];
        feed_books(&mut e, T0, &mut out);
        let v = &e.views(T0 + 10_000)[0];
        assert!(!v.checks.iter().find(|c| c.code == "FRESH_A").unwrap().ok);
        assert!(!v.tradable_plus);
    }

    fn engine_kind(kind: SessionKind, lev: u32) -> Engine {
        let cfg = PairCfg { symbol: "BTC".into(), hl_coin: "BTC".into(), lighter_market_id: 1, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, hl_max_leverage: lev, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, session_kind: kind, ..Default::default() };
        Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default())
    }

    /// 周六同一时刻 11:00 美东
    const T_SAT: i64 = T0 + 24 * 3_600_000;

    #[test]
    fn session_is_per_pair_a_24x7_pair_has_no_session_markup_and_no_luld_band() {
        let q = Qty::parse("5").unwrap();
        let mut out = vec![];

        // 全天候的对：周六也是“正常时段”，阈值倍数 1.0，LULD 带关闭（哪怕杠杆已知）
        let mut c = engine_kind(SessionKind::Continuous, 25);
        feed_books(&mut c, T_SAT, &mut out);
        assert_eq!(c.session_info_of(0, T_SAT), SessionInfo::continuous());
        let d = c.eval_dir(0, Dir::Plus, q, T_SAT).unwrap();
        assert_eq!(d.session_mult, 1.0);
        assert!(d.luld_ok);
        assert!(c.pair_gates(0, T_SAT).iter().find(|g| g.code == "SESSION").unwrap().ok);

        // 美股的对：周六休市，阈值 ×1.5，而且没有收盘参考价就不让开（LULD 未知）
        let mut n = engine_kind(SessionKind::Nyse, 25);
        feed_books(&mut n, T_SAT, &mut out);
        assert_eq!(n.session_info_of(0, T_SAT).state, SessionState::Weekend);
        assert!(!n.session_opens_allowed(n.session_info_of(0, T_SAT)));
        // 打开 weekend_opens：周六允许按盘外倍数开仓，但仍保留 NYSE 周末时段语义与 LULD 保护
        let mut p_wk = Params::default();
        p_wk.weekend_opens = crate::WeekendOpens::On;
        p_wk.off_hours_threshold_mult = 1.25;
        p_wk.off_hours_size_mult = 0.6;
        let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
        let meta = PairMeta { hl_growth: true, hl_max_leverage: 25, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, session_kind: SessionKind::Nyse, ..Default::default() };
        let mut wk = Engine::new(vec![(cfg, meta)], p_wk, Calendar::nyse_default());
        let mut out = vec![];
        feed_books(&mut wk, T0, &mut out);
        wk.on_tick(T0 + 1000, &mut out); // 记下收盘预言机价 100.0
        feed_books(&mut wk, T_SAT, &mut out);
        let info = wk.session_info_of(0, T_SAT);
        assert_eq!(info.state, SessionState::Weekend);
        assert!(wk.session_opens_allowed(info));
        assert_eq!(wk.session_size_mult(info), 0.6);
        assert!(wk.pair_gates(0, T_SAT).iter().find(|c| c.code == "SESSION").unwrap().ok);
        // 周六 HL 价格贴近 LULD 下沿（96.5 vs [96, 104]）：Plus（卖 A）依然被 LULD 保护拦住
        set_hl(&mut wk, T_SAT + 100, "96.49", "96.51", &mut out);
        let q = Qty::parse("5").unwrap();
        assert!(!wk.eval_dir(0, Dir::Plus, q, T_SAT + 100).unwrap().luld_ok);
        assert!(wk.eval_dir(0, Dir::Minus, q, T_SAT + 100).unwrap().luld_ok);
        assert_eq!(wk.eval_dir(0, Dir::Minus, q, T_SAT + 100).unwrap().session_mult, 1.25);
        let d = n.eval_dir(0, Dir::Plus, q, T_SAT).unwrap();
        assert_eq!(d.session_mult, 1.5);
        assert!(!d.luld_ok);
        assert!(!n.pair_gates(0, T_SAT).iter().find(|g| g.code == "SESSION").unwrap().ok);

        // 同样的盘口、同样的成本：全天候对在周六的阈值 = 美股对在 RTH 的阈值
        let mut r = engine_kind(SessionKind::Nyse, 25);
        feed_books(&mut r, T0, &mut out);
        let rth = r.eval_dir(0, Dir::Plus, q, T0).unwrap();
        let cont = c.eval_dir(0, Dir::Plus, q, T_SAT).unwrap();
        assert_eq!(rth.thresholds_bp, cont.thresholds_bp);
    }

    #[test]
    fn min_book_levels_gate_requires_depth_on_both_books() {
        let mk = |levels: usize| {
            let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
            let meta = PairMeta { hl_growth: true, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
            Engine::new(vec![(cfg, meta)], Params { min_book_levels: levels, ..Params::default() }, Calendar::nyse_default())
        };
        let deep = |e: &mut Engine, n: usize, out: &mut Vec<EngineOut>| {
            let side = |base: f64, dir: f64| (0..n).map(|i| lv(&format!("{:.2}", base + dir * 0.02 * i as f64), "50")).collect::<Vec<_>>();
            e.on_event(&ev(Venue::Hyperliquid, T0, Payload::Link(LinkState::Up)), out);
            e.on_event(&ev(Venue::Lighter, T0, Payload::Link(LinkState::Up)), out);
            e.on_event(&ev(Venue::Hyperliquid, T0, Payload::BookSnapshot { bids: side(100.10, -1.0), asks: side(100.12, 1.0), nonce: None }), out);
            e.on_event(&ev(Venue::Lighter, T0, Payload::BookSnapshot { bids: side(100.00, -1.0), asks: side(100.02, 1.0), nonce: Some(1) }), out);
        };
        let book_ok = |e: &Engine| e.pair_gates(0, T0).into_iter().find(|g| g.code == "BOOK").unwrap();
        let mut out = vec![];

        // 只要求 1 档（代码默认值）：单档盘口通过
        let mut e = mk(1);
        deep(&mut e, 1, &mut out);
        assert!(book_ok(&e).ok);
        // 要求 3 档（策略模板的默认值）：单档不过，档数写进了检查详情；3 档才过
        let mut e = mk(3);
        deep(&mut e, 1, &mut out);
        let g = book_ok(&e);
        assert!(!g.ok && g.detail.contains("至少 3 档"), "{}", g.detail);
        deep(&mut e, 3, &mut out);
        assert!(book_ok(&e).ok);
    }
}
