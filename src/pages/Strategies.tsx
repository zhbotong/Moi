import { useCallback, useEffect, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { VenueBadge } from '../components/VenueBadge';
import { api, errorMessage } from '../lib/api';
import { usePolling } from '../lib/usePolling';
import { PageHeader } from '../layout/PageContainer';
import { BackendDown } from '../ui/BackendDown';
import { Button, IconButton } from '../ui/Button';
import { Dropdown } from '../ui/Dropdown';
import { toast } from '../ui/Toast';
import { confirm } from '../ui/confirm';
import { Segmented } from '../ui/controls';
import { Badge, Card, Empty, Skeleton } from '../ui/misc';
import { BacktestPanel } from './strategies/backtest/BacktestPanel';
import { HistoryPanel } from './strategies/HistoryPanel';
import { PairDrawer } from './strategies/PairDrawer';
import { useDraftSize } from './strategies/drafts';
import { ParamsEditor } from './strategies/ParamsEditor';
import { SignalsTable } from './strategies/SignalsTable';
import { StrategyList } from './strategies/StrategyList';
import { CreateModal, MetaModal } from './strategies/StrategyModals';
import { WatchModal } from './strategies/WatchModal';
import type { Signals } from './strategies/types';
import { useStrategiesData } from './strategies/useStrategiesData';

type Tab = 'params' | 'history' | 'signals' | 'backtest';

/**
 * 策略管理：策略模板（一整套参数，可复制 / 热更新 / 回滚）+ 实时信号 + 回测。
 * 信号只是“按这套参数，现在两边行情意味着什么”，**不下单**——下单由 Bot 管理里的 Bot 负责。
 */
export default function Strategies() {
  const { phase, error, strategies, kinds, fields, groups, pairs, runtime, reload, refresh } = useStrategiesData();
  const navigate = useNavigate();
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [tab, setTab] = useState<Tab>('params');
  const [creating, setCreating] = useState<{ copyFrom: number | null } | null>(null);
  const [editingMeta, setEditingMeta] = useState(false);
  const [watching, setWatching] = useState(false);
  const [signals, setSignals] = useState<Signals | null>(null);
  const [signalsErr, setSignalsErr] = useState<string | null>(null);
  const [openPair, setOpenPair] = useState<number | null>(null);

  const selected = strategies.find((s) => s.id === selectedId) ?? null;
  const selectedKind = selected?.kind ?? 'spread_arb';
  const kindDesc = kinds.find((k) => k.kind === selectedKind);
  const activeFields = selectedKind !== 'spread_arb' && kindDesc ? kindDesc.param_fields : fields;
  const activeGroups = selectedKind !== 'spread_arb' && kindDesc ? kindDesc.param_groups : groups;
  const draftSize = useDraftSize(selected ? `strategy:${selected.id}` : null);

  // 默认选中第一个没归档的；选中的被删了就换一个
  useEffect(() => {
    if (phase !== 'ready') return;
    if (selectedId == null || !strategies.some((s) => s.id === selectedId)) setSelectedId((strategies.find((s) => !s.archived) ?? strategies[0])?.id ?? null);
  }, [phase, strategies, selectedId]);

  // 模板列表里的监控状态、行情连接状态：每 5 秒刷新一次
  usePolling(refresh, 5000, phase === 'ready');

  // 实时信号：只在“信号”标签页看着的时候每秒拉一次
  const selId = selected?.id ?? null;
  useEffect(() => {
    setSignals(null);
    setSignalsErr(null);
    setOpenPair(null);
  }, [selId]);
  const loadSignals = useCallback(async () => {
    if (selId == null) return;
    try {
      const s = await api.get<Signals>(`/api/strategies/${selId}/signals`);
      setSignals(s);
      setSignalsErr(null);
    } catch (e) {
      setSignalsErr(errorMessage(e));
    }
  }, [selId]);
  usePolling(loadSignals, 1000, tab === 'signals' && selId != null);

  const header = (
    <PageHeader
      title="策略管理"
      description="策略模板是一整套参数：信号、成本、平仓、执行、守护。模板可以复制、热更新、回滚，实时看到按这套参数两边行情意味着什么，也能用录制的行情回测。这里不下单——下单由 Bot 管理里的 Bot 负责。"
      actions={
        phase === 'ready' && (
          <Button variant="primary" icon="plus" onClick={() => setCreating({ copyFrom: null })}>
            新建模板
          </Button>
        )
      }
    />
  );

  if (phase === 'loading')
    return (
      <>
        {header}
        <Card>
          <div className="ov-skel">
            <Skeleton h={54} />
            <Skeleton h={54} />
            <Skeleton h={54} />
          </div>
        </Card>
      </>
    );

  if (phase === 'down')
    return (
      <>
        {header}
        <Card>
          <BackendDown what="策略管理" onRetry={() => void reload()} />
        </Card>
      </>
    );

  const toggleArchive = async () => {
    if (!selected) return;
    try {
      await api.patch(`/api/strategies/${selected.id}`, { archived: !selected.archived });
      toast.success(selected.archived ? '已取消归档' : '已归档：不再监控，参数只读');
    } catch (e) {
      toast.error({ title: '操作失败', description: errorMessage(e) });
    }
    await reload();
  };

  const remove = async () => {
    if (!selected) return;
    const ok = await confirm({
      title: `删除模板「${selected.name}」？`,
      description: '它的变更历史和观察对会一并删除，不能恢复。只是暂时不用的话，归档更合适。',
      confirmText: '删除',
      danger: true,
    });
    if (!ok) return;
    try {
      await api.delete(`/api/strategies/${selected.id}`);
      toast.success(`已删除「${selected.name}」`);
      setSelectedId(null);
    } catch (e) {
      toast.error({ title: '删除失败', description: errorMessage(e) });
    }
    await reload();
  };

  const livePair = openPair == null ? null : (signals?.pairs.find((p) => p.market_pair_id === openPair) ?? null);

  // 加载出错且一个模板都没拿到：明说出错，不要摆出“还没有策略模板”的空状态把人引去重复新建
  if (error && strategies.length === 0)
    return (
      <>
        {header}
        <Card>
          <Empty
            icon="alert"
            title="策略模板没加载出来"
            description={error}
            actions={
              <Button icon="refresh" onClick={() => void reload()}>
                重试
              </Button>
            }
          />
        </Card>
      </>
    );

  return (
    <>
      {header}
      {error && <p className="form-err">{error}</p>}
      {runtime && !runtime.enabled && <div className="callout callout-warn st-callout">策略运行时没有启用（配置里 <code>[strategy] enabled = false</code>）：模板可以正常编辑，但没有实时信号。</div>}
      {strategies.length === 0 ? (
        <Card>
          <Empty
            icon="workflow"
            title="还没有策略模板"
            description={pairs.length === 0 ? '新建一个模板，就有了一整套可调的参数。观察和回测需要已确认的匹配对——现在市场目录里还没有，先去确认几对。' : '新建一个模板，就有了一整套可调的参数；再选几个已确认的匹配对观察，就能看到实时信号。'}
            actions={
              <>
                <Button variant="primary" icon="plus" onClick={() => setCreating({ copyFrom: null })}>
                  新建模板
                </Button>
                {pairs.length === 0 && (
                  <Button icon="link" onClick={() => navigate('/markets')}>
                    先去确认匹配对
                  </Button>
                )}
              </>
            }
          />
        </Card>
      ) : (
        <div className="st-layout">
          <aside className="st-side">
            <Card title={`策略模板 · ${strategies.length}`} flush>
              <StrategyList strategies={strategies} selectedId={selId} onSelect={setSelectedId} />
            </Card>
          </aside>
          {selected && (
            <div className="st-main">
              <div className="st-head">
                <div className="st-title">
                  <h2>{selected.name}</h2>
                  <Badge tone="accent">v{selected.version}</Badge>
                  {selected.archived && <Badge tone="neutral">已归档</Badge>}
                  {selected.monitor?.pending_restart.length ? <Badge tone="warn">{selected.monitor.pending_restart.length} 项待重启生效</Badge> : null}
                </div>
                {selected.note && <p className="muted st-note">{selected.note}</p>}
                <div className="st-actions">
                  <Segmented<Tab>
                    aria-label="模板内容"
                    value={tab}
                    onChange={setTab}
                    options={[
                      { value: 'params', label: draftSize > 0 ? `参数 ● ${draftSize} 项未应用` : '参数', icon: 'settings' },
                      { value: 'history', label: '历史', icon: 'history' },
                      { value: 'signals', label: `信号 ${selected.watch.length}`, icon: 'activity' },
                      { value: 'backtest', label: '回测', icon: 'flask' },
                    ]}
                  />
                  <Dropdown
                    trigger={<IconButton icon="more" label="更多操作" />}
                    items={[
                      { key: 'meta', label: '名称与备注', icon: 'pencil', onSelect: () => setEditingMeta(true) },
                      { key: 'copy', label: '复制为新模板', icon: 'copy', onSelect: () => setCreating({ copyFrom: selected.id }) },
                      { key: 'arch', label: selected.archived ? '取消归档' : '归档', icon: 'layers', onSelect: () => void toggleArchive() },
                      { type: 'separator', key: 's' },
                      { key: 'del', label: '删除', icon: 'trash', danger: true, onSelect: () => void remove() },
                    ]}
                  />
                </div>
              </div>

              {tab === 'params' && (
                <ParamsEditor
                  key={selected.id}
                  draftKey={`strategy:${selected.id}`}
                  target={{
                    name: selected.name,
                    version: selected.version,
                    params: selected.params,
                    readOnly: selected.archived,
                    readOnlyNote: '这个模板已归档，参数只读。取消归档后才能修改。',
                    previewUrl: `/api/strategies/${selected.id}/params/preview`,
                    applyUrl: `/api/strategies/${selected.id}/params/apply`,
                  }}
                  fields={activeFields}
                  groups={activeGroups}
                  onApplied={reload}
                  footnote="策略专属风控与止损在当前模板内独立配置；全局硬风控（总名义额上限、保证金使用率线、单日亏损熔断、Kill 开关）在「全局风控」统一设置。"
                />
              )}
              {tab === 'history' && <HistoryPanel version={selected.version} historyUrl={`/api/strategies/${selected.id}/history?limit=100`} rollbackUrl={`/api/strategies/${selected.id}/params/rollback`} applyUrl={`/api/strategies/${selected.id}/params/apply`} readOnly={selected.archived} fields={activeFields} onChanged={reload} />}
              {tab === 'backtest' && <BacktestPanel key={selected.id} strategy={selected} pairs={pairs} />}
              {tab === 'signals' && (
                <>
                  {runtime && runtime.feeds.length > 0 && (
                    <div className="st-feeds" aria-label="行情连接">
                      {runtime.feeds.map((f) => (
                        <span key={`${f.venue}${f.rest_url}`} className="st-feed">
                          <VenueBadge venue={f.venue} tone={f.connected ? 'good' : 'warn'} dot />
                          <span className="muted">{f.markets} 个市场 · {f.subscribers} 个订阅</span>
                        </span>
                      ))}
                    </div>
                  )}
                  {signalsErr && <div className="callout callout-bad">{signalsErr}</div>}
                  <SignalsTable strategy={selected} signals={signals} onOpen={(p) => setOpenPair(p.market_pair_id)} onEditWatch={() => setWatching(true)} />
                </>
              )}
            </div>
          )}
        </div>
      )}

      <CreateModal open={creating != null} copyFrom={creating?.copyFrom ?? null} strategies={strategies} kinds={kinds} onClose={() => setCreating(null)} onCreated={async (id) => (await reload(), setSelectedId(id), setTab('params'))} />
      <MetaModal strategy={editingMeta ? selected : null} onClose={() => setEditingMeta(false)} onSaved={reload} />
      {selected && <WatchModal open={watching} onClose={() => setWatching(false)} strategy={selected} pairs={pairs} onSaved={async () => (await reload(), setTab('signals'))} />}
      {selected && <PairDrawer open={openPair != null} onClose={() => setOpenPair(null)} strategyId={selected.id} pair={livePair} />}
    </>
  );
}
