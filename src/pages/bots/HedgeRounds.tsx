import { useCallback, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { fmt, fmtPnl, fmtTime, fmtUsd, pnlClass } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { Card, Empty } from '../../ui/misc';
import { HEDGE_PHASE_LABEL, type HedgeRounds, type HedgeView } from './types';

const direction = (d: '+' | '-') => d === '+' ? '空 HL / 多 Lighter' : '多 HL / 空 Lighter';
const distance = (v: number | null) => v == null ? '未知' : `${fmt(v, 2)}%`;

export function HedgeRoundsPanel({ botId, view, active }: { botId: number; view: HedgeView | null | undefined; active: boolean }) {
  const [history, setHistory] = useState<HedgeRounds | null>(null);
  const [error, setError] = useState<string | null>(null);
  const load = useCallback(async () => {
    try {
      setHistory(await api.get<HedgeRounds>(`/api/bots/${botId}/rounds?limit=100`));
      setError(null);
    } catch (e) { setError(errorMessage(e)); }
  }, [botId]);
  usePolling(load, 5000, active);
  const r = view?.round;
  return <div className="bd-stack">
    <Card title="当前这一轮">
      {r ? <dl className="kv bd-kv">
        <dt>标的 / 方向</dt><dd>{r.symbol} · {direction(r.dir)}</dd>
        <dt>阶段</dt><dd>{HEDGE_PHASE_LABEL[r.phase]}{r.wait_reason ? `：${r.wait_reason}` : ''}</dd>
        <dt>已建 / 目标数量</dt><dd>{fmt(r.held_qty, 4)} / {fmt(r.target_qty, 4)}</dd>
        <dt>计划平仓</dt><dd>{r.close_due_ms == null ? '建仓完成后确定' : fmtTime(r.close_due_ms)}{r.deferred ? '（资金费推迟）' : ''}</dd>
        <dt>离爆仓 HL / Lighter</dt><dd>{distance(r.dist_hl_pct)} / {distance(r.dist_lt_pct)}</dd>
        <dt>本轮资金费 / 手续费</dt><dd>{fmtPnl(r.funding_usd)} / {fmtUsd(r.fees_usd)}</dd>
        <dt>本轮成交量</dt><dd>{fmtUsd(r.volume_usd, 0)}</dd>
      </dl> : <p className="muted">{view?.phase === 'waiting' ? `等待下一轮${view.until_ms ? `，预计 ${fmtTime(view.until_ms)}` : ''}` : view?.phase === 'blocked' ? `挂起：${view.blocked_reason ?? '暂无合格标的'}` : '当前没有进行中的轮次'}</p>}
    </Card>
    <Card title="已完成轮次汇总">
      <div className="bd-kpis">
        <div className="bd-kpi"><div className="muted bd-kpi-l">轮次</div><div className="bd-kpi-v">{history?.totals.rounds ?? '—'}</div></div>
        <div className="bd-kpi"><div className="muted bd-kpi-l">成交量</div><div className="bd-kpi-v">{history ? fmtUsd(history.totals.volume_usd, 0) : '—'}</div></div>
        <div className="bd-kpi"><div className="muted bd-kpi-l">手续费</div><div className="bd-kpi-v">{history ? fmtUsd(history.totals.fees_usd) : '—'}</div></div>
        <div className="bd-kpi"><div className="muted bd-kpi-l">资金费</div><div className={`bd-kpi-v ${pnlClass(history?.totals.funding_usd)}`}>{history ? fmtPnl(history.totals.funding_usd) : '—'}</div></div>
        <div className="bd-kpi"><div className="muted bd-kpi-l">净盈亏</div><div className={`bd-kpi-v ${pnlClass(history?.totals.net_usd)}`}>{history ? fmtPnl(history.totals.net_usd) : '—'}</div></div>
      </div>
    </Card>
    <Card title="历史轮次" flush>
      {error && <div className="callout callout-bad">轮次读取失败：{error}</div>}
      {history?.rounds.length ? <div className="tbl-wrap"><table className="tbl tbl-sm"><thead><tr><th>轮次</th><th>标的 / 方向</th><th>开始</th><th>结束</th><th>原因</th><th className="num">成交量</th><th className="num">手续费</th><th className="num">资金费</th><th className="num">净盈亏</th></tr></thead><tbody>{history.rounds.map((x) => <tr key={x.id}><td>#{x.round_no}</td><td>{x.symbol} · {direction(x.dir)}</td><td>{fmtTime(x.started_at)}</td><td>{fmtTime(x.ended_at)}</td><td>{x.end_reason}</td><td className="num">{fmtUsd(x.volume_usd, 0)}</td><td className="num">{fmtUsd(x.fees_usd)}</td><td className={`num ${pnlClass(x.funding_usd)}`}>{fmtPnl(x.funding_usd)}</td><td className={`num ${pnlClass(x.net_usd)}`}>{fmtPnl(x.net_usd)}</td></tr>)}</tbody></table></div> : !error && <Empty icon="history" title="还没有已完成的轮次" />}
    </Card>
  </div>;
}
