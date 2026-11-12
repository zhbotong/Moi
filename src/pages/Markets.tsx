import { useState } from 'react';
import { api, errorMessage } from '../lib/api';
import { fmtBp } from '../lib/format';
import { PageHeader } from '../layout/PageContainer';
import { Button } from '../ui/Button';
import { BackendDown } from '../ui/BackendDown';
import { toast } from '../ui/Toast';
import { confirm } from '../ui/confirm';
import { Segmented } from '../ui/controls';
import { Card, Empty, Skeleton } from '../ui/misc';
import { MarketsBrowser } from './markets/MarketsBrowser';
import { MatchDrawer } from './markets/MatchDrawer';
import { PairEditModal } from './markets/PairEditModal';
import { PairsTable } from './markets/PairsTable';
import { SourcesPanel } from './markets/SourcesPanel';
import type { Pair, SyncResult } from './markets/types';
import { useMarketsData } from './markets/useMarketsData';

type Tab = 'pairs' | 'hl' | 'lt' | 'sources';

/**
 * 市场目录：收录已对接交易所的永续市场，并维护 Hyperliquid ↔ Lighter 的匹配（白名单）。
 * 铁律（沿用 Top）：同名不等于同一标的——每一对都要人工确认，并且创建时会实时校验两边价差。
 */
export default function Markets() {
  const { phase, error, sources, pairs, threshold, reload } = useMarketsData();
  const [tab, setTab] = useState<Tab>('pairs');
  const [matching, setMatching] = useState(false);
  const [editing, setEditing] = useState<Pair | null>(null);
  const [syncing, setSyncing] = useState(false);
  const [rechecking, setRechecking] = useState<Set<number>>(new Set());
  /** 同步 / 匹配变化后 +1，让浏览标签页重新拉取 */
  const [version, setVersion] = useState(0);
  const refresh = () => {
    setVersion((v) => v + 1);
    return reload();
  };

  const syncAll = async () => {
    setSyncing(true);
    try {
      const r = await api.post<{ results: SyncResult[] }>('/api/markets/sync');
      const bad = r.results.filter((x) => !x.ok);
      const total = r.results.reduce((n, x) => n + (x.diff?.total ?? 0), 0);
      if (r.results.length === 0) toast.info('没有已启用的数据源');
      else if (bad.length === 0) toast.success({ title: `已同步 ${r.results.length} 个数据源`, description: `共 ${total} 个市场` });
      else toast.warning({ title: `${r.results.length - bad.length} 个成功，${bad.length} 个失败`, description: bad.map((b) => `${b.label}：${b.error}`).join('；') });
    } catch (e) {
      toast.error({ title: '同步失败', description: errorMessage(e) });
    } finally {
      setSyncing(false);
      await refresh();
    }
  };

  const recheck = async (p: Pair) => {
    setRechecking((s) => new Set(s).add(p.id));
    try {
      const r = await api.post<Pair>(`/api/market-pairs/${p.id}/recheck`);
      toast.info({ title: `${p.symbol}：价差 ${fmtBp(r.dev_bp)}`, description: `按${r.dev_basis === 'mid' ? '实时中间价' : '最近一次同步的标记价'}计算` });
    } catch (e) {
      toast.error({ title: '重新校验失败', description: errorMessage(e) });
    } finally {
      setRechecking((s) => {
        const n = new Set(s);
        n.delete(p.id);
        return n;
      });
      await reload();
    }
  };

  const remove = async (p: Pair) => {
    const ok = await confirm({
      title: `解除「${p.symbol}」的匹配？`,
      description: `${p.hl.symbol} ↔ ${p.lt.symbol} 这一对会被删除；两边的市场本身不受影响，之后可以重新匹配。`,
      confirmText: '解除匹配',
    });
    if (!ok) return;
    try {
      await api.delete(`/api/market-pairs/${p.id}`);
      toast.success(`已解除 ${p.hl.symbol} ↔ ${p.lt.symbol}`);
    } catch (e) {
      toast.error({ title: '解除失败', description: errorMessage(e) });
    }
    await refresh();
  };

  const header = (
    <PageHeader
      title="市场目录"
      description="收录已对接交易所的永续市场，并维护 Hyperliquid ↔ Lighter 的匹配。匹配是白名单：同名不等于同一标的，每一对都要你确认并校验价差。"
      actions={
        phase === 'ready' && (
          <>
            <Button icon="refresh" loading={syncing} onClick={() => void syncAll()}>
              刷新全部
            </Button>
            <Button variant="primary" icon="link" onClick={() => setMatching(true)}>
              新建匹配
            </Button>
          </>
        )
      }
    />
  );

  if (phase === 'loading') {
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
  }

  if (phase === 'down') {
    return (
      <>
        {header}
        <Card>
          <BackendDown what="市场目录" onRetry={() => void reload()} />
        </Card>
      </>
    );
  }

  // 加载出错且什么都没拿到：明说出错，不要摆出“还没有匹配对 / 数据源”的空状态
  if (error && pairs.length === 0 && sources.length === 0) {
    return (
      <>
        {header}
        <Card>
          <Empty
            icon="alert"
            title="市场目录没加载出来"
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
  }

  const unsynced = sources.filter((s) => s.enabled && s.last_sync_at == null).length;

  return (
    <>
      {header}
      <div className="acct-stack">
        {error && <p className="form-err">{error}</p>}
        {unsynced > 0 && (
          <div className="callout" role="status">
            有 {unsynced} 个数据源还没有同步过，市场列表还是空的。点右上角「刷新全部」。
          </div>
        )}
        <Segmented<Tab>
          aria-label="市场目录"
          value={tab}
          onChange={setTab}
          options={[
            { value: 'pairs', label: `匹配对 ${pairs.length}`, icon: 'link' },
            { value: 'hl', label: 'Hyperliquid 市场', icon: 'layers' },
            { value: 'lt', label: 'Lighter 市场', icon: 'layers' },
            { value: 'sources', label: `数据源 ${sources.length}`, icon: 'plug' },
          ]}
        />
        {tab === 'pairs' && <PairsTable pairs={pairs} threshold={threshold} rechecking={rechecking} onAdd={() => setMatching(true)} onEdit={setEditing} onRecheck={(p) => void recheck(p)} onDelete={(p) => void remove(p)} />}
        {tab === 'hl' && <MarketsBrowser exchange="hyperliquid" sources={sources} version={version} onOpenSources={() => setTab('sources')} />}
        {tab === 'lt' && <MarketsBrowser exchange="lighter" sources={sources} version={version} onOpenSources={() => setTab('sources')} />}
        {tab === 'sources' && <SourcesPanel sources={sources} onChanged={() => void refresh()} />}
      </div>

      <MatchDrawer
        open={matching}
        onOpenSources={() => {
          setMatching(false);
          setTab('sources');
        }}
        sources={sources}
        threshold={threshold}
        onClose={() => setMatching(false)}
        onCreated={() => {
          setTab('pairs');
          void refresh();
        }}
      />
      <PairEditModal
        pair={editing}
        onClose={() => setEditing(null)}
        onSaved={() => {
          setEditing(null);
          void reload();
        }}
      />
    </>
  );
}
