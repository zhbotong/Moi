/** 与 `moi-api` 的 Bot 接口一一对应（snake_case 原样保留） */

/** 停止 Bot 时先平仓最多等多久（秒）。对应后端 `runtime::bot::FLATTEN_TIMEOUT`——改了那边要同步这里 */
export const STOP_WAIT_SECS = 15;

import type { PairSignal, SessionKind } from '../strategies/types';

export interface BotPair {
  market_pair_id: number;
  session_kind: SessionKind;
  enabled: boolean;
  position: number;
  symbol: string;
  hl_symbol: string;
  lt_symbol: string;
  hl_dex: string;
  pair_state: string;
}

/** 一个不能开仓的匹配对和原因（后端 `runtime::health`） */
export interface HealthIssue {
  market_pair_id: number;
  symbol: string;
  /** `risk_disabled` 被风控停用 · `data` 行情 / 映射不可用 · `closed` 不在可开仓时段 · `warmup` 预热中 · `gate` 暂时不满足开仓条件 */
  code: 'risk_disabled' | 'data' | 'closed' | 'warmup' | 'gate';
  detail: string;
}

/** 体检：Bot 还在“运行”不等于在交易。哪些匹配对现在能开仓、不能的原因、“可开仓却没动静”从何时起算 */
export interface BotHealthInfo {
  /** 这个 Bot 里启用的匹配对数 */
  pairs_total: number;
  /** 其中现在可以开仓的（所有准入条件都过；有没有价差机会是另一回事） */
  pairs_ready: number;
  issues: HealthIssue[];
  /** 有可开仓的匹配对、没暂停、没 kill 时：最近一次开 / 平仓，或进入这个状态的时刻（毫秒）。否则 null */
  idle_since_ms: number | null;
}

export interface BotSummary {
  paused: boolean;
  /** `None` / `L1` … `L4` */
  kill: string;
  notional_usd: number;
  lots: number;
  realized_today_usd: number;
  realized_total_usd: number;
  unrealized_usd: number;
  /** 运行中的参数是模板的哪个版本 */
  version: number;
  pending_restart: string[];
  tick_lag_ms: number;
  error: string | null;
  /** 旧后端没有这个字段 */
  health?: BotHealthInfo;
  /** 跨所对冲的当前阶段（价差套利为 null / 没有） */
  hedge?: HedgeBrief | null;
}

// ---------------------------------------------------------------- 跨所对冲

/** Bot 上的对冲配置（创建时填，停止时才能改）。对应后端 `moi_trader::HedgeCfg` */
export interface HedgeCfg {
  hold_min_minutes: number;
  hold_max_minutes: number;
  wait_min_minutes: number;
  wait_max_minutes: number;
  /** 想用的杠杆；实际按每个标的的交易所上限和爆仓阈值往下钳 */
  leverage: number;
  /** 爆仓距离阈值（%） */
  liq_threshold_pct: number;
  /** 每腿最大名义额（美元） */
  max_leg_usd: number;
  /** 0 = 创建时由后端随机给一个 */
  seed: number;
}

export const DEFAULT_HEDGE: HedgeCfg = { hold_min_minutes: 30, hold_max_minutes: 120, wait_min_minutes: 5, wait_max_minutes: 30, leverage: 5, liq_threshold_pct: 5, max_leg_usd: 500, seed: 0 };

export type HedgePhase = 'idle' | 'waiting' | 'blocked' | 'building' | 'holding' | 'reducing' | 'unwinding';

export const HEDGE_PHASE_LABEL: Record<HedgePhase, string> = {
  idle: '待开始',
  waiting: '等待下一轮',
  blocked: '选不出标的',
  building: '建仓中',
  holding: '持有中',
  reducing: '减仓中',
  unwinding: '平仓中',
};

/** 列表用的对冲摘要 */
export interface HedgeBrief {
  phase: HedgePhase;
  until_ms: number | null;
  blocked_reason: string | null;
  round_no: number | null;
  symbol: string | null;
  close_due_ms: number | null;
  min_dist_pct: number | null;
  warned: boolean;
  rounds_done: number;
}

export interface HedgeEstimate {
  /** `+` = 空 Hyperliquid、多 Lighter；`-` = 多 Hyperliquid、空 Lighter */
  dir: '+' | '-';
  fees_bp: number;
  cost_bp: number;
  spread_bp: number;
  basis_bp: number;
  funding_rate_bp_h: number;
  settlements: number;
  funding_bp: number;
  net_bp: number;
}

export interface HedgeSizing {
  lev_hl: number;
  lev_lt: number;
  lev_note: string;
  leg_usd: number;
  usd_note: string;
  qty: number;
  dist_hl_pct: number;
  dist_lt_pct: number;
}

export interface HedgeCandidate {
  pair: number;
  symbol: string;
  ok: boolean;
  note: string;
  sizing: HedgeSizing | null;
  est: HedgeEstimate | null;
}

export interface MicroView {
  spread_a_bp: number | null;
  spread_b_bp: number | null;
  spread_a_median_bp: number | null;
  spread_b_median_bp: number | null;
  move_1m_bp: number | null;
  funding_avg_a_bp_h: number | null;
  funding_avg_b_bp_h: number | null;
}

export interface HedgeRoundView {
  no: number;
  pair: number;
  symbol: string;
  dir: '+' | '-';
  phase: HedgePhase;
  lev_hl: number;
  lev_lt: number;
  target_qty: number;
  held_qty: number;
  target_usd: number;
  hold_planned_min: number;
  started_ms: number;
  build_deadline_ms: number;
  built_ms: number | null;
  close_due_ms: number | null;
  deferred: boolean;
  unwind_started_ms: number | null;
  unwind_deadline_ms: number | null;
  liq_hl: number | null;
  liq_lt: number | null;
  mark_hl: number | null;
  mark_lt: number | null;
  dist_hl_pct: number | null;
  dist_lt_pct: number | null;
  min_dist_pct: number | null;
  est: HedgeEstimate;
  volume_usd: number;
  fees_usd: number;
  funding_usd: number;
  realized_usd: number;
  no_more_adds: boolean;
  warned: boolean;
  emergency: boolean;
  reduce_steps: number;
  slices: number;
  wait_reason: string | null;
  micro: MicroView;
}

export interface HedgeView {
  phase: HedgePhase;
  until_ms: number | null;
  blocked_reason: string | null;
  round: HedgeRoundView | null;
  rounds_done: number;
  candidates: HedgeCandidate[];
  cfg: HedgeCfg;
}

/** 一轮结束后的记录（`/api/bots/{id}/rounds`） */
export interface HedgeRoundRecord {
  no: number;
  random_seed: number;
  symbol: string;
  dir: '+' | '-';
  lev_hl: number;
  lev_lt: number;
  target_qty: number;
  peak_qty: number;
  target_usd: number;
  hold_planned_min: number;
  wait_planned_min: number;
  deferred: boolean;
  started_ms: number;
  built_ms: number | null;
  close_due_ms: number | null;
  unwind_started_ms: number | null;
  ended_ms: number;
  end_reason: string;
  est_net_bp: number;
  est_funding_bp: number;
  volume_usd: number;
  fees_usd: number;
  funding_usd: number;
  net_usd: number;
  min_dist_pct: number | null;
  reduce_steps: number;
  slices: number;
}

export interface HedgeRoundRow {
  id: number;
  round_no: number;
  symbol: string;
  dir: '+' | '-';
  started_at: number;
  ended_at: number;
  end_reason: string;
  volume_usd: number;
  fees_usd: number;
  funding_usd: number;
  net_usd: number;
  record: HedgeRoundRecord | null;
}

export interface HedgeRounds {
  totals: { rounds: number; volume_usd: number; fees_usd: number; funding_usd: number; net_usd: number };
  rounds: HedgeRoundRow[];
}

/** 新建表单的预览（`/api/hedge/preview`），按纸面或所选实盘账户权益估算 */
export interface HedgePreviewRow {
  pair_id: number;
  symbol: string;
  ok: boolean;
  note: string;
  hl_max_leverage: number | null;
  lt_max_leverage: number | null;
  hl_mmr_pct: number | null;
  lt_mmr_pct: number | null;
  lev_hl: number | null;
  lev_lt: number | null;
  lev_note: string | null;
  dist_hl_pct: number | null;
  dist_lt_pct: number | null;
  leg_usd: number | null;
  usd_note: string | null;
  fees_bp: number | null;
  cost_bp: number | null;
}

export interface HedgePreview {
  cfg_error: string | null;
  equity_usd: number;
  equity_hl: number;
  equity_lt: number;
  basis: 'paper' | 'live';
  probation: boolean;
  global_max_leg_leverage: number;
  rows: HedgePreviewRow[];
}

export const HEDGE_DIR_LABEL: Record<'+' | '-', string> = { '+': '空 HL / 多 Lighter', '-': '多 HL / 空 Lighter' };

/** 对冲 lot 的平仓原因 */
export const HEDGE_CLOSE_REASON: Record<string, string> = {
  'hedge-due': '到点平仓',
  'hedge-funding': '资金费提前平',
  'hedge-reduce': '爆仓保护减仓',
  'hedge-emergency': '爆仓保护整轮平',
  'hedge-timeout': '平仓超时一次平掉',
};

/** 纸面交易所参数 */
export interface PaperCfg {
  init_equity_usd: number;
  hl_latency_ms: number;
  lighter_latency_ms: number;
  jitter_ms: number;
  depth_haircut: number;
  seed: number;
}

export type BotAlgo = 'e1' | 'e3';
export type BotFirstLeg = 'hyperliquid' | 'lighter' | 'auto';

/** 实盘配置：账户只以 id 引用，密钥始终在保险库里 */
export interface LiveConfigRow {
  bot_id: number;
  hl_account_id: number;
  lt_account_id: number;
  lt_tier: 'standard' | 'plus' | 'premium';
  key_open: number;
  key_guard: number;
  leverage: number;
  set_leverage: boolean;
  round_trips: number;
  live_since: number | null;
  probation_cleared_at: number | null;
  updated_at: number;
}

/** 试用期：完成 20 个实盘来回（或实盘运行 72 小时）之前，层数钳到 1、单笔额钳到小额 */
export interface Probation {
  /** 配置里是否启用试用期；false 时 active 恒为 false */
  required: boolean;
  active: boolean;
  round_trips: number;
  need_round_trips: number;
  hours_live: number | null;
  need_hours: number;
  can_clear: boolean;
}

export interface LiveStatus {
  probation: boolean;
  probation_u_usd: number;
  clamps: string[];
  lighter_stream_up: boolean;
  hl_stream_up: boolean;
  startup_issues: string[];
  /** 系统自己暂停开仓的原因（私有流断开、持仓轮询连续失败、连续拒单……）；人工恢复后清掉。旧后端没有这个字段 */
  auto_pause?: string | null;
}

export interface LiveInfo {
  config: LiveConfigRow;
  probation: Probation;
  /** 第一次纸面启动距今多少天 */
  paper_days: number | null;
  status: LiveStatus | null;
  /** 库里保存的未平 lot 个数（> 0 = 交易所上有对应的真实持仓：不能改匹配对 / 删除 / 切回纸面） */
  open_lots: number;
}

export interface PreflightCheck {
  name: string;
  status: 'ok' | 'warn' | 'fail' | 'skip';
  detail: string;
}

export interface PreflightResult {
  ok: boolean;
  checks: PreflightCheck[];
  hash: string;
  /** 武装时必须逐字输入这一句 */
  confirm_phrase: string;
  secret_required: boolean;
}

export interface Bot {
  id: number;
  name: string;
  note: string;
  strategy_id: number;
  mode: 'paper' | 'live';
  desired_running: boolean;
  algo: BotAlgo;
  first_leg: BotFirstLeg;
  created_at: number;
  updated_at: number;
  paper: PaperCfg;
  strategy_name: string;
  strategy_version: number;
  pairs: BotPair[];
  state: 'stopped' | 'running' | 'error';
  /** 正在停止（先平仓再停，最多 `STOP_WAIT_SECS` 秒）：这时 `state` 仍是 `running`。别再点停止 / 启动 */
  stopping?: boolean;
  summary: BotSummary | null;
  /** 实盘配置与状态（纸面 Bot、还没配置过实盘的 Bot 为 null） */
  live: LiveInfo | null;
  /** `spread` 价差套利 / `hedge` 跨所对冲（旧后端没有 = 价差套利） */
  kind?: 'spread' | 'hedge';
  /** 跨所对冲的配置 */
  hedge?: HedgeCfg | null;
}

export interface LotView {
  id: number;
  lane: number;
  pair: number;
  symbol: string;
  dir: '+' | '-';
  layer: number;
  qty: number;
  age_s: number;
  entry_edge_bp: number;
  pnl_bp: number | null;
  funding_bp: number;
  stop_bp: number;
  closing: boolean;
}

export interface PositionView {
  lane: number;
  pair: number;
  symbol: string;
  hl: number;
  lighter: number;
  net: number;
  frozen: boolean;
}

export interface MarginView {
  equity_usd: number;
  margin_used_usd: number;
  available_usd: number;
}

export interface LaneView {
  id: number;
  name: string;
  enabled: boolean;
  frozen: boolean;
  tier: string;
  margin_a: MarginView;
  margin_b: MarginView;
}

export interface TradeStats {
  intents_started: number;
  completed: number;
  aborted: number;
  handovers: number;
  rejects: number;
  guard_orders: number;
  freezes: number;
  lots_opened: number;
  lots_closed: number;
}

export interface TradeSnapshot {
  paused: boolean;
  kill: string;
  /** 被风控停用的品种（引擎本地序号，对应 `PairSignal.idx`）。旧后端没有这个字段 */
  disabled?: number[];
  realized_today_usd: number;
  realized_total_usd: number;
  unrealized_usd: number;
  stats: TradeStats;
  lots: LotView[];
  positions: PositionView[];
  lanes: LaneView[];
  frozen: [number, number][];
  /** 跨所对冲的状态（价差套利为 null） */
  hedge?: HedgeView | null;
}

export interface BotSnapshot {
  bot_id: number;
  /** `stopped` 时只有 `state` 和空的 `pairs` */
  state: 'running' | 'error' | 'stopped';
  error?: string | null;
  ts_ms?: number;
  tick_lag_ms?: number;
  dropped_events?: number;
  version?: number;
  pending_restart?: string[];
  paused?: boolean;
  kill?: string;
  notional_usd?: number;
  trading?: TradeSnapshot | null;
  pairs: PairSignal[];
  health?: BotHealthInfo;
}

export interface BotEvent {
  id: number;
  ts: number;
  kind: string;
  /** `info` / `warn` / `alert` */
  level: 'info' | 'warn' | 'alert';
  /** 完整事件：枚举变体名 → 内容（外部标签） */
  data: Record<string, unknown>;
}

export interface PnlPoint {
  ts: number;
  net_usd: number;
  cum_usd: number;
  net_bp: number;
  reason: string;
  pair: number;
  dir: string;
}

export interface Pnl {
  points: PnlPoint[];
  trades: number;
  wins: number;
  total_usd: number;
}

export const ALGO_LABEL: Record<BotAlgo, string> = { e1: 'E1 吃单对冲', e3: 'E3 HL 挂单' };
export const FIRST_LEG_LABEL: Record<BotFirstLeg, string> = { hyperliquid: 'Hyperliquid 先', lighter: 'Lighter 先', auto: '自动' };

export const DEFAULT_PAPER: PaperCfg = { init_equity_usd: 5000, hl_latency_ms: 900, lighter_latency_ms: 400, jitter_ms: 150, depth_haircut: 0.5, seed: 42 };
