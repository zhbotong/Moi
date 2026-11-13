import { useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { api, errorMessage } from '../../lib/api';
import { Field } from '../../ui/Field';
import { Select } from '../../ui/Select';
import { Input, Switch } from '../../ui/controls';
import type { LiveConfigRow } from './types';

interface AccountBrief {
  id: number;
  exchange: 'hyperliquid' | 'lighter';
  label: string;
  network: string;
  enabled: boolean;
  params?: { dex?: string | null };
  keys: { slot: string }[];
}

/** 实盘配置的表单状态（文本，提交前再转数字） */
export interface LiveText {
  hl: string;
  lt: string;
  tier: string;
  keyOpen: string;
  keyGuard: string;
  leverage: string;
  setLeverage: boolean;
}

export const liveToText = (c?: LiveConfigRow | null): LiveText => ({
  hl: c ? String(c.hl_account_id) : '',
  lt: c ? String(c.lt_account_id) : '',
  tier: c?.lt_tier ?? 'standard',
  keyOpen: c ? String(c.key_open) : '4',
  keyGuard: c ? String(c.key_guard) : '5',
  leverage: c ? String(c.leverage) : '3',
  setLeverage: c?.set_leverage ?? false,
});

export function liveBody(t: LiveText) {
  return { hl_account_id: Number(t.hl), lt_account_id: Number(t.lt), lt_tier: t.tier, key_open: Number(t.keyOpen), key_guard: Number(t.keyGuard), leverage: Number(t.leverage), set_leverage: t.setLeverage };
}

export const liveValid = (t: LiveText) => t.hl !== '' && t.lt !== '' && [t.keyOpen, t.keyGuard, t.leverage].every((v) => /^\d+$/.test(v.trim()));

/** Bot 表单里的“实盘配置”：选 Hyperliquid 账户、Lighter 账户、两把 Lighter API key。密钥不在这里出现——它们在保险库里。 */
export function LiveConfigForm({ value, onChange, hedge = false }: { value: LiveText; onChange: (v: LiveText) => void; hedge?: boolean }) {
  const [accounts, setAccounts] = useState<AccountBrief[] | null>(null);
  const [error, setError] = useState<string | null>(null);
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

  const opts = (ex: 'hyperliquid' | 'lighter') => (accounts ?? []).filter((a) => a.exchange === ex).map((a) => ({ value: String(a.id), label: `${a.label}${a.enabled ? '' : '（已停用）'} · ${a.network}` }));
  const hl = accounts?.find((a) => String(a.id) === value.hl);
  const hip3 = Boolean(hl?.params?.dex);
  const lt = accounts?.find((a) => String(a.id) === value.lt);
  const lighterKeys = lt?.keys.filter((k) => k.slot.startsWith('api:')).map((k) => k.slot.slice(4)) ?? [];
  const set = (patch: Partial<LiveText>) => onChange({ ...value, ...patch });

  return (
    <div className="bf-sec lc">
      <div className="bf-sec-hd">
        <b>实盘配置</b>
        <span className="muted">一个实盘 Bot = 一条 lane：一个 Hyperliquid 账户 + 一个 Lighter 账户 + 两把 Lighter API key。多个 Bot 可以预先配置同一账户；启动时，同一账户只允许一个实盘 Bot 运行。</span>
      </div>
      {error && <p className="form-err">{error}</p>}
      {accounts && (opts('hyperliquid').length === 0 || opts('lighter').length === 0) && (
        <div className="callout callout-warn">
          实盘需要先在<Link to="/accounts">账户管理</Link>里添加一个 Hyperliquid 账户（带 agent 私钥）和一个 Lighter 账户（带 API 私钥）。
        </div>
      )}
      <div className="bf-grid">
        <Field label="Hyperliquid 账户" required>
          <Select<string> aria-label="Hyperliquid 账户" value={value.hl} onChange={(v) => set({ hl: v })} options={opts('hyperliquid')} placeholder="选择账户" />
        </Field>
        <Field label="Lighter 账户" required>
          <Select<string> aria-label="Lighter 账户" value={value.lt} onChange={(v) => set({ lt: v })} options={opts('lighter')} placeholder="选择账户" />
        </Field>
      </div>
      {hl && !hl.keys.some((k) => k.slot === 'agent') && <p className="form-err">这个 Hyperliquid 账户没有保存 agent 私钥，不能交易。</p>}
      <div className="bf-grid">
        <Field label="Lighter API key（开仓）" required hint={lighterKeys.length ? `这个账户里已保存的 key：#${lighterKeys.join('、#')}` : undefined}>
          <Input mono aria-label="开仓 key 编号" value={value.keyOpen} onChange={(v) => set({ keyOpen: v })} />
        </Field>
        <Field label="Lighter API key（守护）" required hint="守护补单 / 回滚用。建议和开仓用不同的 key，各有各的 nonce 流">
          <Input mono aria-label="守护 key 编号" value={value.keyGuard} onChange={(v) => set({ keyGuard: v })} />
        </Field>
      </div>
      <div className="bf-grid">
        <Field label="Lighter 费率档" hint="决定用哪一档费率；各档的 maker / taker 数值在策略模板的「手续费」里设">
          <Select<string>
            aria-label="Lighter 费率档"
            value={value.tier}
            onChange={(v) => set({ tier: v })}
            options={[
              { value: 'standard', label: 'Standard' },
              { value: 'plus', label: 'Plus' },
              { value: 'premium', label: 'Premium' },
            ]}
          />
        </Field>
        {!hedge && <Field label="杠杆" hint="用于权益校验；Entropy 等 HIP-3 在启动时设置全仓杠杆，主 dex 可选择是否设置">
          <Input mono aria-label="杠杆" value={value.leverage} onChange={(v) => set({ leverage: v })} />
        </Field>}
      </div>
      {hedge ? <p className="muted">本轮杠杆按上方的对冲配置、每个标的的交易所上限和爆仓距离计算，开仓前分别设置到两所。</p> : <div className="lc-lev">
        {hip3 ? <span>Entropy 等 HIP-3 标的启动时设置全仓杠杆；未开放全仓的标的不会退回逐仓。</span> : <>
          <Switch aria-label="启动时设置 Hyperliquid 杠杆" checked={value.setLeverage} onChange={(v) => set({ setLeverage: v })} />
          <span>启动时替 Hyperliquid 主 dex 设置逐仓杠杆<span className="muted">　默认不设，沿用交易所现有设置。</span></span>
        </>}
      </div>}
    </div>
  );
}
