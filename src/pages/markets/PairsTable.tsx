import { useMemo, useState } from 'react';
import { VenueBadge } from '../../components/VenueBadge';
import { cn } from '../../lib/cn';
import { fmtBp, fmtPrice, fmtTime } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button, IconButton } from '../../ui/Button';
import { Dropdown } from '../../ui/Dropdown';
import { Select } from '../../ui/Select';
import { Tooltip } from '../../ui/Tooltip';
import { Input, Segmented } from '../../ui/controls';
import { Badge, Card, Empty } from '../../ui/misc';
import { STATE_LABEL, devOver, marketSubLabel, pairLegA, pairLegB, type Pair, type PairState } from './types';

interface Props {
  pairs: Pair[];
  threshold: number;
  rechecking: Set<number>;
  onAdd: () => void;
  onEdit: (p: Pair) => void;
  onRecheck: (p: Pair) => void;
  onDelete: (p: Pair) => void;
}

const STATE_TONE: Record<PairState, 'good' | 'neutral' | 'bad'> = { active: 'good', paused: 'neutral', blacklisted: 'bad' };

/** 价差数字：超阈值标红，缺价格显示「—」 */
export function Dev({ dev, threshold }: { dev: number | null | undefined; threshold: number }) {
  const over = devOver(dev, threshold);
  return <span className={cn('dev', over === true && 'dev-bad', over === false && 'dev-ok')}>{fmtBp(dev)}</span>;
}

/** 一个市场的两行摘要：交易所徽标 + 名字 + 补充信息 */
export function MarketCell({ venue, name, sub, dim }: { venue: string; name: string; sub?: string; dim?: boolean }) {
  return (
    <div className={cn('mk-cell', dim && 'is-dim')}>
      <div className="mk-name">
        <VenueBadge venue={venue} compact /> {name}
      </div>
      {sub && <div className="mk-sub muted">{sub}</div>}
    </div>
  );
}

export function PairsTable({ pairs, threshold, rechecking, onAdd, onEdit, onRecheck, onDelete }: Props) {
  const { byId, venueShort, venueName } = useVenues();
  const [q, setQ] = useState('');
  const [state, setState] = useState<'all' | PairState>('all');
  const [venuePair, setVenuePair] = useState<string>('all');

  const venuePairOptions = useMemo(() => {
    const seen = new Map<string, string>();
    for (const p of pairs) {
      const a = pairLegA(p);
      const b = pairLegB(p);
      const key = `${a.exchange}::${b.exchange}`;
      if (!seen.has(key)) seen.set(key, `${venueShort(a.exchange)} ↔ ${venueShort(b.exchange)}`);
    }
    return [{ value: 'all', label: '全部交易所组合' }, ...Array.from(seen.entries()).map(([value, label]) => ({ value, label }))];
  }, [pairs, venueShort]);

  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    return pairs.filter((p) => {
      const a = pairLegA(p);
      const b = pairLegB(p);
      if (state !== 'all' && p.state !== state) return false;
      if (venuePair !== 'all' && `${a.exchange}::${b.exchange}` !== venuePair) return false;
      if (!s) return true;
      return `${p.symbol} ${p.note} ${a.symbol} ${b.symbol} ${venueName(a.exchange)} ${venueName(b.exchange)}`.toLowerCase().includes(s);
    });
  }, [pairs, q, state, venuePair, venueName]);

  return (
    <Card
      title={`匹配对 · ${pairs.length}`}
      flush
      extra={
        <>
          <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索品种 / 市场 / 交易所" aria-label="搜索匹配对" className="rank-search" />
          {venuePairOptions.length > 2 && <Select<string> size="sm" prefix="组合" aria-label="按交易所组合筛选" value={venuePair} onChange={setVenuePair} options={venuePairOptions} />}
          <Segmented<'all' | PairState>
            size="sm"
            aria-label="按状态筛选"
            value={state}
            onChange={setState}
            options={[
              { value: 'all', label: '全部' },
              { value: 'active', label: '启用' },
              { value: 'paused', label: '暂缓' },
              { value: 'blacklisted', label: '黑名单' },
            ]}
          />
        </>
      }
    >
      {pairs.length === 0 ? (
        <Empty
          icon="link"
          title="还没有匹配对"
          description="匹配是白名单：同名不等于同一标的，每一对都要你确认，并且会校验两边价差。先从「建议」里挑，或手动配。"
          actions={
            <Button variant="primary" icon="link" onClick={onAdd}>
              新建匹配
            </Button>
          }
        />
      ) : rows.length === 0 ? (
        <Empty
          icon="search"
          title="没有符合条件的匹配对"
          actions={
            <Button
              onClick={() => {
                setQ('');
                setState('all');
                setVenuePair('all');
              }}
            >
              清除筛选
            </Button>
          }
        />
      ) : (
        <div className="tbl-wrap">
          <table className="tbl pair-tbl">
            <thead>
              <tr>
                <th>品种</th>
                <th>腿 A</th>
                <th>腿 B</th>
                <th className="num">价差</th>
                <th>步长 / 最小量</th>
                <th className="num">杠杆</th>
                <th>状态</th>
                <th aria-label="操作" />
              </tr>
            </thead>
            <tbody>
              {rows.map((p) => {
                const legA = pairLegA(p);
                const legB = pairLegB(p);
                const shared = Math.max(legA.pair_count, legB.pair_count);
                const subA = marketSubLabel(legA, byId(legA.exchange)?.source_schema.scope_placeholder ?? '主市场');
                const subB = marketSubLabel(legB, byId(legB.exchange)?.source_schema.scope_placeholder ?? '主市场');
                return (
                  <tr
                    key={p.id}
                    tabIndex={0}
                    className={cn(p.state !== 'active' && 'is-off')}
                    onClick={() => onEdit(p)}
                    onKeyDown={(e) => {
                      if (e.target === e.currentTarget && (e.key === 'Enter' || e.key === ' ')) {
                        e.preventDefault();
                        onEdit(p);
                      }
                    }}
                  >
                    <td>
                      <div className="mk-name">
                        {p.symbol}
                        {shared > 1 && (
                          <Tooltip content={`这个品种所在的市场被匹配了 ${shared} 次（多对多）`}>
                            <span>
                              <Badge tone="info">×{shared}</Badge>
                            </span>
                          </Tooltip>
                        )}
                      </div>
                      {p.note && <div className="acct-note muted">{p.note}</div>}
                    </td>
                    <td>
                      <MarketCell venue={legA.exchange} name={legA.symbol} sub={subA || undefined} dim={!legA.tradable} />
                    </td>
                    <td>
                      <MarketCell venue={legB.exchange} name={legB.symbol} sub={subB || undefined} dim={!legB.tradable} />
                    </td>
                    <td className="num">
                      <Tooltip
                        content={
                          <>
                            当前（同步价）：{venueShort(legA.exchange)} {fmtPrice(legA.mark_px)} ↔ {venueShort(legB.exchange)} {fmtPrice(legB.mark_px)}
                            <br />
                            {p.dev_at ? `上次校验：${fmtBp(p.dev_bp)}（${p.dev_basis === 'mid' ? '实时中间价' : '同步标记价'}，${fmtTime(p.dev_at)}）${p.dev_confirmed ? ' · 已二次确认' : ''}` : '没有校验记录'}
                          </>
                        }
                      >
                        <span>
                          <Dev dev={p.current_dev_bp ?? p.dev_bp} threshold={threshold} />
                        </span>
                      </Tooltip>
                    </td>
                    <td>
                      <span className="mono-sm">
                        {p.limits.qty_step} / {p.limits.min_qty != null ? `≥${p.limits.min_qty}` : '—'}
                      </span>
                    </td>
                    <td className="num">{p.limits.max_leverage != null ? `≤${p.limits.max_leverage}x` : '—'}</td>
                    <td>
                      <span className="pair-status">
                        <Badge tone={STATE_TONE[p.state]} dot>
                          {STATE_LABEL[p.state]}
                        </Badge>
                        {p.health.level !== 'ok' && (
                          <Tooltip
                            content={
                              <ul className="reasons">
                                {p.health.reasons.map((r) => (
                                  <li key={r}>{r}</li>
                                ))}
                              </ul>
                            }
                          >
                            <span>
                              <Badge tone={p.health.level === 'bad' ? 'bad' : 'warn'}>{p.health.level === 'bad' ? '需处理' : '注意'}</Badge>
                            </span>
                          </Tooltip>
                        )}
                      </span>
                    </td>
                    <td className="c-act" onClick={(e) => e.stopPropagation()}>
                      <Dropdown
                        trigger={<IconButton icon="more" label={`${p.symbol} 的操作`} size="sm" />}
                        items={[
                          { key: 'edit', label: '编辑', icon: 'pencil', onSelect: () => onEdit(p) },
                          { key: 'recheck', label: rechecking.has(p.id) ? '校验中…' : '重新校验价差', icon: 'refresh', disabled: rechecking.has(p.id), onSelect: () => onRecheck(p) },
                          { type: 'separator', key: 's' },
                          { key: 'del', label: '解除匹配', icon: 'unlink', onSelect: () => onDelete(p) },
                        ]}
                      />
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}
