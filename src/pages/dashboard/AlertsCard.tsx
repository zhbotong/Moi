import { useNavigate } from 'react-router-dom';
import { fmtTime } from '../../lib/format';
import { Badge, Card, Empty } from '../../ui/misc';
import { alertText, type AlertRow } from '../bots/alerts';

/** 最近的告警（所有 Bot，新的在前）：P0 / P1 告警、未对冲冻结、引擎崩溃。点一条打开那个 Bot */
export function AlertsCard({ alerts }: { alerts: AlertRow[] }) {
  const navigate = useNavigate();
  const rows = alerts.slice(0, 8);
  return (
    <Card title="最近的告警" flush>
      {rows.length === 0 ? (
        <Empty icon="checkCircle" title="没有告警" description="Bot 的 P0 / P1 告警和冻结会出现在这里（保留 14 天）。" />
      ) : (
        <ul className="ov-alerts">
          {rows.map((a) => (
            <li key={a.id}>
              <button type="button" onClick={() => navigate(`/bots?bot=${a.bot_id}`)}>
                <span className="ov-alert-hd">
                  <b>{a.bot_name}</b> <Badge tone={a.live ? 'bad' : 'neutral'}>{a.live ? '实盘' : '纸面'}</Badge>
                  <span className="muted">{fmtTime(a.ts)}</span>
                </span>
                <span className="ov-alert-tx">{alertText(a)}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}
