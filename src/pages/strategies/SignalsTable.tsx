import { PairLabel } from '../../components/VenueBadge';
import { fmtBp, fmtPrice } from '../../lib/format';
import { Button } from '../../ui/Button';
import { Term } from '../../ui/Term';
import { Tooltip } from '../../ui/Tooltip';
import { Badge, Card, Empty } from '../../ui/misc';
import { SESSION_LABEL, signalOf } from './signal';
import { SESSION_KIND_LABEL, signalLegASymbol, signalLegBSymbol, signalVenueA, signalVenueB, type DirView, type PairSignal, type Signals, type Strategy } from './types';

/** 一个方向的“边际 M / 第一层阈值 E₀”：M 够得着 E₀ 就标成可开 */
function Dir({ d, sign }: { d: DirView; sign: '+' | '−' }) {
  const e0 = d.thresholds_bp[0];
  const hit = d.margin_bp != null && e0 != null && d.margin_bp >= e0;
  return (
    <div className="sg-dir">
      <span className="muted sg-sign">{sign}</span>
      <span className={`dev ${hit ? 'dev-good' : 'dev-ok'}`}>{fmtBp(d.margin_bp)}</span>
      <span className="muted sg-thr">/ {e0 == null ? '—' : e0.toFixed(1)}</span>
    </div>
  );
}

/** 信号表本体（模板的“信号”标签页和 Bot 详情的“信号”标签页共用） */
export function SignalsGrid({ pairs, onOpen }: { pairs: PairSignal[]; onOpen: (p: PairSignal) => void }) {
  return (
    <div className="tbl-wrap">
      <table className="tbl sg-tbl">
        <thead>
          <tr>
            <th>品种</th>
            <th>状态</th>
            <th>时段</th>
            <th className="num">价差 x</th>
            <th className="num">
              <Term k="mu">中枢 μ</Term> ± <Term k="sigma">σ</Term>
            </th>
            <th>
              <Term k="warmup">预热</Term>
            </th>
            <th>
              <Term k="edge">M / E₀</Term>
            </th>
          </tr>
        </thead>
        <tbody>
          {pairs.map((p) => {
            const s = signalOf(p);
            const warm = p.warmed ? 100 : Math.min(99, Math.round(Math.min(p.samples / 1000, p.rth_minutes / 30) * 100));
            return (
              <tr key={p.market_pair_id} tabIndex={0} onClick={() => onOpen(p)} onKeyDown={(e) => (e.key === 'Enter' || e.key === ' ') && (e.preventDefault(), onOpen(p))} style={{ cursor: 'pointer' }}>
                <td>
                  <div className="mk-name">{p.symbol}</div>
                  <div className="mk-sub muted">
                    <PairLabel legA={{ venue: signalVenueA(p), symbol: signalLegASymbol(p) }} legB={{ venue: signalVenueB(p), symbol: signalLegBSymbol(p) }} compact />
                  </div>
                </td>
                <td>
                  {s.failed.length > 0 ? (
                    <Tooltip
                      content={
                        <ul className="reasons">
                          {s.failed.map((c) => (
                            <li key={c.code}>{c.detail}</li>
                          ))}
                        </ul>
                      }
                    >
                      <span>
                        <Badge tone={s.tone}>{s.text}</Badge>
                      </span>
                    </Tooltip>
                  ) : (
                    <Badge tone={s.tone}>{s.text}</Badge>
                  )}
                  <div className="mk-sub muted">
                    {fmtPrice(p.a.bid)} / {fmtPrice(p.b.bid)}
                  </div>
                </td>
                <td>
                  <Tooltip content={`${SESSION_KIND_LABEL[p.meta.session_kind]}${p.meta.session_kind === '24x7' ? '：策略参数是按美股调的，用在币种上没有验证过' : ''}`}>
                    <span>
                      <Badge tone={p.opens_allowed ? 'neutral' : 'warn'}>{SESSION_LABEL[p.session] ?? p.session}</Badge>
                    </span>
                  </Tooltip>
                </td>
                <td className="num">
                  <span className="dev dev-ok">{fmtBp(p.x_mid_bp)}</span>
                </td>
                <td className="num">
                  <span className="dev dev-ok">{fmtBp(p.mu_bp)}</span> <span className="muted">± {p.sigma_x_bp.toFixed(1)}</span>
                </td>
                <td>
                  {p.warmed ? (
                    <Badge tone="good">已预热</Badge>
                  ) : (
                    <span className="sg-warm" role="progressbar" aria-label="预热进度" aria-valuemin={0} aria-valuemax={100} aria-valuenow={warm}>
                      <span className="sg-warm-bar">
                        <i style={{ width: `${warm}%` }} />
                      </span>
                      <span className="muted">{warm}%</span>
                    </span>
                  )}
                </td>
                <td>
                  <div className="sg-dirs">
                    <Dir d={p.plus} sign="+" />
                    <Dir d={p.minus} sign="−" />
                  </div>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

export function SignalsTable({ strategy, signals, onOpen, onEditWatch }: { strategy: Strategy; signals: Signals | null; onOpen: (p: PairSignal) => void; onEditWatch: () => void }) {
  const edit = (
    <Button size="sm" icon="link" onClick={onEditWatch}>
      编辑观察对
    </Button>
  );
  if (strategy.watch.length === 0)
    return (
      <Card title="实时信号" extra={edit}>
        <Empty icon="activity" title="还没有观察对" description="选几个「市场目录」里已确认的匹配对，这个模板就会连上两边的行情，实时算价差、中枢和各层开仓阈值（只出信号，不下单）。" actions={edit} />
      </Card>
    );
  const pairs = signals?.pairs ?? [];
  const running = signals?.state === 'running';
  return (
    <Card
      title={`实时信号 · ${strategy.watch.length}`}
      flush
      extra={
        <>
          {signals?.state === 'error' && <Badge tone="bad">引擎异常</Badge>}
          {(signals?.dropped_events ?? 0) > 0 && (
            <Tooltip content="订阅队列满了，丢掉了一些行情事件。通常是机器卡顿；持续出现要查一下。">
              <span>
                <Badge tone="warn">丢包 {signals?.dropped_events}</Badge>
              </span>
            </Tooltip>
          )}
          {edit}
        </>
      }
    >
      {signals?.state === 'error' && <div className="callout callout-bad sg-callout">{signals.error}</div>}
      {pairs.length === 0 ? (
        <div className="sg-wait muted">{running || !signals ? '正在连接行情…' : '监控没有在运行。'}</div>
      ) : (
        <SignalsGrid pairs={pairs} onOpen={onOpen} />
      )}
    </Card>
  );
}
