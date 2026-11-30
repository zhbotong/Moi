import { useMemo, useState, type ReactNode } from 'react';
import { Icon } from '../../icons';
import { fmtPnl, fmtUsd, pnlClass } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button, IconButton } from '../../ui/Button';
import { Dropdown } from '../../ui/Dropdown';
import { Input, Segmented } from '../../ui/controls';
import { Term } from '../../ui/Term';
import { Badge, Card, Empty } from '../../ui/misc';
import { StatusBadge, botHealth, healthRank } from './status';
import { ALGO_LABEL, botVenues, liveStreams, type Bot } from './types';

export interface BotActions {
  onOpen: (b: Bot) => void;
  onStart: (b: Bot) => void;
  onStop: (b: Bot, flatten: boolean) => void;
  onResume: (b: Bot) => void;
  onPause: (b: Bot) => void;
  onEdit: (b: Bot) => void;
  onDelete: (b: Bot) => void;
}

/** 行内的主操作：按 Bot 当前状态给最常用的那一两个 */
function RowButtons({ b, a, busy }: { b: Bot; a: BotActions; busy: boolean }) {
  // 正在停止（先平仓，最多 20 秒）：不能再点停止 / 启动，等它停完
  if (b.stopping)
    return (
      <Button size="sm" variant="ghost" icon="stop" loading disabled>
        停止中…
      </Button>
    );
  if (b.state !== 'running')
    return (
      <Button size="sm" variant="primary" icon="play" loading={busy} onClick={() => a.onStart(b)}>
        启动
      </Button>
    );
  const paused = b.summary?.paused ?? true;
  return (
    <>
      {paused ? (
        <Button size="sm" variant="primary" icon="play" loading={busy} onClick={() => a.onResume(b)}>
          恢复交易
        </Button>
      ) : (
        <Button size="sm" icon="pause" loading={busy} onClick={() => a.onPause(b)}>
          暂停
        </Button>
      )}
      <Button size="sm" variant="ghost" icon="stop" loading={busy} onClick={() => a.onStop(b, true)}>
        停止
      </Button>
    </>
  );
}

type SortKey = 'name' | 'status' | 'lots' | 'notional' | 'today' | 'total';
type BotFilter = 'all' | 'attention' | 'running' | 'stopped';

/** 排序用的取值（越大越靠前由方向决定）。没在运行的 Bot 没有盈亏，排序时一律垫底 */
function sortValue(b: Bot, k: SortKey): number | string {
  const s = b.summary;
  const on = b.state === 'running';
  switch (k) {
    case 'name':
      return b.name.toLowerCase();
    case 'status':
      return healthRank(b);
    case 'lots':
      return on ? (s?.lots ?? 0) : Number.NEGATIVE_INFINITY;
    case 'notional':
      return on ? (s?.notional_usd ?? 0) : Number.NEGATIVE_INFINITY;
    case 'today':
      return on ? (s?.realized_today_usd ?? 0) : Number.NEGATIVE_INFINITY;
    case 'total':
      return on ? (s?.realized_total_usd ?? 0) : Number.NEGATIVE_INFINITY;
  }
}

/** 可点的表头：点一下升序、再点降序、第三次点回原来的顺序；读屏用 aria-sort */
function SortTh({ k, sort, onSort, num, children }: { k: SortKey; sort: { key: SortKey; dir: 1 | -1 } | null; onSort: (k: SortKey) => void; num?: boolean; children: ReactNode }) {
  const on = sort?.key === k;
  return (
    <th className={num ? 'num' : undefined} aria-sort={on ? (sort.dir === 1 ? 'ascending' : 'descending') : 'none'}>
      <button type="button" className="th-sort" data-on={on || undefined} onClick={() => onSort(k)}>
        {children}
        <Icon name={on ? (sort.dir === 1 ? 'arrowUp' : 'arrowDown') : 'chevronsUpDown'} size={12} />
      </button>
    </th>
  );
}

export function BotsTable({ bots, busy, actions, onCreate }: { bots: Bot[]; busy: Set<number>; actions: BotActions; onCreate: () => void }) {
  const { venueShort } = useVenues();
  const [q, setQ] = useState('');
  const [filter, setFilter] = useState<BotFilter>('all');
  const [sort, setSort] = useState<{ key: SortKey; dir: 1 | -1 } | null>(null);
  const onSort = (key: SortKey) => setSort((s) => (s?.key !== key ? { key, dir: 1 } : s.dir === 1 ? { key, dir: -1 } : null));

  const counts = useMemo(() => ({ all: bots.length, attention: bots.filter((b) => botHealth(b).attention != null).length, running: bots.filter((b) => b.state === 'running').length, stopped: bots.filter((b) => b.state !== 'running').length }), [bots]);
  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    const list = bots.filter((b) => {
      if (filter === 'attention' && botHealth(b).attention == null) return false;
      if (filter === 'running' && b.state !== 'running') return false;
      if (filter === 'stopped' && b.state === 'running') return false;
      return !s || `${b.name} ${b.strategy_name} ${b.pairs.map((p) => p.symbol).join(' ')}`.toLowerCase().includes(s);
    });
    if (!sort) return list;
    return [...list].sort((a, b) => {
      const x = sortValue(a, sort.key);
      const y = sortValue(b, sort.key);
      // 没在运行的 Bot 没有这些数：不管升序降序，一律排在最后
      if ((x === Number.NEGATIVE_INFINITY) !== (y === Number.NEGATIVE_INFINITY)) return x === Number.NEGATIVE_INFINITY ? 1 : -1;
      return (x < y ? -1 : x > y ? 1 : 0) * sort.dir;
    });
  }, [bots, q, filter, sort]);
  // Bot 不多的时候筛选条是噪音：3 个以上才出
  const toolbar = bots.length >= 3;

  if (bots.length === 0)
    return (
      <Card>
        <Empty
          icon="bot"
          title="还没有 Bot"
          description="Bot 是策略模板的运行实例：选一个模板、一批已确认的匹配对，就能在纸面（模拟交易所，吃真实行情、不下真单）里跑起来，看它会怎么开仓平仓、赚多少。"
          actions={
            <Button variant="primary" icon="plus" onClick={onCreate}>
              新建 Bot
            </Button>
          }
        />
      </Card>
    );
  return (
    <Card
      title={`Bot · ${rows.length === bots.length ? bots.length : `${rows.length} / ${bots.length}`}`}
      flush
      extra={
        toolbar && (
          <>
            <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索名称 / 模板 / 品种" aria-label="搜索 Bot" className="rank-search" />
            <Segmented<BotFilter>
              size="sm"
              aria-label="按状态筛选 Bot"
              value={filter}
              onChange={setFilter}
              options={[
                { value: 'all', label: `全部 ${counts.all}` },
                { value: 'attention', label: `需要处理 ${counts.attention}` },
                { value: 'running', label: `运行中 ${counts.running}` },
                { value: 'stopped', label: `已停止 ${counts.stopped}` },
              ]}
            />
          </>
        )
      }
    >
      {rows.length === 0 ? (
        <Empty
          icon="search"
          title="没有符合条件的 Bot"
          actions={
            <Button
              onClick={() => {
                setQ('');
                setFilter('all');
              }}
            >
              清除筛选
            </Button>
          }
        />
      ) : (
      <div className="tbl-wrap">
        <table className="tbl bots-tbl">
          <thead>
            <tr>
              <SortTh k="name" sort={sort} onSort={onSort}>
                名称
              </SortTh>
              <SortTh k="status" sort={sort} onSort={onSort}>
                状态
              </SortTh>
              <th>策略模板</th>
              <th>匹配对</th>
              <SortTh k="lots" num sort={sort} onSort={onSort}>
                持仓（<Term k="lot">lot</Term>）
              </SortTh>
              <SortTh k="notional" num sort={sort} onSort={onSort}>
                未平名义额
              </SortTh>
              <SortTh k="today" num sort={sort} onSort={onSort}>
                今日已实现
              </SortTh>
              <SortTh k="total" num sort={sort} onSort={onSort}>
                累计已实现
              </SortTh>
              <th aria-label="操作" />
            </tr>
          </thead>
          <tbody>
            {rows.map((b) => {
              const s = b.summary;
              const outdated = b.state === 'running' && s != null && s.version !== b.strategy_version;
              const dash = <span className="muted">—</span>;
              const [va, vb] = botVenues(b);
              const streams = liveStreams(b.live?.status, [va, vb]).filter((x) => x.required);
              return (
                <tr key={b.id} tabIndex={0} onClick={() => actions.onOpen(b)} onKeyDown={(e) => (e.key === 'Enter' || e.key === ' ') && (e.preventDefault(), actions.onOpen(b))} style={{ cursor: 'pointer' }}>
                  <td>
                    <div className="mk-name">
                      {b.name}
                      <Badge tone={b.mode === 'live' ? 'bad' : 'neutral'}>{b.mode === 'live' ? '实盘' : '纸面'}</Badge>
                      {b.strategy_kind === 'directional' && <Badge tone="neutral">单所方向性</Badge>}
                    </div>
                    <div className="mk-sub muted">
                      {b.strategy_kind === 'directional'
                        ? `${(b.targets ?? []).map((t) => `${venueShort(t.exchange)} ${t.symbol}`).join(' · ') || '未选市场'}`
                        : `${venueShort(va)} ↔ ${venueShort(vb)} · ${ALGO_LABEL[b.algo]}`}
                    </div>
                  </td>
                  <td>
                    <StatusBadge b={b} withReason />
                    {b.mode === 'live' && b.state === 'running' && streams.length > 0 && (
                      <div className="hs-chips">
                        {streams.map((st) => (
                          <Badge key={st.venue} tone={st.up ? 'good' : 'bad'} dot>
                            {venueShort(st.venue)} 流
                          </Badge>
                        ))}
                      </div>
                    )}
                  </td>
                  <td>
                    <div>{b.strategy_name}</div>
                    <div className="mk-sub muted">
                      v{b.strategy_version}
                      {outdated && <span className="bots-outdated"> · 运行中是 v{s?.version}</span>}
                    </div>
                  </td>
                  <td>
                    <div className="bots-pairs">
                      {b.pairs.slice(0, 4).map((p) => (
                        <Badge key={p.market_pair_id} tone={p.enabled ? 'neutral' : 'warn'}>
                          {p.symbol}
                        </Badge>
                      ))}
                      {b.pairs.length > 4 && <span className="muted">+{b.pairs.length - 4}</span>}
                    </div>
                  </td>
                  <td className="num">{b.state === 'running' ? (s?.lots ?? 0) : dash}</td>
                  <td className="num">{b.state === 'running' ? fmtUsd(s?.notional_usd ?? 0, 0) : dash}</td>
                  <td className={`num ${pnlClass(s?.realized_today_usd)}`}>{b.state === 'running' ? fmtPnl(s?.realized_today_usd) : dash}</td>
                  <td className={`num ${pnlClass(s?.realized_total_usd)}`}>{b.state === 'running' ? fmtPnl(s?.realized_total_usd) : dash}</td>
                  <td className="c-act bots-act" onClick={(e) => e.stopPropagation()}>
                    <RowButtons b={b} a={actions} busy={busy.has(b.id)} />
                    <Dropdown
                      trigger={<IconButton icon="more" label={`${b.name} 的更多操作`} size="sm" />}
                      items={[
                        { key: 'open', label: '详情', icon: 'eye', onSelect: () => actions.onOpen(b) },
                        { key: 'edit', label: '编辑配置', icon: 'pencil', disabled: b.state === 'running', onSelect: () => actions.onEdit(b) },
                        { key: 'hold', label: '立即停止（不平仓）', icon: 'stop', disabled: b.state !== 'running' || b.stopping, onSelect: () => actions.onStop(b, false) },
                        { type: 'separator', key: 's' },
                        { key: 'del', label: '删除', icon: 'trash', danger: true, disabled: b.state === 'running', onSelect: () => actions.onDelete(b) },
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
