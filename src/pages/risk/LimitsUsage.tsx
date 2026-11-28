import { useCallback, useState, type ReactNode } from 'react';
import { api } from '../../lib/api';
import { fmtPnl, fmtUsd } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { useVenues } from '../../lib/venues';
import { useGlobalStatus } from '../../layout/globalStatus';
import { Badge, Card } from '../../ui/misc';
import { Term } from '../../ui/Term';
import { botVenues, type BotSnapshot } from '../bots/types';
import type { RiskData } from './useRiskData';

const num = (v: unknown, d: number) => (typeof v === 'number' && Number.isFinite(v) ? v : d);

/** 进度条：占上限的比例；70% 变橙、90% 变红（和敞口卡、总览一致） */
function Usage({ label, value, text, frac, hint }: { label: string; value: string; text: string; frac: number; hint?: ReactNode }) {
  const pct = Math.max(0, Math.min(100, frac * 100));
  return (
    <div className="rk-use">
      <div className="rk-exp-hd">
        <span>
          {label} <b>{value}</b> <span className="muted">{text}</span>
        </span>
        <span className="muted">{pct.toFixed(0)}%</span>
      </div>
      <div className="rk-bar" role="progressbar" aria-label={`${label}占熔断线的比例`} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(pct)}>
        <i className={pct >= 90 ? 'is-hot' : pct >= 70 ? 'is-warn' : undefined} style={{ width: `${pct}%` }} />
      </div>
      {hint && <div className="muted rk-use-hint">{hint}</div>}
    </div>
  );
}

/**
 * 限额使用度：离“出事”还有多远。风控页以前只能改限额、看不到当前值——只有总名义额一根进度条。
 * 这里按运行中的 Bot 各算两项（和后端 `risk::tick` 同一个公式）：
 * - 单日盈亏：已实现 + 未实现，对比 熔断线 = 权益 × `daily_loss_frac`（亏过线就自动转 reduce-only，即 Kill L2）；
 * - 保证金占用：两个交易所里较高的那个，对比 降仓线 `margin_reduce`（到线自动转 reduce-only）。
 * 净 Delta 和单品种名义额需要逐品种定价，这里没有汇总——要看去 Bot 详情的持仓。
 */
export function LimitsUsage({ data }: { data: RiskData }) {
  const { venueShort } = useVenues();
  const { data: global } = useGlobalStatus();
  const running = data.exposure.bots.filter((b) => b.state === 'running');
  const [snaps, setSnaps] = useState<Record<number, BotSnapshot | null>>({});
  const ids = running.map((b) => b.id).join(',');
  const load = useCallback(async () => {
    const list = ids ? ids.split(',').map(Number) : [];
    const rows = await Promise.all(list.map((id) => api.get<BotSnapshot>(`/api/bots/${id}/snapshot`).catch(() => null)));
    setSnaps(Object.fromEntries(list.map((id, i) => [id, rows[i]])));
  }, [ids]);
  usePolling(load, 3000, running.length > 0);

  const frac = num(data.limits.daily_loss_frac, 0.01);
  const mWarn = num(data.limits.margin_warn, 0.5);
  const mNoOpen = num(data.limits.margin_no_open, 0.6);
  const mReduce = num(data.limits.margin_reduce, 0.75);

  return (
    <Card title="限额使用度">
      {running.length === 0 ? (
        <p className="muted rk-none">没有运行中的 Bot。</p>
      ) : (
        <div className="rk-uses">
          {running.map((b) => {
            const t = snaps[b.id]?.trading;
            const lane = t?.lanes[0];
            return (
              <div key={b.id} className="rk-use-bot">
                <div className="rk-use-name">
                  {b.name} {b.live && <Badge tone="bad">实盘</Badge>}
                </div>
                {!t || !lane ? (
                  <p className="muted rk-none">还没有拿到这个 Bot 的快照…</p>
                ) : (
                  (() => {
                    const equity = lane.margin_a.equity_usd + lane.margin_b.equity_usd;
                    const pnl = t.realized_today_usd + t.unrealized_usd;
                    const line = frac * equity;
                    const lossFrac = equity > 0 && pnl < 0 ? -pnl / line : 0;
                    const util = (m: { equity_usd: number; margin_used_usd: number }) => (m.equity_usd <= 0 ? 1 : m.margin_used_usd / m.equity_usd);
                    const full = global?.bots.find((x) => x.id === b.id);
                    const [va, vb] = full ? botVenues(full) : ['hyperliquid', 'lighter'];
                    const labelA = venueShort(lane.venue_a ?? va);
                    const labelB = venueShort(lane.venue_b ?? vb);
                    const uA = util(lane.margin_a);
                    const uB = util(lane.margin_b);
                    const u = Math.max(uA, uB);
                    const peakVenue = uA >= uB ? labelA : labelB;
                    return (
                      <>
                        <Usage label="单日盈亏" value={fmtPnl(pnl)} text={equity > 0 ? `熔断线 −${fmtUsd(line, 2)}（权益 ${fmtUsd(equity, 0)} 的 ${(frac * 100).toFixed(1)}%）` : '权益未知，不判断'} frac={lossFrac} hint={<>已实现 + 未实现；亏过熔断线会自动转 <Term k="reduceOnly">reduce-only</Term>（<Term k="kill">Kill</Term> L2）</>} />
                        <Usage
                          label={`保证金占用（${peakVenue} 最高）`}
                          value={`${(u * 100).toFixed(0)}%`}
                          text={`${labelA} ${(uA * 100).toFixed(0)}% / ${labelB} ${(uB * 100).toFixed(0)}% · 降仓线 ${(mReduce * 100).toFixed(0)}%（${(mWarn * 100).toFixed(0)}% 告警 · ${(mNoOpen * 100).toFixed(0)}% 不再开仓）`}
                          frac={u / mReduce}
                          hint={<>取两所中占用较高的一侧；到降仓线自动转 <Term k="reduceOnly">reduce-only</Term></>}
                        />
                      </>
                    );
                  })()
                )}
              </div>
            );
          })}
          <p className="muted rk-none">每 3 秒刷新。总名义额见上面的「敞口」；净 Delta 和单品种名义额没有在这里汇总，去 Bot 详情的「总览 / 持仓」里看。</p>
        </div>
      )}
    </Card>
  );
}
