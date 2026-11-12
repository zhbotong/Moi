import { useEffect, useMemo, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { fmt, fmtBp, fmtCompact, fmtPrice } from '../../lib/format';
import { Button } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { Input, Segmented } from '../../ui/controls';
import { Badge, Card, Empty, Skeleton } from '../../ui/misc';
import { EXCHANGE_NAME, marketStatus, type ExchangeId, type Market, type Source } from './types';

const PAGE = 25;
type StatusFilter = 'all' | 'tradable' | 'inactive';

/** 浏览某个交易所的市场目录（来自最近一次同步的快照）：数据源过滤、搜索、状态过滤、分页 */
export function MarketsBrowser({ exchange, sources, version, onOpenSources }: { exchange: ExchangeId; sources: Source[]; version: number; /** 没有数据源时的出路：切到页面的「数据源」标签 */ onOpenSources?: () => void }) {
  const mine = useMemo(() => sources.filter((s) => s.exchange === exchange), [sources, exchange]);
  const [source, setSource] = useState<string>('all');
  const [q, setQ] = useState('');
  const [dq, setDq] = useState('');
  const [status, setStatus] = useState<StatusFilter>('tradable');
  const [page, setPage] = useState(0);
  const [rows, setRows] = useState<Market[] | null>(null);
  const [total, setTotal] = useState(0);
  const [err, setErr] = useState<string | null>(null);

  // 搜索框防抖
  useEffect(() => {
    const h = window.setTimeout(() => setDq(q), 300);
    return () => window.clearTimeout(h);
  }, [q]);
  useEffect(() => setPage(0), [source, dq, status, exchange]);
  // 数据源被删除后，选中的下拉项失效 → 回到「全部」
  useEffect(() => {
    if (source !== 'all' && !mine.some((s) => String(s.id) === source)) setSource('all');
  }, [mine, source]);

  useEffect(() => {
    let live = true;
    const params = new URLSearchParams({ exchange, status, limit: String(PAGE), offset: String(page * PAGE) });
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
  }, [exchange, source, dq, status, page, version]);

  const pages = Math.max(1, Math.ceil(total / PAGE));
  const isHl = exchange === 'hyperliquid';

  return (
    <Card
      title={`${EXCHANGE_NAME[exchange]} 市场 · ${total}`}
      flush
      extra={
        <>
          <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索市场" aria-label="搜索市场" className="rank-search" />
          <Select<string>
            size="sm"
            prefix="数据源"
            aria-label="按数据源筛选"
            value={source}
            onChange={setSource}
            options={[{ value: 'all', label: '全部' }, ...mine.map((s) => ({ value: String(s.id), label: s.dex ? s.dex : s.label }))]}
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
          title={`还没有 ${EXCHANGE_NAME[exchange]} 数据源`}
          description="到「数据源」标签追加一个，或在账户管理里添加这个交易所的账户（会自动派生数据源）。"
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
                  {isHl && <th>dex</th>}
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
                  return (
                    <tr key={m.id} className={cn(!m.tradable && 'is-off')}>
                      <td>
                        <div className="mk-name">{m.symbol}</div>
                        <div className="mk-sub muted">{isHl ? (m.extra?.asset_id != null ? `#${String(m.extra.asset_id)}` : '') : `#${m.ext_id}`}</div>
                      </td>
                      {isHl && <td className="muted">{m.dex || '主 dex'}</td>}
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
              第 {page * PAGE + 1}–{Math.min(total, page * PAGE + rows.length)} 条，共 {total} 条 · 数量精度{isHl ? '' : ' / 价格精度'}取自交易所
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
