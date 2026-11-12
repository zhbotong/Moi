import { useEffect, useMemo, useRef, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button, IconButton } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Drawer } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Input, Segmented, Switch } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import { EXCHANGE_NAME, slotLabel, type Account, type ExchangeId, type ExchangePreset, type KeyMeta, type VaultStatus } from './types';

interface Props {
  open: boolean;
  /** null = 新建 */
  account: Account | null;
  presets: ExchangePreset[];
  vault: VaultStatus;
  onClose: () => void;
  onSaved: (a: Account) => void;
  onNeedUnlock: () => void;
}

/** Lighter 的一行 API key：新增行 index 可编辑；已保存的行 index 固定，secret 留空 = 保持不变 */
interface KeyRow {
  rid: number;
  index: string;
  secret: string;
  existing: KeyMeta | null;
  removed: boolean;
}

const ADDR = /^0x[0-9a-fA-F]{40}$/;
const HEX = /^(0x)?[0-9a-fA-F]+$/;
let rowSeq = 0;
const newRow = (index = ''): KeyRow => ({ rid: ++rowSeq, index, secret: '', existing: null, removed: false });

const EXCHANGE_OPTIONS = (Object.keys(EXCHANGE_NAME) as ExchangeId[]).map((v) => ({ value: v, label: EXCHANGE_NAME[v] }));

export function AccountForm({ open, account, presets, vault, onClose, onSaved, onNeedUnlock }: Props) {
  const edit = account !== null;
  const [exchange, setExchange] = useState<ExchangeId>('hyperliquid');
  const [label, setLabel] = useState('');
  const [network, setNetwork] = useState('mainnet');
  const [restUrl, setRestUrl] = useState('');
  const [enabled, setEnabled] = useState(true);
  const [notes, setNotes] = useState('');
  // Hyperliquid
  const [address, setAddress] = useState('');
  const [dex, setDex] = useState('');
  const [vaultAddr, setVaultAddr] = useState('');
  const [agentKey, setAgentKey] = useState('');
  const [agentMode, setAgentMode] = useState<'keep' | 'replace' | 'remove'>('keep');
  // Lighter
  const [accountIndex, setAccountIndex] = useState('');
  const [l1, setL1] = useState('');
  const [chainId, setChainId] = useState('');
  const [rows, setRows] = useState<KeyRow[]>([]);

  const [tried, setTried] = useState(false);
  const [busy, setBusy] = useState(false);
  const [serverErr, setServerErr] = useState<string | null>(null);
  const bodyRef = useRef<HTMLDivElement>(null);

  // 每次打开都按当前账户重置表单
  useEffect(() => {
    if (!open) return;
    setTried(false);
    setServerErr(null);
    setBusy(false);
    const a = account;
    const ex: ExchangeId = a?.exchange ?? 'hyperliquid';
    setExchange(ex);
    setLabel(a?.label ?? '');
    setNetwork(a?.network ?? (ex === 'hyperliquid' ? 'mainnet' : 'robinhood'));
    setRestUrl(a?.rest_url ?? '');
    setEnabled(a?.enabled ?? true);
    setNotes(a?.notes ?? '');
    setAddress(a?.params.address ?? '');
    setDex(a?.params.dex ?? '');
    setVaultAddr(a?.params.vault_address ?? '');
    setAgentKey('');
    setAgentMode('keep');
    setAccountIndex(a?.params.account_index != null ? String(a.params.account_index) : '');
    setL1(a?.params.l1_address ?? '');
    setChainId(a?.params.chain_id != null ? String(a.params.chain_id) : '');
    setRows(
      ex === 'lighter' && a
        ? a.keys.map((k) => ({ rid: ++rowSeq, index: k.slot.replace('api:', ''), secret: '', existing: k, removed: false }))
        : ex === 'lighter'
          ? [newRow('4'), newRow('5')]
          : [],
    );
  }, [open, account]);

  const switchExchange = (ex: ExchangeId) => {
    setExchange(ex);
    setNetwork(ex === 'hyperliquid' ? 'mainnet' : 'robinhood');
    setRestUrl('');
    setRows(ex === 'lighter' ? [newRow('4'), newRow('5')] : []);
  };

  const networks = useMemo(() => presets.find((p) => p.id === exchange)?.networks ?? [], [presets, exchange]);
  const preset = networks.find((n) => n.id === network);
  const custom = network === 'custom';
  const savedAgent = account?.keys.find((k) => k.slot === 'agent') ?? null;

  // ---- 校验（与后端规则一致；后端仍会再校验一次）
  const errors = useMemo(() => {
    const e: Record<string, string> = {};
    if (!label.trim()) e.label = '请填写名称';
    else if (label.trim().length > 64) e.label = '名称不超过 64 个字符';
    if (custom) {
      if (!/^https?:\/\/\S+$/.test(restUrl.trim())) e.restUrl = '自定义网络需要填写 http(s):// 开头的 REST 地址';
    }
    if (exchange === 'hyperliquid') {
      if (!ADDR.test(address.trim())) e.address = '需要 0x 开头的 40 位十六进制地址';
      if (dex.trim() && !/^[A-Za-z0-9_-]{1,32}$/.test(dex.trim())) e.dex = '只能包含字母、数字、下划线和连字符';
      if (vaultAddr.trim() && !ADDR.test(vaultAddr.trim())) e.vaultAddr = '需要 0x 开头的 40 位十六进制地址';
      const k = agentKey.trim();
      if (k && !(HEX.test(k) && k.replace(/^0x/, '').length === 64)) e.agentKey = 'agent 私钥是 64 位十六进制（可带 0x）';
    } else {
      if (!/^\d+$/.test(accountIndex.trim())) e.accountIndex = 'account_index 是非负整数';
      if (l1.trim() && !ADDR.test(l1.trim())) e.l1 = '需要 0x 开头的 40 位十六进制地址';
      if (custom && !/^\d+$/.test(chainId.trim())) e.chainId = '自定义网络需要填写 chain_id';
      const seen = new Set<string>();
      rows.forEach((r) => {
        if (r.removed) return;
        const idx = r.index.trim();
        const s = r.secret.trim();
        if (!r.existing && !s) return; // 新行没填私钥 = 忽略这一行（"留空 = 只查看账户"）
        if (!/^\d+$/.test(idx) || Number(idx) > 254) e[`row${r.rid}`] = 'API key 下标是 0–254 的整数';
        else if (seen.has(idx)) e[`row${r.rid}`] = '下标重复';
        else if (s && !(HEX.test(s) && s.replace(/^0x/, '').length >= 32)) e[`row${r.rid}`] = '私钥是十六进制（至少 32 个字符，可带 0x）';
        seen.add(idx);
      });
    }
    return e;
  }, [label, custom, restUrl, exchange, address, dex, vaultAddr, agentKey, accountIndex, l1, chainId, rows]);

  // 写了一半的内容（尤其是私钥）：点遮罩 / Esc / × 时先问一声
  const dirty =
    open &&
    !busy &&
    (hasSecretsTyped() ||
      label !== (account?.label ?? '') ||
      notes !== (account?.notes ?? '') ||
      address !== (account?.params.address ?? '') ||
      accountIndex !== (account?.params.account_index != null ? String(account.params.account_index) : ''));
  function hasSecretsTyped() {
    return agentKey !== '' || rows.some((r) => r.secret !== '');
  }
  const hasNewSecrets = exchange === 'hyperliquid' ? agentKey.trim() !== '' : rows.some((r) => !r.removed && r.secret.trim() !== '');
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
    const params =
      exchange === 'hyperliquid'
        ? { address: address.trim(), dex: dex.trim() || null, vault_address: vaultAddr.trim() || null }
        : { account_index: Number(accountIndex.trim()), l1_address: l1.trim() || null, chain_id: custom ? Number(chainId.trim()) : null };
    const secrets =
      exchange === 'hyperliquid'
        ? agentKey.trim()
          ? { agent_key: agentKey.trim() }
          : {}
        : { api_keys: Object.fromEntries(rows.filter((r) => !r.removed && r.secret.trim()).map((r) => [r.index.trim(), r.secret.trim()])) };
    const common = { label: label.trim(), network, rest_url: custom ? restUrl.trim() : null, enabled, notes, params };

    setBusy(true);
    try {
      let saved: Account;
      if (!edit) {
        saved = await api.post<Account>('/api/accounts', { exchange, ...common, secrets });
      } else {
        const remove_keys = exchange === 'hyperliquid' ? (agentMode === 'remove' && savedAgent ? ['agent'] : []) : rows.filter((r) => r.removed && r.existing).map((r) => r.existing!.slot);
        saved = await api.patch<Account>(`/api/accounts/${account.id}`, { ...common, secrets, remove_keys });
      }
      toast.success(edit ? '账户已更新' : '账户已添加');
      onSaved(saved);
    } catch (e) {
      setServerErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const setRow = (rid: number, patch: Partial<KeyRow>) => setRows((rs) => rs.map((r) => (r.rid === rid ? { ...r, ...patch } : r)));

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={520}
      closeOnMask={!busy}
      dirty={dirty}
      title={edit ? '编辑账户' : '添加账户'}
      description={edit ? `${EXCHANGE_NAME[exchange]} · 修改后立即生效，之前的校验结果会保留到下次校验。` : '密钥加密后保存在本机，保存后页面再也看不到它。'}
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
        <div className="callout" role="note">
          <b>只填 agent / API 私钥，不要填主钱包私钥。</b> 这两类密钥只能交易、不能提币。填了主钱包私钥，Hyperliquid 会被直接拒绝保存。
        </div>

        {!edit && (
          <Field label="交易所">
            <Segmented<ExchangeId> aria-label="交易所" value={exchange} onChange={switchExchange} options={EXCHANGE_OPTIONS} />
          </Field>
        )}

        <Field label="名称" required error={show('label')} hint="用来在列表里区分账户，不能重名">
          <Input aria-label="名称" value={label} onChange={setLabel} placeholder={exchange === 'hyperliquid' ? '例如：HL 主账户' : '例如：Lighter 账户 A'} invalid={!!show('label')} />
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

        {exchange === 'hyperliquid' ? (
          <>
            <Field label="账户地址" required error={show('address')} hint="主账户或子账户地址，用来查询余额与持仓——不是 agent 地址（用 agent 地址查只会得到空账户）">
              <Input mono aria-label="账户地址" value={address} onChange={setAddress} placeholder="0x…" invalid={!!show('address')} />
            </Field>
            <div className="form-row">
              <Field label="dex（可选）" error={show('dex')} hint="Entropy 填 io；主 perp 留空">
                <Input mono aria-label="dex" value={dex} onChange={setDex} placeholder="io" invalid={!!show('dex')} />
              </Field>
              <Field label="子账户 / vault 地址（可选）" error={show('vaultAddr')} hint="用子账户交易时填">
                <Input mono aria-label="子账户或 vault 地址" value={vaultAddr} onChange={setVaultAddr} placeholder="0x…" invalid={!!show('vaultAddr')} />
              </Field>
            </div>

            <Field label="agent 私钥" error={show('agentKey')} hint={savedAgent ? undefined : '留空 = 只查看账户，不能交易'}>
              {savedAgent && agentMode !== 'replace' ? (
                <div className="saved-key">
                  <span className={`key-chip ${agentMode === 'remove' ? 'is-removed' : ''}`}>
                    <span className="key-chip-name">agent</span>
                    <code>指纹 {savedAgent.hint}</code>
                  </span>
                  {account?.params.agent_address && <code className="saved-key-addr">{account.params.agent_address}</code>}
                  <div className="saved-key-actions">
                    {agentMode === 'remove' ? (
                      <Button size="sm" variant="ghost" onClick={() => setAgentMode('keep')}>
                        撤销删除
                      </Button>
                    ) : (
                      <>
                        <Button size="sm" onClick={() => setAgentMode('replace')}>
                          替换
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => setAgentMode('remove')}>
                          删除
                        </Button>
                      </>
                    )}
                  </div>
                </div>
              ) : (
                <div className="saved-key">
                  <Input secret mono aria-label="agent 私钥" value={agentKey} onChange={setAgentKey} placeholder="0x…（64 位十六进制）" invalid={!!show('agentKey')} className="grow" />
                  {savedAgent && (
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() => {
                        setAgentKey('');
                        setAgentMode('keep');
                      }}
                    >
                      取消
                    </Button>
                  )}
                </div>
              )}
            </Field>
          </>
        ) : (
          <>
            <div className="form-row">
              <Field label="account_index" required error={show('accountIndex')} hint="Lighter 账户编号">
                <Input mono aria-label="account_index" value={accountIndex} onChange={setAccountIndex} placeholder="例如 12345" invalid={!!show('accountIndex')} />
              </Field>
              {custom && (
                <Field label="chain_id" required error={show('chainId')} hint="签名用">
                  <Input mono aria-label="chain_id" value={chainId} onChange={setChainId} placeholder="466324" invalid={!!show('chainId')} />
                </Field>
              )}
            </div>
            <Field label="L1 地址（可选）" error={show('l1')} hint="填了会在校验时和账户绑定的 L1 地址交叉核对">
              <Input mono aria-label="L1 地址" value={l1} onChange={setL1} placeholder="0x…" invalid={!!show('l1')} />
            </Field>

            <Field label="API key" hint="每个下标一把私钥。建议开仓 / 守护分开用两把，各自走独立的 nonce 流。留空 = 只查看账户">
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
                          <Input secret mono size="sm" aria-label="API 私钥" className="grow" value={r.secret} onChange={(v) => setRow(r.rid, { secret: v })} placeholder="私钥（十六进制）" invalid={!!err} />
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
            <Badge tone="neutral">{EXCHANGE_NAME[exchange]}</Badge> 交易所不能更改；要换交易所请新建账户。
          </p>
        )}
      </div>
    </Drawer>
  );
}
