import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { api, ApiError, errorMessage } from './api';

export type VenueId = string;

export interface NetworkPreset {
  id: string;
  label: string;
  rest: string | null;
  chain_id: number | null;
}

export interface FeeTierDescriptor {
  id: string;
  label: string;
  default_taker_bp: number;
  default_maker_bp: number;
}

export interface VenueCapabilities {
  book_mode: 'full_snapshot' | 'snapshot_plus_bbo' | 'incremental_nonce' | 'incremental_seq';
  order_types: ('ioc' | 'alo' | 'gtc')[];
  supports_cancel: boolean;
  supports_reduce_only: boolean;
  supports_batch: boolean;
  margin_modes: ('cross' | 'isolated')[];
  supports_set_leverage: boolean;
  requires_monotonic_intent_seq: boolean;
  default_latency_ms: number;
  default_stale_ms: number;
  min_notional_usd: number;
  fee_tiers: FeeTierDescriptor[];
  available_label: string;
  security_note: string;
}

export interface AccountParamField {
  key: string;
  label: string;
  kind: 'address' | 'string' | 'integer' | 'number' | 'scope';
  required: boolean;
  placeholder: string;
  help: string;
}

export interface AccountReadonlyParam {
  key: string;
  label: string;
}

export type AccountSecretsSchema =
  | { kind: 'single'; slot: string; label: string; placeholder: string; help: string }
  | { kind: 'indexed_keys'; slot_prefix: string; label: string; index_min: number; index_max: number; placeholder: string; help: string }
  | { kind: 'key_pair'; slots: { slot: string; label: string; required: boolean; placeholder: string }[]; help: string };

export interface AccountSchema {
  params: AccountParamField[];
  readonly_params: AccountReadonlyParam[];
  secrets: AccountSecretsSchema;
}

export interface SourceSchema {
  has_scope: boolean;
  scope_key: string | null;
  scope_label: string | null;
  scope_placeholder: string | null;
  scopes_endpoint: string | null;
}

export interface VenueSignerInfo {
  required: boolean;
  state: 'builtin' | 'loaded' | 'not_configured' | 'missing';
  detail: string | null;
}

/** 与后端 `GET /api/venues` 返回的 `VenueDescriptor` 一一对应 */
export interface VenueMeta {
  id: VenueId;
  name: string;
  short_name: string;
  kind: 'perp_dex' | 'cex' | 'dex';
  default_network: string;
  networks: NetworkPreset[];
  capabilities: VenueCapabilities;
  account_schema: AccountSchema;
  source_schema: SourceSchema;
  signer: VenueSignerInfo;
}

export interface VaultSignerRow {
  venue: VenueId;
  name: string;
  required: boolean;
  state: 'builtin' | 'loaded' | 'not_configured' | 'missing' | string;
  detail: string | null;
}

interface LegacyExchangePreset {
  id: string;
  name: string;
  networks: NetworkPreset[];
}

/** 兼容层：后端尚未提供 `/api/venues`（404）时，按已知交易所补齐元信息，未知交易所给通用默认值 */
function fallbackVenueMeta(id: string, name?: string, networks?: NetworkPreset[]): VenueMeta {
  const displayName = name || (id === 'hyperliquid' ? 'Hyperliquid' : id === 'lighter' ? 'Lighter' : id);
  const nets = networks ?? [];
  const defaultNet = nets.find((n) => n.id !== 'custom')?.id ?? nets[0]?.id ?? 'mainnet';

  if (id === 'hyperliquid') {
    return {
      id,
      name: displayName,
      short_name: 'HL',
      kind: 'perp_dex',
      default_network: nets.some((n) => n.id === 'mainnet') ? 'mainnet' : defaultNet,
      networks: nets,
      capabilities: {
        book_mode: 'snapshot_plus_bbo',
        order_types: ['ioc', 'alo', 'gtc'],
        supports_cancel: true,
        supports_reduce_only: true,
        supports_batch: true,
        margin_modes: ['cross', 'isolated'],
        supports_set_leverage: true,
        requires_monotonic_intent_seq: false,
        default_latency_ms: 850,
        default_stale_ms: 5000,
        min_notional_usd: 10,
        fee_tiers: [],
        available_label: '可提余额',
        security_note: '只填 agent 私钥，不要填主钱包私钥。agent 私钥只能交易、不能提币；填主钱包私钥会被拒绝保存。',
      },
      account_schema: {
        params: [
          {
            key: 'address',
            label: '账户地址',
            kind: 'address',
            required: true,
            placeholder: '0x…',
            help: '主账户或子账户地址，用来查询余额与持仓——不是 agent 地址（用 agent 地址查只会得到空账户）',
          },
          {
            key: 'dex',
            label: 'dex（可选）',
            kind: 'scope',
            required: false,
            placeholder: 'io',
            help: 'Entropy 填 io；主 perp 留空',
          },
          {
            key: 'vault_address',
            label: '子账户 / vault 地址（可选）',
            kind: 'address',
            required: false,
            placeholder: '0x…',
            help: '用子账户交易时填',
          },
          {
            key: 'taker_fee_bp',
            label: '吃单手续费 (bp，可选)',
            kind: 'number',
            required: false,
            placeholder: '4.5',
            help: '标准合约 Taker 费率（bp，1 bp = 0.01%），留空使用默认值 4.5 bp',
          },
          {
            key: 'growth_taker_fee_bp',
            label: 'Growth 吃单手续费 (bp，可选)',
            kind: 'number',
            required: false,
            placeholder: '0.9',
            help: 'HIP-3 Growth 品种 Taker 费率（bp），留空使用默认值 0.9 bp',
          },
          {
            key: 'maker_fee_bp',
            label: '挂单手续费 (bp，可选)',
            kind: 'number',
            required: false,
            placeholder: '1.5',
            help: 'Maker 费率（bp，负值代表返佣），留空使用默认值 1.5 bp',
          },
        ],
        readonly_params: [{ key: 'agent_address', label: 'agent 地址' }],
        secrets: {
          kind: 'single',
          slot: 'agent',
          label: 'agent 私钥',
          placeholder: '0x…（64 位十六进制）',
          help: '留空 = 只查看账户，不能交易',
        },
      },
      source_schema: {
        has_scope: true,
        scope_key: 'dex',
        scope_label: 'dex',
        scope_placeholder: '主 dex',
        scopes_endpoint: '/api/venues/hyperliquid/scopes',
      },
      signer: { required: false, state: 'builtin', detail: null },
    };
  }

  if (id === 'lighter') {
    return {
      id,
      name: displayName,
      short_name: 'LT',
      kind: 'perp_dex',
      default_network: nets.some((n) => n.id === 'robinhood') ? 'robinhood' : defaultNet,
      networks: nets,
      capabilities: {
        book_mode: 'incremental_nonce',
        order_types: ['ioc', 'gtc'],
        supports_cancel: true,
        supports_reduce_only: true,
        supports_batch: false,
        margin_modes: ['cross'],
        supports_set_leverage: true,
        requires_monotonic_intent_seq: true,
        default_latency_ms: 50,
        default_stale_ms: 5000,
        min_notional_usd: 10,
        fee_tiers: [
          { id: 'standard', label: 'Standard', default_taker_bp: 0, default_maker_bp: 0 },
          { id: 'plus', label: 'Plus', default_taker_bp: 2, default_maker_bp: 0 },
          { id: 'premium', label: 'Premium', default_taker_bp: 2, default_maker_bp: 0 },
        ],
        available_label: '可用余额',
        security_note: '只填 API 私钥，不要填主钱包私钥。API 私钥只能交易、不能提币。',
      },
      account_schema: {
        params: [
          {
            key: 'account_index',
            label: 'account_index',
            kind: 'integer',
            required: true,
            placeholder: '例如 12345',
            help: 'Lighter 账户编号',
          },
          {
            key: 'l1_address',
            label: 'L1 地址（可选）',
            kind: 'address',
            required: false,
            placeholder: '0x…',
            help: '填了会在校验时和账户绑定的 L1 地址交叉核对',
          },
          {
            key: 'chain_id',
            label: 'chain_id',
            kind: 'integer',
            required: false,
            placeholder: '466324',
            help: '自定义网络签名用',
          },
          {
            key: 'taker_fee_bp',
            label: '吃单手续费 (bp，可选)',
            kind: 'number',
            required: false,
            placeholder: '2.0',
            help: 'Lighter Taker 费率（bp，1 bp = 0.01%），Standard 账户填 0，留空使用默认值 2.0 bp',
          },
          {
            key: 'maker_fee_bp',
            label: '挂单手续费 (bp，可选)',
            kind: 'number',
            required: false,
            placeholder: '0',
            help: 'Lighter Maker 费率（bp，负值代表返佣），留空使用默认值 0 bp',
          },
        ],
        readonly_params: [],
        secrets: {
          kind: 'indexed_keys',
          slot_prefix: 'api:',
          label: 'API key',
          index_min: 0,
          index_max: 254,
          placeholder: '私钥（十六进制）',
          help: '每个下标一把私钥。建议开仓 / 守护分开用两把，各自走独立的 nonce 流。留空 = 只查看账户',
        },
      },
      source_schema: {
        has_scope: false,
        scope_key: null,
        scope_label: null,
        scope_placeholder: null,
        scopes_endpoint: null,
      },
      signer: { required: true, state: 'not_configured', detail: null },
    };
  }

  return {
    id,
    name: displayName,
    short_name: displayName.slice(0, 3).toUpperCase(),
    kind: 'perp_dex',
    default_network: defaultNet,
    networks: nets,
    capabilities: {
      book_mode: 'full_snapshot',
      order_types: ['ioc', 'gtc'],
      supports_cancel: true,
      supports_reduce_only: true,
      supports_batch: false,
      margin_modes: ['cross'],
      supports_set_leverage: false,
      requires_monotonic_intent_seq: false,
      default_latency_ms: 500,
      default_stale_ms: 5000,
      min_notional_usd: 10,
      fee_tiers: [],
      available_label: '可用余额',
      security_note: '只填交易专用 API 凭证，不要开启提币权限。',
    },
    account_schema: {
      params: [
        {
          key: 'address',
          label: '账户标识 / 地址',
          kind: 'string',
          required: false,
          placeholder: '账户地址或 UID',
          help: '',
        },
      ],
      readonly_params: [],
      secrets: {
        kind: 'key_pair',
        slots: [
          { slot: 'api_key', label: 'API Key', required: true, placeholder: 'API Key' },
          { slot: 'api_secret', label: 'API Secret', required: true, placeholder: 'API Secret' },
        ],
        help: '留空 = 只查看账户，不能交易',
      },
    },
    source_schema: {
      has_scope: false,
      scope_key: null,
      scope_label: null,
      scope_placeholder: null,
      scopes_endpoint: null,
    },
    signer: { required: false, state: 'builtin', detail: null },
  };
}

function normalizeVenue(raw: Partial<VenueMeta> & { id: string; name?: string; networks?: NetworkPreset[] }): VenueMeta {
  const base = fallbackVenueMeta(raw.id, raw.name, raw.networks);
  return {
    ...base,
    ...raw,
    name: raw.name ?? base.name,
    short_name: raw.short_name ?? base.short_name,
    default_network: raw.default_network ?? base.default_network,
    networks: raw.networks ?? base.networks,
    capabilities: raw.capabilities ? { ...base.capabilities, ...raw.capabilities } : base.capabilities,
    account_schema: raw.account_schema ? { ...base.account_schema, ...raw.account_schema } : base.account_schema,
    source_schema: raw.source_schema ? { ...base.source_schema, ...raw.source_schema } : base.source_schema,
    signer: raw.signer ? { ...base.signer, ...raw.signer } : base.signer,
  };
}

export interface VenuesContextValue {
  venues: VenueMeta[];
  loading: boolean;
  error: string | null;
  reload: () => Promise<void>;
  byId: (id: VenueId | null | undefined) => VenueMeta | undefined;
  venueName: (id: VenueId | null | undefined) => string;
  venueShort: (id: VenueId | null | undefined) => string;
  defaultNetwork: (id: VenueId) => string;
  capabilities: (id: VenueId | null | undefined) => VenueCapabilities | undefined;
}

const DEFAULT_VENUES: VenueMeta[] = [fallbackVenueMeta('hyperliquid'), fallbackVenueMeta('lighter')];

const VenuesCtx = createContext<VenuesContextValue | null>(null);

export function VenueProvider({ children }: { children: ReactNode }) {
  const [venues, setVenues] = useState<VenueMeta[]>(DEFAULT_VENUES);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      let list: VenueMeta[];
      try {
        const raw = await api.get<VenueMeta[] | { venues: VenueMeta[] }>('/api/venues');
        const arr = Array.isArray(raw) ? raw : (raw.venues ?? []);
        list = arr.map(normalizeVenue);
      } catch (e) {
        if (e instanceof ApiError && e.status === 404) {
          const legacy = await api.get<LegacyExchangePreset[]>('/api/exchanges');
          list = legacy.map((p) => normalizeVenue(p));
        } else {
          throw e;
        }
      }
      if (!alive.current) return;
      if (list.length > 0) setVenues(list);
      setError(null);
    } catch (e) {
      if (!alive.current) return;
      setError(errorMessage(e));
    } finally {
      if (alive.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  const value = useMemo<VenuesContextValue>(() => {
    const map = new Map(venues.map((v) => [v.id, v]));
    const byId = (id: VenueId | null | undefined) => (id ? map.get(id) : undefined);
    const venueName = (id: VenueId | null | undefined) => {
      if (!id) return '—';
      return map.get(id)?.name ?? fallbackVenueMeta(id).name;
    };
    const venueShort = (id: VenueId | null | undefined) => {
      if (!id) return '—';
      return map.get(id)?.short_name ?? fallbackVenueMeta(id).short_name;
    };
    const defaultNetwork = (id: VenueId) => map.get(id)?.default_network ?? fallbackVenueMeta(id).default_network;
    const capabilities = (id: VenueId | null | undefined) => byId(id)?.capabilities;
    return { venues, loading, error, reload, byId, venueName, venueShort, defaultNetwork, capabilities };
  }, [venues, loading, error, reload]);

  return <VenuesCtx.Provider value={value}>{children}</VenuesCtx.Provider>;
}

export function useVenues(): VenuesContextValue {
  const c = useContext(VenuesCtx);
  if (!c) throw new Error('useVenues 必须在 VenueProvider 里使用');
  return c;
}

export function fallbackVenueName(id: VenueId | null | undefined): string {
  if (!id) return '—';
  return fallbackVenueMeta(id).name;
}
