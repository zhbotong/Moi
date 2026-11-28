import { useEffect, useMemo, useState } from 'react';
import { VenueBadge } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { fmt, fmtBp, fmtCompact, fmtPrice } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { Input, Segmented } from '../../ui/controls';
import { Badge, Card, Empty, Skeleton } from '../../ui/misc';
import { marketScope, marketStatus, sourceScope, type Market, type Source } from './types';

const PAGE = 25;
type StatusFilter = 'all' | 'tradable' | 'inactive';

/** 跨交易所市场浏览与对比：按交易所、数据源、关键词与状态筛选，支持跨所横向对比同一标的。 */
export function MarketsBrowser({ sources, version, onOpenSources }: { sources: Source[]; version: number; onOpenSources?: () => void }) {
  const { venues, byId, venueName } = useVenues();
  const [venue, setVenue] = useState<string>('all');
  const [source, setSource] = useState<string>('all');
  const [q, setQ] = useState('');
  const [dq, setDq] = useState('');
  const [status, setStatus] = useState<StatusFilter>('tradable');
  const [page, setPage] = useState(0);
  const [rows, setRows] = useState<Market[] | null>(null);
  const [total, setTotal] = useState(0);
  const [err, setErr] = useState<string | null>(null);

  const venueOptions = useMemo(() => {
    const known = new Map(venues.map((v) => [v.id, v.name]));
    for (const s of sources) {
      if (!known.has(s.exchange)) known.set(s.exchange, venueName(s.exchange));
    }
    return [{ value: 'all', label: '全部交易所' }, ...Array.from(known.entries()).map(([value, label]) => ({ value, label }))];
  }, [venues, sources, venueName]);

  const mine = useMemo(() => (venue === 'all' ? sources : sources.filter((s) => s.exchange === venue)), [sources, venue]);
  const selectedVenueMeta = venue === 'all' ? undefined : byId(venue);
  const showScopeCol = venue !== 'all' && Boolean(selectedVenueMeta?.source_schema.has_scope);

  useEffect(() => {
    const h = window.setTimeout(() => setDq(q), 300);
    return () => window.clearTimeout(h);
  }, [q]);
  useEffect(() => setPage(0), [venue, source, dq, status]);
  useEffect(() => {
    if (source !== 'all' && !mine.some((s) => String(s.id) === source)) setSource('all');
  }, [mine, source]);

  useEffect(() => {
    let live = true;
    const params = new URLSearchParams({ status, limit: String(PAGE), offset: String(page * PAGE) });
    if (venue !== 'all') params.set('exchange', venue);
    if (source !== 'all') params.set('source_ids', source);
    if (dq.trim()) params.set('q', dq.trim());
    api
      .get<{ total: number; markets: Market[] }>(`/api/markets?${params}`)
      .then((r) => {
        if (!live) return;
        setRows(r.markets);
        setTotal(r.total);
        setErr(null);
      })
      .catch((e) => live && setErr(errorMessage(e)));
    return () => {
      live = false;
    };
  }, [venue, source, dq, status, page, version]);

  const pages = Math.max(1, Math.ceil(total / PAGE));
  const title = venue === 'all' ? `全部市场 · ${total}` : `${venueName(venue)} 市场 · ${total}`;

  return (
    <Card
      title={title}
      flush
      extra={
        <>
          <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索市场（跨所对比）" aria-label="搜索市场" className="rank-search" />
          {venueOptions.length > 4 ? (
            <Select<string> size="sm" prefix="交易所" aria-label="按交易所筛选" value={venue} onChange={setVenue} options={venueOptions} />
          ) : (
            <Segmented<string> size="sm" aria-label="按交易所筛选" value={venue} onChange={setVenue} options={venueOptions} />
          )}
          <Select<string>
            size="sm"
            prefix="数据源"
            aria-label="按数据源筛选"
            value={source}
            onChange={setSource}
            options={[{ value: 'all', label: '全部' }, ...mine.map((s) => ({ value: String(s.id), label: sourceScope(s) || s.label }))]}
          />
          <Segmented<StatusFilter>
            size="sm"
            aria-label="按状态筛选"
            value={status}
            onChange={setStatus}
            options={[
              { value: 'tradable', label: '可交易' },
              { value: 'inactive', label: '已下架' },
              { value: 'all', label: '全部' },
            ]}
          />
        </>
      }
    >
      {err ? (
        <p className="form-err" style={{ margin: 16 }}>
          {err}
        </p>
      ) : !rows ? (
        <div className="ov-skel" style={{ padding: 16 }}>
          <Skeleton h={40} />
          <Skeleton h={40} />
          <Skeleton h={40} />
        </div>
      ) : mine.length === 0 ? (
        <Empty
          icon="layers"
          title={venue === 'all' ? '还没有数据源' : `还没有 ${venueName(venue)} 数据源`}
          description="到「数据源」标签追加一个，或在账户管理里添加对应交易所的账户（会自动派生数据源）。"
          actions={
            onOpenSources && (
              <Button variant="primary" icon="plug" onClick={onOpenSources}>
                去「数据源」
              </Button>
            )
          }
        />
      ) : rows.length === 0 ? (
        <Empty icon="search" title="没有符合条件的市场" description={mine.every((s) => s.last_sync_at == null) ? '这些数据源还没有同步过：点右上角「刷新全部」。' : undefined} />
      ) : (
        <>
          <div className="tbl-wrap">
            <table className="tbl mk-tbl">
              <thead>
                <tr>
                  <th>市场</th>
                  {venue === 'all' && <th>交易所</th>}
                  {showScopeCol && <th>{selectedVenueMeta?.source_schema.scope_label ?? '作用域'}</th>}
                  <th className="num">标记价</th>
                  <th className="num">24h 成交额</th>
                  <th className="num">未平仓量</th>
                  <th className="num">资金费 /h</th>
                  <th className="num">杠杆</th>
                  <th>精度</th>
                  <th>状态</th>
                  <th>匹配</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((m) => {
                  const st = marketStatus(m);
                  const sc = marketScope(m);
                  const scopeDefault = byId(m.exchange)?.source_schema.scope_placeholder ?? '主市场';
                  const subId = m.extra?.asset_id != null ? `#${String(m.extra.asset_id)}` : m.ext_id !== m.symbol ? `#${m.ext_id}` : '';
                  return (
                    <tr key={m.id} className={cn(!m.tradable && 'is-off')}>
                      <td>
                        <div className="mk-name">{m.symbol}</div>
                        {subId && <div className="mk-sub muted">{subId}</div>}
                      </td>
                      {venue === 'all' && (
                        <td>
                          <VenueBadge venue={m.exchange} sub={sc || undefined} />
                        </td>
                      )}
                      {showScopeCol && <td className="muted">{sc || scopeDefault}</td>}
                      <td className="num">{fmtPrice(m.mark_px)}</td>
                      <td className="num">${fmtCompact(m.day_ntl_vlm)}</td>
                      <td className="num">${fmtCompact(m.open_interest_usd)}</td>
                      <td className="num">{m.funding_bp_h != null ? fmtBp(m.funding_bp_h) : '—'}</td>
                      <td className="num">{m.max_leverage != null ? `${fmt(m.max_leverage, 0)}x` : '—'}</td>
                      <td>
                        <span className="mono-sm">
                          {m.size_decimals}
                          {m.price_decimals != null ? ` / ${m.price_decimals}` : ''}
                        </span>
                      </td>
                      <td>
                        <Badge tone={st.tone} dot={st.tone === 'good'}>
                          {st.label}
                        </Badge>
                      </td>
                      <td>{m.pair_count > 0 ? <Badge tone="accent">已匹配 ×{m.pair_count}</Badge> : <span className="muted">—</span>}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
          <div className="tbl-foot">
            <span className="muted">
              第 {page * PAGE + 1}–{Math.min(total, page * PAGE + rows.length)} 条，共 {total} 条 · 数量精度 / 价格精度取自交易所
            </span>
            <span className="tbl-pager">
              <Button size="sm" variant="ghost" disabled={page === 0} onClick={() => setPage((p) => p - 1)}>
                上一页
              </Button>
              <span className="muted">
                {page + 1} / {pages}
              </span>
              <Button size="sm" variant="ghost" disabled={page + 1 >= pages} onClick={() => setPage((p) => p + 1)}>
                下一页
              </Button>
            </span>
          </div>
        </>
      )}
    </Card>
  );
}
