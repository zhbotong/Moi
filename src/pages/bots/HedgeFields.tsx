import { useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { fmt, fmtUsd } from '../../lib/format';
import { Field } from '../../ui/Field';
import { Input } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import type { PaperCfg } from './types';
import { DEFAULT_HEDGE, type HedgeCfg, type HedgePreview } from './types';

/** 跨所对冲配置的文本表单（Bot 表单和回测表单共用）。编辑的是原始文本，提交时用 `hedgeFromText` 转成数字，后端再校验。 */
export type HedgeText = Record<keyof HedgeCfg, string>;

export const hedgeToText = (c?: HedgeCfg): HedgeText => {
  const v = c ?? DEFAULT_HEDGE;
  return {
    hold_min_minutes: String(v.hold_min_minutes),
    hold_max_minutes: String(v.hold_max_minutes),
    wait_min_minutes: String(v.wait_min_minutes),
    wait_max_minutes: String(v.wait_max_minutes),
    leverage: String(v.leverage),
    liq_threshold_pct: String(v.liq_threshold_pct),
    max_leg_usd: c ? String(c.max_leg_usd) : '',
    seed: String(v.seed),
  };
};

const num = (t: string): number => (t.trim() === '' ? NaN : Number(t));

export const hedgeFromText = (t: HedgeText): HedgeCfg => ({
  hold_min_minutes: num(t.hold_min_minutes),
  hold_max_minutes: num(t.hold_max_minutes),
  wait_min_minutes: num(t.wait_min_minutes),
  wait_max_minutes: num(t.wait_max_minutes),
  leverage: num(t.leverage),
  liq_threshold_pct: num(t.liq_threshold_pct),
  max_leg_usd: num(t.max_leg_usd),
  seed: t.seed.trim() === '' ? 0 : num(t.seed),
});

/** 本地先查一遍明显的错（后端会再查一遍）：返回第一条问题，没问题返回 null */
export function hedgeProblem(t: HedgeText): string | null {
  const c = hedgeFromText(t);
  const bad = Object.entries(c).find(([, v]) => !Number.isFinite(v));
  if (bad) return '对冲配置里有没填或不是数字的项';
  if (c.hold_min_minutes < 1 || c.hold_min_minutes > c.hold_max_minutes || c.hold_max_minutes > 1440) return '持有时间：1 ≤ 最短 ≤ 最长 ≤ 1440 分钟';
  if (c.wait_min_minutes < 0 || c.wait_min_minutes > c.wait_max_minutes || c.wait_max_minutes > 1440) return '等待时间：0 ≤ 最短 ≤ 最长 ≤ 1440 分钟';
  if (c.leverage < 1) return '杠杆至少 1 倍';
  if (c.liq_threshold_pct < 1 || c.liq_threshold_pct > 50) return '爆仓距离阈值：1%–50%';
  if (c.max_leg_usd < 10) return '每腿最大名义额至少 10 美元';
  return null;
}

const pct = (x: number | null | undefined, d = 1) => (x == null ? '—' : x >= 100 ? '> 100%' : `${fmt(x, d)}%`);

/** 每个标的按这套配置能开多大：有效杠杆、开仓距离、名义额和实时盘口成本 */
function PreviewTable({ strategyId, pairIds, cfg, paper, liveAccounts, botId }: { strategyId: number | null; pairIds: number[]; cfg: HedgeText; paper?: PaperCfg; liveAccounts?: { hl: string; lt: string }; botId?: number }) {
  const [data, setData] = useState<HedgePreview | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const key = JSON.stringify([strategyId, pairIds, cfg, paper?.init_equity_usd, liveAccounts, botId]);
  useEffect(() => {
    if (pairIds.length === 0 || hedgeProblem(cfg) || (liveAccounts && (!liveAccounts.hl || !liveAccounts.lt))) {
      setData(null);
      return;
    }
    let alive = true;
    const t = setTimeout(() => {
      api
        .post<HedgePreview>('/api/hedge/preview', { strategy_id: strategyId, pairs: pairIds, hedge: hedgeFromText(cfg), paper, bot_id: botId, ...(liveAccounts ? { live: { hl_account_id: Number(liveAccounts.hl), lt_account_id: Number(liveAccounts.lt) } } : {}) })
        .then((r) => alive && (setData(r), setErr(null)))
        .catch((e) => alive && setErr(errorMessage(e)));
    }, 350);
    return () => {
      alive = false;
      clearTimeout(t);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);
  if (pairIds.length === 0) return <p className="muted hf-note">先在下面选标的，这里会算出每个标的实际能用的杠杆和能开多大。</p>;
  if (liveAccounts && (!liveAccounts.hl || !liveAccounts.lt)) return <p className="muted hf-note">选好两所账户后，会按实时权益预览每个标的。</p>;
  if (err) return <div className="callout callout-bad">预览失败：{err}</div>;
  if (!data) return <p className="muted hf-note">正在计算…</p>;
  return (
    <div className="hf-preview">
      {Number(cfg.leverage) > data.global_max_leg_leverage && <div className="callout callout-warn">设置的杠杆高于全局风控的每腿杠杆上限 {fmt(data.global_max_leg_leverage, 1)}x；实际名义额会被钳住。要提高上限，请先调整全局风控。</div>}
      {data.probation && <div className="callout callout-info">实盘试用期生效：每腿金额会先被试用期上限钳住。</div>}
      <div className="tbl-wrap">
        <table className="tbl tbl-sm">
          <thead>
            <tr>
              <th>标的</th>
              <th className="num">杠杆 HL / Lighter</th>
              <th className="num">开仓时离爆仓 HL / Lighter</th>
              <th className="num">每腿最多</th>
              <th className="num">预计成本 / 轮</th>
              <th>说明</th>
            </tr>
          </thead>
          <tbody>
            {data.rows.map((r) => (
              <tr key={r.pair_id}>
                <td>
                  {r.symbol} {!r.ok && <Badge tone="warn">开不了</Badge>}
                </td>
                <td className="num">{r.lev_hl == null ? '—' : `${r.lev_hl}x / ${r.lev_lt}x`}</td>
                <td className="num">
                  {pct(r.dist_hl_pct)} / {pct(r.dist_lt_pct)}
                </td>
                <td className="num">{r.leg_usd == null ? '—' : fmtUsd(r.leg_usd, 0)}</td>
                <td className="num">{r.cost_bp == null ? '行情未到' : `${fmt(r.cost_bp, 1)}bp`}</td>
                <td className="hf-why">
                  {r.lev_note && r.lev_note !== '按你设的' && <div>杠杆：{r.lev_note}</div>}
                  {r.usd_note && <div>名义额受「{r.usd_note}」限制</div>}
                  {!r.ok && <div className="down">{r.note}</div>}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="muted hf-note">
        {data.basis === 'live' ? `按账户当前权益估算（HL ${fmtUsd(data.equity_hl, 0)} / Lighter ${fmtUsd(data.equity_lt, 0)}）` : `按纸面初始权益（两所各 ${fmtUsd(data.equity_usd, 0)}）、空仓估算`}；实际每轮开仓前按当时两所的可用余额重算。Entropy 等 HIP-3 只选已开放全仓的标的，Hyperliquid 和 Lighter 均按全仓权益估算爆仓距离。成本取当前盘口前 3 档的 20% 深度和四笔吃单手续费，开仓时会重算。
      </p>
    </div>
  );
}

/** 跨所对冲的配置：持有 / 等待时间范围、杠杆、爆仓距离阈值、每腿最大名义额，加上按标的的预览 */
export function HedgeFields({ value, onChange, strategyId, pairIds, paper, liveAccounts, botId }: { value: HedgeText; onChange: (next: HedgeText) => void; strategyId: number | null; pairIds: number[]; paper?: PaperCfg; liveAccounts?: { hl: string; lt: string }; botId?: number }) {
  const set = (k: keyof HedgeText) => (v: string) => onChange({ ...value, [k]: v });
  const range = (label: string, a: keyof HedgeText, b: keyof HedgeText, hint: string) => (
    <Field label={label} hint={hint}>
      <div className="hf-range">
        <Input mono size="sm" aria-label={`${label}（最短）`} value={value[a]} onChange={set(a)} />
        <span className="muted">–</span>
        <Input mono size="sm" aria-label={`${label}（最长）`} value={value[b]} onChange={set(b)} />
        <span className="muted">分钟</span>
      </div>
    </Field>
  );
  const one = (label: string, k: keyof HedgeText, unit: string, hint: string) => (
    <Field label={label} hint={hint}>
      <div className="bf-paper-row">
        <Input mono size="sm" aria-label={label} value={value[k]} onChange={set(k)} />
        <span className="muted">{unit}</span>
      </div>
    </Field>
  );
  const problem = hedgeProblem(value);
  return (
    <div className="bf-sec">
      <div className="bf-sec-hd">
        <b>跨所对冲</b>
        <span className="muted">每轮只拿一个标的，两所同量反向（方向按资金费和跨所价差选），分批开、分批平；下一轮自动换别的标的。所有标的按 24 小时处理。</span>
      </div>
      <div className="bf-grid">
        {range('每轮持有', 'hold_min_minutes', 'hold_max_minutes', '每轮在这个范围里随机；下一次资金费结算有利且快到整点时会推迟一次')}
        {range('平仓后等待', 'wait_min_minutes', 'wait_max_minutes', '每轮随机，等完再开下一轮')}
        {one('杠杆', 'leverage', '倍', '不设上限，但每个标的会被交易所上限和爆仓阈值往下钳（见下表）')}
        {one('爆仓距离阈值', 'liq_threshold_pct', '%', '某条腿离爆仓低于它就两腿等比减仓；低于一半就整轮平掉')}
        {one('每腿最大名义额（必填）', 'max_leg_usd', '美元', '实际还受两所可用余额、爆仓距离和全局风控限制，取最小')}
      </div>
      {problem && <div className="callout callout-warn">{problem}</div>}
      <PreviewTable strategyId={strategyId} pairIds={pairIds} cfg={value} paper={paper} liveAccounts={liveAccounts} botId={botId} />
    </div>
  );
}
