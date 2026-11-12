import { useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { Button, IconButton } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { Tooltip } from '../../ui/Tooltip';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Input, Segmented, Switch } from '../../ui/controls';
import { Badge, Card, Empty } from '../../ui/misc';
import type { ExchangePreset } from '../accounts/types';
import { EXCHANGE_NAME, type ExchangeId, type HlDex, type Source, type SyncDiff, type SyncResult } from './types';

const MAIN = '__main__';
const diffText = (d: SyncDiff) => `共 ${d.total} 个 · 新增 ${d.added.length} · 消失 ${d.removed.length} · 变更 ${d.changed.length}`;

/** 追加数据源：Hyperliquid 选 dex（从 perpDexs 里拉），Lighter 选实例 */
function AddSourceModal({ open, onClose, onAdded }: { open: boolean; onClose: () => void; onAdded: () => void }) {
  const [presets, setPresets] = useState<ExchangePreset[]>([]);
  const [exchange, setExchange] = useState<ExchangeId>('hyperliquid');
  const [network, setNetwork] = useState('mainnet');
  const [restUrl, setRestUrl] = useState('');
  const [dex, setDex] = useState(MAIN);
  const [dexes, setDexes] = useState<HlDex[] | null>(null);
  const [dexErr, setDexErr] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    setErr(null);
    setDex(MAIN);
    api.get<ExchangePreset[]>('/api/exchanges').then(setPresets).catch(() => undefined);
  }, [open]);

  const networks = presets.find((p) => p.id === exchange)?.networks ?? [];
  const custom = network === 'custom';

  const switchExchange = (ex: ExchangeId) => {
    setExchange(ex);
    setNetwork(ex === 'hyperliquid' ? 'mainnet' : 'robinhood');
    setRestUrl('');
    setDex(MAIN);
  };

  // Hyperliquid：网络确定后拉 dex 列表（自定义网络要先填好 REST 地址）
  useEffect(() => {
    if (!open || exchange !== 'hyperliquid') return;
    if (custom && !/^https?:\/\/\S+$/.test(restUrl.trim())) {
      setDexes(null);
      return;
    }
    let live = true;
    setDexes(null);
    setDexErr(null);
    const h = window.setTimeout(() => {
      const params = new URLSearchParams({ network });
      if (custom) params.set('rest_url', restUrl.trim());
      api
        .get<{ dexes: HlDex[] }>(`/api/market-sources/hl-dexes?${params}`)
        .then((r) => live && setDexes(r.dexes))
        .catch((e) => live && setDexErr(errorMessage(e)));
    }, custom ? 500 : 0);
    return () => {
      live = false;
      window.clearTimeout(h);
    };
  }, [open, exchange, network, custom, restUrl]);

  const submit = async () => {
    if (custom && !/^https?:\/\/\S+$/.test(restUrl.trim())) {
      setErr('自定义网络需要填写 http(s):// 开头的 REST 地址');
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      const r = await api.post<{ source: Source; sync: SyncResult }>('/api/market-sources', {
        exchange,
        network,
        rest_url: custom ? restUrl.trim() : null,
        dex: exchange === 'hyperliquid' && dex !== MAIN ? dex : null,
      });
      if (r.sync.ok && r.sync.diff) toast.success({ title: `已追加「${r.source.label}」`, description: `已同步：${diffText(r.sync.diff)}` });
      else toast.warning({ title: `已追加「${r.source.label}」，但同步失败`, description: r.sync.error ?? undefined });
      onAdded();
      onClose();
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      width={480}
      title="追加数据源"
      description="数据源 = 交易所 + 网络 + dex。账户会自动派生自己用到的数据源；这里可以再追加别的（例如 Hyperliquid 的其他 HIP-3 dex）。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" icon="plus" loading={busy} onClick={() => void submit()}>
            追加并同步
          </Button>
        </>
      }
    >
      <div className="form-stack">
        <Field label="交易所">
          <Segmented<ExchangeId>
            aria-label="交易所"
            value={exchange}
            onChange={switchExchange}
            options={(Object.keys(EXCHANGE_NAME) as ExchangeId[]).map((v) => ({ value: v, label: EXCHANGE_NAME[v] }))}
          />
        </Field>
        <Field label="网络">
          <Select<string> aria-label="网络" value={network} onChange={setNetwork} options={networks.map((n) => ({ value: n.id, label: n.label }))} />
        </Field>
        {custom && (
          <Field label="REST 地址" required>
            <Input mono aria-label="REST 地址" value={restUrl} onChange={setRestUrl} placeholder="https://" />
          </Field>
        )}
        {exchange === 'hyperliquid' && (
          <Field label="dex" hint={dexErr ? undefined : '主 dex 是 Hyperliquid 原生永续（BTC、ETH…）；其余是 HIP-3 builder dex（io = Entropy、xyz = XYZ…）'} error={dexErr}>
            <Select<string>
              aria-label="dex"
              value={dex}
              onChange={setDex}
              placeholder={dexes ? '选择 dex' : '加载中…'}
              disabled={!dexes}
              options={(dexes ?? []).map((d) => ({ value: d.name === '' ? MAIN : d.name, label: d.name === '' ? '主 dex' : `${d.name}（${d.full_name}）` }))}
            />
          </Field>
        )}
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Modal>
  );
}

export function SourcesPanel({ sources, onChanged }: { sources: Source[]; onChanged: () => void }) {
  const [adding, setAdding] = useState(false);
  const [busy, setBusy] = useState<Set<number>>(new Set());
  const mark = (id: number, on: boolean) =>
    setBusy((s) => {
      const n = new Set(s);
      if (on) n.add(id);
      else n.delete(id);
      return n;
    });

  const sync = async (s: Source) => {
    mark(s.id, true);
    try {
      const r = await api.post<{ diff: SyncDiff }>(`/api/market-sources/${s.id}/sync`);
      toast.success({ title: `「${s.label}」已同步`, description: diffText(r.diff) });
    } catch (e) {
      toast.error({ title: `「${s.label}」同步失败`, description: errorMessage(e) });
    } finally {
      mark(s.id, false);
      onChanged();
    }
  };

  const toggle = async (s: Source, enabled: boolean) => {
    try {
      await api.patch(`/api/market-sources/${s.id}`, { enabled });
      onChanged();
    } catch (e) {
      toast.error({ title: '修改失败', description: errorMessage(e) });
    }
  };

  const remove = async (s: Source) => {
    const ok = await confirm({
      title: `删除数据源「${s.label}」？`,
      description: `它下面的市场快照会一并删除（交易所上的市场不受影响，重新追加后可以再同步回来）。如果这些市场还在匹配对里，会被拒绝。`,
      confirmText: '删除',
    });
    if (!ok) return;
    try {
      await api.delete(`/api/market-sources/${s.id}`);
      toast.success(`已删除「${s.label}」`);
    } catch (e) {
      toast.error({ title: '删除失败', description: errorMessage(e) });
    }
    onChanged();
  };

  return (
    <>
      <Card
        title={`数据源 · ${sources.length}`}
        flush
        // 页头 / 卡头的「新建」只留一个：列表空着时空状态里有，这里不重复
        extra={
          sources.length > 0 && (
            <Button size="sm" variant="primary" icon="plus" onClick={() => setAdding(true)}>
              追加数据源
            </Button>
          )
        }
      >
        {sources.length === 0 ? (
          <Empty
            icon="layers"
            title="还没有数据源"
            description="在账户管理里添加账户会自动派生数据源；也可以在这里手动追加。"
            actions={
              <Button variant="primary" icon="plus" onClick={() => setAdding(true)}>
                追加数据源
              </Button>
            }
          />
        ) : (
          <div className="tbl-wrap">
            <table className="tbl src-tbl">
              <thead>
                <tr>
                  <th>数据源</th>
                  <th>交易所</th>
                  <th>网络</th>
                  <th>来源</th>
                  <th>最近同步</th>
                  <th className="num">可交易市场</th>
                  <th>启用</th>
                  <th aria-label="操作" />
                </tr>
              </thead>
              <tbody>
                {sources.map((s) => {
                  const working = busy.has(s.id) || s.syncing;
                  return (
                    <tr key={s.id} className={s.enabled ? undefined : 'is-off'}>
                      <td>
                        <div className="mk-name">{s.label}</div>
                        <div className="mk-sub muted">{s.rest_url}</div>
                      </td>
                      <td>
                        <Badge tone="neutral">{EXCHANGE_NAME[s.exchange]}</Badge>
                      </td>
                      <td className="muted">{s.network}</td>
                      <td>
                        <Badge tone={s.origin === 'account' ? 'info' : 'neutral'}>{s.origin === 'account' ? '账户派生' : '手动追加'}</Badge>
                      </td>
                      <td>
                        {working ? (
                          <Badge tone="info">同步中…</Badge>
                        ) : s.last_sync_at == null ? (
                          <Badge tone="neutral">未同步</Badge>
                        ) : s.last_sync_ok ? (
                          <span className="status-cell">
                            <Badge tone="good" dot>
                              已同步
                            </Badge>
                            <span className="muted status-time">{fmtTime(s.last_sync_at)}</span>
                          </span>
                        ) : (
                          <span className="status-cell">
                            <Tooltip content={s.last_sync_error ?? '同步失败'}>
                              <span>
                                <Badge tone="bad" dot>
                                  失败
                                </Badge>
                              </span>
                            </Tooltip>
                            <span className="muted status-time">{fmtTime(s.last_sync_at)}</span>
                          </span>
                        )}
                      </td>
                      <td className="num">{s.market_count}</td>
                      <td>
                        <Switch aria-label={`${s.enabled ? '停用' : '启用'} ${s.label}`} checked={s.enabled} onChange={(v) => void toggle(s, v)} />
                      </td>
                      <td className="c-act c-act2">
                        <IconButton icon="refresh" label="立即同步" size="sm" disabled={working} onClick={() => void sync(s)} />
                        <IconButton icon="trash" label="删除数据源" size="sm" onClick={() => void remove(s)} />
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
      <AddSourceModal open={adding} onClose={() => setAdding(false)} onAdded={onChanged} />
    </>
  );
}
