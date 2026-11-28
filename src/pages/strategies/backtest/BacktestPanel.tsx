import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { PairLabel, VenueBadge } from '../../../components/VenueBadge';
import { api, errorMessage } from '../../../lib/api';
import { fmtPnl, fmtTime, pnlClass } from '../../../lib/format';
import { usePolling } from '../../../lib/usePolling';
import { useVenues, type VenueId } from '../../../lib/venues';
import { Button, IconButton } from '../../../ui/Button';
import { DatePicker } from '../../../ui/DatePicker';
import { Dropdown } from '../../../ui/Dropdown';
import { Field } from '../../../ui/Field';
import { Select } from '../../../ui/Select';
import { toast } from '../../../ui/Toast';
import { confirm } from '../../../ui/confirm';
import { Checkbox, Segmented } from '../../../ui/controls';
import { Badge, Card, Empty, Skeleton, type BadgeTone } from '../../../ui/misc';
import { PaperFields, paperFromText, paperToText, type PaperText } from '../../bots/PaperFields';
import { STATE_LABEL, marketScope, pairLegA, pairLegB } from '../../markets/types';
import { SESSION_KIND_LABEL, type Pair, type SessionKind, type Strategy } from '../types';
import { BacktestReport } from './BacktestReport';
import { JOB_STATUS_LABEL, MAX_RANGE_HOURS, type Job, type JobStatus, type RecorderStatus, type Recording } from './types';

const STATUS_TONE: Record<JobStatus, BadgeTone> = { queued: 'neutral', running: 'info', done: 'good', failed: 'bad', cancelled: 'neutral' };
const HOUR = 3_600_000;
const defaultKind = (p: Pair): SessionKind => {
  const legA = pairLegA(p);
  const extraKind = legA.extra?.default_session_kind;
  if (extraKind === 'nyse' || extraKind === '24x7') return extraKind;
  return marketScope(legA) === '' ? '24x7' : 'nyse';
};
const fmtBytes = (n: number) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : n >= 1e6 ? `${(n / 1e6).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1e3))} KB`);

/** 本地时间的“日期 + 整点”→ 毫秒 */
const at = (day: Date, hour: number) => new Date(day.getFullYear(), day.getMonth(), day.getDate(), hour).getTime();

/**
 * 回测：用录制的原始行情，按当前模板的参数快照重放一遍纸面交易。
 * 回测是**样本内**的——它只回答“这套参数在那段行情上会怎样”，不能证明“以后也会这样”。
 */
export function BacktestPanel({ strategy, pairs }: { strategy: Strategy; pairs: Pair[] }) {
  const { venueName, capabilities } = useVenues();
  const [jobs, setJobs] = useState<Job[] | null>(null);
  const [recs, setRecs] = useState<Recording[]>([]);
  const [recorder, setRecorder] = useState<RecorderStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [openJob, setOpenJob] = useState<number | null>(null);

  // 表单
  const [picked, setPicked] = useState<Map<number, SessionKind>>(new Map());
  const [day, setDay] = useState<Date | null>(null);
  const [hour, setHour] = useState('0');
  const [hours, setHours] = useState('3');
  const [paper, setPaper] = useState<PaperText>(paperToText());
  const [busy, setBusy] = useState(false);
  const [formErr, setFormErr] = useState<string | null>(null);

  const sid = strategy.id;
  const load = useCallback(async () => {
    try {
      const [j, r] = await Promise.all([api.get<{ jobs: Job[] }>(`/api/backtests?strategy_id=${sid}&limit=50`), api.get<{ recordings: Recording[]; recorder: RecorderStatus }>('/api/recordings')]);
      setJobs(j.jobs);
      setRecs(r.recordings);
      setRecorder(r.recorder);
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, [sid]);
  // 有作业在排队 / 运行就每秒看一次进度，否则 5 秒一次
  const active = jobs?.some((j) => j.status === 'queued' || j.status === 'running') ?? false;
  usePolling(load, active ? 1000 : 5000);

  /** 当前所选匹配对涉及的所有交易所（去重）；未选时按全部已录制交易所估算 */
  const activeVenues = useMemo<VenueId[]>(() => {
    const pickedPairs = pairs.filter((p) => picked.has(p.id));
    if (pickedPairs.length > 0) {
      const s = new Set<VenueId>();
      for (const p of pickedPairs) {
        s.add(pairLegA(p).exchange);
        s.add(pairLegB(p).exchange);
      }
      return [...s];
    }
    const recorded = [...new Set(recs.map((r) => r.venue))];
    return recorded.length >= 2 ? recorded : ['hyperliquid', 'lighter'];
  }, [pairs, picked, recs]);

  /** 所选匹配对涉及的所有交易所都有录制数据的交集时间范围 */
  const span = useMemo(() => {
    if (activeVenues.length === 0) return null;
    let from = -Infinity;
    let to = Infinity;
    for (const v of activeVenues) {
      const list = recs.filter((r) => r.venue === v);
      if (list.length === 0) return null;
      from = Math.max(from, Math.min(...list.map((r) => r.first_ms)));
      to = Math.min(to, Math.max(...list.map((r) => r.last_ms)));
    }
    return from <= to ? { from, to } : null;
  }, [recs, activeVenues]);

  // 打开时按模板的观察对初始化勾选（只做一次；之后用户的勾选不能被轮询带来的新数组重置）
  const watchRef = useRef(strategy.watch);
  watchRef.current = strategy.watch;
  useEffect(() => {
    setPicked(new Map(watchRef.current.map((w) => [w.market_pair_id, w.session_kind])));
  }, [sid]);

  /** 默认起点：把时长放在最近录到的数据末尾 */
  const filled = useRef(false);
  const fillRecent = useCallback(
    (h: number) => {
      if (!span) return;
      const end = span.to;
      const start = Math.max(span.from, end - h * HOUR);
      const d = new Date(start);
      setDay(new Date(d.getFullYear(), d.getMonth(), d.getDate()));
      setHour(String(d.getHours()));
    },
    [span],
  );
  useEffect(() => {
    if (span && !filled.current) {
      filled.current = true;
      fillRecent(Number(hours));
    }
  }, [span, fillRecent, hours]);

  const fromMs = day ? at(day, Number(hour)) : null;
  const toMs = fromMs == null ? null : fromMs + Number(hours) * HOUR;
  const outside = span && fromMs != null && toMs != null && (toMs < span.from || fromMs > span.to);

  const submit = async () => {
    if (fromMs == null || toMs == null) return;
    setBusy(true);
    setFormErr(null);
    try {
      const body = {
        strategy_id: sid,
        pairs: pairs.filter((p) => picked.has(p.id)).map((p) => ({ pair_id: p.id, session_kind: picked.get(p.id) })),
        from_ms: fromMs,
        to_ms: toMs,
        paper: paperFromText(paper, activeVenues, (v) => capabilities(v)?.default_latency_ms ?? 500),
      };
      const r = await api.post<{ job: Job }>('/api/backtests', body);
      toast.success(`已排队：回测 #${r.job.id}`);
      await load();
      setOpenJob(r.job.id);
    } catch (e) {
      setFormErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const cancel = async (j: Job) => {
    try {
      await api.post(`/api/backtests/${j.id}/cancel`, {});
      toast.info('已请求取消：下一批行情处理完就会停下');
    } catch (e) {
      toast.error({ title: '取消失败', description: errorMessage(e) });
    }
    await load();
  };
  const remove = async (j: Job) => {
    const ok = await confirm({ title: `删除回测 #${j.id}？`, description: '报告和当时的参数快照会一并删除，不能恢复。', confirmText: '删除' });
    if (!ok) return;
    try {
      await api.delete(`/api/backtests/${j.id}`);
      if (openJob === j.id) setOpenJob(null);
    } catch (e) {
      toast.error({ title: '删除失败', description: errorMessage(e) });
    }
    await load();
  };

  const toggleKind = (p: Pair, on: boolean) =>
    setPicked((m) => {
      const n = new Map(m);
      if (on) n.set(p.id, defaultKind(p));
      else n.delete(p.id);
      return n;
    });
  const kinds = (Object.keys(SESSION_KIND_LABEL) as SessionKind[]).map((k) => ({ value: k, label: SESSION_KIND_LABEL[k] }));
  const hourOptions = Array.from({ length: 24 }, (_, h) => ({ value: String(h), label: `${String(h).padStart(2, '0')}:00` }));
  // 现在为什么不能开始：就地写清楚（以前按钮只是灰着，录制没开的话要自己想到去全局风控打开、再等几个小时）
  const blockers: ReactNode[] = [];
  if (recorder && !recorder.available) blockers.push(<>没有配置录制目录（配置文件 <code>[strategy] rec_dir</code>），不提供回测</>);
  else if (recs.length === 0)
    blockers.push(
      recorder?.enabled ? (
        '行情录制已打开，但还没有写出完整的小时文件——录满一小时左右再来'
      ) : (
        <>
          行情录制还没打开：<Link to="/risk" className="bt-link">去「全局风控」打开录制</Link>，让它录几个小时（要包含你关心的行情）再回来
        </>
      ),
    );
  else if (!span) blockers.push(`回测需要所涉及交易所（${activeVenues.map(venueName).join('、')}）同时有重叠的录制数据`);
  if (picked.size === 0) blockers.push('先选至少一个匹配对');
  if (fromMs == null && span) blockers.push('选一个起点日期');
  const canRun = blockers.length === 0;

  return (
    <div className="bt">
      <div className="callout callout-info bt-note">
        回测用<b>录制下来的真实行情</b>，按这个模板<b>当前版本（v{strategy.version}）的参数</b>重放一遍纸面交易；成交由同一个保守模型撮合，不下真单。
        它是<b>样本内</b>的：只能说明这套参数在那段行情上的表现，不能证明以后也会这样。
      </div>

      <Card
        title="数据来源：行情录制"
        extra={
          <Link to="/risk" className="bt-link">
            去「全局风控」开关录制
          </Link>
        }
      >
        {recorder && !recorder.available ? (
          <p className="muted bt-rec-note">没有配置录制目录（配置文件 <code>[strategy] rec_dir</code>），所以不提供回测。</p>
        ) : recs.length === 0 ? (
          <p className="muted bt-rec-note">
            {recorder?.enabled ? '录制已打开，还没有写出完整的小时文件——录满一小时左右再来。' : '还没有录制数据：先在「全局风控」里打开行情录制，让它录一段（建议至少几个小时，包含你关心的行情），再回来回测。'}
          </p>
        ) : (
          <ul className="bt-recs">
            {recs.map((r) => (
              <li key={r.feed}>
                <VenueBadge venue={r.venue} tone="accent" />
                <span className="mono-sm">{r.feed.replace(/^[a-z]+_/, '')}</span>
                <span className="muted">
                  {fmtTime(r.first_ms)} → {fmtTime(r.last_ms)}（{r.files} 个小时文件，{fmtBytes(r.bytes)}）
                </span>
              </li>
            ))}
          </ul>
        )}
        {recorder?.enabled && <p className="muted bt-rec-note">录制正在进行{recorder.stats ? `：已写 ${recorder.stats.frames.toLocaleString()} 帧，磁盘 ${fmtBytes(recorder.stats.disk_bytes)}` : ''}。</p>}
      </Card>

      <Card title="新建回测">
        <div className="bt-form">
          <Field label="匹配对" hint="只能选市场目录里已确认的对；一次回测里的所有对必须来自同一对交易所数据源。">
            {pairs.length === 0 ? (
              <p className="muted">还没有匹配对。</p>
            ) : (
              <ul className="wm bt-pairs">
                {pairs.map((p) => {
                  const legA = pairLegA(p);
                  const legB = pairLegB(p);
                  const on = picked.has(p.id);
                  const kind = picked.get(p.id) ?? defaultKind(p);
                  return (
                    <li key={p.id} className={on ? 'is-on' : undefined}>
                      <label className="wm-pick">
                        <Checkbox aria-label={`回测 ${p.symbol}`} checked={on} onChange={(v) => toggleKind(p, v)} />
                        <span className="wm-name">
                          <span className="mk-name">
                            {p.symbol}
                            {p.state !== 'active' && <Badge tone="warn">{STATE_LABEL[p.state]}</Badge>}
                          </span>
                          <span className="mk-sub muted">
                            <PairLabel legA={{ venue: legA.exchange, symbol: legA.symbol }} legB={{ venue: legB.exchange, symbol: legB.symbol }} compact />
                          </span>
                        </span>
                      </label>
                      <div className="wm-kind">
                        <Select<SessionKind> size="sm" aria-label={`${p.symbol} 的时段规则`} value={kind} onChange={(v) => on && setPicked((m) => new Map(m).set(p.id, v))} options={kinds} disabled={!on} />
                        {on && kind === '24x7' && <span className="muted wm-warn">币种上没验证过</span>}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </Field>

          <div className="bt-range">
            <Field label="起点（本地时间）">
              <div className="bt-start">
                <DatePicker value={day} onChange={setDay} today={new Date()} placeholder="选择日期" aria-label="回测起点日期" />
                <Select<string> size="md" aria-label="回测起点整点" value={hour} onChange={setHour} options={hourOptions} />
              </div>
            </Field>
            <Field label="时长" hint={`一次最长 ${MAX_RANGE_HOURS} 小时`}>
              <Segmented<string>
                aria-label="回测时长"
                value={hours}
                onChange={(v) => {
                  setHours(v);
                  fillRecent(Number(v));
                }}
                options={['1', '3', '6', '12', '24'].map((h) => ({ value: h, label: `${h} 小时` }))}
              />
            </Field>
          </div>
          {fromMs != null && toMs != null && (
            <p className="muted bt-span">
              回测范围：{fmtTime(fromMs)} → {fmtTime(toMs)}
              {span && <>；录制覆盖 {fmtTime(span.from)} → {fmtTime(span.to)}</>}
              {outside && <b className="bt-warn">　范围完全在录制之外，会得到“没有录制数据”。</b>}
            </p>
          )}
          <p className="muted bt-span">起点最好落在一次行情连接建立之后：依赖增量盘口快照的交易所从连接中间开始时，前面一段盘口不可用。</p>

          <PaperFields value={paper} onChange={setPaper} venues={activeVenues} />

          {formErr && (
            <p className="form-err" role="alert">
              {formErr}
            </p>
          )}
          <div className="bt-run">
            <Button variant="primary" icon="play" loading={busy} disabled={!canRun} onClick={() => void submit()}>
              开始回测
            </Button>
          </div>
          {blockers.length > 0 && (
            <ul className="bt-why" role="status" aria-label="现在不能开始回测的原因">
              {blockers.map((b, i) => (
                <li key={i}>{b}</li>
              ))}
            </ul>
          )}
        </div>
      </Card>

      {error && <div className="callout callout-bad">{error}</div>}
      {jobs == null ? (
        <Card>
          <div className="ov-skel">
            <Skeleton h={40} />
            <Skeleton h={40} />
          </div>
        </Card>
      ) : jobs.length === 0 ? (
        <Card>
          <Empty icon="flask" title="还没有回测" description="选好匹配对和时间范围，开始第一次回测。" />
        </Card>
      ) : (
        <Card title={`回测作业 · ${jobs.length}`} flush>
          <div className="tbl-wrap">
            <table className="tbl bt-tbl">
              <thead>
                <tr>
                  <th>#</th>
                  <th>状态</th>
                  <th>参数版本</th>
                  <th>范围</th>
                  <th>匹配对</th>
                  <th className="num">笔数</th>
                  <th className="num">净盈亏</th>
                  <th>创建</th>
                  <th aria-label="操作" />
                </tr>
              </thead>
              <tbody>
                {jobs.map((j) => (
                  <tr key={j.id} tabIndex={0} onClick={() => setOpenJob(j.id)} onKeyDown={(e) => (e.key === 'Enter' || e.key === ' ') && (e.preventDefault(), setOpenJob(j.id))} style={{ cursor: 'pointer' }}>
                    <td className="mono-sm">{j.id}</td>
                    <td>
                      <Badge tone={STATUS_TONE[j.status]} dot={j.status === 'running'}>
                        {JOB_STATUS_LABEL[j.status]}
                      </Badge>
                      {(j.status === 'running' || j.status === 'queued') && (
                        <div className="bt-prog" role="progressbar" aria-valuenow={Math.round(j.progress * 100)} aria-valuemin={0} aria-valuemax={100} aria-label={`回测 ${j.id} 进度`}>
                          <i style={{ width: `${Math.round(j.progress * 100)}%` }} />
                        </div>
                      )}
                    </td>
                    <td>
                      <Badge tone={j.strategy_version === strategy.version ? 'accent' : 'neutral'}>v{j.strategy_version}</Badge>
                    </td>
                    <td className="muted">{j.config ? `${fmtTime(j.config.from_ms)} → ${fmtTime(j.config.to_ms)}` : '—'}</td>
                    <td>{j.config?.pairs.map((p) => p.symbol).join('、') || '—'}</td>
                    <td className="num">{j.summary ? j.summary.trades : '—'}</td>
                    <td className={`num ${pnlClass(j.summary?.net_usd)}`}>{j.summary && j.summary.trades > 0 ? fmtPnl(j.summary.net_usd) : '—'}</td>
                    <td className="muted">{fmtTime(j.created_at)}</td>
                    <td className="c-act" onClick={(e) => e.stopPropagation()}>
                      <Dropdown
                        trigger={<IconButton icon="more" label={`回测 ${j.id} 的操作`} />}
                        items={[
                          { key: 'open', label: '查看报告', icon: 'eye', onSelect: () => setOpenJob(j.id) },
                          ...(j.status === 'queued' || j.status === 'running'
                            ? [{ key: 'cancel', label: '取消', icon: 'stop' as const, onSelect: () => void cancel(j) }]
                            : [{ key: 'del', label: '删除', icon: 'trash' as const, onSelect: () => void remove(j) }]),
                        ]}
                      />
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      <BacktestReport jobId={openJob} onClose={() => setOpenJob(null)} />
    </div>
  );
}
