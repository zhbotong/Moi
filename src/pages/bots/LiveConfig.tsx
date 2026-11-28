import { useEffect, useMemo, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { api, errorMessage } from '../../lib/api';
import { useVenues, type VenueId, type VenueMeta } from '../../lib/venues';
import { Field } from '../../ui/Field';
import { Select } from '../../ui/Select';
import { Input, Switch } from '../../ui/controls';
import type { LiveConfigRow } from './types';

interface AccountBrief {
  id: number;
  exchange: VenueId;
  label: string;
  network: string;
  enabled: boolean;
  params?: Record<string, unknown>;
  keys: { slot: string }[];
}

export interface LiveLegText {
  accountId: string;
  tier: string;
  keyOpen: string;
  keyGuard: string;
  setLeverage: boolean;
}

/** 实盘配置的表单状态（按腿 A / 腿 B 组织，提交时同时兼容新旧字段） */
export interface LiveText {
  legA: LiveLegText;
  legB: LiveLegText;
  leverage: string;
}

const emptyLeg = (): LiveLegText => ({ accountId: '', tier: 'standard', keyOpen: '', keyGuard: '', setLeverage: false });

export function liveToText(c?: LiveConfigRow | null): LiveText {
  if (!c) return { legA: emptyLeg(), legB: emptyLeg(), leverage: '3' };
  const la = c.legs?.leg_a;
  const lb = c.legs?.leg_b;
  return {
    legA: {
      accountId: String(la?.account_id ?? c.hl_account_id ?? ''),
      tier: la?.fee_tier ?? 'standard',
      keyOpen: la?.key_open != null ? String(la.key_open) : '',
      keyGuard: la?.key_guard != null ? String(la.key_guard) : '',
      setLeverage: la?.set_leverage ?? c.set_leverage ?? false,
    },
    legB: {
      accountId: String(lb?.account_id ?? c.lt_account_id ?? ''),
      tier: lb?.fee_tier ?? c.lt_tier ?? 'standard',
      keyOpen: String(lb?.key_open ?? c.key_open ?? ''),
      keyGuard: String(lb?.key_guard ?? c.key_guard ?? ''),
      setLeverage: lb?.set_leverage ?? false,
    },
    leverage: String(c.leverage ?? 3),
  };
}

export function liveBody(t: LiveText, venueA: VenueId, venueB: VenueId, overrides?: { leverage?: string; setLeverage?: boolean }) {
  const lev = Number(overrides?.leverage ?? t.leverage);
  const setLev = overrides?.setLeverage ?? t.legA.setLeverage;
  const keyOpen = t.legB.keyOpen !== '' ? Number(t.legB.keyOpen) : t.legA.keyOpen !== '' ? Number(t.legA.keyOpen) : 0;
  const keyGuard = t.legB.keyGuard !== '' ? Number(t.legB.keyGuard) : t.legA.keyGuard !== '' ? Number(t.legA.keyGuard) : 0;
  const tier = t.legB.tier || t.legA.tier || 'standard';
  return {
    hl_account_id: Number(t.legA.accountId),
    lt_account_id: Number(t.legB.accountId),
    lt_tier: tier,
    key_open: keyOpen,
    key_guard: keyGuard,
    leverage: lev,
    set_leverage: setLev,
    legs: {
      leg_a: {
        account_id: Number(t.legA.accountId),
        venue: venueA,
        fee_tier: t.legA.tier || undefined,
        key_open: t.legA.keyOpen !== '' ? Number(t.legA.keyOpen) : undefined,
        key_guard: t.legA.keyGuard !== '' ? Number(t.legA.keyGuard) : undefined,
        set_leverage: setLev,
      },
      leg_b: {
        account_id: Number(t.legB.accountId),
        venue: venueB,
        fee_tier: t.legB.tier || undefined,
        key_open: t.legB.keyOpen !== '' ? Number(t.legB.keyOpen) : undefined,
        key_guard: t.legB.keyGuard !== '' ? Number(t.legB.keyGuard) : undefined,
        set_leverage: t.legB.setLeverage,
      },
    },
  };
}

export function liveValid(t: LiveText, metaA?: VenueMeta, metaB?: VenueMeta): boolean {
  if (!t.legA.accountId || !t.legB.accountId) return false;
  if (!/^\d+$/.test(t.leverage.trim())) return false;
  const checkIndexed = (leg: LiveLegText, meta?: VenueMeta) => {
    if (meta?.account_schema.secrets.kind !== 'indexed_keys') return true;
    return /^\d+$/.test(leg.keyOpen.trim()) && /^\d+$/.test(leg.keyGuard.trim());
  };
  return checkIndexed(t.legA, metaA) && checkIndexed(t.legB, metaB);
}

function indexedKeysOf(account: AccountBrief | undefined, prefix: string): string[] {
  const re = new RegExp(`^${prefix.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(\\d+)$`);
  return [
    ...new Set(
      (account?.keys ?? [])
        .map((k) => k.slot.match(re)?.[1])
        .filter((x): x is string => x != null)
        .map(Number)
        .filter((n) => Number.isInteger(n) && n >= 0),
    ),
  ]
    .sort((a, b) => a - b)
    .map(String);
}

function indexedKeyDefaults(account: AccountBrief | undefined, prefix: string, current?: Pick<LiveLegText, 'keyOpen' | 'keyGuard'>): Pick<LiveLegText, 'keyOpen' | 'keyGuard'> {
  const keys = indexedKeysOf(account, prefix);
  const keyOpen = current && keys.includes(current.keyOpen) ? current.keyOpen : (keys.find((k) => k !== current?.keyGuard) ?? keys[0] ?? '');
  const keyGuard = current && keys.includes(current.keyGuard) ? current.keyGuard : (keys.find((k) => k !== keyOpen) ?? keyOpen);
  return { keyOpen, keyGuard };
}

/** 能力驱动的实盘配置表单：按腿 A / 腿 B 所属交易所动态筛选账户、按能力展示编号密钥 / 费率档 / 杠杆开关。 */
export function LiveConfigForm({
  value,
  onChange,
  venueA,
  venueB,
  sizingManaged = false,
}: {
  sizingManaged?: boolean;
  venueA: VenueId;
  venueB: VenueId;
  value: LiveText;
  onChange: (v: LiveText) => void;
}) {
  const { byId, venueName } = useVenues();
  const [accounts, setAccounts] = useState<AccountBrief[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const initRef = useRef<{ a: string | null; b: string | null }>({ a: null, b: null });

  useEffect(() => {
    let alive = true;
    api
      .get<{ accounts: AccountBrief[] }>('/api/accounts')
      .then((r) => alive && setAccounts(r.accounts))
      .catch((e) => alive && setError(errorMessage(e)));
    return () => {
      alive = false;
    };
  }, []);

  const metaA = byId(venueA);
  const metaB = byId(venueB);
  const nameA = venueName(venueA);
  const nameB = venueName(venueB);

  const optsFor = (ex: VenueId) => (accounts ?? []).filter((a) => a.exchange === ex).map((a) => ({ value: String(a.id), label: `${a.label}${a.enabled ? '' : '（已停用）'} · ${a.network}` }));
  const optsA = useMemo(() => optsFor(venueA), [accounts, venueA]);
  const optsB = useMemo(() => optsFor(venueB), [accounts, venueB]);

  const acctA = accounts?.find((a) => String(a.id) === value.legA.accountId);
  const acctB = accounts?.find((a) => String(a.id) === value.legB.accountId);

  const patchLeg = (which: 'legA' | 'legB', patch: Partial<LiveLegText>) => onChange({ ...value, [which]: { ...value[which], ...patch } });

  // 当交易所变化导致当前选中账户不再属于该交易所时，自动清空
  useEffect(() => {
    if (!accounts) return;
    let changed = false;
    const next = { ...value };
    if (value.legA.accountId && !accounts.some((a) => String(a.id) === value.legA.accountId && a.exchange === venueA)) {
      next.legA = { ...emptyLeg(), tier: metaA?.capabilities.fee_tiers[0]?.id ?? 'standard' };
      initRef.current.a = null;
      changed = true;
    }
    if (value.legB.accountId && !accounts.some((a) => String(a.id) === value.legB.accountId && a.exchange === venueB)) {
      next.legB = { ...emptyLeg(), tier: metaB?.capabilities.fee_tiers[0]?.id ?? 'standard' };
      initRef.current.b = null;
      changed = true;
    }
    if (changed) onChange(next);
  }, [accounts, venueA, venueB, value, onChange, metaA, metaB]);

  // 编号密钥自动带入默认值
  useEffect(() => {
    const secB = metaB?.account_schema.secrets;
    if (acctB && secB?.kind === 'indexed_keys' && initRef.current.b !== value.legB.accountId) {
      initRef.current.b = value.legB.accountId;
      const keys = indexedKeyDefaults(acctB, secB.slot_prefix, value.legB);
      if (keys.keyOpen !== value.legB.keyOpen || keys.keyGuard !== value.legB.keyGuard) patchLeg('legB', keys);
    }
    const secA = metaA?.account_schema.secrets;
    if (acctA && secA?.kind === 'indexed_keys' && initRef.current.a !== value.legA.accountId) {
      initRef.current.a = value.legA.accountId;
      const keys = indexedKeyDefaults(acctA, secA.slot_prefix, value.legA);
      if (keys.keyOpen !== value.legA.keyOpen || keys.keyGuard !== value.legA.keyGuard) patchLeg('legA', keys);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [acctA, acctB, metaA, metaB, value.legA.accountId, value.legB.accountId]);

  const selectAccount = (which: 'legA' | 'legB', id: string, meta?: VenueMeta) => {
    if (id === value[which].accountId) return;
    const acc = accounts?.find((a) => String(a.id) === id);
    const sec = meta?.account_schema.secrets;
    if (which === 'legA') initRef.current.a = id;
    else initRef.current.b = id;
    const keyPatch = sec?.kind === 'indexed_keys' ? indexedKeyDefaults(acc, sec.slot_prefix) : {};
    patchLeg(which, { accountId: id, ...keyPatch });
  };

  const renderLegExtras = (which: 'legA' | 'legB', name: string, leg: LiveLegText, acct: AccountBrief | undefined, meta?: VenueMeta) => {
    const sec = meta?.account_schema.secrets;
    const tiers = meta?.capabilities.fee_tiers ?? [];
    const indexed = sec?.kind === 'indexed_keys' ? indexedKeysOf(acct, sec.slot_prefix) : [];
    const hasScopedParam = Boolean(meta?.source_schema.has_scope && acct?.params?.[meta.source_schema.scope_key ?? 'dex']);
    return (
      <>
        {acct && acct.keys.length === 0 && <p className="form-err">这个 {name} 账户没有保存交易密钥（只读账户），不能实盘下单。</p>}
        {sec?.kind === 'indexed_keys' && (
          <div className="bf-grid">
            <Field label={`${name} API key（开仓）`} required hint={indexed.length ? `默认从账户带入，可修改。已保存：#${indexed.join('、#')}` : acct ? '该账户尚未保存 API key，请先到账户管理添加' : undefined}>
              <Input mono aria-label={`${name} 开仓 key 编号`} value={leg.keyOpen} onChange={(v) => patchLeg(which, { keyOpen: v })} disabled={!acct} placeholder={acct ? 'key 编号' : `先选择 ${name} 账户`} />
            </Field>
            <Field label={`${name} API key（守护）`} required hint="守护补单 / 回滚用。建议和开仓用不同的 key，各有独立的 nonce 流">
              <Input mono aria-label={`${name} 守护 key 编号`} value={leg.keyGuard} onChange={(v) => patchLeg(which, { keyGuard: v })} disabled={!acct} placeholder={acct ? 'key 编号' : `先选择 ${name} 账户`} />
            </Field>
          </div>
        )}
        {tiers.length > 0 && (
          <div className="bf-grid">
            <Field label={`${name} 费率档`} hint="决定用哪一档费率；各档吃单费率在策略模板的「手续费」里设置">
              <Select<string> aria-label={`${name} 费率档`} value={leg.tier} onChange={(v) => patchLeg(which, { tier: v })} options={tiers.map((t) => ({ value: t.id, label: t.label }))} />
            </Field>
          </div>
        )}
        {!sizingManaged && meta?.capabilities.supports_set_leverage && (
          <div className="lc-lev">
            {hasScopedParam ? (
              <span>{name} 子作用域标的在启动时设置全仓杠杆。</span>
            ) : (
              <>
                <Switch aria-label={`启动时设置 ${name} 杠杆`} checked={leg.setLeverage} onChange={(v) => patchLeg(which, { setLeverage: v })} />
                <span>
                  启动时替 {name} 设置杠杆<span className="muted">　默认不设，沿用交易所现有设置。</span>
                </span>
              </>
            )}
          </div>
        )}
      </>
    );
  };

  return (
    <div className="bf-sec lc">
      <div className="bf-sec-hd">
        <b>实盘配置</b>
        <span className="muted">
          一个实盘 Bot = 一条 lane：一个 {nameA} 账户 + 一个 {nameB} 账户。多个 Bot 可预先配置同一账户；启动时同一账户只允许一个实盘 Bot 运行。
        </span>
      </div>
      {error && <p className="form-err">{error}</p>}
      {accounts && (optsA.length === 0 || optsB.length === 0) && (
        <div className="callout callout-warn">
          实盘需要先在<Link to="/accounts">账户管理</Link>里添加 {nameA} 与 {nameB} 的交易账户（含密钥）。
        </div>
      )}
      <div className="bf-grid">
        <Field label={`${nameA} 账户（腿 A）`} required>
          <Select<string> aria-label={`${nameA} 账户`} value={value.legA.accountId} onChange={(v) => selectAccount('legA', v, metaA)} options={optsA} placeholder="选择账户" />
        </Field>
        <Field label={`${nameB} 账户（腿 B）`} required>
          <Select<string> aria-label={`${nameB} 账户`} value={value.legB.accountId} onChange={(v) => selectAccount('legB', v, metaB)} options={optsB} placeholder="选择账户" />
        </Field>
      </div>
      {renderLegExtras('legA', nameA, value.legA, acctA, metaA)}
      {renderLegExtras('legB', nameB, value.legB, acctB, metaB)}
      {!sizingManaged && (
        <div className="bf-grid">
          <Field label="杠杆" hint="用于权益校验与开仓前杠杆设置">
            <Input mono aria-label="杠杆" value={value.leverage} onChange={(v) => onChange({ ...value, leverage: v })} />
          </Field>
        </div>
      )}
      {sizingManaged && <p className="muted">杠杆使用上方的 Bot 仓位配置，开仓前设置到两个交易所。</p>}
    </div>
  );
}
