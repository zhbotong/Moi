import { useCallback, useEffect, useMemo, useState } from 'react';
import { LineChart, type LineBand, type LineSeries } from '../../charts/LineChart';
import { api } from '../../lib/api';
import { fmt, fmtBp, fmtPrice, fmtUsd } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { useVenues } from '../../lib/venues';
import { Drawer } from '../../ui/Modal';
import { Segmented } from '../../ui/controls';
import { Badge, Card } from '../../ui/misc';
import { ChecksList } from './ChecksList';
import { SESSION_LABEL, signalOf } from './signal';
import { SESSION_KIND_LABEL, signalLegASymbol, signalLegBSymbol, signalVenueA, signalVenueB, type Bar, type DirView, type PairSignal, type VenueView } from './types';

type Range = '1h' | '6h' | '24h';
const RANGE_MS: Record<Range, number> = { '1h': 3_600_000, '6h': 6 * 3_600_000, '24h': 24 * 3_600_000 };

function Venue({ name, v }: { name: string; v: VenueView }) {
  return (
    <div className="pd-venue">
      <div className="pd-venue-hd">
        <b>{name}</b>
        <Badge tone={v.connected ? 'good' : 'bad'} dot>
          {v.connected ? '已连接' : '断开'}
        </Badge>
      </div>
      <dl className="kv">
        <dt>买一 / 卖一</dt>
        <dd className="mono-sm">
          {fmtPrice(v.bid)} / {fmtPrice(v.ask)}
        </dd>
        <dt>价差</dt>
        <dd className="mono-sm">{v.spread_bp == null ? '—' : `${v.spread_bp.toFixed(2)}bp`}</dd>
        <dt>深度（买 / 卖）</dt>
        <dd className="mono-sm">
          {fmtUsd(v.depth_bid_usd, 0)} / {fmtUsd(v.depth_ask_usd, 0)}
        </dd>
        <dt>预言机 / 指数价</dt>
        <dd className="mono-sm">{fmtPrice(v.ref_px)}</dd>
        <dt>资金费</dt>
        <dd className="mono-sm">{v.funding_bp_h == null ? '—' : `${v.funding_bp_h.toFixed(3)}bp/小时`}</dd>
        <dt>距上次消息</dt>
        <dd className="mono-sm">{v.age_ms == null ? '—' : `${v.age_ms}ms`}</dd>
      </dl>
      <table className="pd-book mono-sm" aria-label={`${name} 前五档`}>
        <tbody>
          {[...v.top_asks.slice(0, 5)].reverse().map(([px, sz]) => (
            <tr key={`a${px}`} className="ask">
              <td>{fmtPrice(px)}</td>
              <td className="num">{fmt(sz, sz < 10 ? 3 : 1)}</td>
            </tr>
          ))}
          {v.top_bids.slice(0, 5).map(([px, sz]) => (
            <tr key={`b${px}`} className="bid">
              <td>{fmtPrice(px)}</td>
              <td className="num">{fmt(sz, sz < 10 ? 3 : 1)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** 一个方向：边际、各层阈值（够得着的亮起来）、成本拆解 */
function Direction({ title, d }: { title: string; d: DirView }) {
  const m = d.margin_bp;
  return (
    <div className="pd-dir">
      <div className="pd-dir-hd">
        <b>{title}</b>
        <span className="mono-sm">
          可执行价差 {fmtBp(d.e_bp)} · 边际 <b className={m != null && d.thresholds_bp[0] != null && m >= d.thresholds_bp[0] ? 'up' : ''}>{fmtBp(m)}</b>
        </span>
      </div>
      <div className="pd-chips" aria-label="各层开仓阈值">
        {d.thresholds_bp.map((t, k) => (
          <span key={k} className={`pd-chip${m != null && m >= t ? ' is-hit' : ''}`}>
            E<sub>{k}</sub> {t.toFixed(1)}
          </span>
        ))}
        <span className="muted pd-chip-note">已开 {d.layers_open} 层</span>
      </div>
      {d.cost && (
        <dl className="kv pd-cost">
          <dt>手续费（往返）</dt>
          <dd className="mono-sm">{d.cost.fee.toFixed(2)}</dd>
          <dt>平仓摩擦</dt>
          <dd className="mono-sm">{d.cost.s_exit.toFixed(2)}</dd>
          <dt>延迟风险</dt>
          <dd className="mono-sm">{d.cost.l_lat.toFixed(2)}</dd>
          <dt>对冲失败期望</dt>
          <dd className="mono-sm">{d.cost.r_fail.toFixed(2)}</dd>
          <dt>资金费折扣</dt>
          <dd className="mono-sm">{(-d.cost.carry).toFixed(2)}</dd>
          <dt>最低净利</dt>
          <dd className="mono-sm">{d.cost.m_min.toFixed(2)}</dd>
          <dt>
            <b>成本合计 C</b>
          </dt>
          <dd className="mono-sm">
            <b>{d.cost.total.toFixed(2)}bp</b>
          </dd>
        </dl>
      )}
      <div className="muted pd-cap">
        单笔容量 {fmtUsd(d.capacity_usd, 0)} · 深度{d.depth_ok ? '够' : '不够'}
      </div>
    </div>
  );
}

/** 一个观察对的详情：价差图（x / μ / ±σ、边际 vs 阈值）、两边盘口、两个方向、检查清单 */
export function PairDrawer({ open, onClose, strategyId, pair }: { open: boolean; onClose: () => void; strategyId: number; pair: PairSignal | null }) {
  const { venueName, venueShort } = useVenues();
  // 关闭动画期间 pair 可能已经被清掉：保留最后一次的内容，免得抽屉内容闪空
  const [shown, setShown] = useState<PairSignal | null>(pair);
  useEffect(() => {
    if (pair) setShown(pair);
  }, [pair]);
  const [range, setRange] = useState<Range>('1h');
  const [bars, setBars] = useState<Bar[]>([]);
  const pid = shown?.market_pair_id;

  const loadBars = useCallback(async () => {
    if (pid == null) return;
    const to = Date.now();
    const r = await api.get<{ bars: Bar[] }>(`/api/strategies/${strategyId}/pairs/${pid}/bars?from=${to - RANGE_MS[range]}&to=${to}&max_points=600`);
    setBars(r.bars);
  }, [strategyId, pid, range]);
  usePolling(loadBars, 10_000, open && pid != null);

  const times = useMemo(() => bars.map((b) => b.ts_bucket), [bars]);
  const spread: { series: LineSeries[]; bands: LineBand[] } = useMemo(
    () => ({
      series: [
        { key: 'x', label: '价差 x', color: 'var(--accent)', values: bars.map((b) => b.x_mid_bp) },
        { key: 'mu', label: '中枢 μ', color: 'var(--fg-3)', dashed: true, width: 1.5, values: bars.map((b) => b.mu_bp) },
      ],
      bands: [{ key: 'sigma', color: 'var(--accent)', lo: bars.map((b) => b.mu_bp - b.sigma_bp), hi: bars.map((b) => b.mu_bp + b.sigma_bp) }],
    }),
    [bars],
  );
  const p = shown;
  const va = p ? signalVenueA(p) : 'hyperliquid';
  const vb = p ? signalVenueB(p) : 'lighter';
  const nameA = venueName(va);
  const nameB = venueName(vb);
  const shortA = venueShort(va);
  const shortB = venueShort(vb);

  const edge: LineSeries[] = useMemo(
    () => [
      { key: 'mp', label: `边际 M⁺（卖 ${shortA} 买 ${shortB}）`, color: 'var(--good)', values: bars.map((b) => b.m_plus_bp) },
      { key: 'tp', label: '阈值 E₀⁺', color: 'var(--good)', dashed: true, width: 1.25, values: bars.map((b) => b.thr_plus_bp) },
      { key: 'mm', label: `边际 M⁻（买 ${shortA} 卖 ${shortB}）`, color: 'var(--warn)', values: bars.map((b) => b.m_minus_bp) },
      { key: 'tm', label: '阈值 E₀⁻', color: 'var(--warn)', dashed: true, width: 1.25, values: bars.map((b) => b.thr_minus_bp) },
    ],
    [bars, shortA, shortB],
  );

  const s = p ? signalOf(p) : null;
  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={760}
      title={p ? `${p.symbol} · 实时信号` : '实时信号'}
      description={
        p
          ? `${signalLegASymbol(p)}（${nameA}${p.meta.hl_asset_id != null ? ` #${p.meta.hl_asset_id}` : ''}）↔ ${nameB} ${signalLegBSymbol(p)}`
          : undefined
      }
    >
      {p && s && (
        <div className="pd">
          <div className="pd-top">
            <Badge tone={s.tone}>{s.text}</Badge>
            <Badge tone={p.opens_allowed ? 'neutral' : 'warn'}>
              {SESSION_LABEL[p.session] ?? p.session}
              {p.close_only_window ? ' · 只平不开' : ''}
            </Badge>
            <Badge tone={p.meta.session_kind === '24x7' ? 'warn' : 'neutral'}>{SESSION_KIND_LABEL[p.meta.session_kind]}</Badge>
            <span className="muted">
              x {fmtBp(p.x_mid_bp)} · μ {fmtBp(p.mu_bp)} · σ {p.sigma_x_bp.toFixed(1)}bp · 单层 {fmtUsd(p.notional_usd, 0)}
            </span>
          </div>
          {p.meta.session_kind === '24x7' && <div className="callout callout-warn">这个对按「全天候」运行：没有时段划分和 LULD 保护。策略参数是按美股调的，用在币种上没有验证过。</div>}
          {!p.meta.mapping_ok && <div className="callout callout-bad">{p.meta.mapping_note}</div>}

          <Card
            title="价差与中枢"
            extra={<Segmented<Range> size="sm" aria-label="时间范围" value={range} onChange={setRange} options={[{ value: '1h', label: '1 小时' }, { value: '6h', label: '6 小时' }, { value: '24h', label: '24 小时' }]} />}
          >
            <LineChart series={spread.series} bands={spread.bands} times={times} unit="bp" ariaLabel="价差 x、中枢 μ 与 ±σ 带" />
            <p className="muted pd-note">阴影是 μ ± σ。价差 x 长期偏离 μ 才有开仓机会，偏离超过「合理性上限」会被当作异常。</p>
          </Card>
          <Card title="开仓边际 vs 第一层阈值">
            <LineChart series={edge} times={times} unit="bp" ariaLabel="两个方向的开仓边际与第一层阈值" />
            <p className="muted pd-note">实线（边际 M）升到同色虚线（阈值 E₀）之上，才满足这一层的开仓条件。</p>
          </Card>

          <div className="pd-venues">
            <Venue name={nameA} v={p.a} />
            <Venue name={nameB} v={p.b} />
          </div>
          <div className="pd-dirs">
            <Direction title={`卖 ${shortA} · 买 ${shortB}（+）`} d={p.plus} />
            <Direction title={`买 ${shortA} · 卖 ${shortB}（−）`} d={p.minus} />
          </div>
          <Card title="为什么没交易">
            <ChecksList checks={p.checks} />
          </Card>
        </div>
      )}
    </Drawer>
  );
}
