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
}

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
