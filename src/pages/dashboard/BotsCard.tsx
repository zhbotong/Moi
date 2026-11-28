import { useNavigate } from 'react-router-dom';
import { fmtPnl, fmtUsd, pnlClass } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Term } from '../../ui/Term';
import { Badge, Card, Empty } from '../../ui/misc';
import { StatusBadge } from '../bots/status';
import { botVenues, type Bot } from '../bots/types';

/** 所有 Bot 一览。点一行直接打开那个 Bot 的详情 */
export function BotsCard({ bots }: { bots: Bot[] }) {
  const navigate = useNavigate();
  const { venueShort } = useVenues();
  const open = (id: number) => navigate(`/bots?bot=${id}`);
  return (
    <Card
      title="Bot"
      flush
      extra={
        <Button size="sm" variant="ghost" onClick={() => navigate('/bots')}>
          Bot 管理
        </Button>
      }
    >
      {bots.length === 0 ? (
        <Empty
          icon="bot"
          title="还没有 Bot"
          description="Bot 是策略模板的运行实例：选一个模板和一批已确认的匹配对。先在纸面里跑，确认没问题再考虑实盘。"
          actions={
            <Button variant="primary" icon="plus" onClick={() => navigate('/bots')}>
              去新建
            </Button>
          }
        />
      ) : (
        <div className="tbl-wrap">
          <table className="tbl">
            <thead>
              <tr>
                <th>名称</th>
                <th>状态</th>
                <th className="num">持仓（<Term k="lot">lot</Term>）</th>
                <th className="num">未平名义额</th>
                <th className="num">今日已实现</th>
                <th className="num">累计已实现</th>
              </tr>
            </thead>
            <tbody>
              {bots.map((b) => {
                const s = b.summary;
                const on = b.state === 'running';
                const [va, vb] = botVenues(b);
                return (
                  <tr key={b.id} className="is-clickable" onClick={() => open(b.id)}>
                    <td>
                      <button type="button" className="ov-name" onClick={(e) => { e.stopPropagation(); open(b.id); }}>
                        {b.name}
                      </button>{' '}
                      <Badge tone={b.mode === 'live' ? 'bad' : 'neutral'}>{b.mode === 'live' ? '实盘' : '纸面'}</Badge>
                      <div className="mk-sub muted">
                        {venueShort(va)} ↔ {venueShort(vb)}
                      </div>
                    </td>
                    <td>
                      <StatusBadge b={b} withReason />
                    </td>
                    <td className="num">{on ? (s?.lots ?? 0) : '—'}</td>
                    <td className="num">{on ? fmtUsd(s?.notional_usd ?? 0, 0) : '—'}</td>
                    <td className={`num ${pnlClass(s?.realized_today_usd)}`}>{on ? fmtPnl(s?.realized_today_usd) : '—'}</td>
                    <td className={`num ${pnlClass(s?.realized_total_usd)}`}>{on ? fmtPnl(s?.realized_total_usd) : '—'}</td>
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
