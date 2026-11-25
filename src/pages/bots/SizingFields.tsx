import { Field } from '../../ui/Field';
import { Input } from '../../ui/controls';
import { DEFAULT_SIZING, type BotSizing } from './types';

type SizingText = Record<keyof BotSizing, string>;
export const sizingToText = (s: BotSizing = DEFAULT_SIZING): SizingText => ({
  leverage: String(s.leverage), max_order_usd: String(s.max_order_usd), max_position_usd: String(s.max_position_usd),
});
export const sizingFromText = (s: SizingText): BotSizing => ({
  leverage: Number(s.leverage), max_order_usd: Number(s.max_order_usd), max_position_usd: Number(s.max_position_usd),
});
export function sizingProblem(t: SizingText): string | null {
  if (Object.values(t).some((v) => v.trim() === '' || !Number.isFinite(Number(v)))) return '请填写完整的仓位配置';
  const s = sizingFromText(t);
  if (!Number.isInteger(s.leverage) || s.leverage < 1 || s.leverage > 20) return '杠杆倍数须为 1–20 的整数';
  if (s.max_order_usd < 10 || s.max_order_usd > 10_000_000) return '单笔下单最大金额须在 10–10,000,000 美元之间';
  if (s.max_position_usd < s.max_order_usd || s.max_position_usd > 10_000_000) return '单边总仓位须不小于单笔金额，且不超过 10,000,000 美元';
  return null;
}

export function SizingFields({ value, onChange }: { value: SizingText; onChange: (s: SizingText) => void }) {
  const field = (key: keyof BotSizing, label: string, unit: string, hint: string) => (
    <Field label={label} required hint={hint}>
      <div className="bf-paper-row">
        <Input mono aria-label={label} value={value[key]} onChange={(v) => onChange({ ...value, [key]: v })} />
        <span className="muted">{unit}</span>
      </div>
    </Field>
  );
  const problem = sizingProblem(value);
  return <div className="bf-sec">
    <div className="bf-sec-hd"><b>仓位配置</b><span className="muted">仅对这个 Bot 生效。金额均为名义金额；例如 5 倍杠杆、下单 $500，保证金约 $100。</span></div>
    <div className="bf-grid">
      {field('leverage', '杠杆倍数', '倍', '1–20 倍；实际可用杠杆受交易所和全局风控限制')}
      {field('max_order_usd', '单笔下单最大金额', '美元', '每条腿每笔开平仓的上限，按下单时价格估算；盘口深度或剩余额度不足时会自动向下缩量')}
      {field('max_position_usd', '单边总仓位', '美元', '每个交易所一侧的所有品种合计上限；在途开仓也占额度，达到上限后停止加仓')}
    </div>
    {problem && <p className="form-err" role="alert">{problem}</p>}
  </div>;
}
