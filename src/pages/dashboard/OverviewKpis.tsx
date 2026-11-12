import type { ReactNode } from 'react';
import { useNavigate } from 'react-router-dom';
import { fmtPnl, fmtUsd, pnlClass } from '../../lib/format';
import { Badge, Card } from '../../ui/misc';
import type { AlertRow } from '../bots/alerts';
import { summarize, type Overview } from './useOverview';

const DAY_MS = 24 * 3600_000;

function Kpi({ label, children, unit, sub, foot, index, to }: { label: string; children: ReactNode; unit?: string; sub: ReactNode; foot?: ReactNode; index: number; /** 点整张卡跳到哪 */ to?: string }) {
  const navigate = useNavigate();
  const body = (
    <div className="kpi-in" style={{ animationDelay: `${index * 70}ms` }}>
      <div className="kpi-label">{label}</div>
      <div className="kpi-value">
        <span className="kpi-num">{children}</span>
        {unit && <span className="kpi-unit">{unit}</span>}
      </div>
      <div className="kpi-sub">{sub}</div>
      {foot && <div className="kpi-foot">{foot}</div>}
    </div>
  );
  return (
    <Card className={`kpi${to ? ' is-link' : ''}`} bodyClassName="kpi-bd">
      {to ? (
        <button type="button" className="kpi-link" onClick={() => navigate(to)}>
          {body}
        </button>
      ) : (
        body
      )}
    </Card>
  );
}

/** 24 小时内的告警条数，实盘和纸面分开数（接口只给最近 30 条：满了就写“30+”） */
function recentAlerts(alerts: AlertRow[]) {
  const recent = alerts.filter((a) => Date.now() - a.ts < DAY_MS);
  const capped = alerts.length >= 30 && recent.length === alerts.length;
  return { live: recent.filter((a) => a.live).length, paper: recent.filter((a) => !a.live).length, capped };
}

/** 用量阈值：和「全局风控」页的进度条一致（70% 变橙、90% 变红） */
const utilTone = (u: number) => (u >= 0.9 ? 'bad' : u >= 0.7 ? 'warn' : 'neutral');

/**
 * 四张 KPI：运行中的 Bot、今日已实现、未平名义额、风控状态。实盘和纸面**分开算**。
 * 现在还没有实盘 Bot 时，主数字用纸面的（明确标“纸面 · 模拟”），不再把有内容的数字塞进副标题、主位写个“—”。
 * 每张卡可点，直达对应的页。
 */
export function OverviewKpis({ data }: { data: Overview }) {
  const s = summarize(data.bots);
  const { risk } = data;
  const alerts = recentAlerts(data.alerts);
  const exp = risk?.exposure;
  const hasLive = s.live.length > 0;

  // 名义额：有实盘 Bot 就看实盘（和实盘上限比），否则看纸面（和风控里设的总名义额上限比）
  const notional = exp ? (hasLive ? exp.live_notional_usd : exp.paper_notional_usd) : null;
  const cap = exp ? (hasLive ? exp.max_live_total_notional_usd : exp.max_total_notional_usd) : 0;
  const util = notional != null && cap > 0 ? notional / cap : null;

  return (
    <div className="kpis">
      <Kpi
        index={0}
        to="/bots"
        label="运行中的 Bot"
        unit="个"
        sub={`实盘 ${s.live.length} · 纸面 ${s.paper.length}`}
        foot={
          s.errored.length > 0 ? (
            <Badge tone="bad">{s.errored.length} 个异常停止</Badge>
          ) : s.running.length === 0 ? (
            <Badge tone="neutral">没有在运行</Badge>
          ) : s.limited.length > 0 ? (
            <Badge tone="warn">{s.limited.length} 个受限或无成交</Badge>
          ) : s.paused.length > 0 ? (
            <Badge tone="warn">{s.paused.length} 个暂停中</Badge>
          ) : (
            <Badge tone="good">全部正常</Badge>
          )
        }
      >
        {s.running.length}
      </Kpi>

      <Kpi
        index={1}
        to="/bots"
        label={hasLive ? '今日已实现（实盘）' : s.paper.length > 0 ? '今日已实现（纸面 · 模拟）' : '今日已实现'}
        sub={
          hasLive ? (
            <>
              纸面 <span className={pnlClass(s.paperToday)}>{fmtPnl(s.paperToday)}</span>（模拟，不是真钱）
            </>
          ) : (
            '没有实盘 Bot 在运行 · 纸面盈亏是模拟的，不是真钱'
          )
        }
        foot={<span className="kpi-vs is-wrap">{hasLive ? <>未实现 <span className={pnlClass(s.liveUnrealized)}>{fmtPnl(s.liveUnrealized)}</span> · </> : null}「今日」按美东日历日算，约北京时间 12–13 点归零</span>}
      >
        {hasLive ? <span className={pnlClass(s.liveToday)}>{fmtPnl(s.liveToday)}</span> : s.paper.length > 0 ? <span className={pnlClass(s.paperToday)}>{fmtPnl(s.paperToday)}</span> : '—'}
      </Kpi>

      <Kpi
        index={2}
        to="/risk"
        label={hasLive ? '未平名义额（实盘）' : '未平名义额（纸面 · 模拟）'}
        sub={exp ? (hasLive ? `上限 ${fmtUsd(cap, 0)} · 纸面 ${fmtUsd(exp.paper_notional_usd, 0)}` : `上限 ${fmtUsd(cap, 0)} · 实盘 ${fmtUsd(exp.live_notional_usd, 0)}`) : '风控数据不可用'}
        foot={util == null ? undefined : <Badge tone={utilTone(util)}>已用 {(util * 100).toFixed(0)}%</Badge>}
      >
        {notional != null ? fmtUsd(notional, 0) : '—'}
      </Kpi>

      <Kpi
        index={3}
        to="/risk"
        label="风控"
        sub={risk ? `停用的匹配对 ${risk.disabled_pairs.length} 个${alerts.paper > 0 ? ` · 纸面告警 ${alerts.paper} 条` : ''}` : '策略运行时没有启用'}
        foot={
          alerts.live > 0 ? (
            <Badge tone="bad">
              {alerts.live}
              {alerts.capped ? '+' : ''} 条实盘告警（24 小时内）
            </Badge>
          ) : (
            <Badge tone="good">24 小时内没有实盘告警</Badge>
          )
        }
      >
        {risk ? (risk.kill_level > 0 ? <span className="down">Kill L{risk.kill_level}</span> : '正常') : '—'}
      </Kpi>
    </div>
  );
}
