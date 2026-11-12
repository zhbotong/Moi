import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { LineChart, type LineSeries } from '../../charts/LineChart';
import { api } from '../../lib/api';
import { fmtPnl, pnlClass } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { Card, Empty, Skeleton } from '../../ui/misc';
import type { Bot, Pnl } from '../bots/types';

interface Trade {
  ts: number;
  usd: number;
  live: boolean;
}

/**
 * 累计已实现盈亏（所有 Bot 合计，近 14 天）。实盘和纸面画成两条线、**不加在一起**：纸面是模拟成交，不是真钱。
 * 数据是每个 Bot 的 `/api/bots/:id/pnl`（由已平 lot 的事件算出，事件保留 14 天）。
 */
export function PnlCard({ bots }: { bots: Pick<Bot, 'id' | 'mode'>[] }) {
  const [trades, setTrades] = useState<Trade[] | null>(null);
  const [failed, setFailed] = useState(false);
  const key = bots.map((b) => `${b.id}:${b.mode}`).join(',');

  const load = useCallback(async () => {
    const res = await Promise.all(bots.map((b) => api.get<Pnl>(`/api/bots/${b.id}/pnl`).then((p) => p.points.map((pt): Trade => ({ ts: pt.ts, usd: pt.net_usd, live: b.mode === 'live' }))).catch(() => null)));
    if (res.some((r) => r == null)) setFailed(true);
    else setFailed(false);
    setTrades(res.flatMap((r) => r ?? []).sort((a, b) => a.ts - b.ts));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);
  usePolling(load, 30_000);
  // Bot 增减 / 换模式之后马上重取，不等下一个 30 秒（第一次挂载时 `usePolling` 已经取过了）
  const mounted = useRef(false);
  useEffect(() => {
    if (!mounted.current) {
      mounted.current = true;
      return;
    }
    void load();
  }, [load]);

  const chart = useMemo(() => {
    if (!trades || trades.length === 0) return null;
    // 在最早一笔之前补一个 0 的起点，只有一笔时也能画出线
    const times = [trades[0].ts - 60_000, ...trades.map((t) => t.ts)];
    const acc = (live: boolean) => {
      let cum = 0;
      return [0, ...trades.map((t) => (cum += t.live === live ? t.usd : 0))];
    };
    const series: LineSeries[] = [];
    if (trades.some((t) => t.live)) series.push({ key: 'live', label: '实盘（真钱）', color: 'var(--accent)', values: acc(true) });
    if (trades.some((t) => !t.live)) series.push({ key: 'paper', label: '纸面（模拟）', color: 'var(--fg-3)', values: acc(false), dashed: true });
    const total = (live: boolean) => trades.filter((t) => t.live === live).reduce((a, t) => a + t.usd, 0);
    return { times, series, live: trades.some((t) => t.live) ? total(true) : null, paper: trades.some((t) => !t.live) ? total(false) : null };
  }, [trades]);

  return (
    <Card title="累计已实现盈亏（近 14 天）">
      {trades == null ? (
        <Skeleton h={220} />
      ) : !chart ? (
        <Empty icon="barChart" title="近 14 天还没有已平仓的 lot" description="Bot 平掉第一个 lot 之后，盈亏曲线会出现在这里。" />
      ) : (
        <>
          <div className="ov-pnl-sum">
            {chart.live != null && (
              <span>
                实盘 <b className={pnlClass(chart.live)}>{fmtPnl(chart.live)}</b>
              </span>
            )}
            {chart.paper != null && (
              <span>
                纸面（模拟） <b className={pnlClass(chart.paper)}>{fmtPnl(chart.paper)}</b>
              </span>
            )}
          </div>
          <LineChart series={chart.series} times={chart.times} digits={2} ariaLabel="累计已实现盈亏，实盘和纸面分开" />
          <p className="muted ov-foot">
            每个点是一个已平仓的 lot。纸面按保守模型撮合，没有真实交易所的排队、冲击成本和限频——纸面盈利不等于实盘盈利。
            {failed && ' 有的 Bot 的盈亏没取到，曲线可能不完整。'}
          </p>
        </>
      )}
    </Card>
  );
}
