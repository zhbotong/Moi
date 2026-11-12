/** 与后端 `moi-api` 的市场目录接口一一对应（snake_case 原样保留） */

export type ExchangeId = 'hyperliquid' | 'lighter';

export interface Source {
  id: number;
  exchange: ExchangeId;
  network: string;
  rest_url: string;
  /** Hyperliquid 的 dex；主 dex 与 Lighter 为空字符串 */
  dex: string;
  label: string;
  enabled: boolean;
  /** `account`＝由账户派生，`manual`＝手动追加 */
  origin: 'account' | 'manual';
  last_sync_at: number | null;
  last_sync_ok: boolean | null;
  last_sync_error: string | null;
  /** 可交易的市场数 */
  market_count: number;
  created_at: number;
  syncing: boolean;
}

export interface Market {
  id: number;
  source_id: number;
  /** HL：币名（`io:NVDA`）；Lighter：market_id 的十进制文本 */
  ext_id: string;
  symbol: string;
  /** 归一化后的标的名，只用来生成建议 */
  base: string;
  status: string;
  /** 最近一次同步里还在不在 */
  active: boolean;
  tradable: boolean;
  size_decimals: number;
  price_decimals: number | null;
  min_base: number | null;
  min_quote: number | null;
  max_leverage: number | null;
  mark_px: number | null;
  index_px: number | null;
  funding_bp_h: number | null;
  open_interest: number | null;
  open_interest_usd: number | null;
  day_ntl_vlm: number | null;
  first_seen: number;
  last_seen: number;
  updated_at: number;
  exchange: ExchangeId;
  network: string;
  dex: string;
  source_label: string;
  source_enabled: boolean;
  source_last_sync_at: number | null;
  /** 被匹配的次数 */
  pair_count: number;
  extra: Record<string, unknown> | null;
}

export interface PairLimits {
  qty_step: number;
  step_decimals: number;
  min_qty: number | null;
  min_notional_usd: number;
  max_leverage: number | null;
}

export interface Health {
  level: 'ok' | 'warn' | 'bad';
  reasons: string[];
}

export type PairState = 'active' | 'paused' | 'blacklisted';

export interface Pair {
  id: number;
  symbol: string;
  hl_market_id: number;
  lt_market_id: number;
  state: PairState;
  note: string;
  /** 创建 / 上次重新校验时的价差（HL 相对 Lighter，bp） */
  dev_bp: number | null;
  /** `mid`＝两边实时中间价，`mark`＝最近一次同步的标记价 */
  dev_basis: 'mid' | 'mark' | null;
  dev_at: number | null;
  dev_confirmed: boolean;
  created_at: number;
  updated_at: number;
  hl: Market;
  lt: Market;
  limits: PairLimits;
  health: Health;
  /** 按最近一次同步的标记价算的当前价差 */
  current_dev_bp: number | null;
  hl_asset_id: number | null;
}

export interface Suggestion {
  lt_market_id: number;
  hl_market_id: number;
  reason: 'same_name' | 'alias';
  dev_bp: number | null;
  price_ok: boolean | null;
  already_paired: boolean;
  hl: Market;
  lt: Market;
}

export interface SyncDiff {
  added: string[];
  removed: string[];
  changed: string[];
  total: number;
}

export interface SyncResult {
  source_id: number;
  label: string;
  ok: boolean;
  error: string | null;
  diff: SyncDiff | null;
}

export interface HlDex {
  index: number;
  name: string;
  full_name: string;
}

export const EXCHANGE_NAME: Record<ExchangeId, string> = { hyperliquid: 'Hyperliquid', lighter: 'Lighter' };
export const STATE_LABEL: Record<PairState, string> = { active: '启用', paused: '暂缓', blacklisted: '黑名单' };

/** 市场的"状态"文案：已消失 > 交易所标记的状态 */
export function marketStatus(m: Pick<Market, 'active' | 'status'>): { label: string; tone: 'good' | 'bad' | 'warn' | 'neutral' } {
  if (!m.active) return { label: '已消失', tone: 'bad' };
  if (m.status === 'active') return { label: '可交易', tone: 'good' };
  if (m.status === 'delisted') return { label: '已下架', tone: 'bad' };
  if (m.status === 'frozen') return { label: '已冻结', tone: 'warn' };
  return { label: m.status, tone: 'neutral' };
}

/** 偏差是否超阈值（缺价格视为"未知"，返回 null） */
export const devOver = (dev: number | null | undefined, threshold: number): boolean | null => (dev == null ? null : Math.abs(dev) > threshold);
