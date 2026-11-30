import { useEffect, useMemo, useRef, useState } from 'react';
import { VenueBadge } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { useVenues, type AccountParamField, type VenueMeta } from '../../lib/venues';
import { Button, IconButton } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Input, Segmented, Switch } from '../../ui/controls';
import { slotLabel, type Account, type ExchangeId, type KeyMeta, type VaultStatus } from './types';

interface Props {
  open: boolean;
  /** null = 新建 */
  account: Account | null;
  vault: VaultStatus;
  onClose: () => void;
  onSaved: (a: Account) => void;
  onNeedUnlock: () => void;
}

/** 编号密钥列表的一行：新增行 index 可编辑；已保存的行 index 固定，secret 留空 = 保持不变 */
interface IndexedKeyRow {
  rid: number;
  index: string;
  secret: string;
  existing: KeyMeta | null;
  removed: boolean;
}

const ADDR = /^0x[0-9a-fA-F]{40}$/;
const HEX = /^(0x)?[0-9a-fA-F]+$/;
const SCOPE = /^[A-Za-z0-9_-]{1,32}$/;
let rowSeq = 0;
const newRow = (index = ''): IndexedKeyRow => ({ rid: ++rowSeq, index, secret: '', existing: null, removed: false });

function initParamValues(venue: VenueMeta | undefined, account: Account | null): Record<string, string> {
  const out: Record<string, string> = {};
  for (const f of venue?.account_schema.params ?? []) {
    const v = account?.params?.[f.key];
    out[f.key] = v != null ? String(v) : '';
  }
  return out;
}

function initIndexedRows(venue: VenueMeta | undefined, account: Account | null): IndexedKeyRow[] {
  const sec = venue?.account_schema.secrets;
  if (!sec || sec.kind !== 'indexed_keys') return [];
  if (account) {
    return account.keys
      .filter((k) => k.slot.startsWith(sec.slot_prefix))
      .map((k) => ({ rid: ++rowSeq, index: k.slot.slice(sec.slot_prefix.length), secret: '', existing: k, removed: false }));
  }
  return [newRow('4'), newRow('5')];
}

function isFieldVisible(f: AccountParamField, custom: boolean): boolean {
  // chain_id 仅在自定义网络时展示和必填
  if (f.key === 'chain_id') return custom;
  return true;
}

/** 100% 由 `VenueMeta.account_schema` 驱动的账户新建 / 编辑抽屉，无交易所硬编码分支。 */
export function AccountForm({ open, account, vault, onClose, onSaved, onNeedUnlock }: Props) {
  const { venues, byId, venueName, defaultNetwork } = useVenues();
  const edit = account !== null;

  const [exchange, setExchange] = useState<ExchangeId>(() => venues[0]?.id ?? 'hyperliquid');
  const [label, setLabel] = useState('');
  const [network, setNetwork] = useState('');
  const [restUrl, setRestUrl] = useState('');
  const [enabled, setEnabled] = useState(true);
  const [notes, setNotes] = useState('');
  const [paramVals, setParamVals] = useState<Record<string, string>>({});

  // 密钥状态：覆盖 single / indexed_keys / key_pair 三种 schema
  const [slotVals, setSlotVals] = useState<Record<string, string>>({});
  const [slotModes, setSlotModes] = useState<Record<string, 'keep' | 'replace' | 'remove'>>({});
  const [rows, setRows] = useState<IndexedKeyRow[]>([]);

  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const [serverErr, setServerErr] = useState<string | null>(null);
  const bodyRef = useRef<HTMLDivElement>(null);

  const venue = byId(exchange);
  const schema = venue?.account_schema;
  const secretsSchema = schema?.secrets;
  const networks = venue?.networks ?? [];
  const preset = networks.find((n) => n.id === network);
  const custom = network === 'custom';

  // 每次打开按当前账户重置表单
  useEffect(() => {
    if (!open) return;
    setTried(false);
    setServerErr(null);
    setBusy(false);
    const a = account;
    const ex: ExchangeId = a?.exchange ?? venues[0]?.id ?? 'hyperliquid';
    const meta = byId(ex);
    setExchange(ex);
    setLabel(a?.label ?? '');
    setNetwork(a?.network ?? defaultNetwork(ex));
    setRestUrl(a?.rest_url ?? '');
    setEnabled(a?.enabled ?? true);
    setNotes(a?.notes ?? '');
    setParamVals(initParamValues(meta, a));
    setSlotVals({});
    setSlotModes({});
    setRows(initIndexedRows(meta, a));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, account]);

  const switchExchange = (ex: ExchangeId) => {
    const meta = byId(ex);
    setExchange(ex);
    setNetwork(defaultNetwork(ex));
    setRestUrl('');
    setParamVals(initParamValues(meta, null));
    setSlotVals({});
    setSlotModes({});
    setRows(initIndexedRows(meta, null));
    setTried(false);
    setServerErr(null);
  };

  const setParam = (key: string, val: string) => setParamVals((p) => ({ ...p, [key]: val }));
  const setSlot = (slot: string, val: string) => setSlotVals((s) => ({ ...s, [slot]: val }));
  const setSlotMode = (slot: string, mode: 'keep' | 'replace' | 'remove') => setSlotModes((m) => ({ ...m, [slot]: mode }));
  const setRow = (rid: number, patch: Partial<IndexedKeyRow>) => setRows((rs) => rs.map((r) => (r.rid === rid ? { ...r, ...patch } : r)));

  // ---- 前端校验（按 schema.params & schema.secrets；后端仍会再校验一次）
  const errors = useMemo(() => {
    const e: Record<string, string> = {};
    if (!label.trim()) e.label = '请填写名称';
    else if (label.trim().length > 64) e.label = '名称不超过 64 个字符';
    if (custom && !/^https?:\/\/\S+$/.test(restUrl.trim())) {
      e.restUrl = '自定义网络需要填写 http(s):// 开头的 REST 地址';
    }

    for (const f of schema?.params ?? []) {
      if (!isFieldVisible(f, custom)) continue;
      const raw = (paramVals[f.key] ?? '').trim();
      const req = f.required || (f.key === 'chain_id' && custom);
      if (!raw) {
        if (req) e[`p:${f.key}`] = `请填写 ${f.label}`;
        continue;
      }
      if (f.kind === 'address' && !ADDR.test(raw)) e[`p:${f.key}`] = '需要 0x 开头的 40 位十六进制地址';
      else if (f.kind === 'integer' && !/^\d+$/.test(raw)) e[`p:${f.key}`] = `${f.label} 必须是非负整数`;
      else if (f.kind === 'number') {
        const n = Number(raw);
        if (!Number.isFinite(n) || n < -50 || n > 100) e[`p:${f.key}`] = `${f.label} 必须是 -50 到 100 之间的数字`;
      } else if (f.kind === 'scope' && !SCOPE.test(raw)) e[`p:${f.key}`] = '只能包含字母、数字、下划线和连字符';
    }

    if (secretsSchema?.kind === 'single') {
      const k = (slotVals[secretsSchema.slot] ?? '').trim();
      if (k && !(HEX.test(k) && k.replace(/^0x/, '').length === 64)) {
        e[`s:${secretsSchema.slot}`] = `${secretsSchema.label} 需要 64 位十六进制（可带 0x）`;
      }
    } else if (secretsSchema?.kind === 'indexed_keys') {
      const seen = new Set<string>();
      rows.forEach((r) => {
        if (r.removed) return;
        const idx = r.index.trim();
        const s = r.secret.trim();
        if (!r.existing && !s) return;
        const n = Number(idx);
        if (!/^\d+$/.test(idx) || n < secretsSchema.index_min || n > secretsSchema.index_max) {
          e[`row${r.rid}`] = `下标必须是 ${secretsSchema.index_min}–${secretsSchema.index_max} 的整数`;
        } else if (seen.has(idx)) {
          e[`row${r.rid}`] = '下标重复';
        } else if (s && !(HEX.test(s) && s.replace(/^0x/, '').length >= 32)) {
          e[`row${r.rid}`] = '私钥是十六进制（至少 32 个字符，可带 0x）';
        }
        seen.add(idx);
      });
    } else if (secretsSchema?.kind === 'key_pair') {
      const anyTyped = secretsSchema.slots.some((s) => (slotVals[s.slot] ?? '').trim() !== '');
      if (anyTyped) {
        for (const s of secretsSchema.slots) {
          const hasExisting = account?.keys.some((k) => k.slot === s.slot) ?? false;
          if (s.required && !hasExisting && !(slotVals[s.slot] ?? '').trim()) {
            e[`s:${s.slot}`] = `请填写 ${s.label}`;
          }
        }
      }
    }

    return e;
  }, [label, custom, restUrl, schema, paramVals, secretsSchema, slotVals, rows, account]);

  const hasSecretsTyped = Object.values(slotVals).some((v) => v !== '') || rows.some((r) => r.secret !== '');
  const hasNewSecrets = Object.values(slotVals).some((v) => v.trim() !== '') || rows.some((r) => !r.removed && r.secret.trim() !== '');
  const dirty =
    open &&
    !busy &&
    (hasSecretsTyped ||
      label !== (account?.label ?? '') ||
      notes !== (account?.notes ?? '') ||
      (schema?.params ?? []).some((f) => (paramVals[f.key] ?? '') !== (account?.params?.[f.key] != null ? String(account.params[f.key]) : '')));

  const show = (k: string) => (tried ? errors[k] : undefined);

  const save = async () => {
    setTried(true);
    setServerErr(null);
    if (Object.keys(errors).length) {
      bodyRef.current?.querySelector('.has-error')?.scrollIntoView({ block: 'center', behavior: 'smooth' });
      return;
    }
    if (hasNewSecrets && !vault.unlocked) {
      toast.warning({ title: '需要先解锁密钥库', description: '要写入或替换私钥，先输入口令解锁。' });
      onNeedUnlock();
      return;
    }

    // 组装通用 params
    const params: Record<string, unknown> = {};
    for (const f of schema?.params ?? []) {
      if (!isFieldVisible(f, custom)) {
        params[f.key] = null;
        continue;
      }
      const raw = (paramVals[f.key] ?? '').trim();
      if (!raw) params[f.key] = null;
      else if (f.kind === 'integer' || f.kind === 'number') params[f.key] = Number(raw);
      else params[f.key] = raw;
    }

    // 组装通用 secrets: { slots: Record<string, string> } & remove_keys: string[]
    const slots: Record<string, string> = {};
    const remove_keys: string[] = [];

    if (secretsSchema?.kind === 'single') {
      const val = (slotVals[secretsSchema.slot] ?? '').trim();
      if (val) slots[secretsSchema.slot] = val;
      if (slotModes[secretsSchema.slot] === 'remove' && account?.keys.some((k) => k.slot === secretsSchema.slot)) {
        remove_keys.push(secretsSchema.slot);
      }
    } else if (secretsSchema?.kind === 'indexed_keys') {
      for (const r of rows) {
        if (!r.removed && r.secret.trim()) {
          slots[`${secretsSchema.slot_prefix}${r.index.trim()}`] = r.secret.trim();
        }
        if (r.removed && r.existing) {
          remove_keys.push(r.existing.slot);
        }
      }
    } else if (secretsSchema?.kind === 'key_pair') {
      for (const s of secretsSchema.slots) {
        const val = (slotVals[s.slot] ?? '').trim();
        if (val) slots[s.slot] = val;
        if (slotModes[s.slot] === 'remove' && account?.keys.some((k) => k.slot === s.slot)) {
          remove_keys.push(s.slot);
        }
      }
    }

    const common = { label: label.trim(), network, rest_url: custom ? restUrl.trim() : null, enabled, notes, params };

    setBusy(true);
    try {
      const saved = edit
        ? await api.patch<Account>(`/api/accounts/${account.id}`, { ...common, secrets: { slots }, remove_keys })
        : await api.post<Account>('/api/accounts', { exchange, ...common, secrets: { slots } });
      toast.success(edit ? '账户已更新' : '账户已添加');
      onSaved(saved);
    } catch (e) {
      setServerErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const venueOptions = venues.map((v) => ({ value: v.id, label: v.name }));
  const visibleParams = (schema?.params ?? []).filter((f) => isFieldVisible(f, custom));
  const savedKeyMap = new Map((account?.keys ?? []).map((k) => [k.slot, k]));

  const renderSingleSlot = (slot: string, slotLabelText: string, placeholder: string, help?: string, required?: boolean) => {
    const saved = savedKeyMap.get(slot) ?? null;
    const mode = slotModes[slot] ?? 'keep';
    const val = slotVals[slot] ?? '';
    const err = show(`s:${slot}`);
    const derivedAddr = schema?.readonly_params?.[0] ? account?.params?.[schema.readonly_params[0].key] : null;
    return (
      <Field key={slot} label={slotLabelText} required={required && !saved} error={err} hint={saved ? undefined : help}>
        {saved && mode !== 'replace' ? (
          <div className="saved-key">
            <span className={`key-chip ${mode === 'remove' ? 'is-removed' : ''}`}>
              <span className="key-chip-name">{slotLabel(saved.slot)}</span>
              <code>指纹 {saved.hint}</code>
            </span>
            {typeof derivedAddr === 'string' && derivedAddr && <code className="saved-key-addr">{derivedAddr}</code>}
            <div className="saved-key-actions">
              {mode === 'remove' ? (
                <Button size="sm" variant="ghost" onClick={() => setSlotMode(slot, 'keep')}>
                  撤销删除
                </Button>
              ) : (
                <>
                  <Button size="sm" onClick={() => setSlotMode(slot, 'replace')}>
                    替换
                  </Button>
                  <Button size="sm" variant="ghost" onClick={() => setSlotMode(slot, 'remove')}>
                    删除
                  </Button>
                </>
              )}
            </div>
          </div>
        ) : (
          <div className="saved-key">
            <Input secret mono aria-label={slotLabelText} value={val} onChange={(v) => setSlot(slot, v)} placeholder={placeholder} invalid={!!err} className="grow" />
            {saved && (
              <Button
                size="sm"
                variant="ghost"
                onClick={() => {
                  setSlot(slot, '');
                  setSlotMode(slot, 'keep');
                }}
              >
                取消
              </Button>
            )}
          </div>
        )}
      </Field>
    );
  };

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={520}
      closeOnMask={!busy}
      dirty={dirty}
      title={edit ? '编辑账户' : '添加账户'}
      description={edit ? `${venueName(exchange)} · 修改后立即生效，之前的校验结果会保留到下次校验。` : '密钥加密后保存在本机，保存后页面再也看不到它。'}
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" icon="check" loading={busy} onClick={() => void save()}>
            {edit ? '保存修改' : '添加账户'}
          </Button>
        </>
      }
    >
      <div className="form-stack" ref={bodyRef}>
        {venue?.capabilities.security_note && (
          <div className="callout" role="note">
            <b>安全提示：</b>
            {venue.capabilities.security_note}
          </div>
        )}

        {!edit && (
          <Field label="交易所">
            {venueOptions.length > 3 ? (
              <Select<string> aria-label="交易所" value={exchange} onChange={switchExchange} options={venueOptions} />
            ) : (
              <Segmented<string> aria-label="交易所" value={exchange} onChange={switchExchange} options={venueOptions} />
            )}
          </Field>
        )}

        <Field label="名称" required error={show('label')} hint="用来在列表里区分账户，不能重名">
          <Input aria-label="名称" value={label} onChange={setLabel} placeholder={`例如：${venue?.short_name ?? venueName(exchange)} 主账户`} invalid={!!show('label')} />
        </Field>

        <div className="form-row">
          <Field label="网络" required>
            <Select<string> aria-label="网络" value={network} onChange={setNetwork} options={networks.map((n) => ({ value: n.id, label: n.label }))} />
          </Field>
          <Field label="启用">
            <div className="switch-row">
              <Switch aria-label="启用该账户" checked={enabled} onChange={setEnabled} />
              <span className="muted">{enabled ? '启用' : '停用'}</span>
            </div>
          </Field>
        </div>

        {custom ? (
          <Field label="REST 地址" required error={show('restUrl')} hint="例如 http://127.0.0.1:8000；末尾的 / 会被去掉">
            <Input mono aria-label="REST 地址" value={restUrl} onChange={setRestUrl} placeholder="https://" invalid={!!show('restUrl')} />
          </Field>
        ) : (
          preset?.rest && (
            <p className="field-msg preset-line">
              REST：<code>{preset.rest}</code>
              {preset.chain_id != null && (
                <>
                  {' '}
                  · chain_id <code>{preset.chain_id}</code>
                </>
              )}
            </p>
          )
        )}

        {visibleParams.map((f) => {
          const err = show(`p:${f.key}`);
          const req = f.required || (f.key === 'chain_id' && custom);
          return (
            <Field key={f.key} label={f.label} required={req} error={err} hint={f.help || undefined}>
              <Input mono aria-label={f.label} value={paramVals[f.key] ?? ''} onChange={(v) => setParam(f.key, v)} placeholder={f.placeholder} invalid={!!err} />
            </Field>
          );
        })}

        {secretsSchema?.kind === 'single' && renderSingleSlot(secretsSchema.slot, secretsSchema.label, secretsSchema.placeholder, secretsSchema.help)}

        {secretsSchema?.kind === 'indexed_keys' && (
          <Field label={secretsSchema.label} hint={secretsSchema.help}>
            <div className="key-rows">
              {rows.map((r) => {
                const err = show(`row${r.rid}`);
                return (
                  <div key={r.rid} className={`key-row ${err ? 'has-error' : ''} ${r.removed ? 'is-removed' : ''}`}>
                    <div className="key-row-main">
                      <Input mono size="sm" aria-label="API key 下标" className="key-idx" value={r.index} onChange={(v) => setRow(r.rid, { index: v })} placeholder="下标" disabled={!!r.existing} invalid={!!err} />
                      {r.existing ? (
                        r.removed ? (
                          <span className="muted key-row-note">将在保存时删除（指纹 {r.existing.hint}）</span>
                        ) : (
                          <Input secret mono size="sm" aria-label={`API 私钥 #${r.index}`} className="grow" value={r.secret} onChange={(v) => setRow(r.rid, { secret: v })} placeholder={`已保存 · 指纹 ${r.existing.hint} · 留空保持不变`} invalid={!!err} />
                        )
                      ) : (
                        <Input secret mono size="sm" aria-label="API 私钥" className="grow" value={r.secret} onChange={(v) => setRow(r.rid, { secret: v })} placeholder={secretsSchema.placeholder} invalid={!!err} />
                      )}
                      {r.existing && r.removed ? (
                        <Button size="sm" variant="ghost" onClick={() => setRow(r.rid, { removed: false })}>
                          撤销
                        </Button>
                      ) : (
                        <IconButton
                          icon="trash"
                          size="sm"
                          label={r.existing ? `删除已保存的 ${slotLabel(r.existing.slot)}` : '移除这一行'}
                          onClick={() => (r.existing ? setRow(r.rid, { removed: true, secret: '' }) : setRows((rs) => rs.filter((x) => x.rid !== r.rid)))}
                        />
                      )}
                    </div>
                    {err && (
                      <p className="field-msg field-err" role="alert">
                        {err}
                      </p>
                    )}
                  </div>
                );
              })}
              <Button size="sm" variant="ghost" icon="plus" onClick={() => setRows((rs) => [...rs, newRow()])}>
                添加一把 key
              </Button>
            </div>
          </Field>
        )}

        {secretsSchema?.kind === 'key_pair' && (
          <>
            {secretsSchema.slots.map((s) => renderSingleSlot(s.slot, s.label, s.placeholder, undefined, s.required))}
            {secretsSchema.help && <p className="field-msg">{secretsSchema.help}</p>}
          </>
        )}

        <Field label="备注（可选）" hint="例如用途、资金规模、风险提示">
          <Input aria-label="备注" value={notes} onChange={setNotes} placeholder="备注" />
        </Field>

        {hasNewSecrets && !vault.unlocked && (
          <div className="callout callout-warn" role="status">
            密钥库目前是锁定状态。保存时会先请你输入口令解锁。
          </div>
        )}
        {serverErr && (
          <p className="form-err" role="alert">
            {serverErr}
          </p>
        )}
        {edit && (
          <p className="muted form-foot">
            <VenueBadge venue={exchange} /> 交易所不能更改；要换交易所请新建账户。
          </p>
        )}
      </div>
    </Drawer>
  );
}
