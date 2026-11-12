import { useNavigate } from 'react-router-dom';
import { fmt, fmtPnl, pnlClass } from '../../../lib/format';
import { Button } from '../../../ui/Button';
import { Card } from '../../../ui/misc';
import { stashPreset } from '../../bots/preset';
import type { JobDetail, Report } from './types';

/**
 * 回测小结的“提醒线”。**这些不是上实盘的合格线**——合格线（样本多长、回撤多大能接受）要你自己定，这里没有替你定。
 * 它们只是客观的统计提醒：样本够不够、有没有明显的硬伤。想加自己的线就改这里。
 */
export const REF = {
  /** 少于这么多笔，胜率和每笔边际的误差大到基本不能用 */
  MIN_TRADES: 30,
  /** 不到一天，一天里不同时段（美股开盘 / 收盘 / 夜盘）可能一个都没碰到 */
  MIN_HOURS: 24,
  /** 实现 / 预期边际低于它：和后端“边际衰减”的第一道线（0.5，到线阈值 ×1.5）一致 */
  EDGE_RATIO: 0.5,
  /** 止损占全部平仓的比例高于它，提一句 */
  STOP_SHARE: 0.2,
};

export interface Flag {
  tone: 'bad' | 'warn' | 'info';
  text: string;
}

const hoursText = (h: number) => (h < 1 ? '不到 1' : h.toFixed(1));

export function flagsOf(r: Report, hours: number): Flag[] {
  const f: Flag[] = [];
  if (r.trades > 0 && r.net_usd < 0) f.push({ tone: 'bad', text: '这段行情上是亏的（净盈亏为负）。' });
  if (r.trades > 0 && r.trades < REF.MIN_TRADES) f.push({ tone: 'warn', text: `只有 ${r.trades} 笔成交（少于 ${REF.MIN_TRADES}）：胜率和每笔边际的误差会很大，别拿它下结论。` });
  if (hours < REF.MIN_HOURS) f.push({ tone: 'warn', text: `只覆盖 ${hoursText(hours)} 小时（不到 ${REF.MIN_HOURS}）：一天里不同时段的行情可能一个都没碰到，尤其是美股开盘前后。` });
  if (r.realized_over_expected != null && r.realized_over_expected < REF.EDGE_RATIO) {
    f.push({ tone: 'warn', text: `实现边际只有预期的 ${r.realized_over_expected.toFixed(2)}（低于 ${REF.EDGE_RATIO}）：成交质量比假设差，真实交易所上多半更差。` });
  }
  const stops = r.by_reason.stop ?? 0;
  if (r.trades > 0 && stops / r.trades > REF.STOP_SHARE) f.push({ tone: 'warn', text: `止损占了 ${((stops / r.trades) * 100).toFixed(0)}% 的平仓（${stops}/${r.trades}）：这套参数常被行情打到止损。` });
  if (r.guard_interventions > 0) f.push({ tone: 'warn', text: `对冲守护介入了 ${r.guard_interventions} 次：有几次两条腿没有一起成交，在真实交易所上这正是暴露风险的时刻。` });
  if (r.open_lots_at_end > 0) f.push({ tone: 'info', text: `期末还有 ${r.open_lots_at_end} 个 lot 没平：净盈亏只算已平仓的，它们最后是赚是亏不在里面。` });
  return f;
}

/** 回测小结：这次回测能说明什么、不能说明什么，以及直达「按这套设置新建 Bot」 */
export function Verdict({ r, job }: { r: Report; job: JobDetail }) {
  const navigate = useNavigate();
  const hours = Math.max(0, (r.end_ms - r.start_ms) / 3_600_000);
  const equity = job.config ? 2 * job.config.paper.init_equity_usd : null;
  const ddPct = equity && equity > 0 ? (r.max_drawdown_usd / equity) * 100 : null;
  const perDay = hours >= 1 / 60 && r.trades > 0 ? r.net_usd / (hours / 24) : null;
  const flags = flagsOf(r, hours);
  const canCreate = job.strategy_id != null && job.config != null;

  const create = () => {
    if (!job.config || job.strategy_id == null) return;
    stashPreset({
      name: `回测 #${job.id} 同款`,
      note: `来自回测 #${job.id}（${job.strategy_name} v${job.strategy_version}）`,
      strategy_id: job.strategy_id,
      version: job.strategy_version,
      algo: job.config.algo,
      pairs: job.config.pairs.map((p) => ({ pair_id: p.pair_id, kind: p.session_kind })),
      paper: job.config.paper,
      fromBacktest: job.id,
    });
    navigate('/bots?new=preset');
  };

  return (
    <Card
      title="回测小结"
      extra={
        canCreate ? (
          <Button size="sm" icon="bot" onClick={create}>
            按这次的设置新建 Bot（纸面）
          </Button>
        ) : undefined
      }
    >
      <div className="bt-sum">
        <div>
          <div className="muted bd-kpi-l">净盈亏（已平仓）</div>
          <b className={pnlClass(r.net_usd)}>{r.trades ? fmtPnl(r.net_usd) : '$0.00'}</b>
        </div>
        <div>
          <div className="muted bd-kpi-l">折合每天</div>
          <b className={pnlClass(perDay)}>{perDay == null ? '—' : fmtPnl(perDay)}</b>
        </div>
        <div>
          <div className="muted bd-kpi-l">最大回撤{ddPct != null ? '（占两边初始权益）' : ''}</div>
          <b>{r.max_drawdown_usd > 0 ? `−$${fmt(r.max_drawdown_usd, 2)}${ddPct != null ? ` · ${ddPct.toFixed(2)}%` : ''}` : '$0.00'}</b>
        </div>
        <div>
          <div className="muted bd-kpi-l">样本</div>
          <b>
            {r.trades} 笔 · {hoursText(hours)} 小时
          </b>
        </div>
      </div>
      {flags.length > 0 ? (
        <ul className="bt-flags" aria-label="要注意的点">
          {flags.map((x, i) => (
            <li key={i} data-tone={x.tone}>
              {x.text}
            </li>
          ))}
        </ul>
      ) : (
        r.trades > 0 && <p className="muted bd-foot">没有触发上面这些统计提醒——这不等于可以上实盘。</p>
      )}
      <p className="muted bd-foot">
        这里<b>没有「能上实盘」的合格线</b>：样本要多长、回撤多大能接受，由你来定，上面的提醒只是帮你看样本够不够、有没有明显的坑。实盘前后端还要求纸面至少跑够规定的天数，而且实盘路径从未在真实交易所上跑过。
      </p>
    </Card>
  );
}
