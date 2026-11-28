import { useState } from 'react';
import { useVenues, type VenueId } from '../../lib/venues';
import { Field } from '../../ui/Field';
import { Input } from '../../ui/controls';
import { DEFAULT_PAPER, type PaperCfg } from './types';

/** 纸面交易所参数的文本表单（Bot 表单和回测表单共用）。编辑的是原始文本，提交时用 `paperFromText` 转成数字，后端再校验范围。 */
export interface PaperText {
  init_equity_usd: string;
  hl_latency_ms: string;
  lighter_latency_ms: string;
  latencies: Record<string, string>;
  jitter_ms: string;
  depth_haircut: string;
  seed: string;
}

export const paperToText = (pc: PaperCfg = DEFAULT_PAPER): PaperText => ({
  init_equity_usd: String(pc.init_equity_usd),
  hl_latency_ms: String(pc.latencies_ms?.hyperliquid ?? pc.hl_latency_ms),
  lighter_latency_ms: String(pc.latencies_ms?.lighter ?? pc.lighter_latency_ms),
  latencies: {
    hyperliquid: String(pc.latencies_ms?.hyperliquid ?? pc.hl_latency_ms),
    lighter: String(pc.latencies_ms?.lighter ?? pc.lighter_latency_ms),
    ...Object.fromEntries(Object.entries(pc.latencies_ms ?? {}).map(([k, v]) => [k, String(v)])),
  },
  jitter_ms: String(pc.jitter_ms),
  depth_haircut: String(pc.depth_haircut),
  seed: String(pc.seed),
});

const num = (t: string | undefined): number => (!t || t.trim() === '' ? NaN : Number(t));

export function paperFromText(t: PaperText, activeVenues?: VenueId[], defaultLatencyOf?: (v: VenueId) => number): PaperCfg {
  const venueList = activeVenues && activeVenues.length > 0 ? activeVenues : ['hyperliquid', 'lighter'];
  const latencies_ms: Record<string, number> = {};
  for (const v of venueList) {
    const raw = t.latencies[v] ?? (v === 'hyperliquid' ? t.hl_latency_ms : v === 'lighter' ? t.lighter_latency_ms : undefined);
    const parsed = raw != null && raw.trim() !== '' ? Number(raw) : (defaultLatencyOf?.(v) ?? 500);
    latencies_ms[v] = parsed;
  }
  const firstLat = latencies_ms[venueList[0]] ?? num(t.hl_latency_ms);
  const secondLat = latencies_ms[venueList[1]] ?? num(t.lighter_latency_ms);
  return {
    init_equity_usd: num(t.init_equity_usd),
    hl_latency_ms: latencies_ms.hyperliquid ?? firstLat,
    lighter_latency_ms: latencies_ms.lighter ?? secondLat,
    latencies_ms,
    jitter_ms: num(t.jitter_ms),
    depth_haircut: num(t.depth_haircut),
    seed: num(t.seed),
  };
}

export function PaperFields({
  value,
  onChange,
  venues: activeVenues,
}: {
  value: PaperText;
  onChange: (next: PaperText) => void;
  /** 参与模拟的交易所列表（默认从已选匹配对派生，未传时兜底 `['hyperliquid', 'lighter']`） */
  venues?: VenueId[];
}) {
  const { venueName, capabilities } = useVenues();
  const [open, setOpen] = useState(false);
  const venueList = activeVenues && activeVenues.length > 0 ? [...new Set(activeVenues)] : ['hyperliquid', 'lighter'];

  const field = (key: 'init_equity_usd' | 'depth_haircut' | 'jitter_ms' | 'seed', label: string, unit: string, hint?: string) => (
    <Field label={label} hint={hint}>
      <div className="bf-paper-row">
        <Input mono size="sm" aria-label={label} value={value[key]} onChange={(v) => onChange({ ...value, [key]: v })} />
        <span className="muted">{unit}</span>
      </div>
    </Field>
  );

  const setLatency = (v: VenueId, text: string) => {
    const next: PaperText = {
      ...value,
      latencies: { ...value.latencies, [v]: text },
    };
    if (v === 'hyperliquid') next.hl_latency_ms = text;
    if (v === 'lighter') next.lighter_latency_ms = text;
    onChange(next);
  };

  return (
    <div className="bf-sec">
      <button type="button" className="bf-toggle" aria-expanded={open} onClick={() => setOpen((v) => !v)}>
        纸面交易所参数（高级）{open ? ' ▾' : ' ▸'}
      </button>
      {open && (
        <div className="bf-grid bf-paper">
          {field('init_equity_usd', '初始权益', '美元（两边各一份）')}
          {field('depth_haircut', '吃单比例', '0.05 – 1', '保守成交：只能吃到显示数量的这一比例')}
          {venueList.map((v) => {
            const defLat = capabilities(v)?.default_latency_ms ?? 500;
            const cur = value.latencies[v] ?? String(defLat);
            return (
              <Field key={v} label={`${venueName(v)} 延迟`}>
                <div className="bf-paper-row">
                  <Input mono size="sm" aria-label={`${venueName(v)} 延迟`} value={cur} onChange={(t) => setLatency(v, t)} />
                  <span className="muted">毫秒</span>
                </div>
              </Field>
            );
          })}
          {field('jitter_ms', '延迟抖动', '毫秒')}
          {field('seed', '随机种子', '', '同一个种子 + 同样的行情 = 同样的成交')}
        </div>
      )}
    </div>
  );
}
