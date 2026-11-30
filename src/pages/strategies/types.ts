/** 与 `moi-api` 的策略接口一一对应（snake_case 原样保留） */

import type { VenueId } from '../../lib/venues';
import { marketScope, pairLegA, pairLegB, type Pair } from '../markets/types';

export type { Pair };

export type SessionKind = 'nyse' | '24x7';
export const SESSION_KIND_LABEL: Record<SessionKind, string> = { nyse: '按美股时段', '24x7': '全天候' };

/** 匹配对的默认时段类型：优先后端标记，其次 HIP-3 / 非空作用域（如 io:NVDA、io:SNDK）按美股时段（nyse），其余全天候（24x7） */
export function defaultSessionKind(p: Pair): SessionKind {
  const legA = pairLegA(p);
  const legB = pairLegB(p);
  const extraKind = legA.extra?.default_session_kind ?? legB.extra?.default_session_kind;
  if (extraKind === 'nyse' || extraKind === '24x7') return extraKind;
  if (marketScope(legA) !== '' || marketScope(legB) !== '' || legA.symbol.includes(':') || legB.symbol.includes(':')) {
    return 'nyse';
  }
  return '24x7';
}

/** 完整参数集：`strategy`（信号 / 成本 / 估计器 / 准入）+ `trade`（平仓 / 执行 / 守护；`trade.risk` 在模板里不可改） */
export interface ParamSet {
  strategy: Record<string, unknown>;
  trade: Record<string, unknown>;
}

export interface SchemaField {
  path: string;
  label: string;
  unit: string;
  group: 'signal' | 'fees' | 'estimator' | 'gates' | 'exit' | 'exec' | 'guard' | 'policy' | 'risk';
  min: number;
  max: number;
  /** 能否推给运行中的监控 / bot；false = 下次启动才生效 */
  hot: boolean;
  hidden: boolean;
  choices: string[] | null;
  /** 整数参数：只能填整数 */
  int: boolean;
  default: unknown;
}

export interface SchemaGroup {
  id: string;
  label: string;
}

export interface MonitorBrief {
  state: 'running' | 'error' | 'stopped';
  version: number;
  error: string | null;
  pending_restart: string[];
}

export interface WatchItem {
  market_pair_id: number;
  session_kind: SessionKind;
  position: number;
  symbol: string;
  leg_a_venue?: VenueId;
  leg_b_venue?: VenueId;
  leg_a_symbol?: string;
  leg_b_symbol?: string;
  hl_symbol: string;
  lt_symbol: string;
  hl_dex: string;
  pair_state: string;
  default_session_kind: SessionKind;
}

export interface StrategyKindDesc {
  kind: string;
  name: string;
  description: string;
  target_kind: 'market_pair' | 'single_market';
  leg_count: number;
  risk_profile: string;
  implemented: boolean;
  param_groups: { id: string; label: string; hint: string }[];
  param_fields: SchemaField[];
}

export const STRATEGY_KIND_LABEL: Record<string, string> = {
  spread_arb: '价差套利',
  directional: '单所方向性',
  funding_arb: '资金费套利',
  market_making: '盘口做市',
};

export interface Strategy {
  id: number;
  name: string;
  note: string;
  kind?: string;
  version: number;
  archived: boolean;
  created_at: number;
  updated_at: number;
  params: ParamSet;
  watch: WatchItem[];
  monitor: MonitorBrief | null;
}

export interface Change {
  path: string;
  old: unknown;
  new: unknown;
}

export interface HistoryItem {
  version: number;
  ts: number;
  actor: string;
  note: string;
  changes: Change[];
}

export interface Preview {
  version: number;
  changes: Change[];
  /** 全局风控限额全部热更新，接口里没有这一项 */
  needs_restart: string[];
}

// ───────────── 实时信号（监控 actor 每秒发布的快照）

export interface Check {
  code: string;
  ok: boolean;
  detail: string;
}

export interface VenueView {
  connected: boolean;
  bid: number | null;
  ask: number | null;
  spread_bp: number | null;
  depth_bid_usd: number;
  depth_ask_usd: number;
  age_ms: number | null;
  /** Hyperliquid：预言机价；Lighter：指数价 */
  ref_px: number | null;
  mark: number | null;
  funding_bp_h: number | null;
  lag_ms: number | null;
  top_bids: [number, number][];
  top_asks: [number, number][];
}

export interface CostBreakdown {
  fee: number;
  s_exit: number;
  l_lat: number;
  r_fail: number;
  carry: number;
  m_min: number;
  total: number;
}

export interface DirView {
  e_bp: number | null;
  margin_bp: number | null;
  s_exit_bp: number | null;
  cost: CostBreakdown | null;
  /** 分层阈值 E_0 … E_{K-1}（已含时段倍数） */
  thresholds_bp: number[];
  layers_open: number;
  capacity_usd: number;
  depth_ok: boolean;
  edge_ok: boolean;
}

export interface PairSignal {
  market_pair_id: number;
  idx: number;
  symbol: string;
  enabled: boolean;
  meta: {
    venue_a?: VenueId;
    venue_b?: VenueId;
    leg_a_symbol?: string;
    leg_b_symbol?: string;
    leg_a_ext_id?: string;
    leg_b_ext_id?: string;
    hl_coin: string;
    hl_asset_id: number | null;
    hl_growth: boolean;
    hl_main_dex: boolean;
    session_kind: SessionKind;
    lighter_market_id: number;
    qty_step: number;
    mapping_ok: boolean;
    mapping_note: string;
  };
  session: string;
  opens_allowed: boolean;
  close_only_window: boolean;
  x_mid_bp: number | null;
  mu_bp: number;
  sigma_x_bp: number;
  sigma_1s_bp: number;
  oracle_basis_bp: number | null;
  warmed: boolean;
  samples: number;
  rth_minutes: number;
  qty: number;
  notional_usd: number;
  a: VenueView;
  b: VenueView;
  plus: DirView;
  minus: DirView;
  checks: Check[];
  tradable_plus: boolean;
  tradable_minus: boolean;
}

export interface Signals {
  strategy_id: number;
  /** `idle` = 没有观察对，没在跑 */
  state: 'idle' | 'running' | 'error' | 'stopped';
  error?: string | null;
  version?: number;
  ts_ms?: number;
  tick_lag_ms?: number;
  dropped_events?: number;
  pending_restart?: string[];
  engine?: { events: number; lighter_gaps: number; resync_requests: number };
  pairs: PairSignal[];
}

export interface Bar {
  market_pair_id: number;
  ts_bucket: number;
  x_mid_bp: number | null;
  mu_bp: number;
  sigma_bp: number;
  e_plus_bp: number | null;
  e_minus_bp: number | null;
  m_plus_bp: number | null;
  m_minus_bp: number | null;
  thr_plus_bp: number | null;
  thr_minus_bp: number | null;
  session: string;
}

export interface FeedHealth {
  venue: string;
  rest_url: string;
  markets: number;
  subscribers: number;
  connected: boolean;
}

export interface RuntimeStatus {
  enabled: boolean;
  feeds: FeedHealth[];
  persist_dropped: number;
  /** 行情录制状态（运行时没启用时没有） */
  recorder?: RecorderStatus;
  /** 实盘的全局配置（只读；改它只能改配置文件并重启） */
  live?: LiveCfg;
  /** 正在运行的实盘 Bot 的 id */
  live_bots?: number[];
  /** 对外告警通道（Telegram）的状态 */
  alerts?: AlertChannel;
  /** 美股休市日历的覆盖情况 */
  calendar?: CalendarCoverage;
}

export interface CalendarCoverage {
  /** 覆盖到哪一年（含）；null = 不设限 */
  through_year: number | null;
  /** 距覆盖范围最后一天还有几天；负数 = 已过期 */
  days_left: number | null;
  state: 'unlimited' | 'ok' | 'expiring' | 'expired';
  /** 快到期 / 已过期时的一句话说明，没问题时为 null */
  warning: string | null;
}

export interface AlertChannel {
  configured: boolean;
  channel: 'telegram' | null;
  /** 已经推送成功的消息条数（不是告警条数：一阵告警会合并成一条） */
  sent: number;
  failed: number;
  /** 因为“每小时最多 N 条消息”被压掉的告警条数 */
  suppressed: number;
  dropped: number;
  last_error: string | null;
  last_sent_at: number | null;
  max_per_hour: number;
}

export interface LiveCfg {
  allow: boolean;
  max_total_notional_usd?: number;
  /** 武装时是否要输入口令 */
  secret_required?: boolean;
}

export interface RecorderStatus {
  /** 是否配置了录制目录 */
  available: boolean;
  /** 开关（持久化，重启后按它恢复） */
  enabled: boolean;
  dir: string | null;
  retention_days: number;
  stats: { frames: number; raw_bytes: number; files: number; write_errors: number; disk_bytes: number } | null;
}

export const signalVenueA = (p: PairSignal): VenueId => p.meta.venue_a ?? 'hyperliquid';
export const signalVenueB = (p: PairSignal): VenueId => p.meta.venue_b ?? 'lighter';
export const signalLegASymbol = (p: PairSignal): string => p.meta.leg_a_symbol ?? p.meta.hl_coin;
export const signalLegBSymbol = (p: PairSignal): string => p.meta.leg_b_symbol ?? `#${p.meta.lighter_market_id}`;

// ───────────── 参数路径工具

/** `a.b.c` 取值 */
export function getPath(obj: unknown, path: string): unknown {
  return path.split('.').reduce<unknown>((o, k) => (o && typeof o === 'object' ? (o as Record<string, unknown>)[k] : undefined), obj);
}

/** `路径 → 值` 还原成嵌套补丁 */
export function nestPatch(entries: [string, unknown][]): Record<string, unknown> {
  const root: Record<string, unknown> = {};
  for (const [path, v] of entries) {
    const parts = path.split('.');
    let node = root;
    parts.slice(0, -1).forEach((k) => {
      node = (node[k] ??= {}) as Record<string, unknown>;
    });
    node[parts[parts.length - 1]] = v;
  }
  return root;
}

export const GROUP_HINT: Record<string, string> = {
  signal: '决定一个价差机会值不值得开：层数、成本项（平仓摩擦已含双边半点差与冲击成本，不重复叠加）',
  fees: '两家交易所的吃单手续费（bp，每笔每边）。要按自己账户的真实费率填：它进开仓阈值、纸面和回测的成交手续费。改了要重启 Bot 才生效',
  estimator: '价差中枢 μ 与波动 σ 的估计器（盘外收盘权重按盘外半衰期衰减，σ 采样做异常值截断）。改了要重建状态，所以只在重启后生效',
  gates: '行情是否可信、能不能开仓的准入条件（Hyperliquid 较新 BBO 会叠加到整本快照上保留深档）',
  exit: '什么时候平仓：结合 x−μ 回归程度与时间衰减的止盈目标、常态补腿滑点预留、单 lot 止损与防插针、边际衰减自停、时间止损与资金费推迟',
  exec: '怎么下单、怎么对冲：超时与对冲极端保护滑点上限（hedge_slip_floor_bp 只用于对冲保护限价，不再拦截正常止盈）',
  guard: '对冲守护：净敞口超过零头并持续一段时间后介入补腿或回滚',
  policy: '策略风控：仅作用于当前策略模板的 Delta 中性与双腿敞口约束（单品种名义额、净 Delta、单腿最大杠杆）',
  risk: '全局硬风控（跨策略、跨 Bot 统一生效）：总名义额上限、保证金使用率线、单日亏损熔断',
};
