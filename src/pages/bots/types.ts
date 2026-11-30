/** 与 `moi-api` 的 Bot 接口一一对应（snake_case 原样保留） */

/** 停止 Bot 时先平仓最多等多久（秒）。对应后端 `runtime::bot::FLATTEN_TIMEOUT`——改了那边要同步这里 */
export const STOP_WAIT_SECS = 15;

import type { VenueId } from '../../lib/venues';
import type { PairSignal, SessionKind } from '../strategies/types';

export interface PairOverrides {
  m_min?: number | null;
  p_floor_bp?: number | null;
  max_neg_entry_edge_bp?: number | null;
  min_margin_cost_ratio?: number | null;
  max_order_usd?: number | null;
  max_position_usd?: number | null;
}

export type PairOverrideKey = keyof PairOverrides;

export const PAIR_OVERRIDE_FIELDS: readonly {
  key: PairOverrideKey;
  label: string;
  short: string;
  unit: string;
  positiveOnly?: boolean;
}[] = [
  { key: 'm_min', label: '最低毛利 m_min (bp)', short: 'm_min', unit: 'bp' },
  { key: 'p_floor_bp', label: '止盈底线 p_floor (bp)', short: 'p_floor', unit: 'bp' },
  { key: 'max_neg_entry_edge_bp', label: '最大负入场基差 (bp)', short: '负入场≤', unit: 'bp' },
  { key: 'min_margin_cost_ratio', label: '最低成本比', short: '成本比≥', unit: 'x' },
  { key: 'max_order_usd', label: '单笔上限 ($)', short: '单笔≤', unit: '$', positiveOnly: true },
  { key: 'max_position_usd', label: '品种持仓上限 ($)', short: '持仓≤', unit: '$', positiveOnly: true },
];

export function formatOverrideSummary(ov?: PairOverrides | null): string | null {
  if (!ov) return null;
  const parts: string[] = [];
  for (const f of PAIR_OVERRIDE_FIELDS) {
    const v = ov[f.key];
    if (typeof v !== 'number' || !Number.isFinite(v)) continue;
    if (f.unit === '$') parts.push(`${f.short}$${v}`);
    else if (f.unit === 'x') parts.push(`${f.short}${v}`);
    else parts.push(`${f.short} ${v}${f.unit}`);
  }
  return parts.length > 0 ? parts.join(' · ') : null;
}

export interface BotPair {
  market_pair_id: number;
  session_kind: SessionKind;
  enabled: boolean;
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
  overrides?: PairOverrides;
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
  /** 新接口：按交易所 id 指定的模拟延迟（毫秒） */
  latencies_ms?: Record<string, number>;
  jitter_ms: number;
  depth_haircut: number;
  seed: number;
}

export type BotAlgo = 'e1';
export type BotFirstLeg = 'leg_a' | 'leg_b' | 'auto' | 'hyperliquid' | 'lighter' | (string & {});

export interface LiveLegConfig {
  account_id: number;
  venue: VenueId;
  fee_tier?: string;
  key_open?: number;
  key_guard?: number;
  set_leverage?: boolean;
}

/** 实盘配置：账户只以 id 引用，密钥始终在保险库里 */
export interface LiveConfigRow {
  bot_id: number;
  hl_account_id: number;
  lt_account_id: number;
  lt_tier: 'standard' | 'plus' | 'premium' | string;
  key_open: number;
  key_guard: number;
  leverage: number;
  set_leverage: boolean;
  legs?: { leg_a: LiveLegConfig; leg_b: LiveLegConfig };
  live_since: number | null;
  updated_at: number;
}

export interface StreamHealth {
  venue: VenueId;
  required: boolean;
  up: boolean;
}

export interface LiveStatus {
  clamps: string[];
  lighter_stream_up: boolean;
  hl_stream_up: boolean;
  streams?: StreamHealth[];
  startup_issues: string[];
  /** 系统自己暂停开仓的原因（私有流断开、持仓轮询连续失败、连续拒单……）；人工恢复后清掉。旧后端没有这个字段 */
  auto_pause?: string | null;
}

export interface LiveInfo {
  config: LiveConfigRow;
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

export interface BotSizing {
  leverage: number;
  max_order_usd: number;
  max_position_usd: number;
}

export const DEFAULT_SIZING: BotSizing = { leverage: 3, max_order_usd: 500, max_position_usd: 2000 };

export interface BotTarget {
  target_type: string;
  target_id: number;
  session_kind: SessionKind;
  enabled: boolean;
  position: number;
  symbol: string;
  exchange: VenueId;
  network: string;
  dex: string;
}

export interface Bot {
  sizing?: BotSizing | null;
  id: number;
  name: string;
  note: string;
  strategy_id: number;
  strategy_kind?: string;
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
  targets?: BotTarget[];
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
  qty_a?: number;
  qty_b?: number;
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
  venue_a?: VenueId;
  venue_b?: VenueId;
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
  strategy_kind?: string;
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
  core_snapshot?: {
    strategy_kind: string;
    notional_usd: number;
    realized_today_usd: number;
    realized_total_usd: number;
    unrealized_usd: number;
    paused: boolean;
    kill: string;
    open_positions: number;
    detail?: {
      positions?: Array<{
        target: number;
        symbol: string;
        side: string;
        qty: number;
        entry_px: number;
        mark_px: number;
        unrealized_usd: number;
        unrealized_bp: number;
      }>;
      margin?: MarginView;
    };
  } | null;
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

export const ALGO_LABEL: Record<BotAlgo, string> = { e1: 'E1 吃单对冲' };
export const DEFAULT_PAPER: PaperCfg = { init_equity_usd: 5000, hl_latency_ms: 850, lighter_latency_ms: 50, jitter_ms: 150, depth_haircut: 0.5, seed: 42 };

/** 推断一个 Bot 的两条腿交易所 id（优先实盘配置 legs，其次首个匹配对，兜底 hyperliquid / lighter） */
export function botVenues(b: Pick<Bot, 'pairs' | 'live'>): [VenueId, VenueId] {
  const legs = b.live?.config.legs;
  if (legs?.leg_a?.venue && legs?.leg_b?.venue) return [legs.leg_a.venue, legs.leg_b.venue];
  const p = b.pairs[0];
  return [p?.leg_a_venue ?? 'hyperliquid', p?.leg_b_venue ?? 'lighter'];
}

/** 归一化实盘私有流健康列表（优先新字段 `streams`，兼容旧 `hl_stream_up`/`lighter_stream_up`） */
export function liveStreams(st: LiveStatus | null | undefined, venues: [VenueId, VenueId]): StreamHealth[] {
  if (!st) return [];
  if (st.streams && st.streams.length > 0) return st.streams;
  return [
    { venue: venues[1], required: true, up: st.lighter_stream_up },
    { venue: venues[0], required: false, up: st.hl_stream_up },
  ];
}

export function firstLegLabel(v: BotFirstLeg, nameA: string, nameB: string): string {
  if (v === 'auto') return '自动（动态选薄腿/慢腿）';
  if (v === 'leg_a' || v === 'hyperliquid') return `${nameA} 先`;
  if (v === 'leg_b' || v === 'lighter') return `${nameB} 先`;
  return `${v} 先`;
}
