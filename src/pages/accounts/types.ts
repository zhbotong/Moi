/** 与后端 `moi-api` 的 JSON 一一对应（snake_case 原样保留） */

import type { AccountSchema, VaultSignerRow, VenueId } from '../../lib/venues';

export type ExchangeId = VenueId;

export interface VaultStatus {
  initialized: boolean;
  unlocked: boolean;
  /** 新接口：按交易所列出需要外部签名库的条目 */
  signers?: VaultSignerRow[];
  /** 兼容旧后端 */
  lighter_signer?: { state: 'not_configured' | 'loaded' | 'missing'; detail: string | null };
}

export interface KeyMeta {
  /** 密钥槽位名，例如 `agent`、`api:<下标>`、`api_key` */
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
  params: Record<string, unknown>;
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
  /** 账户模式（如标准账户 / 统一账户…）；无此概念的交易所为 null */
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

/** 账户的主标识文本：按 schema 的首个必填参数取值（兼容无 schema 时兜底） */
export function accountRef(a: Account, schema?: AccountSchema): string {
  const p = a.params ?? {};
  const primary = schema?.params.find((f) => f.required) ?? schema?.params[0];
  if (primary) {
    const val = p[primary.key];
    if (val != null && String(val) !== '') {
      return primary.kind === 'integer' ? `#${String(val)}` : String(val);
    }
  }
  if (typeof p.address === 'string' && p.address) return p.address;
  if (p.account_index != null) return `#${String(p.account_index)}`;
  const first = Object.values(p).find((v) => v != null && String(v) !== '');
  return first != null ? String(first) : '—';
}

export function accountScope(a: Account, schema?: AccountSchema): string | null {
  const p = a.params ?? {};
  const scopeField = schema?.params.find((f) => f.kind === 'scope');
  const val = scopeField ? p[scopeField.key] : p.dex;
  return typeof val === 'string' && val.trim() !== '' ? val : null;
}

export function slotLabel(slot: string): string {
  if (slot.startsWith('api:')) return slot.replace('api:', 'API #');
  if (slot === 'api_key') return 'API Key';
  if (slot === 'api_secret') return 'API Secret';
  if (slot === 'passphrase') return 'Passphrase';
  return slot;
}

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
