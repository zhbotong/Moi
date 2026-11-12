import { Tooltip } from '../ui/Tooltip';

export interface StackSegment {
  key: string;
  label: string;
  value: number;
  color: string;
  /** 悬浮提示的完整文案 */
  tip: string;
}

/** 分段堆叠条：每段宽度按 value 占比，悬浮显示自绘 Tooltip */
export function StackBar({ segments, height = 12, ariaLabel }: { segments: StackSegment[]; height?: number; ariaLabel: string }) {
  return (
    <div className="stack" role="img" aria-label={ariaLabel} style={{ height }}>
      {segments.map((s) => (
        <Tooltip key={s.key} content={s.tip} className="stack-seg" style={{ flexGrow: s.value, ['--seg' as string]: s.color }}>
          <span className="stack-fill" />
        </Tooltip>
      ))}
    </div>
  );
}
