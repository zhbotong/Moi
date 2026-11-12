/** 与后端 `moi-api` 的 JSON 一一对应（snake_case 原样保留） */

export type ExchangeId = 'hyperliquid' | 'lighter';

export interface NetworkPreset {
  id: string;
  label: string;
  rest: string | null;
  chain_id: number | null;
}
export interface ExchangePreset {
  id: ExchangeId;
  name: string;
  networks: NetworkPreset[];
}

export interface VaultStatus {
  initialized: boolean;
  unlocked: boolean;
  lighter_signer: { state: 'not_configured' | 'loaded' | 'missing'; detail: string | null };
}

export interface KeyMeta {
  /** `agent`（Hyperliquid）或 `api:<下标>`（Lighter） */
  slot: string;
  /** 密钥指纹（keccak 前 4 字节），只用来分辨是不是同一把，不能还原密钥 */
  hint: string;
  created_at: number;
}

export type CheckStatus = 'ok' | 'warn' | 'fail' | 'skip';
export interface Check {
  name: string;
  status: CheckStatus;
  detail: string;
}
export interface LastCheck {
  at: number;
  ok: boolean;
  checks: Check[];
}

export interface HlParams {
  address: string;
  dex: string | null;
  vault_address: string | null;
  agent_address: string | null;
}
export interface LtParams {
  account_index: number;
  l1_address: string | null;
  chain_id: number | null;
}

export interface Account {
  id: number;
  exchange: ExchangeId;
  label: string;
  network: string;
  rest_url: string | null;
  resolved_rest: string | null;
  resolved_chain_id: number | null;
  enabled: boolean;
  notes: string;
  params: Partial<HlParams & LtParams>;
  keys: KeyMeta[];
  last_check: LastCheck | null;
  created_at: number;
  updated_at: number;
}

export interface PositionRow {
  symbol: string;
  size: number;
  entry_px: number | null;
  liq_px: number | null;
  position_value: number | null;
  unrealized_pnl: number | null;
  leverage: number | null;
}
export interface Overview {
  exchange: ExchangeId;
  fetched_at: number;
  /** Hyperliquid 账户模式（标准账户 / 统一账户…）；Lighter 为 null */
  account_mode: string | null;
  equity_usd: number | null;
  margin_used_usd: number | null;
  available_usd: number | null;
  positions: PositionRow[];
  rate_limit: { used: number; cap: number } | null;
  errors: string[];
}

export interface AuditRow {
  id: number;
  ts: number;
  action: string;
  target: string;
  detail: string;
  /** 「谁、从哪来」：`用户名@来源地址`；没登录时的操作（登录 / 退出本身）只有地址 */
  remote_addr: string;
}

export const EXCHANGE_NAME: Record<ExchangeId, string> = { hyperliquid: 'Hyperliquid', lighter: 'Lighter' };

/** 账户的"账户标识"：HL 是地址，Lighter 是 account_index */
export function accountRef(a: Account): string {
  return a.exchange === 'hyperliquid' ? (a.params.address ?? '') : `#${a.params.account_index ?? '?'}`;
}

export const slotLabel = (slot: string) => (slot === 'agent' ? 'agent' : slot.replace('api:', 'API #'));

export const AUDIT_LABEL: Record<string, string> = {
  'vault.init': '初始化密钥库',
  'vault.unlock': '解锁密钥库',
  'vault.unlock_failed': '解锁失败（口令错误）',
  'vault.lock': '锁定密钥库',
  'account.create': '添加账户',
  'account.update': '修改账户',
  'account.delete': '删除账户',
  'account.verify': '连接校验',
};
