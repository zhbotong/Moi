import { useState } from 'react';
import { Field } from '../../ui/Field';
import { Input } from '../../ui/controls';
import { DEFAULT_PAPER, type PaperCfg } from './types';

/** 纸面交易所参数的文本表单（Bot 表单和回测表单共用）。编辑的是原始文本，提交时用 `paperFromText` 转成数字，后端再校验范围。 */
export type PaperText = Record<keyof PaperCfg, string>;

export const paperToText = (pc: PaperCfg = DEFAULT_PAPER): PaperText => ({
  init_equity_usd: String(pc.init_equity_usd),
  hl_latency_ms: String(pc.hl_latency_ms),
  lighter_latency_ms: String(pc.lighter_latency_ms),
  jitter_ms: String(pc.jitter_ms),
  depth_haircut: String(pc.depth_haircut),
  seed: String(pc.seed),
});

const num = (t: string): number => (t.trim() === '' ? NaN : Number(t));

export const paperFromText = (t: PaperText): PaperCfg => ({
  init_equity_usd: num(t.init_equity_usd),
  hl_latency_ms: num(t.hl_latency_ms),
  lighter_latency_ms: num(t.lighter_latency_ms),
  jitter_ms: num(t.jitter_ms),
  depth_haircut: num(t.depth_haircut),
  seed: num(t.seed),
});

export function PaperFields({ value, onChange }: { value: PaperText; onChange: (next: PaperText) => void }) {
  const [open, setOpen] = useState(false);
  const field = (key: keyof PaperCfg, label: string, unit: string, hint?: string) => (
    <Field label={label} hint={hint}>
      <div className="bf-paper-row">
        <Input mono size="sm" aria-label={label} value={value[key]} onChange={(v) => onChange({ ...value, [key]: v })} />
        <span className="muted">{unit}</span>
      </div>
    </Field>
  );
  return (
    <div className="bf-sec">
      <button type="button" className="bf-toggle" aria-expanded={open} onClick={() => setOpen((v) => !v)}>
        纸面交易所参数（高级）{open ? ' ▾' : ' ▸'}
      </button>
      {open && (
        <div className="bf-grid bf-paper">
          {field('init_equity_usd', '初始权益', '美元（两边各一份）')}
          {field('depth_haircut', '吃单比例', '0.05 – 1', '保守成交：只能吃到显示数量的这一比例')}
          {field('hl_latency_ms', 'Hyperliquid 延迟', '毫秒')}
          {field('lighter_latency_ms', 'Lighter 延迟', '毫秒')}
          {field('jitter_ms', '延迟抖动', '毫秒')}
          {field('seed', '随机种子', '', '同一个种子 + 同样的行情 = 同样的成交')}
        </div>
      )}
    </div>
  );
}
