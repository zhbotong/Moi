import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { LineChart } from '../../charts/LineChart';
import { api, errorMessage } from '../../lib/api';
import { fmt, fmtBp, fmtPnl, fmtTime, fmtUsd, pnlClass } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { Button } from '../../ui/Button';
import { Drawer } from '../../ui/Modal';
import { StaleBanner } from '../../ui/StaleBanner';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Segmented } from '../../ui/controls';
import { Term } from '../../ui/Term';
import { Badge, Card, Empty, Skeleton } from '../../ui/misc';
import { LiveInfoCard } from './LiveInfoCard';
import { HedgeRoundsPanel } from './HedgeRounds';
import { PairDrawer } from '../strategies/PairDrawer';
import { SignalsGrid } from '../strategies/SignalsTable';
import { SESSION_KIND_LABEL, type PairSignal } from '../strategies/types';
import type { BotActions } from './BotsTable';
import { CLOSE_REASON, EVENT_KIND_LABEL, StatusBadge, botHealth, closedText, describeEvent } from './status';
import { ALGO_LABEL, FIRST_LEG_LABEL, STOP_WAIT_SECS, type Bot, type BotEvent, type BotSnapshot, type Pnl } from './types';

type Tab = 'overview' | 'rounds' | 'signals' | 'lots' | 'events' | 'pnl' | 'config';

export const DETAIL_TABS: readonly Tab[] = ['overview', 'rounds', 'signals', 'lots', 'events', 'pnl', 'config'];

/** 打开 Bot 详情时的落点（`/bots?bot=ID&tab=events&event=EID`）。`nonce` 让同一个落点能再触发一次 */
export interface DetailFocus {
  tab: Tab;
  event: number | null;
  nonce: number;
}

function Kpi({ label, children, sub }: { label: React.ReactNode; children: React.ReactNode; sub?: React.ReactNode }) {
  return (
    <div className="bd-kpi">
      <div className="muted bd-kpi-l">{label}</div>
      <div className="bd-kpi-v">{children}</div>
      {sub && <div className="muted bd-kpi-s">{sub}</div>}
    </div>
  );
}

function Controls({ b, a, busy }: { b: Bot; a: BotActions; busy: boolean }) {
  if (b.stopping)
    return (
      <Button icon="stop" loading disabled>
        停止中：先平仓，最多等 {STOP_WAIT_SECS} 秒…
      </Button>
    );
  if (b.state !== 'running')
    return (
      <Button variant="primary" icon="play" loading={busy} onClick={() => a.onStart(b)}>
        启动（暂停状态）
      </Button>
    );
  const paused = b.summary?.paused ?? true;
  return (
    <div className="bd-ctl">
      {paused ? (
        <Button variant="primary" icon="play" loading={busy} onClick={() => a.onResume(b)}>
          恢复交易
        </Button>
      ) : (
        <Button icon="pause" loading={busy} onClick={() => a.onPause(b)}>
          暂停交易
        </Button>
      )}
      <Button variant="ghost" icon="stop" loading={busy} onClick={() => a.onStop(b, true)}>
        停止（先平仓）
      </Button>
      <Button variant="ghost" loading={busy} onClick={() => a.onStop(b, false)}>
        立即停止
      </Button>
    </div>
  );
}

// ───────────── 总览

/** 健康状态说明：Bot 在“运行”，但暂停了 / 被限制了 / 一直没动静时，在最上面说清楚原因（休市、预热这类正常情形用中性底色） */
function HealthNote({ bot }: { bot: Bot }) {
  const h = botHealth(bot);
  if (['ok', 'starting', 'stopped', 'error', 'kill', 'stopping'].includes(h.kind)) return null;
  const issues = bot.summary?.health?.issues ?? [];
  return (
    <div className={`callout${h.tone === 'bad' ? ' callout-bad' : h.tone === 'warn' ? ' callout-warn' : ''}`}>
      <b>{h.text}</b>
      {h.reason ? `：${h.reason}` : ''}
      {h.kind === 'idle' && h.detail ? <div className="bd-note-sub">{h.detail}</div> : null}
      {(h.kind === 'limited' || h.kind === 'partial' || h.kind === 'waiting' || h.kind === 'closed' || h.kind === 'warmup') && issues.length > 0 && (
        <ul className="bd-issues">
          {issues.map((i) => (
            <li key={i.market_pair_id}>
              <b>{i.symbol}</b> {i.code === 'closed' ? closedText(i.detail) : i.detail}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/** 实盘网关的健康：Lighter 私有流（下单结果只来自它）、Hyperliquid 私有流。这是实盘能不能安全交易的前提，放在总览里而不是配置页 */
function LiveChips({ bot }: { bot: Bot }) {
  const st = bot.live?.status;
  if (bot.mode !== 'live' || !st) return null;
  return (
    <div className="bd-chips" aria-label="实盘网关状态">
      <Badge tone={st.lighter_stream_up ? 'good' : 'bad'} dot>
        Lighter 私有流 {st.lighter_stream_up ? '已连上' : '断开'}
      </Badge>
      <Badge tone={st.hl_stream_up ? 'good' : 'neutral'} dot>
        Hyperliquid 私有流 {st.hl_stream_up ? '已连上' : '未连接'}
      </Badge>
      {st.startup_issues.length > 0 && <Badge tone="bad">启动对账有 {st.startup_issues.length} 个问题</Badge>}
    </div>
  );
}

function Overview({ bot, snap, onUnfreeze }: { bot: Bot; snap: BotSnapshot | null; onUnfreeze: (marketPairId: number, symbol: string) => void }) {
  const t = snap?.trading;
  // 首帧还没拿到快照：运行中的 Bot 显示骨架，别闪一下“Bot 没有在运行”
  if (!snap && bot.state === 'running')
    return (
      <Card>
        <div className="ov-skel">
          <Skeleton h={54} />
          <Skeleton h={54} />
          <Skeleton h={54} />
        </div>
      </Card>
    );
  if (!snap || snap.state === 'stopped' || !t)
    return (
      <Card>
        <Empty icon="bot" title={snap?.state === 'error' ? 'Bot 异常停止' : 'Bot 没有在运行'} description={snap?.error ?? '启动后这里会显示盈亏、持仓、保证金和下单统计。Bot 以暂停状态启动，需要你手动恢复交易。'} />
      </Card>
    );
  const lane = t.lanes[0];
  return (
    <div className="bd-stack">
      <HealthNote bot={bot} />
      <LiveChips bot={bot} />
      {snap.kill && snap.kill !== 'None' && <div className="callout callout-bad">全局 Kill {snap.kill} 生效中：{snap.kill === 'L1' ? '不再开新仓' : snap.kill === 'L2' ? '只减仓' : snap.kill === 'L3' ? '正在平掉全部持仓' : '已全撤并停机'}。到「全局风控」解除后才能恢复交易。</div>}
      <div className="bd-kpis">
        <Kpi label="今日已实现">
          <span className={pnlClass(t.realized_today_usd)}>{fmtPnl(t.realized_today_usd)}</span>
        </Kpi>
        <Kpi label="累计已实现">
          <span className={pnlClass(t.realized_total_usd)}>{fmtPnl(t.realized_total_usd)}</span>
        </Kpi>
        <Kpi label="未实现">
          <span className={pnlClass(t.unrealized_usd)}>{fmtPnl(t.unrealized_usd)}</span>
        </Kpi>
        <Kpi label={<Term k="lot">持仓 lot</Term>} sub={`名义额 ${fmtUsd(snap.notional_usd ?? 0, 0)}`}>
          {t.lots.length}
        </Kpi>
        <Kpi label="下单" sub={<>中止 {t.stats.aborted} · 移交<Term k="guard">守护</Term> {t.stats.handovers}</>}>
          {t.stats.completed} 次完成
        </Kpi>
        <Kpi label={<>拒单 / <Term k="guard">守护</Term>单</>} sub={<><Term k="freeze">冻结</Term> {t.stats.freezes} 次</>}>
          {t.stats.rejects} / {t.stats.guard_orders}
        </Kpi>
      </div>

      {t.frozen.length > 0 && (
        <div className="callout callout-bad">
          有 {t.frozen.length} 个品种被对冲守护<b><Term k="freeze">冻结</Term></b>（两边持仓和 lot 长时间对不上）。先核对两边的真实持仓，再在下面的持仓表里解冻。
        </div>
      )}
      <Card title={bot.mode === 'live' ? '两边持仓' : '两边持仓（模拟交易所）'} flush>
        {t.positions.length === 0 && <div className="sg-wait muted">还没有持仓。Bot 开仓后，两边的数量和净敞口会列在这里。</div>}
        <div className="tbl-wrap">
          <table className="tbl">
            <thead>
              <tr>
                <th>品种</th>
                <th className="num">Hyperliquid</th>
                <th className="num">Lighter</th>
                <th className="num">净敞口</th>
                <th>状态</th>
                <th aria-label="操作" />
              </tr>
            </thead>
            <tbody>
              {t.positions.map((p) => {
                const mp = snap.pairs[p.pair]?.market_pair_id;
                return (
                  <tr key={`${p.lane}-${p.pair}`}>
                    <td>{p.symbol}</td>
                    <td className="num">{fmt(p.hl, 4)}</td>
                    <td className="num">{fmt(p.lighter, 4)}</td>
                    <td className={`num ${Math.abs(p.net) > 1e-9 ? 'down' : ''}`}>{fmt(p.net, 4)}</td>
                    <td>{p.frozen ? <Badge tone="bad">已冻结</Badge> : <Badge tone="neutral">正常</Badge>}</td>
                    <td className="c-act">
                      {p.frozen && mp != null && (
                        <Button size="sm" onClick={() => onUnfreeze(mp, p.symbol)}>
                          解冻
                        </Button>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>
      {lane && (
        <Card title={bot.mode === 'live' ? '账户权益与保证金（交易所）' : '模拟账户的保证金'}>
          <dl className="kv bd-kv">
            <dt>Hyperliquid 权益 / 已用</dt>
            <dd className="mono-sm">
              {fmtUsd(lane.margin_a.equity_usd, 0)} / {fmtUsd(lane.margin_a.margin_used_usd, 0)}
            </dd>
            <dt>Lighter 权益 / 已用</dt>
            <dd className="mono-sm">
              {fmtUsd(lane.margin_b.equity_usd, 0)} / {fmtUsd(lane.margin_b.margin_used_usd, 0)}
            </dd>
            <dt>Lighter 费率档</dt>
            <dd className="mono-sm">{lane.tier}</dd>
          </dl>
        </Card>
      )}
      {(snap.pending_restart?.length ?? 0) > 0 && <div className="callout callout-warn">模板里有 {snap.pending_restart?.length} 个需重启才生效的参数已经改了：停止再启动这个 Bot 才会用上。</div>}
      <p className="muted bd-foot">
        运行中的参数是模板 v{snap.version}（{bot.strategy_name} 现在是 v{bot.strategy_version}）· tick 延迟 {snap.tick_lag_ms ?? 0}ms · 丢包 {snap.dropped_events ?? 0}
      </p>
    </div>
  );
}

// ───────────── 持仓 lot

function Lots({ snap }: { snap: BotSnapshot | null }) {
  const lots = snap?.trading?.lots ?? [];
  if (lots.length === 0) return <Card><Empty icon="layers" title="当前没有持仓" description="Bot 开仓后，每一层的 lot 会列在这里，带着实时的盈亏和止损线。" /></Card>;
  return (
    <Card title={`持仓 lot · ${lots.length}`} flush>
      <div className="tbl-wrap">
        <table className="tbl">
          <thead>
            <tr>
              <th>品种</th>
              <th>方向</th>
              <th className="num">层</th>
              <th className="num">数量</th>
              <th className="num">持有</th>
              <th className="num">入场边际</th>
              <th className="num">当前盈亏</th>
              <th className="num">止损线</th>
              <th className="num">资金费</th>
            </tr>
          </thead>
          <tbody>
            {lots.map((l) => (
              <tr key={l.id}>
                <td>
                  {l.symbol} {l.closing && <Badge tone="warn">平仓中</Badge>}
                </td>
                <td className="muted">{l.dir === '+' ? '卖 HL 买 Lighter' : '买 HL 卖 Lighter'}</td>
                <td className="num">{l.layer + 1}</td>
                <td className="num">{fmt(l.qty, 4)}</td>
                <td className="num muted">{l.age_s < 120 ? `${l.age_s}秒` : `${Math.round(l.age_s / 60)}分钟`}</td>
                <td className="num">{fmtBp(l.entry_edge_bp)}</td>
                <td className={`num ${pnlClass(l.pnl_bp)}`}>{fmtBp(l.pnl_bp)}</td>
                <td className="num muted">−{l.stop_bp.toFixed(0)}bp</td>
                <td className="num muted">{fmtBp(l.funding_bp)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

// ───────────── 事件

type EventFilter = 'all' | 'trade' | 'fill' | 'alert';
const FILTERS: Record<EventFilter, (e: BotEvent) => boolean> = {
  all: () => true,
  trade: (e) => e.kind === 'LotOpened' || e.kind === 'LotClosed',
  fill: (e) => e.kind === 'Fill',
  alert: (e) => e.level !== 'info',
};

function Events({ bot, snapshotPairs, active, highlight }: { bot: Bot; snapshotPairs: PairSignal[]; active: boolean; /** 从告警点过来：高亮这一条并滚到它那里 */ highlight?: number | null }) {
  const [events, setEvents] = useState<BotEvent[]>([]);
  const [filter, setFilter] = useState<EventFilter>('all');
  const [error, setError] = useState<string | null>(null);
  const last = useRef(0);
  useEffect(() => {
    setEvents([]);
    last.current = 0;
  }, [bot.id]);

  const load = useCallback(async () => {
    try {
      if (last.current === 0) {
        const r = await api.get<BotEvent[]>(`/api/bots/${bot.id}/events?limit=200`);
        if (r.length > 0) last.current = r[0].id;
        setEvents(r);
      } else {
        const r = await api.get<BotEvent[]>(`/api/bots/${bot.id}/events?after_id=${last.current}&limit=200`);
        if (r.length > 0) {
          last.current = r[r.length - 1].id;
          setEvents((old) => [...r.reverse(), ...old].slice(0, 500));
        }
      }
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, [bot.id]);
  usePolling(load, 2000, active);

  const symbolOf = useCallback((idx: unknown) => (typeof idx === 'number' ? (snapshotPairs[idx]?.symbol ?? bot.pairs[idx]?.symbol ?? `#${idx}`) : '—'), [snapshotPairs, bot.pairs]);
  const shown = events.filter(FILTERS[filter]);
  return (
    <Card
      title="事件"
      flush
      extra={
        <Segmented<EventFilter>
          size="sm"
          aria-label="事件类型"
          value={filter}
          onChange={setFilter}
          options={[
            { value: 'all', label: '全部' },
            { value: 'trade', label: '开平仓' },
            { value: 'fill', label: '成交' },
            { value: 'alert', label: '告警与风控' },
          ]}
        />
      }
    >
      {error && <div className="callout callout-bad bd-callout">{error}</div>}
      {shown.length === 0 ? (
        <div className="sg-wait muted">还没有事件。启动、恢复、开仓、成交、告警都会记在这里（保留 14 天）。</div>
      ) : (
        <ul className="ev">
          {shown.map((e) => (
            <li
              key={e.id}
              className={`ev-${e.level}${e.id === highlight ? ' ev-hl' : ''}`}
              ref={e.id === highlight ? (el) => el?.scrollIntoView({ block: 'center' }) : undefined}
              aria-current={e.id === highlight ? 'true' : undefined}
            >
              <span className="ev-time muted mono-sm">{fmtTime(e.ts)}</span>
              <Badge tone={e.level === 'alert' ? 'bad' : e.level === 'warn' ? 'warn' : 'neutral'}>{EVENT_KIND_LABEL[e.kind] ?? e.kind}</Badge>
              <span className="ev-text">{describeEvent(e, symbolOf)}</span>
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}

// ───────────── 盈亏

function PnlTab({ bot, symbols, active }: { bot: Bot; symbols: string[]; active: boolean }) {
  const [pnl, setPnl] = useState<Pnl | null>(null);
  const load = useCallback(async () => setPnl(await api.get<Pnl>(`/api/bots/${bot.id}/pnl`)), [bot.id]);
  usePolling(load, 5000, active);
  useEffect(() => setPnl(null), [bot.id]);
  const pts = pnl?.points ?? [];
  const times = useMemo(() => pts.map((p) => p.ts), [pts]);
  if (!pnl) return null;
  if (pnl.trades === 0) return <Card><Empty icon="barChart" title="还没有已平仓的交易" description="每平掉一个 lot，这里就多一个点：累计已实现盈亏（美元）。事件保留 14 天，曲线最长 14 天。" /></Card>;
  return (
    <div className="bd-stack">
      <div className="bd-kpis">
        <Kpi label="累计已实现">
          <span className={pnlClass(pnl.total_usd)}>{fmtPnl(pnl.total_usd)}</span>
        </Kpi>
        <Kpi label="已平 lot">{pnl.trades}</Kpi>
        <Kpi label="胜率">{((pnl.wins / pnl.trades) * 100).toFixed(0)}%</Kpi>
      </div>
      <Card title="累计已实现盈亏（美元）">
        <LineChart series={[{ key: 'cum', label: '累计已实现', color: 'var(--accent)', values: pts.map((p) => p.cum_usd) }]} times={times} digits={2} ariaLabel="累计已实现盈亏" />
        <p className="muted bd-foot">每个点是一个已平仓的 lot。纸面成交按保守模型撮合（只能吃到显示数量的一部分、带延迟），但真实交易所的排队、冲击成本、限频这里都没有——纸面盈利不等于实盘盈利。实盘 Bot 的盈亏来自交易所的真实成交回报。</p>
      </Card>
      <Card title="最近的平仓" flush>
        <div className="tbl-wrap">
          <table className="tbl">
            <thead>
              <tr>
                <th>时间</th>
                <th>品种</th>
                <th>原因</th>
                <th className="num">净 bp</th>
                <th className="num">净美元</th>
              </tr>
            </thead>
            <tbody>
              {[...pts].reverse().slice(0, 20).map((p, i) => (
                <tr key={`${p.ts}-${i}`}>
                  <td className="muted">{fmtTime(p.ts)}</td>
                  <td>{symbols[p.pair] ?? `#${p.pair}`}</td>
                  <td>{CLOSE_REASON[p.reason] ?? p.reason}</td>
                  <td className={`num ${pnlClass(p.net_bp)}`}>{fmtBp(p.net_bp)}</td>
                  <td className={`num ${pnlClass(p.net_usd)}`}>{fmtPnl(p.net_usd)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </Card>
    </div>
  );
}

// ───────────── 配置

function Config({ bot, onEdit, onRefresh }: { bot: Bot; onEdit: (b: Bot) => void; onRefresh: () => Promise<void> | void }) {
  const p = bot.paper;
  return (
    <div className="bd-stack">
      <Card title="配置" extra={<Button size="sm" icon="pencil" disabled={bot.state === 'running'} onClick={() => onEdit(bot)}>{bot.state === 'running' ? '停止后才能编辑' : '编辑'}</Button>}>
        <dl className="kv bd-kv">
          <dt>模式</dt>
          <dd>{bot.mode === 'live' ? <Badge tone="bad">实盘：用保险库里的私钥向两个交易所下真单</Badge> : '纸面（模拟交易所，吃真实行情，不下真单）'}</dd>
          <dt>策略模板</dt>
          <dd>
            {bot.strategy_name}（v{bot.strategy_version}）
          </dd>
          {bot.sizing && <>
            <dt>杠杆倍数</dt><dd>{bot.sizing.leverage} 倍</dd>
            <dt>单笔下单最大金额</dt><dd>{fmtUsd(bot.sizing.max_order_usd)} / 每腿</dd>
            <dt>单边总仓位</dt><dd>{fmtUsd(bot.sizing.max_position_usd)} / 每个交易所（所有品种合计）</dd>
          </>}
          <dt>下单算法</dt>
          <dd>{ALGO_LABEL[bot.algo]}</dd>
          <dt>先打哪一腿</dt>
          <dd>{FIRST_LEG_LABEL[bot.first_leg]}</dd>
          <dt>匹配对</dt>
          <dd>
            <ul className="bd-pairs">
              {bot.pairs.map((x) => (
                <li key={x.market_pair_id}>
                  <b>{x.symbol}</b> <span className="muted">{x.hl_symbol} ↔ {x.lt_symbol}</span> <Badge tone="neutral">{SESSION_KIND_LABEL[x.session_kind]}</Badge> {!x.enabled && <Badge tone="warn">只看信号</Badge>}
                </li>
              ))}
            </ul>
          </dd>
          <dt>创建时间</dt>
          <dd>{fmtTime(bot.created_at)}</dd>
          {bot.note && (
            <>
              <dt>备注</dt>
              <dd>{bot.note}</dd>
            </>
          )}
        </dl>
      </Card>
      <LiveInfoCard bot={bot} onChanged={onRefresh} />
      {bot.mode !== 'live' && (
      <Card title="纸面交易所参数">
        <dl className="kv bd-kv">
          <dt>初始权益（两边各）</dt>
          <dd className="mono-sm">{fmtUsd(p.init_equity_usd, 0)}</dd>
          <dt>延迟（HL / Lighter / 抖动）</dt>
          <dd className="mono-sm">
            {p.hl_latency_ms} / {p.lighter_latency_ms} / ±{p.jitter_ms} 毫秒
          </dd>
          <dt>吃单比例</dt>
          <dd className="mono-sm">{p.depth_haircut}</dd>
          <dt>随机种子</dt>
          <dd className="mono-sm">{p.seed}</dd>
        </dl>
        <p className="muted bd-foot">纸面持仓不会跨重启保留：Bot 重启后模拟交易所是空仓，已实现盈亏历史在「盈亏」里（事件保留 14 天）。</p>
      </Card>
      )}
    </div>
  );
}

/** Bot 详情：总览 / 信号 / 持仓 / 事件 / 盈亏 / 配置 */
export function BotDetail({ bot, focus = null, staleSince = null, open, onClose, actions, busy, onEdit, onRefresh }: { bot: Bot | null; /** 从告警 / 链接点过来时要落在哪个标签、高亮哪条事件 */ focus?: DetailFocus | null; /** 列表轮询过期了（后端没响应）：抽屉里的快照同样是旧的 */ staleSince?: number | null; open: boolean; onClose: () => void; actions: BotActions; busy: boolean; onEdit: (b: Bot) => void; onRefresh: () => Promise<void> | void }) {
  const [shown, setShown] = useState<Bot | null>(bot);
  useEffect(() => {
    if (bot) setShown(bot);
  }, [bot]);
  const [tab, setTab] = useState<Tab>('overview');
  const [snap, setSnap] = useState<BotSnapshot | null>(null);
  const [openPair, setOpenPair] = useState<number | null>(null);
  const id = shown?.id ?? null;
  useEffect(() => {
    setSnap(null);
    setOpenPair(null);
    setTab(focus?.tab ?? 'overview');
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id]);
  // 同一个 Bot 已经开着时又点了另一条告警：跳到那个落点
  useEffect(() => {
    if (focus) setTab(focus.tab);
  }, [focus]);

  const loadSnap = useCallback(async () => {
    if (id != null) setSnap(await api.get<BotSnapshot>(`/api/bots/${id}/snapshot`));
  }, [id]);
  usePolling(loadSnap, 1000, open && id != null);

  const unfreeze = async (marketPairId: number, symbol: string) => {
    if (!shown) return;
    const ok = await confirm({ title: `解冻「${symbol}」？`, description: '解冻前请确认两边的真实持仓已经对齐（实盘里去交易所核对；纸面里是模拟持仓）。解冻后对冲守护会重新开始工作。', confirmText: '解冻', danger: shown.mode === 'live' });
    if (!ok) return;
    try {
      await api.post(`/api/bots/${shown.id}/unfreeze`, { pair_id: marketPairId });
      toast.success(`已解冻 ${symbol}`);
    } catch (e) {
      toast.error({ title: '解冻失败', description: errorMessage(e) });
    }
  };

  const b = shown;
  const pairs = snap?.pairs ?? [];
  const livePair = openPair == null ? null : (pairs.find((p) => p.market_pair_id === openPair) ?? null);
  return (
    <>
      <Drawer
        open={open}
        onClose={onClose}
        width={900}
        title={
          b ? (
            <span className="bd-title">
              {b.name} <StatusBadge b={b} /> {b.mode === 'live' ? <Badge tone="bad">实盘</Badge> : <Badge tone="neutral">纸面</Badge>}
            </span>
          ) : (
            'Bot'
          )
        }
        description={b ? `${b.strategy_name}（v${b.strategy_version}）· ${b.pairs.length} 个匹配对 · ${ALGO_LABEL[b.algo]}` : undefined}
      >
        {b && (
          <div className="bd">
            <StaleBanner since={staleSince} />
            <div className="bd-head">
              <Controls b={b} a={actions} busy={busy} />
              <Segmented<Tab>
                aria-label="Bot 内容"
                value={tab}
                onChange={setTab}
                options={[
                  { value: 'overview', label: '总览', icon: 'dashboard' },
                  ...(b.kind === 'hedge' ? [{ value: 'rounds' as const, label: '轮次', icon: 'history' as const }] : []),
                  { value: 'signals', label: '信号', icon: 'activity' },
                  { value: 'lots', label: `持仓 ${snap?.trading?.lots.length ?? 0}`, icon: 'layers' },
                  { value: 'events', label: '事件', icon: 'history' },
                  { value: 'pnl', label: '盈亏', icon: 'barChart' },
                  { value: 'config', label: '配置', icon: 'settings' },
                ]}
              />
            </div>
            {tab === 'overview' && <Overview bot={b} snap={snap} onUnfreeze={(mp, s) => void unfreeze(mp, s)} />}
            {tab === 'rounds' && b.kind === 'hedge' && <HedgeRoundsPanel botId={b.id} view={snap?.trading?.hedge} active={open} />}
            {tab === 'signals' &&
              (pairs.length === 0 ? (
                <Card>
                  <Empty icon="activity" title={b.state === 'running' ? '正在连接行情…' : 'Bot 没有在运行'} description="启动后这里实时显示每个匹配对的价差、中枢、各层阈值，以及为什么开 / 不开仓。" />
                </Card>
              ) : (
                <Card title={`实时信号 · ${pairs.length}`} flush>
                  <SignalsGrid pairs={pairs} onOpen={(p) => setOpenPair(p.market_pair_id)} />
                </Card>
              ))}
            {tab === 'lots' && <Lots snap={snap} />}
            {tab === 'events' && <Events bot={b} snapshotPairs={pairs} active={open && tab === 'events'} highlight={focus?.tab === 'events' ? focus.event : null} />}
            {tab === 'pnl' && <PnlTab bot={b} symbols={b.pairs.map((p) => p.symbol)} active={open && tab === 'pnl'} />}
            {tab === 'config' && <Config bot={b} onEdit={onEdit} onRefresh={onRefresh} />}
          </div>
        )}
      </Drawer>
      {b && <PairDrawer open={open && openPair != null} onClose={() => setOpenPair(null)} strategyId={b.strategy_id} pair={livePair} />}
    </>
  );
}
