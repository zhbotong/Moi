import { useCallback, useEffect, useMemo, useState } from 'react';
import { LineChart } from '../../../charts/LineChart';
import { StackBar } from '../../../charts/StackBar';
import { api, errorMessage } from '../../../lib/api';
import { fmt, fmtBp, fmtPnl, fmtTime, pnlClass } from '../../../lib/format';
import { usePolling } from '../../../lib/usePolling';
import { useVenues } from '../../../lib/venues';
import { IconButton } from '../../../ui/Button';
import { Drawer } from '../../../ui/Modal';
import { Badge, Card, Empty, Skeleton, type BadgeTone } from '../../../ui/misc';
import { CLOSE_REASON } from '../../bots/status';
import { SESSION_KIND_LABEL } from '../types';
import { JOB_STATUS_LABEL, type JobDetail, type JobStatus, type Report } from './types';
import { Verdict } from './Verdict';

const STATUS_TONE: Record<JobStatus, BadgeTone> = { queued: 'neutral', running: 'info', done: 'good', failed: 'bad', cancelled: 'neutral' };
const PAGE = 50;
const REASON_COLOR: Record<string, string> = { 'take-profit': 'var(--good)', stop: 'var(--bad)', 'time-stop': 'var(--warn)', 'kill-flatten': 'var(--fg-3)' };

function Kpi({ label, children, sub }: { label: string; children: React.ReactNode; sub?: React.ReactNode }) {
  return (
    <div className="bd-kpi">
      <div className="muted bd-kpi-l">{label}</div>
      <div className="bd-kpi-v">{children}</div>
      {sub && <div className="muted bd-kpi-s">{sub}</div>}
    </div>
  );
}

const minutes = (m: number) => (m >= 120 ? `${(m / 60).toFixed(1)} 小时` : `${m.toFixed(1)} 分钟`);

function Result({ r, job }: { r: Report; job: JobDetail }) {
  const { venueShort } = useVenues();
  const [page, setPage] = useState(0);
  const times = useMemo(() => r.equity_curve.map((p) => p[0]), [r]);
  const reasons = Object.entries(r.by_reason).sort((a, b) => b[1] - a[1]);
  const pages = Math.max(1, Math.ceil(r.closed.length / PAGE));
  const rows = r.closed.slice(page * PAGE, page * PAGE + PAGE);
  const va = job.config?.venue_a ?? 'hyperliquid';
  const vb = job.config?.venue_b ?? 'lighter';
  const shortA = venueShort(va);
  const shortB = venueShort(vb);
  const latencySummary = job.config
    ? job.config.paper.latencies_ms
      ? Object.entries(job.config.paper.latencies_ms)
          .map(([v, ms]) => `${venueShort(v)} ${ms}ms`)
          .join(' / ')
      : `${shortA} ${job.config.paper.hl_latency_ms}ms / ${shortB} ${job.config.paper.lighter_latency_ms}ms`
    : '';
  const feedsSummary = job.config
    ? job.config.feeds
      ? Object.values(job.config.feeds).join(' + ')
      : `${job.config.hl_feed} + ${job.config.lt_feed}`
    : '—';

  return (
    <div className="bd-stack">
      <div className="callout callout-info">
        <b>样本内结果。</b>这是用这套参数在<b>同一段行情</b>上跑出来的，参数本来就可能是看着这段行情调的；它不能证明以后也盈利。真实交易所的排队位置、冲击成本、限频这里都没有，纸面盈利不等于实盘盈利。
      </div>
      {r.frames === 0 || r.trades === 0 ? (
        <div className="callout callout-warn">
          这段行情里一笔都没有成交（共回放 {fmt(r.frames)} 帧）。可能是：预热还没完成（模板要先攒够样本才会出信号）、价差始终没有超过阈值，或者范围从行情连接中间开始、增量盘口不可用。
        </div>
      ) : null}
      <Verdict r={r} job={job} />
      <div className="bd-kpis">
        <Kpi label="净盈亏" sub={`${r.trades} 笔 · 胜率 ${(r.win_rate * 100).toFixed(0)}%（${r.wins} 胜）`}>
          {r.trades ? <span className={pnlClass(r.net_usd)}>{fmtPnl(r.net_usd)}</span> : '$0.00'}
        </Kpi>
        <Kpi label="平均每笔净边际" sub={r.trades ? `毛 ${fmtBp(r.gross_bp_avg)} · 费 ${fmtBp(r.fees_bp_avg)} · 资金费 ${fmtBp(r.funding_bp_avg)}` : '没有成交'}>
          {r.trades ? <span className={pnlClass(r.net_bp_avg)}>{fmtBp(r.net_bp_avg)}</span> : '—'}
        </Kpi>
        <Kpi label="最大回撤" sub="权益曲线的峰谷差">
          {r.max_drawdown_usd > 0 ? `−$${fmt(r.max_drawdown_usd, 2)}` : '$0.00'}
        </Kpi>
        <Kpi label="平均持仓">{r.trades ? minutes(r.avg_hold_min) : '—'}</Kpi>
        <Kpi label="实现 / 预期边际" sub="远低于 1 = 边际衰减，成交质量比假设差">
          {r.realized_over_expected == null ? '—' : r.realized_over_expected.toFixed(2)}
        </Kpi>
        <Kpi label="守护介入" sub={`期末未平 ${r.open_lots_at_end} 个 lot`}>
          {r.guard_interventions}
        </Kpi>
      </div>

      <Card title="权益曲线（已实现 + 未实现，美元）">
        {r.equity_curve.length >= 2 ? (
          <LineChart series={[{ key: 'eq', label: '权益', color: 'var(--accent)', values: r.equity_curve.map((p) => p[1]) }]} times={times} digits={2} ariaLabel="回测权益曲线" />
        ) : (
          <p className="muted">范围太短，没有足够的点画曲线。</p>
        )}
        <p className="muted bd-foot">
          回放了 {fmt(r.frames)} 帧行情（{fmt(r.events)} 个事件），{fmtTime(r.start_ms)} → {fmtTime(r.end_ms)}。每分钟记一个点，终点再补一个。
        </p>
      </Card>

      {r.by_pair.length > 0 && (
        <Card title="按匹配对" flush>
          <div className="tbl-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>匹配对</th>
                  <th className="num">笔数</th>
                  <th className="num">胜</th>
                  <th className="num">平均净 bp</th>
                  <th className="num">平均持仓</th>
                  <th className="num">净盈亏</th>
                </tr>
              </thead>
              <tbody>
                {r.by_pair.map((p) => (
                  <tr key={p.symbol}>
                    <td>{p.symbol}</td>
                    <td className="num">{p.trades}</td>
                    <td className="num">{p.wins}</td>
                    <td className="num">{fmtBp(p.avg_net_bp)}</td>
                    <td className="num">{minutes(p.avg_hold_min)}</td>
                    <td className={`num ${pnlClass(p.net_usd)}`}>{fmtPnl(p.net_usd)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      {reasons.length > 0 && (
        <Card title="按平仓原因">
          <StackBar
            ariaLabel={`平仓原因：${reasons.map(([k, n]) => `${CLOSE_REASON[k] ?? k} ${n} 笔`).join('，')}`}
            segments={reasons.map(([k, n]) => ({ key: k, label: CLOSE_REASON[k] ?? k, value: n, color: REASON_COLOR[k] ?? 'var(--accent)', tip: `${CLOSE_REASON[k] ?? k} · ${n} 笔` }))}
          />
          <ul className="bt-reasons">
            {reasons.map(([k, n]) => (
              <li key={k}>
                <i style={{ background: REASON_COLOR[k] ?? 'var(--accent)' }} />
                {CLOSE_REASON[k] ?? k} <b>{n}</b>
              </li>
            ))}
          </ul>
        </Card>
      )}

      {r.closed.length > 0 && (
        <Card
          title={`已平仓明细 · ${r.closed_total}`}
          extra={
            pages > 1 && (
              <div className="bt-pager">
                <IconButton size="sm" icon="chevronLeft" label="上一页" disabled={page === 0} onClick={() => setPage((p) => p - 1)} />
                <span className="muted">
                  {page + 1} / {pages}
                </span>
                <IconButton size="sm" icon="chevronRight" label="下一页" disabled={page >= pages - 1} onClick={() => setPage((p) => p + 1)} />
              </div>
            )
          }
          flush
        >
          <div className="tbl-wrap">
            <table className="tbl bt-lots">
              <thead>
                <tr>
                  <th>匹配对</th>
                  <th>开仓</th>
                  <th>平仓</th>
                  <th className="num">数量</th>
                  <th className="num">入场边际</th>
                  <th className="num">毛</th>
                  <th className="num">费</th>
                  <th className="num">资金费</th>
                  <th className="num">净 bp</th>
                  <th className="num">净美元</th>
                  <th>原因</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((c, i) => (
                  <tr key={`${c.close_ts}-${i}`}>
                    <td>
                      {c.pair} <span className="muted">{c.dir === '+' ? `卖 ${shortA} 买 ${shortB}` : `买 ${shortA} 卖 ${shortB}`}</span>
                    </td>
                    <td className="muted">{fmtTime(c.open_ts)}</td>
                    <td className="muted">{fmtTime(c.close_ts)}</td>
                    <td className="num">{fmt(c.qty, 4)}</td>
                    <td className="num">{fmtBp(c.entry_edge_bp)}</td>
                    <td className="num">{fmtBp(c.gross_bp)}</td>
                    <td className="num">{fmtBp(c.fees_bp)}</td>
                    <td className="num">{fmtBp(c.funding_bp)}</td>
                    <td className={`num ${pnlClass(c.net_bp)}`}>{fmtBp(c.net_bp)}</td>
                    <td className={`num ${pnlClass(c.net_usd)}`}>{fmtPnl(c.net_usd)}</td>
                    <td>{CLOSE_REASON[c.reason] ?? c.reason}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {r.closed_truncated && <p className="muted bd-foot bt-trunc">只保留前 {r.closed.length} 笔明细（共 {r.closed_total} 笔）；上面的汇总统计覆盖全部。</p>}
        </Card>
      )}

      <Card title="这次回测的输入">
        <dl className="kv bd-kv">
          <dt>模板 / 参数版本</dt>
          <dd>
            {job.strategy_name} · v{job.strategy_version}
            <span className="muted">　（参数快照存在作业里，模板之后怎么改都不影响）</span>
          </dd>
          <dt>匹配对</dt>
          <dd>{job.config?.pairs.map((p) => `${p.symbol}（${SESSION_KIND_LABEL[p.session_kind]}）`).join('、') || '—'}</dd>
          <dt>算法</dt>
          <dd>E1 吃单</dd>
          <dt>纸面交易所</dt>
          <dd className="mono-sm">
            {job.config ? `权益 $${fmt(job.config.paper.init_equity_usd)} · 延迟 ${latencySummary} · 抖动 ${job.config.paper.jitter_ms}ms · 吃单比例 ${job.config.paper.depth_haircut} · 种子 ${job.config.paper.seed}` : '—'}
          </dd>
          <dt>数据来源</dt>
          <dd className="mono-sm">{feedsSummary}</dd>
        </dl>
        <p className="muted bd-foot">同样的录制 + 同样的输入，重跑一次报告逐字节一致。</p>
      </Card>
    </div>
  );
}

/** 回测报告抽屉：运行中显示进度，失败显示原因，完成显示 KPI / 权益曲线 / 按对 / 按原因 / 已平仓明细 */
export function BacktestReport({ jobId, onClose }: { jobId: number | null; onClose: () => void }) {
  const [job, setJob] = useState<JobDetail | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setJob(null);
    setError(null);
  }, [jobId]);

  const load = useCallback(async () => {
    if (jobId == null) return;
    try {
      setJob(await api.get<JobDetail>(`/api/backtests/${jobId}`));
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, [jobId]);
  const live = job == null || job.status === 'queued' || job.status === 'running';
  usePolling(load, 1000, jobId != null && live);

  return (
    <Drawer
      open={jobId != null}
      onClose={onClose}
      width={900}
      title={
        <span className="bd-title">
          回测 #{jobId}
          {job && <Badge tone={STATUS_TONE[job.status]}>{JOB_STATUS_LABEL[job.status]}</Badge>}
        </span>
      }
      description={job?.config ? `${fmtTime(job.config.from_ms)} → ${fmtTime(job.config.to_ms)} · ${job.config.pairs.map((p) => p.symbol).join('、')}` : undefined}
    >
      {error && !job ? (
        <div className="callout callout-bad">{error}</div>
      ) : !job ? (
        <div className="ov-skel">
          <Skeleton h={60} />
          <Skeleton h={160} />
        </div>
      ) : job.status === 'queued' || job.status === 'running' ? (
        <Empty
          icon="flask"
          title={job.status === 'queued' ? '排队中' : `回放中 ${Math.round(job.progress * 100)}%`}
          description="同一时间只跑一个回测，其余排队。可以关掉这个窗口，作业会在后台继续。"
        />
      ) : job.status === 'failed' ? (
        <div className="callout callout-bad">回测失败：{job.error ?? '未知原因'}</div>
      ) : job.report ? (
        <>
          {job.status === 'cancelled' && <div className="callout callout-warn bt-cancelled">作业被取消，下面只统计取消之前已经回放的那一部分。</div>}
          <Result r={job.report} job={job} />
        </>
      ) : (
        <Empty icon="flask" title="没有报告" description={job.status === 'cancelled' ? '作业在开始前就被取消了。' : '这个作业没有留下报告。'} />
      )}
    </Drawer>
  );
}
