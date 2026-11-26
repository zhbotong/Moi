//! 跨所对冲（hedge）：按轮次在一个标的上两所同量反向持仓。
//!
//! 每一轮：等待 → 选标的 → 建仓 → 持有 → 平仓 → 等待……
//! - **选标的**：先抽本轮的持有时间，再给每个合格标的的两个方向打分
//!   （预计净收益 = 每次结算的费差 × 跨过的整点数 + 进场价差相对均值的偏离 × 权重 − 4 次吃单手续费 − 来回点差），
//!   预计成本超过上限的去掉，剩下的随机选一个（排除上一轮的），方向取得分高的；
//! - **杠杆和金额**：有效杠杆 = min(你设的, 两所上限, 爆仓阈值允许的)；每腿名义额取各项限制里最小的（见 `sizing`）；
//! - **建仓 / 平仓**：分片吃单，每片 = 一个 E1 意图（先第一腿、再对冲），守护兜底；点差太宽、价格动得太快就等；
//! - **持有**：到点平仓；下一次结算有利且快到整点就推迟一次，费差翻成不利就赶在结算前提前平；
//! - **爆仓保护**：全程运行（暂停、kill L1 / L2 时也跑）：离爆仓低于 `warn_mult` 倍阈值预警并停止加仓，
//!   低于阈值两腿等比减仓、复查、再减，低于 `emergency_mult` 倍阈值或连减几次都没改善就整轮平掉。
//!
//! 所有标的按 24 小时可交易处理：不看美股时段、休市日历、LULD（用户的决定）。只看交易所当下的状态：
//! 连接、行情新鲜、盘口档数、映射。

use crate::adapters::EngQuotes;
use crate::{decide, other, Trader, TradeEvent};
use moi_core::trade::{Command, Dir, LaneId, MarginView, Side};
use moi_core::{bp_ln, Qty, Venue};
use moi_execution::exec::{first_leg_limit, IntentKind, IntentSpec};
use moi_execution::{ExecMode, Quotes};
use moi_risk::OpenCtx;
use moi_strategy::{Engine, MicroView, PairMeta};
use serde::{Deserialize, Serialize};

const HOUR_MS: i64 = 3_600_000;
const LANE: LaneId = LaneId(0);
/// 选标的时估计点差用的那一片的大小上限（建仓按片吃，不会一口吃掉整个目标数量）
const SPREAD_WINDOW_MS: i64 = 10 * 60_000;
const MOVE_WINDOW_MS: i64 = 60_000;

// ---------------------------------------------------------------- 配置

/// Bot 上的配置：创建 Bot 时填，停止时才能改
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HedgeCfg {
    /// 每轮持有时间范围（分钟，每轮在这个范围里随机）
    pub hold_min_minutes: f64,
    pub hold_max_minutes: f64,
    /// 平仓后到下一轮开仓的等待时间范围（分钟，每轮随机）
    pub wait_min_minutes: f64,
    pub wait_max_minutes: f64,
    /// 想用的杠杆（倍）。实际每个标的会被交易所上限和爆仓阈值往下钳
    pub leverage: f64,
    /// 爆仓距离阈值（%）：某条腿 |标记价 − 爆仓价| ÷ 标记价 低于它就两腿等比减仓
    pub liq_threshold_pct: f64,
    /// 每腿最大名义额（美元）
    #[serde(default = "missing_max_leg")]
    pub max_leg_usd: f64,
    /// 随机种子：持有 / 等待时间、选标的、下单间隔的抖动都由它决定（回测可复现）。0 = 创建 Bot 时由接口随机给一个
    pub seed: u64,
}

impl Default for HedgeCfg {
    fn default() -> Self {
        Self { hold_min_minutes: 30.0, hold_max_minutes: 120.0, wait_min_minutes: 5.0, wait_max_minutes: 30.0, leverage: 5.0, liq_threshold_pct: 5.0, max_leg_usd: 500.0, seed: 0 }
    }
}

fn missing_max_leg() -> f64 { 0.0 }

impl HedgeCfg {
    pub fn validate(&self) -> Result<(), String> {
        let fin = [self.hold_min_minutes, self.hold_max_minutes, self.wait_min_minutes, self.wait_max_minutes, self.leverage, self.liq_threshold_pct, self.max_leg_usd].iter().all(|x| x.is_finite());
        if !fin {
            return Err("对冲配置里有不是数字的值".into());
        }
        if !(1.0..=1440.0).contains(&self.hold_min_minutes) || !(1.0..=1440.0).contains(&self.hold_max_minutes) || self.hold_min_minutes > self.hold_max_minutes {
            return Err("持有时间：1 ≤ 最短 ≤ 最长 ≤ 1440 分钟".into());
        }
        if !(0.0..=1440.0).contains(&self.wait_min_minutes) || !(0.0..=1440.0).contains(&self.wait_max_minutes) || self.wait_min_minutes > self.wait_max_minutes {
            return Err("等待时间：0 ≤ 最短 ≤ 最长 ≤ 1440 分钟".into());
        }
        if !(1.0..=1000.0).contains(&self.leverage) {
            return Err("杠杆：1–1000 倍（实际按每个标的的交易所上限和爆仓阈值往下钳）".into());
        }
        if !(1.0..=50.0).contains(&self.liq_threshold_pct) {
            return Err("爆仓距离阈值：1%–50%".into());
        }
        if !(10.0..=10_000_000.0).contains(&self.max_leg_usd) {
            return Err("每腿最大名义额：10–10,000,000 美元".into());
        }
        Ok(())
    }
}

/// 模板里的对冲参数（可热更新）：管“怎么交易”
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HedgeParams {
    /// 每轮成本上限（bp）：四次吃单手续费、点差和冲击成本超过它就不开
    pub cost_cap_bp: f64,
    /// 进场价差相对均值 μ 的偏离，按多少比例算进预计收益（0 = 不看；只在估计器预热完后算）
    pub basis_weight: f64,
    /// 资金费推迟：到点时离整点不超过这么多分钟、且下一次结算有利（≥ `defer_min_bp_h`）→ 推迟到结算之后
    pub defer_window_min: f64,
    pub defer_max_min: f64,
    pub defer_min_bp_h: f64,
    /// 提前平仓：费差翻成不利、低于 −它（bp/h），且离整点不超过 `defer_window_min` 分钟
    pub early_exit_bp_h: f64,
    /// 每片最多吃两所盘口前 3 档深度的这个比例
    pub slice_depth_frac: f64,
    /// 每片第一腿限价相对当前可成交价的容忍（bp）
    pub slice_tol_bp: f64,
    /// 点差不超过近 10 分钟中位数的这个倍数（且至少放宽 1bp）才下单
    pub spread_max_mult: f64,
    /// 近 1 分钟价格振幅超过它（bp）就等
    pub move_max_bp: f64,
    /// 两片之间至少隔多久（秒），再加 0–`slice_jitter_s` 秒的随机抖动
    pub slice_gap_s: f64,
    pub slice_jitter_s: f64,
    /// 建仓最多用持有时间的这个比例；到点就按已建的量持有
    pub build_frac: f64,
    /// 平仓最多用多少分钟；到点剩下的放宽容忍度一次平掉
    pub unwind_max_min: f64,
    /// 建仓时跨所价差比选标的那一刻差了超过它（bp）就等
    pub basis_drift_max_bp: f64,
    /// 开仓时离爆仓至少是阈值的这个倍数（决定杠杆和 Lighter 那边能开多大）
    pub open_dist_mult: f64,
    /// 低于阈值的这个倍数：预警、不再加仓
    pub warn_mult: f64,
    /// 低于阈值：每次两腿各减这个比例
    pub reduce_step_frac: f64,
    /// 减仓后等多久（秒）再看一次爆仓价
    pub reduce_recheck_s: f64,
    /// 连续减这么多次距离都没改善 → 整轮平仓
    pub reduce_max_steps: u32,
    /// 低于阈值的这个倍数：整轮平仓
    pub emergency_mult: f64,
    /// 可用余额最多用这个比例
    pub usage_frac: f64,
    /// 任何一所的可用余额低于它（美元）就不开新一轮
    pub min_free_usd: f64,
    /// 选不出标的时隔多久（秒）再试
    pub retry_s: f64,
}

impl Default for HedgeParams {
    fn default() -> Self {
        Self {
            cost_cap_bp: 10.0,
            basis_weight: 1.0,
            defer_window_min: 20.0,
            defer_max_min: 60.0,
            defer_min_bp_h: 0.3,
            early_exit_bp_h: 0.5,
            slice_depth_frac: 0.2,
            slice_tol_bp: 3.0,
            spread_max_mult: 1.5,
            move_max_bp: 30.0,
            slice_gap_s: 3.0,
            slice_jitter_s: 2.0,
            build_frac: 0.2,
            unwind_max_min: 10.0,
            basis_drift_max_bp: 15.0,
            open_dist_mult: 2.0,
            warn_mult: 2.0,
            reduce_step_frac: 0.25,
            reduce_recheck_s: 3.0,
            reduce_max_steps: 3,
            emergency_mult: 0.5,
            usage_frac: 0.8,
            min_free_usd: 50.0,
            retry_s: 30.0,
        }
    }
}

impl HedgeParams {
    /// 参数之间的关系（单个参数的范围由参数白名单检查）
    pub fn validate(&self) -> Result<(), String> {
        if !(self.emergency_mult < 1.0 && 1.0 < self.warn_mult && self.warn_mult <= self.open_dist_mult) {
            return Err("爆仓保护的几条线要满足：整轮平仓倍数 < 1 < 预警倍数 ≤ 开仓距离倍数".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 状态

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    /// 刚启动：恢复交易后立刻选第一轮
    Idle,
    Waiting { until_ms: i64 },
    /// 选不出标的（或余额不够）：隔一会儿再试
    Blocked { until_ms: i64, reason: String },
    Building,
    Holding,
    Unwinding,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Waiting { .. } => "waiting",
            Phase::Blocked { .. } => "blocked",
            Phase::Building => "building",
            Phase::Holding => "holding",
            Phase::Unwinding => "unwinding",
        }
    }
    fn in_round(&self) -> bool {
        matches!(self, Phase::Building | Phase::Holding | Phase::Unwinding)
    }
}

/// 一个标的在当前账户 / 杠杆下能开多大
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Sizing {
    pub lev_hl: u32,
    pub lev_lt: u32,
    /// 杠杆被谁钳住
    pub lev_note: String,
    pub leg_usd: f64,
    /// 名义额被谁限制
    pub usd_note: String,
    pub qty: f64,
    #[serde(skip)]
    pub qty_q: Qty,
    #[serde(skip)]
    pub min_qty: Qty,
    /// 开仓时离爆仓的距离（估计，%）
    pub dist_hl_pct: f64,
    pub dist_lt_pct: f64,
}

/// 一个方向的预计收益（bp，按每腿名义额）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    /// `+` = 空 Hyperliquid、多 Lighter；`-` = 多 Hyperliquid、空 Lighter
    pub dir: String,
    pub fees_bp: f64,
    /// 一轮四笔吃单的手续费、买卖价差和盘口冲击，不抵扣资金费或价差机会。
    #[serde(default)]
    pub cost_bp: f64,
    /// 来回点差（负数 = 成本）：现在开、价格不动时马上平的毛损益
    pub spread_bp: f64,
    pub basis_bp: f64,
    pub funding_rate_bp_h: f64,
    pub settlements: i64,
    pub funding_bp: f64,
    pub net_bp: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CandidateView {
    pub pair: u16,
    pub symbol: String,
    pub ok: bool,
    pub note: String,
    pub sizing: Option<Sizing>,
    pub est: Option<Estimate>,
}

/// 一轮结束后的记录（落库到 `hedge_rounds`）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoundRecord {
    pub no: u64,
    pub random_seed: u64,
    pub pair: u16,
    pub symbol: String,
    pub dir: String,
    pub lev_hl: u32,
    pub lev_lt: u32,
    pub target_qty: f64,
    pub peak_qty: f64,
    pub target_usd: f64,
    pub hold_planned_min: f64,
    pub wait_planned_min: f64,
    pub deferred: bool,
    pub started_ms: i64,
    pub built_ms: Option<i64>,
    pub close_due_ms: Option<i64>,
    pub unwind_started_ms: Option<i64>,
    pub ended_ms: i64,
    pub end_reason: String,
    pub est_net_bp: f64,
    pub est_funding_bp: f64,
    pub volume_usd: f64,
    pub fees_usd: f64,
    pub funding_usd: f64,
    pub net_usd: f64,
    pub min_dist_pct: Option<f64>,
    pub reduce_steps: u32,
    pub slices: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Round {
    no: u64,
    #[serde(default)]
    random_seed: u64,
    pair: u16,
    symbol: String,
    dir: Dir,
    lev_hl: u32,
    lev_lt: u32,
    target_qty: Qty,
    min_qty: Qty,
    target_usd: f64,
    hold_ms: i64,
    started_ms: i64,
    build_deadline_ms: i64,
    built_ms: Option<i64>,
    close_due_ms: Option<i64>,
    original_due_ms: Option<i64>,
    deferred: bool,
    unwind_started_ms: Option<i64>,
    unwind_deadline_ms: Option<i64>,
    /// 平仓意图的原因（落在 lot 的平仓原因里）
    close_reason: String,
    /// 选标的那一刻一片的可成交价差（建仓时看它漂了多少）
    entry_edge_bp: f64,
    est: Estimate,
    no_more_adds: bool,
    warned: bool,
    #[serde(default)]
    liq_unknown_since_ms: Option<i64>,
    emergency: bool,
    #[serde(default)]
    reduce_active: bool,
    /// 仅本次进程恢复时使用；没有仓位的建仓轮次要重新取得两所的杠杆回执。
    #[serde(skip)]
    reissue_leverage: bool,
    reduce_steps: u32,
    #[serde(default)]
    reduce_remaining: Qty,
    no_improve: u32,
    last_reduce_ms: i64,
    dist_at_reduce: Option<f64>,
    min_dist: Option<f64>,
    peak_qty: Qty,
    slices: u32,
    next_slice_ms: i64,
    wait_reason: Option<String>,
    volume_usd: f64,
    fees_usd: f64,
    funding_usd: f64,
    net_usd: f64,
    end_reason: Option<String>,
}

/// 当前这一轮（界面用）
#[derive(Clone, Debug, Serialize)]
pub struct RoundView {
    pub no: u64,
    pub pair: u16,
    pub symbol: String,
    pub dir: &'static str,
    pub phase: &'static str,
    pub lev_hl: u32,
    pub lev_lt: u32,
    pub target_qty: f64,
    pub held_qty: f64,
    pub target_usd: f64,
    pub hold_planned_min: f64,
    pub started_ms: i64,
    pub build_deadline_ms: i64,
    pub built_ms: Option<i64>,
    pub close_due_ms: Option<i64>,
    pub deferred: bool,
    pub unwind_started_ms: Option<i64>,
    pub unwind_deadline_ms: Option<i64>,
    pub liq_hl: Option<f64>,
    pub liq_lt: Option<f64>,
    pub mark_hl: Option<f64>,
    pub mark_lt: Option<f64>,
    pub dist_hl_pct: Option<f64>,
    pub dist_lt_pct: Option<f64>,
    pub min_dist_pct: Option<f64>,
    pub est: Estimate,
    pub volume_usd: f64,
    pub fees_usd: f64,
    /// 已平部分的资金费 + 未平 lot 已累计的资金费
    pub funding_usd: f64,
    /// 已平部分的净盈亏
    pub realized_usd: f64,
    pub no_more_adds: bool,
    pub warned: bool,
    pub emergency: bool,
    pub reduce_steps: u32,
    pub slices: u32,
    pub wait_reason: Option<String>,
    pub micro: MicroView,
}

#[derive(Clone, Debug, Serialize)]
pub struct HedgeView {
    pub phase: &'static str,
    pub until_ms: Option<i64>,
    pub blocked_reason: Option<String>,
    pub round: Option<RoundView>,
    pub rounds_done: u64,
    pub candidates: Vec<CandidateView>,
    pub cfg: HedgeCfg,
}

pub struct HedgePlanner {
    pub cfg: HedgeCfg,
    pub hp: HedgeParams,
    rng: u64,
    pub phase: Phase,
    round: Option<Round>,
    rounds_done: u64,
    next_no: u64,
    last_pair: Option<u16>,
    candidates: Vec<CandidateView>,
}

#[derive(Serialize, Deserialize)]
struct PlannerState {
    rng: u64,
    phase: Phase,
    round: Option<Round>,
    rounds_done: u64,
    next_no: u64,
    last_pair: Option<u16>,
}

impl HedgePlanner {
    pub(crate) fn accepts_leverage(&self, round: u64, pair: u16) -> bool {
        self.round.as_ref().is_some_and(|r| r.no == round && r.pair == pair)
    }

    pub fn new(cfg: HedgeCfg, hp: HedgeParams) -> Self {
        Self { rng: cfg.seed.max(1), cfg, hp, phase: Phase::Idle, round: None, rounds_done: 0, next_no: 1, last_pair: None, candidates: Vec::new() }
    }

    fn rand(&mut self) -> u64 {
        // SplitMix64：确定性
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// [a, b] 里均匀取一个数
    fn uniform(&mut self, a: f64, b: f64) -> f64 {
        let u = (self.rand() >> 11) as f64 / (1u64 << 53) as f64;
        a + (b - a) * u
    }

    /// 现在有没有一轮在进行
    pub fn active_pair(&self) -> Option<u16> {
        self.round.as_ref().filter(|_| self.phase.in_round()).map(|r| r.pair)
    }

    fn state(&self) -> PlannerState {
        PlannerState { rng: self.rng, phase: self.phase.clone(), round: self.round.clone(), rounds_done: self.rounds_done, next_no: self.next_no, last_pair: self.last_pair }
    }

    fn restore(&mut self, json: &str, eng: &Engine) -> Result<(), String> {
        let state: PlannerState = serde_json::from_str(json).map_err(|e| format!("轮次状态无法解析：{e}"))?;
        if state.phase.in_round() != state.round.is_some() {
            return Err("轮次阶段与进行中的轮次不一致".into());
        }
        if let Some(r) = &state.round {
            if r.pair as usize >= eng.pair_count() || eng.symbol(r.pair as usize) != r.symbol {
                return Err("轮次标的与 Bot 的匹配对不一致".into());
            }
        }
        self.rng = state.rng;
        self.phase = state.phase;
        self.round = state.round;
        self.rounds_done = state.rounds_done;
        self.next_no = state.next_no;
        self.last_pair = state.last_pair;
        Ok(())
    }
}

/// 两个费率口径里保守的那个：同号取绝对值小的，异号算 0；没有平均值就用当前的
fn conservative(cur: f64, avg: Option<f64>) -> f64 {
    match avg {
        None => cur,
        Some(a) if a.signum() == cur.signum() => {
            if a.abs() < cur.abs() {
                a
            } else {
                cur
            }
        }
        Some(_) => 0.0,
    }
}

/// 建仓在截止前的任何时刻结束都可能开始计持有时间；给出这段区间内跨整点次数的上下界。
fn settlement_bounds(now_ms: i64, hold_ms: i64, build_ms: i64) -> (i64, i64) {
    let end = now_ms.saturating_add(build_ms.max(0));
    let count = |t: i64| (t + hold_ms).div_euclid(HOUR_MS) - t.div_euclid(HOUR_MS);
    let (mut lo, mut hi) = (count(now_ms), count(now_ms));
    let mut inspect = |t: i64| {
        if (now_ms..=end).contains(&t) {
            let n = count(t);
            lo = lo.min(n);
            hi = hi.max(n);
        }
    };
    inspect(end);
    let first_hour = now_ms.div_euclid(HOUR_MS) * HOUR_MS;
    let last_hour = (end + hold_ms).div_euclid(HOUR_MS) * HOUR_MS + HOUR_MS;
    let mut hour = first_hour;
    while hour <= last_hour {
        for boundary in [hour, hour - hold_ms] {
            inspect(boundary - 1);
            inspect(boundary);
        }
        hour += HOUR_MS;
    }
    (lo, hi)
}

/// 这个方向每小时收到的资金费（bp/h，正 = 收入）：Plus 空 A 多 B → fA − fB
fn dir_rate(dir: Dir, fa: f64, fb: f64) -> f64 {
    match dir {
        Dir::Plus => fa - fb,
        Dir::Minus => fb - fa,
    }
}

/// 一个标的的杠杆方案（只看交易所上限、维持保证金率和爆仓阈值，不看余额）
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LevPlan {
    pub lev_hl: u32,
    pub lev_lt: u32,
    /// 杠杆被谁钳住
    pub note: String,
    pub hl_max: f64,
    pub lt_max: f64,
    pub hl_mmr: f64,
    pub lt_mmr: f64,
    /// 开仓时要求的离爆仓距离（比例）
    pub d_open: f64,
    /// HIP-3 全仓按账户权益和名义额限制爆仓距离；主 dex 保留逐仓口径。
    pub hl_cross: bool,
}

impl LevPlan {
    pub fn hl_distance(&self, equity: f64, notional: f64) -> f64 {
        if self.hl_cross { equity / notional - self.hl_mmr } else { 1.0 / self.lev_hl as f64 - self.hl_mmr }
    }
}

/// HIP-3 必须确认支持全仓；全仓的爆仓距离靠名义额上限控制，逐仓才按杠杆钳制。
pub fn leverage_plan(cfg: &HedgeCfg, hp: &HedgeParams, meta: &PairMeta) -> Result<LevPlan, String> {
    if !meta.hl_main_dex && !meta.hl_cross_supported {
        return Err("Hyperliquid 这个 HIP-3 标的尚未确认支持全仓；不会改用逐仓".into());
    }
    let hl_cross = !meta.hl_main_dex;
    let hl_max = meta.hl_max_leverage as f64;
    let lt_max = meta.lighter_max_leverage;
    if hl_max <= 0.0 {
        return Err("Hyperliquid 的最大杠杆未知（市场目录还没同步到）".into());
    }
    if lt_max <= 0.0 {
        return Err("Lighter 的最大杠杆未知（市场目录还没同步到）".into());
    }
    let hl_mmr = meta.hl_mmr.unwrap_or(0.5 / hl_max);
    let lt_mmr = meta.lighter_mmr.unwrap_or(0.5 / lt_max);
    let d_open = hp.open_dist_mult * cfg.liq_threshold_pct / 100.0;
    let lev_liq = if hl_cross { f64::INFINITY } else { 1.0 / (d_open + hl_mmr) };
    if !hl_cross && lev_liq < 1.0 {
        return Err(format!("爆仓阈值 {:.1}% 太大：开仓时要离爆仓 {:.1}%，在 Hyperliquid 上 1 倍杠杆都做不到", cfg.liq_threshold_pct, pct(d_open)));
    }
    let want = cfg.leverage.floor().max(1.0);
    let effective = want.min(hl_max.floor()).min(lt_max.floor()).min(lev_liq.floor()).max(1.0);
    let lev_a = effective;
    let note = if lev_a >= want { "按你设的".to_string() }
        else if lev_a >= lt_max.floor() && lt_max.floor() <= hl_max.floor() && lt_max.floor() <= lev_liq.floor() { format!("Lighter 上限 {lt_max:.0}x") }
        else if lev_a >= hl_max.floor() && hl_max.floor() <= lev_liq.floor() { format!("Hyperliquid 上限 {hl_max:.0}x") }
        else { format!("Hyperliquid 逐仓被爆仓阈值钳到 {lev_a:.0}x（开仓要离爆仓 ≥ {:.1}%）", pct(d_open)) };
    let lev_b = effective;
    Ok(LevPlan { lev_hl: lev_a as u32, lev_lt: lev_b as u32, note, hl_max, lt_max, hl_mmr, lt_mmr, d_open, hl_cross })
}

/// 每腿名义额的各项上限（名称, 美元），不含风控限额。全仓两所都按账户权益钳爆仓距离。
pub fn notional_caps(cfg: &HedgeCfg, hp: &HedgeParams, plan: &LevPlan, avail_hl: f64, avail_lt: f64, eq_hl: f64, eq_lt: f64) -> Vec<(&'static str, f64)> {
    let mut caps = vec![
        ("你设的上限", cfg.max_leg_usd),
        ("Hyperliquid 可用余额 × 杠杆", avail_hl * hp.usage_frac * plan.lev_hl as f64),
        ("Lighter 可用余额 × 杠杆", avail_lt * hp.usage_frac * plan.lev_lt as f64),
        ("Lighter 爆仓距离", eq_lt / (plan.d_open + plan.lt_mmr)),
    ];
    if plan.hl_cross { caps.push(("Hyperliquid 爆仓距离", eq_hl / (plan.d_open + plan.hl_mmr))); }
    caps
}

/// 按这条腿实际设置的杠杆计算，保证开仓后保证金占用不超过全局风控线。
pub fn margin_room_usd(m: &MarginView, leverage: u32, max_util: f64) -> f64 {
    ((m.equity_usd * max_util - m.margin_used_usd).max(0.0) * leverage as f64).max(0.0)
}

fn floor_step(q: f64, step: Qty) -> Qty {
    let s = step.0.max(1);
    Qty((Qty::from_f64(q).0 / s) * s)
}

fn pct(x: f64) -> f64 {
    x * 100.0
}

fn liq_distance(mark: f64, liq: f64, long: bool) -> Option<f64> {
    if !mark.is_finite() || mark <= 0.0 || !liq.is_finite() || liq < 0.0 {
        return None;
    }
    // 多仓算出的爆仓价 ≤ 0 时，正价格区间内不会触发强平；距离至少 100%。
    if liq == 0.0 { return long.then_some(1.0); }
    Some(if (long && mark <= liq) || (!long && mark >= liq) { 0.0 } else { (mark - liq).abs() / mark })
}

// ---------------------------------------------------------------- 交易核心里的对冲模式

impl Trader {
    /// 进入跨所对冲模式：开平仓由轮次状态机决定（价差套利的开平仓逻辑不再运行），资金费按整点结算记
    pub fn enable_hedge(&mut self, cfg: HedgeCfg, hp: HedgeParams) {
        self.port.hourly_funding = true;
        self.hedge = Some(Box::new(HedgePlanner::new(cfg, hp)));
        self.hedge_mode = true;
    }
    pub fn is_hedge(&self) -> bool {
        self.hedge_mode
    }

    /// 停机前确认：没有未平 lot、在途意图/订单、守护敞口和两所实际持仓。
    pub fn stop_flat(&self, eng: &Engine, now_ms: i64) -> bool {
        if self.port.lot_count() > 0 || !self.exec.handover_keys().is_empty() {
            return false;
        }
        for lane in &self.lanes {
            for pair in 0..eng.pair_count() as u16 {
                if self.exec.busy(lane.id, pair)
                    || self.exec.has_pending_orders(lane.id, pair, now_ms)
                    || (self.guard.exposed(lane.id, pair) && !self.guard.is_frozen(lane.id, pair))
                    || self.port.pos(lane.id, Venue::Hyperliquid, pair).0 != 0
                    || self.port.pos(lane.id, Venue::Lighter, pair).0 != 0 {
                    return false;
                }
            }
        }
        true
    }

    pub fn hedge_round_active(&self) -> bool {
        self.hedge.as_ref().is_some_and(|h| h.phase.in_round())
    }

    pub fn hedge_state_json(&self) -> Option<String> {
        serde_json::to_string(&self.hedge.as_ref()?.state()).ok()
    }

    pub fn restore_hedge_json(&mut self, json: &str, eng: &Engine) -> Result<(), String> {
        self.hedge.as_mut().ok_or("这不是对冲 Bot")?.restore(json, eng)?;
        let building_pair = self.hedge.as_ref().filter(|h| matches!(h.phase, Phase::Building)).and_then(|h| h.round.as_ref().map(|r| r.pair));
        if let Some(pair) = building_pair {
            let has_lots = self.hedge_lots_qty(pair).0 > 0;
            if let Some(r) = self.hedge.as_mut().and_then(|h| h.round.as_mut()) {
                if has_lots {
                    // 有仓位时不改交易所杠杆；按已建仓位继续持有。
                    r.no_more_adds = true;
                } else {
                    r.reissue_leverage = true;
                }
            }
        }
        Ok(())
    }
    pub fn validate_hedge_restored_lots(&self) -> Result<(), String> {
        let Some(first) = self.port.lots().next() else { return Ok(()) };
        if self.port.lots().any(|lot| lot.pair != first.pair) {
            return Err("未平 lot 横跨多个标的，不能恢复单标的轮次".into());
        }
        if self.hedge.as_ref().and_then(|h| h.active_pair()) != Some(first.pair) {
            return Err(format!("未平 lot 在品种 {}，但持久化轮次没有对应的进行中标的", first.pair));
        }
        Ok(())
    }
    /// 热更新模板里的对冲参数
    pub fn set_hedge_params(&mut self, hp: HedgeParams) {
        if let Some(h) = self.hedge.as_mut() {
            h.hp = hp;
        }
    }

    fn hedge_lots_qty(&self, pair: u16) -> Qty {
        Qty(self.port.lots().filter(|l| l.pair == pair).map(|l| l.qty.0).sum())
    }

    fn pair_flat(&self, eng: &Engine, pair: u16, now_ms: i64) -> bool {
        self.hedge_lots_qty(pair).0 == 0
            && !self.exec.busy(LANE, pair)
            && !self.exec.has_pending_orders(LANE, pair, now_ms)
            && !self.guard.exposed(LANE, pair)
            && self.exec.handover_keys().iter().all(|(l, p, _)| !(*l == LANE && *p == pair))
            && self.is_dust(eng, pair, self.port.pos(LANE, Venue::Hyperliquid, pair).0)
            && self.is_dust(eng, pair, self.port.pos(LANE, Venue::Lighter, pair).0)
    }

    /// 最小下单量：一个步长、Lighter 的 min_base、最小名义额，三者取大
    fn hedge_min_qty(&self, eng: &Engine, pair: u16, px: f64) -> Qty {
        let i = pair as usize;
        let step = eng.qty_step(i);
        let by_notional = if px > 0.0 { eng.params().min_notional_usd / px } else { 0.0 };
        let raw = by_notional.max(eng.pair_meta(i).lighter_min_base).max(step.to_f64());
        let s = step.0.max(1);
        let q = Qty::from_f64(raw).0;
        Qty((q + s - 1) / s * s)
    }

    /// 风控（数值限额）允许的这个品种的最大每腿名义额
    fn risk_cap_usd(&self, eng: &Engine, pair: u16, upper: f64) -> f64 {
        let rt = &self.rt[&LANE];
        let pair_now = self.port.notional_usd(Some(LANE), Some(pair)) + self.inflight_open_notional_usd(eng, Some(LANE), Some(pair));
        let total_now = self.port.notional_usd(None, None) + self.inflight_open_notional_usd(eng, None, None);
        let lane_now = self.port.notional_usd(Some(LANE), None) + self.inflight_open_notional_usd(eng, Some(LANE), None);
        let ctx = |add: f64| OpenCtx {
            lane: LANE,
            pair,
            dir: Dir::Plus,
            add_notional_usd: add,
            pair_notional_usd: pair_now,
            total_notional_usd: total_now,
            net_delta_after_usd: self.global_net_delta_usd(eng),
            lane_notional_after_usd: lane_now + add,
            margin_a: rt.margin_a.clone(),
            margin_b: rt.margin_b.clone(),
            margin_leverage: None,
        };
        if self.risk.size_ok(&ctx(upper)).is_ok() {
            return upper;
        }
        let (mut lo, mut hi) = (0.0, upper);
        for _ in 0..30 {
            let mid = (lo + hi) / 2.0;
            if self.risk.size_ok(&ctx(mid)).is_ok() {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// 这个标的现在能开多大（杠杆、每腿名义额、开仓时离爆仓）。开不了返回原因
    pub(crate) fn hedge_sizing(&self, cfg: &HedgeCfg, hp: &HedgeParams, eng: &Engine, pair: u16) -> Result<Sizing, String> {
        let i = pair as usize;
        let plan = leverage_plan(cfg, hp, eng.pair_meta(i))?;
        if plan.lev_hl as f64 > self.risk.limits.max_leg_leverage || plan.lev_lt as f64 > self.risk.limits.max_leg_leverage {
            return Err(format!("本轮实际杠杆 {}x 高于全局风控每腿上限 {:.1}x", plan.lev_hl.max(plan.lev_lt), self.risk.limits.max_leg_leverage));
        }
        let px = eng.mid(i, Venue::Hyperliquid).or_else(|| eng.mid(i, Venue::Lighter)).ok_or("还没有行情")?;
        let rt = &self.rt[&LANE];
        let (ma, mb) = (&rt.margin_a, &rt.margin_b);
        if ma.equity_usd <= 0.0 || mb.equity_usd <= 0.0 {
            return Err("还没拿到两所的权益".into());
        }
        if ma.available_usd < hp.min_free_usd {
            return Err(format!("Hyperliquid 可用余额 ${:.0} 低于下限 ${:.0}", ma.available_usd, hp.min_free_usd));
        }
        if mb.available_usd < hp.min_free_usd {
            return Err(format!("Lighter 可用余额 ${:.0} 低于下限 ${:.0}", mb.available_usd, hp.min_free_usd));
        }
        let caps = notional_caps(cfg, hp, &plan, ma.available_usd, mb.available_usd, ma.equity_usd, mb.equity_usd);
        let (mut leg_usd, mut usd_note) = caps.iter().fold((f64::MAX, ""), |(v, n), (name, c)| if *c < v { (*c, *name) } else { (v, n) });
        let margin_room = margin_room_usd(ma, plan.lev_hl, self.risk.limits.margin_no_open)
            .min(margin_room_usd(mb, plan.lev_lt, self.risk.limits.margin_no_open));
        if margin_room < leg_usd {
            leg_usd = margin_room;
            usd_note = "开仓后保证金占用";
        }
        let book_depth_usd = Self::slice_depth(eng, pair, Dir::Plus, false).min(Self::slice_depth(eng, pair, Dir::Minus, false)) * px;
        if book_depth_usd < leg_usd {
            leg_usd = book_depth_usd;
            usd_note = "盘口前 3 档深度";
        }
        let risk_cap = self.risk_cap_usd(eng, pair, leg_usd);
        if risk_cap < leg_usd - 1e-6 {
            leg_usd = risk_cap;
            usd_note = "全局风控限额";
        }
        let step = eng.qty_step(i);
        let qty = floor_step(leg_usd / px, step);
        let min_qty = self.hedge_min_qty(eng, pair, px);
        if qty < min_qty {
            return Err(format!("能开的名义额 ${leg_usd:.0}（受{usd_note}限制）低于最小下单量 {min_qty}"));
        }
        let notional = qty.to_f64() * px;
        Ok(Sizing {
            lev_hl: plan.lev_hl,
            lev_lt: plan.lev_lt,
            lev_note: plan.note.clone(),
            leg_usd: notional,
            usd_note: usd_note.to_string(),
            qty: qty.to_f64(),
            qty_q: qty,
            min_qty,
            dist_hl_pct: pct(plan.hl_distance(ma.equity_usd, notional)),
            dist_lt_pct: pct(mb.equity_usd / notional - plan.lt_mmr),
        })
    }

    /// 一片（`q`）的可成交价差：Plus = ln(A 卖出均价 / B 买入均价)，Minus = ln(B 卖出 / A 买入)
    fn open_edge_bp(eng: &Engine, pair: u16, dir: Dir, q: Qty) -> Option<f64> {
        let i = pair as usize;
        Some(match dir {
            Dir::Plus => bp_ln(eng.vwap(i, Venue::Hyperliquid, false, q)?, eng.vwap(i, Venue::Lighter, true, q)?),
            Dir::Minus => bp_ln(eng.vwap(i, Venue::Lighter, false, q)?, eng.vwap(i, Venue::Hyperliquid, true, q)?),
        })
    }

    /// 一个方向的预计收益（见模块说明）
    pub(crate) fn hedge_estimate(hp: &HedgeParams, eng: &Engine, pair: u16, dir: Dir, q: Qty, hold_ms: i64, now_ms: i64) -> Option<Estimate> {
        let i = pair as usize;
        let e_open = Self::open_edge_bp(eng, pair, dir, q)?;
        let eps = eng.close_cost_bp(i, dir, q)?;
        let spread_bp = e_open - eps;
        let fees_bp = 2.0 * (eng.taker_fee_bp(i, Venue::Hyperliquid) + eng.taker_fee_bp(i, Venue::Lighter));
        let book_cost = [Venue::Hyperliquid, Venue::Lighter].iter().map(|v| {
            let mid = eng.mid(i, *v)?;
            let buy = eng.vwap(i, *v, true, q)?;
            let sell = eng.vwap(i, *v, false, q)?;
            (mid > 0.0).then_some((buy - sell) / mid * 1e4)
        }).sum::<Option<f64>>()?;
        let cost_bp = fees_bp + book_cost;
        let warmed = eng.pair_gates(i, now_ms).iter().find(|c| c.code == "WARMUP").is_some_and(|c| c.ok);
        let basis_bp = match (warmed, eng.mid(i, Venue::Hyperliquid), eng.mid(i, Venue::Lighter)) {
            (true, Some(a), Some(b)) => {
                let x = bp_ln(a, b);
                let dev = match dir {
                    Dir::Plus => x - eng.mu(i),
                    Dir::Minus => eng.mu(i) - x,
                };
                (hp.basis_weight * dev).clamp(-50.0, 50.0)
            }
            _ => 0.0,
        };
        let (fa, fb) = eng.funding_bp_h(i);
        let avg = match eng.funding_avg_bp_h(i) {
            (Some(a), Some(b)) => Some(dir_rate(dir, a, b)),
            _ => None,
        };
        let rate = conservative(dir_rate(dir, fa, fb), avg);
        let build_ms = (hold_ms as f64 * hp.build_frac) as i64;
        let (fewest, most) = settlement_bounds(now_ms, hold_ms, build_ms);
        let settlements = if rate >= 0.0 { fewest } else { most };
        let funding_bp = rate * settlements as f64;
        Some(Estimate { dir: dir.as_str().to_owned(), fees_bp, cost_bp, spread_bp, basis_bp, funding_rate_bp_h: rate, settlements, funding_bp, net_bp: spread_bp + basis_bp + funding_bp - fees_bp })
    }

    /// 开仓 / 平仓一片要吃的两边盘口前 3 档的较小者（基础币）
    fn slice_depth(eng: &Engine, pair: u16, dir: Dir, closing: bool) -> f64 {
        let i = pair as usize;
        let (sa, sb) = if closing { dir.close_sides() } else { dir.open_sides() };
        let d = |v: Venue, s: Side| eng.levels(i, v, s == Side::Buy, 3).iter().map(|(_, q)| q).sum::<f64>();
        d(Venue::Hyperliquid, sa).min(d(Venue::Lighter, sb))
    }

    /// 这一刻适不适合下一片：点差不比平时宽太多、价格没在快速移动。返回不适合的原因
    fn slice_blocker(hp: &HedgeParams, eng: &Engine, pair: u16, now_ms: i64) -> Option<String> {
        let i = pair as usize;
        for v in [Venue::Hyperliquid, Venue::Lighter] {
            let (Some(cur), Some(med)) = (eng.spread_bp(i, v), eng.spread_median_bp(i, v, now_ms, SPREAD_WINDOW_MS)) else { continue };
            let lim = (med * hp.spread_max_mult).max(med + 1.0);
            if cur > lim {
                return Some(format!("{} 点差 {cur:.1}bp 比平时（中位数 {med:.1}bp）宽太多", v.as_str()));
            }
        }
        if let Some(mv) = eng.move_bp(i, now_ms, MOVE_WINDOW_MS) {
            if mv > hp.move_max_bp {
                return Some(format!("近 1 分钟价格振幅 {mv:.1}bp 超过上限 {:.0}bp", hp.move_max_bp));
            }
        }
        None
    }

    /// 对冲模式的一个 tick（kill / 停止时的平仓由 `hedge_flatten` 处理）
    pub(crate) fn hedge_tick(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let Some(mut h) = self.hedge.take() else { return };
        // 1) 爆仓保护：只要这一轮还有仓位就跑（暂停、kill L1 / L2 时也跑）
        if h.phase.in_round() {
            self.liq_guard(&mut h, now_ms, eng, out);
        }
        match h.phase.clone() {
            Phase::Idle | Phase::Waiting { .. } | Phase::Blocked { .. } => {
                let due = match &h.phase {
                    Phase::Waiting { until_ms } | Phase::Blocked { until_ms, .. } => now_ms >= *until_ms,
                    _ => true,
                };
                // 暂停、kill、交易通道没解锁时不开新一轮
                if due && self.risk.allows_open() && self.trading_enabled && !self.flatten_now() {
                    self.hedge_select(&mut h, now_ms, eng, out);
                }
            }
            Phase::Building => self.hedge_build(&mut h, now_ms, eng, out),
            Phase::Holding => self.hedge_hold(&mut h, now_ms, eng),
            Phase::Unwinding => self.hedge_unwind(&mut h, now_ms, eng, out),
        }
        self.hedge_maybe_finish(&mut h, now_ms, eng);
        self.hedge = Some(h);
    }

    /// kill L3 以上 / 停止 Bot：平掉全部 lot（放宽容忍度），这一轮按“停止”结束
    pub(crate) fn hedge_flatten(&mut self, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let Some(mut h) = self.hedge.take() else { return };
        if let Some(r) = h.round.as_mut().filter(|_| h.phase.in_round()) {
            if r.end_reason.is_none() {
                r.end_reason = Some(if self.stop_flatten { "Bot 停止，平仓结束".into() } else { format!("kill {:?}，平仓结束", self.risk.kill()) });
            }
            r.no_more_adds = true;
            r.reduce_remaining = Qty::ZERO;
            r.reduce_active = false;
            if r.unwind_started_ms.is_none() {
                r.unwind_started_ms = Some(now_ms);
            }
            h.phase = Phase::Unwinding;
        }
        let ids: Vec<u64> = self.port.lots().filter(|l| !l.closing).map(|l| l.id).collect();
        for id in ids {
            self.start_close(id, "kill-flatten", now_ms, eng, out);
        }
        self.hedge_maybe_finish(&mut h, now_ms, eng);
        self.hedge = Some(h);
    }

    fn hedge_event(&mut self, round: u64, level: &'static str, msg: String) {
        self.events.push(TradeEvent::Hedge { round, level, msg });
    }

    fn hedge_select(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let round_seed = h.rng;
        let hold_ms = (h.uniform(h.cfg.hold_min_minutes, h.cfg.hold_max_minutes) * 60_000.0) as i64;
        let mut cands: Vec<CandidateView> = Vec::new();
        let mut picks: Vec<(u16, Sizing, Estimate, f64)> = Vec::new();
        let frozen = self.rt.get(&LANE).is_some_and(|r| r.frozen);
        // 轮次间应当空仓。已映射标的上的手工持仓也属于外部持仓，不能只查“未映射市场”。
        // 统一账户的现货 hold 汇总所有共用抵押品的 DEX。轮次间本 Bot 已空仓，
        // 此时仍有保证金占用，说明账户上还有别的仓位或挂单，不能按完整权益计算新轮次。
        let hl_unattributed_margin = self.port.lot_count() == 0
            && self.rt.get(&LANE).is_some_and(|r| r.margin_a.margin_used_usd > 1.0)
            && (0..eng.pair_count()).any(|p| eng.pair_enabled(p) && !eng.pair_meta(p).hl_main_dex);
        let foreign_hl = hl_unattributed_margin || self.hl_external_positions || (0..eng.pair_count() as u16).any(|p| {
            self.port.pos(LANE, Venue::Hyperliquid, p).0 != self.port.expected_pos_from_lots(LANE, Venue::Hyperliquid, p)
        });
        let foreign_lt = self.lighter_external_positions || (0..eng.pair_count() as u16).any(|p| {
            self.port.pos(LANE, Venue::Lighter, p).0 != self.port.expected_pos_from_lots(LANE, Venue::Lighter, p)
        });
        for pair in 0..eng.pair_count() as u16 {
            let i = pair as usize;
            if !eng.pair_enabled(i) {
                continue;
            }
            let symbol = eng.symbol(i).to_string();
            let mut cv = CandidateView { pair, symbol, ok: false, note: String::new(), sizing: None, est: None };
            let fails = eng.hedge_gate_failures(i, now_ms);
            if self.risk.pair_disabled(pair) {
                cv.note = "被风控停用".into();
            } else if foreign_hl || foreign_lt {
                cv.note = if foreign_hl { "Hyperliquid 全仓账户有外部仓位或保证金占用" } else { "Lighter 全仓账户有不属于此 Bot 的持仓" }.into();
            } else if frozen || self.guard.is_frozen(LANE, pair) {
                cv.note = "冻结中".into();
            } else if !fails.is_empty() {
                cv.note = format!("数据检查没过：{}", fails.iter().map(|c| c.code).collect::<Vec<_>>().join("、"));
            } else if !self.pair_flat(eng, pair, now_ms) {
                cv.note = "这个标的上还有仓位或在途订单".into();
            } else {
                match self.hedge_sizing(&h.cfg, &h.hp, eng, pair) {
                    Err(e) => cv.note = e,
                    Ok(sz) => {
                        let depth_q = floor_step(h.hp.slice_depth_frac * Self::slice_depth(eng, pair, Dir::Plus, false).min(Self::slice_depth(eng, pair, Dir::Minus, false)), eng.qty_step(i));
                        if depth_q < sz.min_qty {
                            cv.note = format!("盘口前 3 档的 20% 深度 {} 小于最小下单量 {}", depth_q, sz.min_qty);
                            cv.sizing = Some(sz);
                            cands.push(cv);
                            continue;
                        }
                        let q = Qty(sz.qty_q.0.min(depth_q.0));
                        // 预计收益一样（比如这一轮跨不过整点，资金费不进账）时，取资金费有利的方向：推迟平仓时它才有用
                        let best = Dir::ALL
                            .iter()
                            .filter_map(|d| Self::hedge_estimate(&h.hp, eng, pair, *d, q, hold_ms, now_ms))
                            .max_by(|a, b| (a.net_bp, a.funding_rate_bp_h).partial_cmp(&(b.net_bp, b.funding_rate_bp_h)).unwrap_or(std::cmp::Ordering::Equal));
                        match best {
                            None => cv.note = "盘口深度不够算出成交价".into(),
                            Some(est) => {
                                let dir = if est.dir == "+" { Dir::Plus } else { Dir::Minus };
                                if est.cost_bp > h.hp.cost_cap_bp {
                                    cv.note = format!("预计成本 {:.1}bp 超过每轮上限 {:.0}bp", est.cost_bp, h.hp.cost_cap_bp);
                                } else if let Some(edge) = Self::open_edge_bp(eng, pair, dir, q) {
                                    cv.ok = true;
                                    cv.note = format!("预计每轮 {:+.1}bp", est.net_bp);
                                    picks.push((pair, sz.clone(), est.clone(), edge));
                                }
                                cv.est = Some(est);
                            }
                        }
                        cv.sizing = Some(sz);
                    }
                }
            }
            cands.push(cv);
        }
        h.candidates = cands;
        // 换标的：排除上一轮的，只剩它一个时允许重复
        let pool: Vec<usize> = {
            let others: Vec<usize> = picks.iter().enumerate().filter(|(_, p)| Some(p.0) != h.last_pair).map(|(k, _)| k).collect();
            if others.is_empty() { (0..picks.len()).collect() } else { others }
        };
        if pool.is_empty() {
            let reason = if h.candidates.is_empty() {
                "没有启用的标的".to_string()
            } else {
                h.candidates.iter().map(|c| format!("{}：{}", c.symbol, c.note)).collect::<Vec<_>>().join("；")
            };
            // 只是行情还没到（刚启动、刚重连）：几秒后就再看，不用等满重试间隔
            let only_data = !h.candidates.is_empty() && h.candidates.iter().all(|c| c.note.starts_with("数据检查没过") || c.note.starts_with("还没"));
            let retry_s = if only_data { h.hp.retry_s.min(5.0) } else { h.hp.retry_s };
            let changed = !matches!(&h.phase, Phase::Blocked { reason: r, .. } if *r == reason);
            if changed {
                self.hedge_event(0, "warn", format!("选不出能开的标的，{retry_s:.0} 秒后再试：{reason}"));
                if foreign_lt {
                    self.events.push(TradeEvent::Alert { level: "P2", msg: "Lighter 全仓账户有不属于此 Bot 的持仓，停止开启新轮次".into() });
                }
                if foreign_hl {
                    self.events.push(TradeEvent::Alert { level: "P2", msg: "Hyperliquid 全仓账户有外部仓位或保证金占用，停止开启新轮次".into() });
                }
            }
            h.phase = Phase::Blocked { until_ms: now_ms + (retry_s * 1000.0) as i64, reason };
            return;
        }
        let k = pool[(h.rand() % pool.len() as u64) as usize];
        let (pair, sz, est, edge) = picks.swap_remove(k);
        let dir = if est.dir == "+" { Dir::Plus } else { Dir::Minus };
        let no = h.next_no;
        h.next_no += 1;
        h.last_pair = Some(pair);
        self.leverage_ready.remove(&(Venue::Hyperliquid, pair));
        self.leverage_ready.remove(&(Venue::Lighter, pair));
        out.push(Command::SetLeverage { lane: LANE, venue: Venue::Hyperliquid, pair, leverage: sz.lev_hl, round: no });
        out.push(Command::SetLeverage { lane: LANE, venue: Venue::Lighter, pair, leverage: sz.lev_lt, round: no });
        let symbol = eng.symbol(pair as usize).to_string();
        let build_ms = (hold_ms as f64 * h.hp.build_frac) as i64;
        self.hedge_event(
            no,
            "info",
            format!(
                "第 {no} 轮：{symbol}，{}，每腿约 ${:.0}（数量 {}，受{}限制），杠杆 Hyperliquid {}x / Lighter {}x（{}），计划持有 {:.0} 分钟；预计 {:+.1}bp（手续费 −{:.1}、点差 {:+.1}、价差偏离 {:+.1}、资金费 {:+.1} × {} 次结算）",
                if dir == Dir::Plus { "空 Hyperliquid / 多 Lighter" } else { "多 Hyperliquid / 空 Lighter" },
                sz.leg_usd,
                sz.qty_q,
                sz.usd_note,
                sz.lev_hl,
                sz.lev_lt,
                sz.lev_note,
                hold_ms as f64 / 60_000.0,
                est.net_bp,
                est.fees_bp,
                est.spread_bp,
                est.basis_bp,
                est.funding_rate_bp_h,
                est.settlements,
            ),
        );
        h.round = Some(Round {
            no,
            random_seed: round_seed,
            pair,
            symbol,
            dir,
            lev_hl: sz.lev_hl,
            lev_lt: sz.lev_lt,
            target_qty: sz.qty_q,
            min_qty: sz.min_qty,
            target_usd: sz.leg_usd,
            hold_ms,
            started_ms: now_ms,
            build_deadline_ms: now_ms + build_ms.max(1_000),
            built_ms: None,
            close_due_ms: None,
            original_due_ms: None,
            deferred: false,
            unwind_started_ms: None,
            unwind_deadline_ms: None,
            close_reason: "hedge-due".into(),
            entry_edge_bp: edge,
            est,
            no_more_adds: false,
            warned: false,
            liq_unknown_since_ms: None,
            emergency: false,
            reduce_active: false,
            reissue_leverage: false,
            reduce_steps: 0,
            reduce_remaining: Qty::ZERO,
            no_improve: 0,
            last_reduce_ms: 0,
            dist_at_reduce: None,
            min_dist: None,
            peak_qty: Qty::ZERO,
            slices: 0,
            // 设杠杆的命令先走一会儿
            next_slice_ms: now_ms + 1000,
            wait_reason: None,
            volume_usd: 0.0,
            fees_usd: 0.0,
            funding_usd: 0.0,
            net_usd: 0.0,
            end_reason: None,
        });
        h.phase = Phase::Building;
    }

    fn start_holding(&mut self, h: &mut HedgePlanner, now_ms: i64, why: &str) {
        let Some(r) = h.round.as_mut() else { return };
        r.built_ms = Some(now_ms);
        let due = now_ms + r.hold_ms;
        r.close_due_ms = Some(due);
        r.original_due_ms = Some(due);
        let (no, held, target, slices) = (r.no, self.hedge_lots_qty(r.pair), r.target_qty, r.slices);
        h.phase = Phase::Holding;
        self.hedge_event(no, "info", format!("建仓结束（{why}）：{held} / {target}，{slices} 片；开始持有 {:.0} 分钟", h.round.as_ref().map_or(0.0, |r| r.hold_ms as f64 / 60_000.0)));
    }

    fn start_unwind(&mut self, h: &mut HedgePlanner, now_ms: i64, reason: &'static str, why: String) {
        let Some(r) = h.round.as_mut() else { return };
        r.no_more_adds = true;
        r.reduce_remaining = Qty::ZERO;
        r.reduce_active = false;
        r.close_reason = reason.into();
        r.unwind_started_ms.get_or_insert(now_ms);
        r.unwind_deadline_ms.get_or_insert(now_ms + (h.hp.unwind_max_min * 60_000.0) as i64);
        if r.end_reason.is_none() {
            r.end_reason = Some(why.clone());
        }
        r.next_slice_ms = now_ms;
        let no = r.no;
        h.phase = Phase::Unwinding;
        self.hedge_event(no, "info", format!("开始平仓：{why}"));
    }

    fn hedge_build(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let Some(r) = h.round.clone() else { return };
        let pair = r.pair;
        let i = pair as usize;
        let held = self.hedge_lots_qty(pair);
        if let Some(x) = h.round.as_mut() {
            x.peak_qty = Qty(x.peak_qty.0.max(held.0));
        }
        let remaining = Qty(r.target_qty.0 - held.0);
        let done = r.no_more_adds || remaining < r.min_qty || now_ms >= r.build_deadline_ms;
        if done {
            if self.exec.busy(LANE, pair) || self.guard.exposed(LANE, pair) {
                return; // 等在途的一片落地
            }
            if held < r.min_qty {
                if now_ms >= r.build_deadline_ms || r.no_more_adds {
                    let why = if r.no_more_adds { r.end_reason.as_deref().unwrap_or("风控不让加仓") } else { "建仓时间用完" };
                    self.start_unwind(h, now_ms, "hedge-due", format!("{why}，一片都没建成"));
                }
                return;
            }
            let why = if remaining < r.min_qty { "建满".to_string() } else if r.no_more_adds { r.end_reason.clone().unwrap_or_else(|| "风控不让再加".into()) } else { "建仓时间用完，按已建的量持有".to_string() };
            self.start_holding(h, now_ms, &why);
            return;
        }
        let set_wait = |h: &mut HedgePlanner, why: Option<String>, next: i64| {
            if let Some(x) = h.round.as_mut() {
                x.wait_reason = why;
                x.next_slice_ms = next;
            }
        };
        if !self.risk.allows_open() || !self.trading_enabled {
            set_wait(h, Some("暂停 / kill 中，不加仓".into()), now_ms + 1000);
            return;
        }
        if r.lev_hl as f64 > self.risk.limits.max_leg_leverage || r.lev_lt as f64 > self.risk.limits.max_leg_leverage {
            if let Some(x) = h.round.as_mut() {
                x.no_more_adds = true;
                x.end_reason = Some("全局每腿杠杆上限收紧".into());
            }
            self.events.push(TradeEvent::Alert { level: "P1", msg: format!("跨所对冲第 {} 轮：实际杠杆 {}x 超过新的全局上限 {:.1}x，停止加仓", r.no, r.lev_hl.max(r.lev_lt), self.risk.limits.max_leg_leverage) });
            return;
        }
        if r.reissue_leverage {
            out.push(Command::SetLeverage { lane: LANE, venue: Venue::Hyperliquid, pair, leverage: r.lev_hl, round: r.no });
            out.push(Command::SetLeverage { lane: LANE, venue: Venue::Lighter, pair, leverage: r.lev_lt, round: r.no });
            if let Some(x) = h.round.as_mut() { x.reissue_leverage = false; }
            set_wait(h, Some("恢复后重新确认两所杠杆".into()), now_ms + 1000);
            return;
        }
        if r.liq_unknown_since_ms.is_some() {
            set_wait(h, Some("等待两所爆仓距离刷新".into()), now_ms + 1000);
            return;
        }
        if self.leverage_ready.get(&(Venue::Hyperliquid, pair)) != Some(&(r.lev_hl, r.no))
            || self.leverage_ready.get(&(Venue::Lighter, pair)) != Some(&(r.lev_lt, r.no)) {
            set_wait(h, Some("等待两所确认本轮杠杆".into()), now_ms + 1000);
            return;
        }
        if now_ms < r.next_slice_ms || self.exec.busy(LANE, pair) || self.guard.exposed(LANE, pair) {
            return;
        }
        if let Some(why) = Self::slice_blocker(&h.hp, eng, pair, now_ms) {
            set_wait(h, Some(why), now_ms + 1000);
            return;
        }
        let step = eng.qty_step(i);
        let depth = floor_step(h.hp.slice_depth_frac * Self::slice_depth(eng, pair, r.dir, false), step);
        if depth < r.min_qty {
            set_wait(h, Some("盘口前 3 档的 20% 深度低于最小下单量".into()), now_ms + 1000);
            return;
        }
        let mut q = Qty(remaining.0.min(depth.0));
        // 剩下的不够再分一片就一起吃掉，免得留个零头
        if remaining.0 - q.0 < r.min_qty.0 && remaining <= depth {
            q = remaining;
        }
        q = crate::decide::capped_qty(&self.p, eng, pair, q, self.bot_order_room(eng));
        if q < r.min_qty {
            set_wait(h, Some("Bot 单笔金额或单边总仓位剩余额度不足最小下单量".into()), now_ms + 1000);
            return;
        }
        let Some(edge) = Self::open_edge_bp(eng, pair, r.dir, q) else {
            set_wait(h, Some("盘口深度不够这一片".into()), now_ms + 1000);
            return;
        };
        if edge < r.entry_edge_bp - h.hp.basis_drift_max_bp {
            set_wait(h, Some(format!("跨所价差比选标的时差了 {:.1}bp（上限 {:.0}bp）", r.entry_edge_bp - edge, h.hp.basis_drift_max_bp)), now_ms + 1000);
            return;
        }
        let px = eng.mid(i, Venue::Hyperliquid).unwrap_or(0.0);
        let rt = &self.rt[&LANE];
        let ctx = OpenCtx {
            lane: LANE,
            pair,
            dir: r.dir,
            add_notional_usd: q.to_f64() * px,
            pair_notional_usd: self.port.notional_usd(Some(LANE), Some(pair)) + self.inflight_open_notional_usd(eng, Some(LANE), Some(pair)),
            total_notional_usd: self.port.notional_usd(None, None) + self.inflight_open_notional_usd(eng, None, None),
            net_delta_after_usd: self.global_net_delta_usd(eng),
            lane_notional_after_usd: self.port.notional_usd(Some(LANE), None) + self.inflight_open_notional_usd(eng, Some(LANE), None) + q.to_f64() * px,
            margin_a: rt.margin_a.clone(),
            margin_b: rt.margin_b.clone(),
            margin_leverage: Some(f64::from(r.lev_hl.min(r.lev_lt))),
        };
        if let Err(e) = self.risk.can_open(&ctx) {
            set_wait(h, Some(format!("风控：{e}")), now_ms + 2000);
            return;
        }
        let margin_room = margin_room_usd(&rt.margin_a, r.lev_hl, self.risk.limits.margin_no_open)
            .min(margin_room_usd(&rt.margin_b, r.lev_lt, self.risk.limits.margin_no_open));
        if ctx.add_notional_usd > margin_room + 1e-6 {
            set_wait(h, Some("风控：按实际杠杆计算，开仓后保证金占用会超过上限".into()), now_ms + 2000);
            return;
        }
        let Some(lane) = self.lane(LANE).cloned() else { return };
        let first = decide::pick_first(&lane, eng, pair, r.dir, false, &self.p);
        let second = other(first);
        let (sa, sb) = r.dir.open_sides();
        let (sf, ss) = if first == Venue::Hyperliquid { (sa, sb) } else { (sb, sa) };
        let Some(other_vwap) = eng.vwap(i, second, ss == Side::Buy, q) else { return };
        // 第一腿的限价：这一片的可成交价差最多比现在差 `slice_tol_bp`（见 `first_leg_limit`：μ 取 0、阈值取现在的价差）
        let lim = first_leg_limit(r.dir, first, other_vwap, 0.0, edge, h.hp.slice_tol_bp);
        let first_limit = EngQuotes(eng).rule(pair, first).round(lim, sf);
        let spec = IntentSpec { lane: LANE, pair, dir: r.dir, kind: IntentKind::Open { layer: 0, expected_margin_bp: 0.0, mu_bp: eng.mu(i) }, qty: q, first, first_limit, mode: ExecMode::Taker };
        let gap = h.hp.slice_gap_s + h.uniform(0.0, h.hp.slice_jitter_s);
        if self.start_intent(spec, now_ms, None, None, out) {
            if let Some(x) = h.round.as_mut() {
                x.slices += 1;
                x.wait_reason = None;
                x.next_slice_ms = now_ms + (gap * 1000.0) as i64;
            }
        } else {
            set_wait(h, Some("请求额度不够，稍后再下".into()), now_ms + 1000);
        }
    }

    fn hedge_hold(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine) {
        let Some(r) = h.round.clone() else { return };
        let i = r.pair as usize;
        let (fa, fb) = eng.funding_bp_h(i);
        let rate = dir_rate(r.dir, fa, fb);
        let to_hour_min = (HOUR_MS - now_ms.rem_euclid(HOUR_MS)) as f64 / 60_000.0;
        let next_hour = now_ms.div_euclid(HOUR_MS) * HOUR_MS + HOUR_MS;
        // 提前平：费差翻成不利，而且快到整点了——赶在结算之前平掉
        if r.est.funding_rate_bp_h >= 0.0 && rate <= -h.hp.early_exit_bp_h && to_hour_min <= h.hp.defer_window_min {
            self.start_unwind(h, now_ms, "hedge-funding", format!("资金费转为不利（{rate:+.2}bp/h），赶在 {:.0} 分钟后的整点结算前平仓", to_hour_min));
            return;
        }
        let Some(due) = r.close_due_ms else { return };
        if now_ms < due {
            return;
        }
        let original = r.original_due_ms.unwrap_or(due);
        let deferred_due = next_hour + 60_000;
        if !r.deferred && rate >= h.hp.defer_min_bp_h && to_hour_min <= h.hp.defer_window_min && (deferred_due - original) as f64 <= h.hp.defer_max_min * 60_000.0 {
            if let Some(x) = h.round.as_mut() {
                x.deferred = true;
                x.close_due_ms = Some(deferred_due);
            }
            self.hedge_event(r.no, "info", format!("持有时间到了，但 {to_hour_min:.0} 分钟后的整点结算对这一轮有利（{rate:+.2}bp/h）：推迟到结算之后再平"));
            return;
        }
        self.start_unwind(h, now_ms, "hedge-due", "持有时间到".into());
    }

    fn hedge_unwind(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let Some(r) = h.round.clone() else { return };
        let pair = r.pair;
        if now_ms < r.next_slice_ms || self.exec.busy(LANE, pair) || self.guard.exposed(LANE, pair) {
            return;
        }
        let Some(lot) = self.port.lots().filter(|l| l.pair == pair && !l.closing).max_by_key(|l| l.qty.0).cloned() else { return };
        let urgent = r.emergency || r.unwind_deadline_ms.is_some_and(|d| now_ms >= d);
        let set_wait = |h: &mut HedgePlanner, why: Option<String>, next: i64| {
            if let Some(x) = h.round.as_mut() {
                x.wait_reason = why;
                x.next_slice_ms = next;
            }
        };
        if urgent {
            let reason = if r.emergency { "hedge-emergency" } else { "hedge-timeout" };
            self.start_close_qty(lot.id, reason, None, self.p.close_tol_urgent_bp, now_ms, eng, out);
            set_wait(h, None, now_ms + 500);
            return;
        }
        if let Some(why) = Self::slice_blocker(&h.hp, eng, pair, now_ms) {
            set_wait(h, Some(why), now_ms + 1000);
            return;
        }
        let step = eng.qty_step(pair as usize);
        let depth = floor_step(h.hp.slice_depth_frac * Self::slice_depth(eng, pair, lot.dir, true), step);
        if depth < r.min_qty && lot.qty > depth {
            set_wait(h, Some("盘口前 3 档的 20% 深度低于最小平仓量".into()), now_ms + 1000);
            return;
        }
        let mut q = Qty(lot.qty.0.min(depth.0));
        if lot.qty.0 - q.0 < r.min_qty.0 && lot.qty <= depth {
            q = lot.qty;
        }
        let reason = match r.close_reason.as_str() {
            "hedge-funding" => "hedge-funding",
            "hedge-emergency" => "hedge-emergency",
            "hedge-timeout" => "hedge-timeout",
            _ => "hedge-due",
        };
        self.start_close_qty(lot.id, reason, Some(q), h.hp.slice_tol_bp, now_ms, eng, out);
        let gap = h.hp.slice_gap_s + h.uniform(0.0, h.hp.slice_jitter_s);
        set_wait(h, None, now_ms + (gap * 1000.0) as i64);
    }

    /// 一条腿的爆仓价和标记价：交易所给了就用，没给按开仓均价自己估
    fn leg_liq(&self, r: &Round, venue: Venue, eng: &Engine) -> (Option<f64>, Option<f64>) {
        let i = r.pair as usize;
        let mark = eng.mark(i, venue);
        if let Some(px) = self.liq.get(&(LANE, venue, r.pair)).copied().flatten().filter(|px| px.is_finite() && *px > 0.0) {
            return (Some(px), mark);
        }
        let lots: Vec<_> = self.port.lots().filter(|l| l.pair == r.pair).collect();
        let q: f64 = lots.iter().map(|l| l.qty.to_f64()).sum();
        if q <= 0.0 {
            return (None, mark);
        }
        let entry = lots.iter().map(|l| l.qty.to_f64() * if venue == Venue::Hyperliquid { l.px_a_open } else { l.px_b_open }).sum::<f64>() / q;
        let meta = eng.pair_meta(i);
        // 这条腿在这一所是多还是空：Plus 空 A 多 B
        let long = matches!((r.dir, venue), (Dir::Plus, Venue::Lighter) | (Dir::Minus, Venue::Hyperliquid));
        let hl_cross = !meta.hl_main_dex && meta.hl_cross_supported;
        let est = if venue == Venue::Hyperliquid && !hl_cross {
            let mmr = meta.hl_mmr.unwrap_or(0.0);
            let inv_l = 1.0 / r.lev_hl.max(1) as f64;
            if long { entry * (1.0 - inv_l) / (1.0 - mmr) } else { entry * (1.0 + inv_l) / (1.0 + mmr) }
        } else {
            let (Some(m), eq) = (mark, if venue == Venue::Hyperliquid { self.rt[&LANE].margin_a.equity_usd } else { self.rt[&LANE].margin_b.equity_usd }) else { return (None, mark) };
            if !eq.is_finite() || eq <= 0.0 { return (None, mark); }
            let mmr = if venue == Venue::Hyperliquid { meta.hl_mmr.unwrap_or(0.0) } else { meta.lighter_mmr.unwrap_or(0.0) };
            let z = if long { q } else { -q };
            let c = eq - z * (m - entry);
            (-c + z * entry) / (z - mmr * z.abs())
        };
        let liq = if est.is_finite() && est > 0.0 { Some(est) }
            else if est.is_finite() && est <= 0.0 && long { Some(0.0) }
            else { None };
        (liq, mark)
    }

    fn leg_dist(&self, r: &Round, venue: Venue, eng: &Engine) -> Option<f64> {
        match self.leg_liq(r, venue, eng) {
            (Some(liq), Some(m)) => {
                let long = matches!((r.dir, venue), (Dir::Plus, Venue::Lighter) | (Dir::Minus, Venue::Hyperliquid));
                liq_distance(m, liq, long)
            }
            _ => None,
        }
    }

    /// 爆仓保护（见模块说明）
    fn liq_guard(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine, out: &mut Vec<Command>) {
        let Some(r) = h.round.clone() else { return };
        if r.emergency || self.hedge_lots_qty(r.pair).0 == 0 {
            return;
        }
        let d = [self.leg_dist(&r, Venue::Hyperliquid, eng), self.leg_dist(&r, Venue::Lighter, eng)];
        if d.iter().any(Option::is_none) {
            let since = r.liq_unknown_since_ms.unwrap_or(now_ms);
            if let Some(x) = h.round.as_mut() { x.liq_unknown_since_ms = Some(since); }
            // 第一片刚成交时两所的持仓 / 保证金快照可能相差数秒；给真实网关一次刷新机会。
            if now_ms - since >= 3_000 && !self.exec.busy(LANE, r.pair) && !self.guard.exposed(LANE, r.pair) && !r.no_more_adds {
                if let Some(x) = h.round.as_mut() { x.no_more_adds = true; }
                self.events.push(TradeEvent::Alert { level: "P1", msg: format!("跨所对冲第 {} 轮（{}）：无法取得或估算两条腿的爆仓距离，停止加仓", r.no, r.symbol) });
            }
        } else if let Some(x) = h.round.as_mut() {
            x.liq_unknown_since_ms = None;
        }
        let Some(dmin) = d.iter().flatten().copied().reduce(f64::min) else { return };
        if let Some(x) = h.round.as_mut() {
            x.min_dist = Some(x.min_dist.map_or(dmin, |m| m.min(dmin)));
        }
        let thr = h.cfg.liq_threshold_pct / 100.0;
        if let Some(x) = h.round.as_mut() { x.reduce_active = dmin < thr || r.reduce_remaining.0 > 0; }
        let which = if d[0].is_some_and(|x| x <= dmin + 1e-12) { "Hyperliquid" } else { "Lighter" };
        let emergency = |t: &mut Trader, h: &mut HedgePlanner, why: String| {
            if let Some(x) = h.round.as_mut() {
                x.emergency = true;
                x.no_more_adds = true;
                x.end_reason = Some(why.clone());
            }
            t.events.push(TradeEvent::Alert { level: "P0", msg: format!("跨所对冲第 {} 轮（{}）：{why}，整轮平仓", r.no, r.symbol) });
            t.start_unwind(h, now_ms, "hedge-emergency", why);
        };
        if dmin < h.hp.emergency_mult * thr {
            emergency(self, h, format!("{which} 离爆仓只剩 {:.2}%（整轮平仓线 {:.2}%）", pct(dmin), pct(h.hp.emergency_mult * thr)));
            return;
        }
        if dmin < thr || r.reduce_remaining.0 > 0 {
            if matches!(h.phase, Phase::Building) {
                if let Some(x) = h.round.as_mut() {
                    x.no_more_adds = true;
                }
            }
            if (r.reduce_remaining.0 == 0 && now_ms - r.last_reduce_ms < (h.hp.reduce_recheck_s * 1000.0) as i64)
                || self.exec.busy(LANE, r.pair) || self.guard.exposed(LANE, r.pair) {
                return;
            }
            let remaining = if r.reduce_remaining.0 > 0 {
                r.reduce_remaining
            } else {
                let no_improve = if r.reduce_steps > 0 && r.dist_at_reduce.is_some_and(|prev| dmin <= prev + 1e-5) { r.no_improve + 1 } else { 0 };
                if no_improve >= h.hp.reduce_max_steps {
                    emergency(self, h, format!("连续减仓 {no_improve} 次，{which} 离爆仓的距离（{:.2}%）都没改善", pct(dmin)));
                    return;
                }
                let total = self.hedge_lots_qty(r.pair);
                let step = eng.qty_step(r.pair as usize);
                let q = Qty(floor_step(total.to_f64() * h.hp.reduce_step_frac, step).0.max(r.min_qty.0).min(total.0));
                if r.reduce_steps == 0 {
                    self.events.push(TradeEvent::Alert { level: "P1", msg: format!("跨所对冲第 {} 轮（{}）：{which} 离爆仓 {:.2}% 低于阈值 {:.1}%，两腿等比减仓", r.no, r.symbol, pct(dmin), h.cfg.liq_threshold_pct) });
                }
                if let Some(x) = h.round.as_mut() {
                    x.reduce_remaining = q;
                    x.no_improve = no_improve;
                    x.dist_at_reduce = Some(dmin);
                    x.no_more_adds = true;
                }
                self.hedge_event(r.no, "warn", format!("{which} 离爆仓 {:.2}%：第 {} 次减仓目标 {q}（当前 {total} 的 {:.0}%）", pct(dmin), r.reduce_steps + 1, h.hp.reduce_step_frac * 100.0));
                q
            };
            let Some(lot) = self.port.lots().filter(|l| l.pair == r.pair && !l.closing).max_by_key(|l| l.qty.0).cloned() else { return };
            let mut q = Qty(remaining.0.min(lot.qty.0));
            if lot.qty.0 - q.0.min(lot.qty.0) < r.min_qty.0 {
                q = lot.qty;
            }
            if self.start_close_qty(lot.id, "hedge-reduce", Some(q), self.p.close_tol_urgent_bp, now_ms, eng, out) {
                self.hedge_event(r.no, "warn", format!("第 {} 次减仓：本片 {q}，目标尚余 {remaining}", r.reduce_steps + 1));
            }
            return;
        }
        if dmin < h.hp.warn_mult * thr && !r.warned {
            if let Some(x) = h.round.as_mut() {
                x.warned = true;
                x.no_more_adds = true;
            }
            self.hedge_event(r.no, "warn", format!("{which} 离爆仓 {:.2}%，低于预警线 {:.1}%：这一轮不再加仓", pct(dmin), pct(h.hp.warn_mult * thr)));
        }
    }

    /// 这一轮的仓位都没了、也没有在途的东西 → 结束这一轮，抽等待时间
    fn hedge_maybe_finish(&mut self, h: &mut HedgePlanner, now_ms: i64, eng: &Engine) {
        if !h.phase.in_round() {
            return;
        }
        let Some(r) = h.round.clone() else { return };
        if !self.pair_flat(eng, r.pair, now_ms) {
            return;
        }
        // 建仓阶段还没开出第一片（或者在途的一片没成交）不算结束；持有 / 平仓阶段仓位没了就是结束
        if matches!(h.phase, Phase::Building) && r.peak_qty.0 == 0 && now_ms < r.build_deadline_ms && !r.no_more_adds {
            return;
        }
        let end_reason = r.end_reason.clone().unwrap_or_else(|| if matches!(h.phase, Phase::Unwinding) { "平仓完成".into() } else { "仓位已经没了（可能被交易所强平，或被对账平账）".into() });
        let wait_min = h.uniform(h.cfg.wait_min_minutes, h.cfg.wait_max_minutes);
        let rec = RoundRecord {
            no: r.no,
            random_seed: r.random_seed,
            pair: r.pair,
            symbol: r.symbol.clone(),
            dir: r.dir.as_str().into(),
            lev_hl: r.lev_hl,
            lev_lt: r.lev_lt,
            target_qty: r.target_qty.to_f64(),
            peak_qty: r.peak_qty.to_f64(),
            target_usd: r.target_usd,
            hold_planned_min: r.hold_ms as f64 / 60_000.0,
            wait_planned_min: wait_min,
            deferred: r.deferred,
            started_ms: r.started_ms,
            built_ms: r.built_ms,
            close_due_ms: r.close_due_ms,
            unwind_started_ms: r.unwind_started_ms,
            ended_ms: now_ms,
            end_reason: end_reason.clone(),
            est_net_bp: r.est.net_bp,
            est_funding_bp: r.est.funding_bp,
            volume_usd: r.volume_usd,
            fees_usd: r.fees_usd,
            funding_usd: r.funding_usd,
            net_usd: r.net_usd,
            min_dist_pct: r.min_dist.map(pct),
            reduce_steps: r.reduce_steps,
            slices: r.slices,
        };
        self.hedge_event(r.no, "info", format!("第 {} 轮结束（{end_reason}）：成交量 ${:.0}，手续费 ${:.2}，资金费 ${:+.2}，净 ${:+.2}；{wait_min:.0} 分钟后开下一轮", r.no, r.volume_usd, r.fees_usd, r.funding_usd, r.net_usd));
        self.events.push(TradeEvent::RoundEnded { record: rec });
        h.rounds_done += 1;
        h.round = None;
        h.phase = Phase::Waiting { until_ms: now_ms + (wait_min * 60_000.0) as i64 };
    }

    /// 成交计入这一轮（成交量、手续费）
    pub(crate) fn hedge_on_fill(&mut self, pair: u16, qty: f64, px: f64, fee_usd: f64) {
        if let Some(r) = self.hedge.as_mut().and_then(|h| h.round.as_mut()).filter(|r| r.pair == pair) {
            r.volume_usd += qty * px;
            r.fees_usd += fee_usd;
        }
    }
    /// 已平 lot / 回滚盈亏计入这一轮（`notional` = 这个 lot 的开仓名义额，用来把资金费换成美元）
    pub(crate) fn hedge_on_closed(&mut self, pair: u16, net_usd: f64, funding_bp: f64, notional: f64) {
        if let Some(r) = self.hedge.as_mut().and_then(|h| h.round.as_mut()).filter(|r| r.pair == pair) {
            r.net_usd += net_usd;
            r.funding_usd += funding_bp / 1e4 * notional;
        }
    }
    /// 一片紧急减仓完成后扣除本次 25% 目标；多个 lot 可以串行完成同一次减仓。
    pub(crate) fn hedge_on_reduce_fill(&mut self, pair: u16, qty: Qty, now_ms: i64) {
        if let Some(r) = self.hedge.as_mut().and_then(|h| h.round.as_mut()).filter(|r| r.pair == pair && r.reduce_remaining.0 > 0) {
            r.reduce_remaining = Qty((r.reduce_remaining.0 - qty.0).max(0));
            if r.reduce_remaining.0 == 0 {
                r.reduce_steps += 1;
                r.last_reduce_ms = now_ms;
            }
        }
    }

    /// 界面用的对冲状态
    pub fn hedge_view(&self, eng: &Engine, now_ms: i64) -> Option<HedgeView> {
        let h = self.hedge.as_ref()?;
        let (until_ms, blocked_reason) = match &h.phase {
            Phase::Waiting { until_ms } => (Some(*until_ms), None),
            Phase::Blocked { until_ms, reason } => (Some(*until_ms), Some(reason.clone())),
            _ => (None, None),
        };
        let round = h.round.as_ref().filter(|_| h.phase.in_round()).map(|r| {
            let (liq_hl, mark_hl) = self.leg_liq(r, Venue::Hyperliquid, eng);
            let (liq_lt, mark_lt) = self.leg_liq(r, Venue::Lighter, eng);
            let open_funding: f64 = self.port.lots().filter(|l| l.pair == r.pair).map(|l| l.funding_bp / 1e4 * l.notional_open_usd).sum();
            RoundView {
                no: r.no,
                pair: r.pair,
                symbol: r.symbol.clone(),
                dir: r.dir.as_str(),
                phase: if r.reduce_active { "reducing" } else { h.phase.as_str() },
                lev_hl: r.lev_hl,
                lev_lt: r.lev_lt,
                target_qty: r.target_qty.to_f64(),
                held_qty: self.hedge_lots_qty(r.pair).to_f64(),
                target_usd: r.target_usd,
                hold_planned_min: r.hold_ms as f64 / 60_000.0,
                started_ms: r.started_ms,
                build_deadline_ms: r.build_deadline_ms,
                built_ms: r.built_ms,
                close_due_ms: r.close_due_ms,
                deferred: r.deferred,
                unwind_started_ms: r.unwind_started_ms,
                unwind_deadline_ms: r.unwind_deadline_ms,
                liq_hl,
                liq_lt,
                mark_hl,
                mark_lt,
                dist_hl_pct: self.leg_dist(r, Venue::Hyperliquid, eng).map(pct),
                dist_lt_pct: self.leg_dist(r, Venue::Lighter, eng).map(pct),
                min_dist_pct: r.min_dist.map(pct),
                est: r.est.clone(),
                volume_usd: r.volume_usd,
                fees_usd: r.fees_usd,
                funding_usd: r.funding_usd + open_funding,
                realized_usd: r.net_usd,
                no_more_adds: r.no_more_adds,
                warned: r.warned,
                emergency: r.emergency,
                reduce_steps: r.reduce_steps,
                slices: r.slices,
                wait_reason: r.wait_reason.clone(),
                micro: eng.micro_view(r.pair as usize, now_ms),
            }
        });
        Some(HedgeView { phase: h.phase.as_str(), until_ms, blocked_reason, round, rounds_done: h.rounds_done, candidates: h.candidates.clone(), cfg: h.cfg.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conservative_funding_takes_the_smaller_same_sign_rate_and_zero_on_disagreement() {
        assert_eq!(conservative(1.0, Some(0.4)), 0.4);
        assert_eq!(conservative(0.3, Some(0.9)), 0.3);
        assert_eq!(conservative(-1.0, Some(-0.2)), -0.2);
        assert_eq!(conservative(1.0, Some(-0.5)), 0.0, "当前和平均方向相反：不指望它");
        assert_eq!(conservative(0.7, None), 0.7, "没有平均值时只能用当前的");
        assert!((dir_rate(Dir::Plus, 0.7, 0.2) - 0.5).abs() < 1e-12, "空 A 多 B：收 A 的、付 B 的");
        assert!((dir_rate(Dir::Minus, 0.7, 0.2) + 0.5).abs() < 1e-12);
    }

    #[test]
    fn funding_score_accounts_for_when_building_finishes() {
        let minute = 60_000;
        assert_eq!(settlement_bounds(10 * HOUR_MS + 50 * minute, 30 * minute, 6 * minute), (1, 1));
        assert_eq!(settlement_bounds(10 * HOUR_MS + 58 * minute, 30 * minute, 6 * minute), (0, 1));
        assert_eq!(settlement_bounds(10 * HOUR_MS + 58 * minute, HOUR_MS, 12 * minute), (1, 1));
    }

    #[test]
    fn cfg_and_params_validation() {
        assert!(HedgeCfg::default().validate().is_ok());
        assert!(HedgeCfg { hold_min_minutes: 60.0, hold_max_minutes: 30.0, ..Default::default() }.validate().is_err());
        assert!(HedgeCfg { wait_min_minutes: -1.0, ..Default::default() }.validate().is_err());
        assert!(HedgeCfg { liq_threshold_pct: 0.1, ..Default::default() }.validate().is_err());
        assert!(HedgeCfg { leverage: f64::NAN, ..Default::default() }.validate().is_err());
        let missing: HedgeCfg = serde_json::from_str("{}").unwrap();
        assert!(missing.validate().is_err(), "请求里每腿最大名义额必须显式填写");
        assert!(HedgeParams::default().validate().is_ok());
        assert!(HedgeParams { warn_mult: 3.0, open_dist_mult: 2.5, ..Default::default() }.validate().is_err(), "预警线不能比开仓距离还远");
        assert!(HedgeParams { emergency_mult: 1.2, ..Default::default() }.validate().is_err());
    }

    #[test]
    fn leverage_is_clamped_by_the_liquidation_threshold_and_the_exchange_caps() {
        // HL 最大 15x（维持保证金 1/30 ≈ 3.33%），阈值 5%，开仓距离 10% ⇒ L ≤ 7.5 ⇒ 两所均 7x
        let meta = PairMeta { hl_main_dex: true, hl_max_leverage: 15, lighter_max_leverage: 10.0, hl_mmr: Some(1.0 / 30.0), lighter_mmr: Some(0.03), ..Default::default() };
        let hp = HedgeParams::default();
        let p = leverage_plan(&HedgeCfg { leverage: 20.0, ..Default::default() }, &hp, &meta).unwrap();
        assert_eq!((p.lev_hl, p.lev_lt), (7, 7));
        assert!(p.note.contains("爆仓阈值"), "{}", p.note);
        assert!((p.hl_distance(1000.0, 100.0) - (1.0 / 7.0 - 1.0 / 30.0)).abs() < 1e-12 && p.hl_distance(1000.0, 100.0) >= p.d_open, "钳完以后开仓距离够");
        // 杠杆设得低：按你设的
        let p = leverage_plan(&HedgeCfg { leverage: 3.0, ..Default::default() }, &hp, &meta).unwrap();
        assert_eq!((p.lev_hl, p.lev_lt, p.note.as_str()), (3, 3, "按你设的"));
        // 阈值宽松、杠杆想要很高：交易所上限先起作用
        let p = leverage_plan(&HedgeCfg { leverage: 50.0, liq_threshold_pct: 1.0, ..Default::default() }, &hp, &meta).unwrap();
        assert_eq!(p.lev_hl, 10);
        assert!(p.note.starts_with("Lighter 上限"));
        // 阈值太大：1 倍都不够
        assert!(leverage_plan(&HedgeCfg { liq_threshold_pct: 50.0, ..Default::default() }, &hp, &meta).is_err());
        // 最大杠杆未知：不开
        assert!(leverage_plan(&HedgeCfg::default(), &hp, &PairMeta { lighter_max_leverage: 10.0, ..Default::default() }).is_err());
        // Lighter 全仓：名义额被“权益 ÷ (开仓距离 + mmr)”限制
        let p = leverage_plan(&HedgeCfg::default(), &hp, &meta).unwrap();
        let caps = notional_caps(&HedgeCfg { max_leg_usd: 1e9, ..Default::default() }, &hp, &p, 1e9, 1e9, 1000.0, 1000.0);
        let lt = caps.iter().find(|(n, _)| *n == "Lighter 爆仓距离").unwrap().1;
        assert!((lt - 1000.0 / (0.10 + 0.03)).abs() < 1e-6);

        // HIP-3 全仓：杠杆不再代替爆仓距离；按 Hyperliquid 账户权益限制名义额。
        let cross_meta = PairMeta { hl_main_dex: false, hl_cross_supported: true, ..meta };
        let cross = leverage_plan(&HedgeCfg { leverage: 20.0, ..Default::default() }, &hp, &cross_meta).unwrap();
        assert!(cross.hl_cross);
        assert_eq!((cross.lev_hl, cross.lev_lt), (10, 10));
        let caps = notional_caps(&HedgeCfg { max_leg_usd: 1e9, ..Default::default() }, &hp, &cross, 1e9, 1e9, 1000.0, 1000.0);
        let hl = caps.iter().find(|(n, _)| *n == "Hyperliquid 爆仓距离").unwrap().1;
        assert!((hl - 1000.0 / (0.10 + 1.0 / 30.0)).abs() < 1e-6);
        assert!(cross.hl_distance(1000.0, hl) >= cross.d_open - 1e-12);
        assert!(leverage_plan(&HedgeCfg::default(), &hp, &PairMeta { hl_cross_supported: false, hl_main_dex: false, ..cross_meta }).is_err());
    }

    #[test]
    fn actual_leverage_sets_the_margin_room() {
        let m = MarginView { equity_usd: 1000.0, margin_used_usd: 500.0, available_usd: 500.0 };
        assert_eq!(margin_room_usd(&m, 2, 0.6), 200.0);
        assert_eq!(margin_room_usd(&m, 5, 0.6), 500.0);
        assert_eq!(margin_room_usd(&m, 2, 0.4), 0.0);
    }

    #[test]
    fn crossed_liquidation_price_has_zero_remaining_distance() {
        assert_eq!(liq_distance(100.0, 90.0, true), Some(0.1));
        assert_eq!(liq_distance(80.0, 90.0, true), Some(0.0));
        assert_eq!(liq_distance(100.0, 110.0, false), Some(0.1));
        assert_eq!(liq_distance(120.0, 110.0, false), Some(0.0));
        assert_eq!(liq_distance(100.0, 0.0, true), Some(1.0));
        assert_eq!(liq_distance(100.0, 0.0, false), None);
    }

    #[test]
    fn the_planner_rng_is_reproducible_from_the_seed() {
        let mut a = HedgePlanner::new(HedgeCfg { seed: 7, ..Default::default() }, HedgeParams::default());
        let mut b = HedgePlanner::new(HedgeCfg { seed: 7, ..Default::default() }, HedgeParams::default());
        let xs: Vec<f64> = (0..5).map(|_| a.uniform(30.0, 120.0)).collect();
        let ys: Vec<f64> = (0..5).map(|_| b.uniform(30.0, 120.0)).collect();
        assert_eq!(xs, ys);
        assert!(xs.iter().all(|x| (30.0..=120.0).contains(x)));
        assert!(xs.windows(2).any(|w| w[0] != w[1]), "每轮都随机");
    }

    #[test]
    fn live_planner_state_restores_phase_and_random_sequence() {
        let cfg = HedgeCfg { seed: 73, ..Default::default() };
        let mut a = HedgePlanner::new(cfg.clone(), HedgeParams::default());
        a.phase = Phase::Blocked { until_ms: 123_456, reason: "余额不足".into() };
        a.next_no = 4;
        a.rounds_done = 3;
        a.last_pair = Some(1);
        let json = serde_json::to_string(&a.state()).unwrap();
        let engine = Engine::new(vec![], moi_strategy::Params::default(), moi_strategy::Calendar::nyse_default());
        let mut b = HedgePlanner::new(cfg, HedgeParams::default());
        b.restore(&json, &engine).unwrap();
        assert_eq!(serde_json::to_string(&b.state()).unwrap(), json);
        assert_eq!(a.rand(), b.rand());
    }
}
