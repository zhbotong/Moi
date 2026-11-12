import { useEffect, useRef, useState, type KeyboardEvent } from 'react';
import { cn } from '../lib/cn';
import { addDays, addMonths, dayKey, fmtCN, fmtMonthCN, monthGrid, sameDay, sameMonth, startOfDay, startOfMonth, WEEKDAYS } from '../lib/date';
import { Button, IconButton } from './Button';
import { Floating } from './Floating';

interface CalendarProps {
  value?: Date | null;
  onSelect: (d: Date) => void;
  today: Date;
  min?: Date;
  max?: Date;
  /** 返回某天的标记类型（如 launch / mint），渲染成圆点 */
  marks?: (d: Date) => string[];
  autoFocus?: boolean;
  className?: string;
}

/** 自绘月历（周一为首列）。方向键移动、PageUp/PageDown 翻月、Enter 选择 */
export function Calendar({ value, onSelect, today, min, max, marks, autoFocus, className }: CalendarProps) {
  const [focusD, setFocusD] = useState<Date>(() => startOfDay(value ?? today));
  const [view, setView] = useState(() => startOfMonth(value ?? today));
  const grid = useRef<HTMLDivElement>(null);
  const pendingFocus = useRef(!!autoFocus);

  useEffect(() => {
    if (!pendingFocus.current) return;
    pendingFocus.current = false;
    grid.current?.querySelector<HTMLElement>(`[data-date="${dayKey(focusD)}"]`)?.focus({ preventScroll: true });
  }, [focusD, view]);

  const disabled = (d: Date) => (min && d < startOfDay(min)) || (max && d > startOfDay(max));
  /** 键盘导航不进入禁用区：越界时停在最近的可选日期 */
  const clamp = (d: Date) => (max && d > startOfDay(max) ? startOfDay(max) : min && d < startOfDay(min) ? startOfDay(min) : d);

  const jump = (d: Date, focus = true) => {
    const t = clamp(d);
    setFocusD(t);
    setView(startOfMonth(t));
    pendingFocus.current = focus;
  };
  const shiftMonth = (n: number) => {
    const t = addMonths(focusD, n);
    const last = new Date(t.getFullYear(), t.getMonth() + 1, 0).getDate();
    // 键盘翻月后焦点要跟到新月份的格子上，否则旧格子被移除、焦点掉到 <body>，后续按键全部失效
    jump(new Date(t.getFullYear(), t.getMonth(), Math.min(focusD.getDate(), last)), true);
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const map: Record<string, () => void> = {
      ArrowLeft: () => jump(addDays(focusD, -1)),
      ArrowRight: () => jump(addDays(focusD, 1)),
      ArrowUp: () => jump(addDays(focusD, -7)),
      ArrowDown: () => jump(addDays(focusD, 7)),
      PageUp: () => shiftMonth(-1),
      PageDown: () => shiftMonth(1),
    };
    const fn = map[e.key];
    if (fn) {
      e.preventDefault();
      fn();
    } else if ((e.key === 'Enter' || e.key === ' ') && !disabled(focusD)) {
      e.preventDefault();
      onSelect(focusD);
    }
  };

  const days = monthGrid(view);
  const weeks = Array.from({ length: 6 }, (_, i) => days.slice(i * 7, i * 7 + 7));

  return (
    <div className={cn('cal', className)}>
      <div className="cal-hd">
        <div className="cal-title" aria-live="polite">
          {fmtMonthCN(view)}
        </div>
        <div className="cal-nav">
          <IconButton icon="chevronLeft" label="上个月" size="sm" onClick={() => setView(addMonths(view, -1))} />
          <Button
            size="sm"
            variant="ghost"
            disabled={!!disabled(startOfDay(today))}
            onClick={() => {
              jump(startOfDay(today), false);
              onSelect(startOfDay(today));
            }}
          >
            今天
          </Button>
          <IconButton icon="chevronRight" label="下个月" size="sm" onClick={() => setView(addMonths(view, 1))} />
        </div>
      </div>
      <div className="cal-wk" aria-hidden="true">
        {WEEKDAYS.map((w) => (
          <span key={w}>{w}</span>
        ))}
      </div>
      <div ref={grid} role="grid" aria-label={fmtMonthCN(view)} onKeyDown={onKeyDown}>
        {weeks.map((w, wi) => (
          <div key={wi} role="row" className="cal-row">
            {w.map((d) => {
              const m = marks?.(d) ?? [];
              const isFocus = sameDay(d, focusD);
              return (
                <button
                  key={dayKey(d)}
                  type="button"
                  role="gridcell"
                  data-date={dayKey(d)}
                  data-outside={!sameMonth(d, view) || undefined}
                  data-today={sameDay(d, today) || undefined}
                  data-selected={(value && sameDay(d, value)) || undefined}
                  aria-selected={!!value && sameDay(d, value)}
                  aria-label={`${fmtCN(d)}${m.length ? `，${m.length} 个事件` : ''}`}
                  disabled={!!disabled(d)}
                  tabIndex={isFocus ? 0 : -1}
                  className="cal-cell"
                  onClick={() => {
                    setFocusD(d);
                    if (!sameMonth(d, view)) setView(startOfMonth(d));
                    onSelect(d);
                  }}
                >
                  <span className="cal-num">{d.getDate()}</span>
                  <span className="cal-dots">
                    {m.slice(0, 3).map((k, i) => (
                      <i key={i} className={`k-${k}`} />
                    ))}
                  </span>
                </button>
              );
            })}
          </div>
        ))}
      </div>
    </div>
  );
}

interface DatePickerProps {
  value: Date | null;
  onChange: (d: Date) => void;
  today: Date;
  min?: Date;
  max?: Date;
  placeholder?: string;
  size?: 'sm' | 'md';
  'aria-label'?: string;
}

/** 自绘日期选择器：按钮 + 浮层月历（替代 <input type="date">） */
export function DatePicker({ value, onChange, today, min, max, placeholder = '选择日期', size = 'md', ...aria }: DatePickerProps) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLButtonElement>(null);
  return (
    <>
      <Button
        ref={ref}
        size={size}
        icon="calendar"
        iconRight="chevronDown"
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-label={aria['aria-label']}
        className={cn('datepicker', open && 'is-open')}
        onClick={() => setOpen((o) => !o)}
      >
        {value ? fmtCN(value) : placeholder}
      </Button>
      <Floating
        open={open}
        anchor={ref}
        placement="bottom-end"
        role="dialog"
        className="pop cal-pop"
        onClose={(r) => {
          setOpen(false);
          if (r === 'escape') ref.current?.focus();
        }}
      >
        <Calendar
          autoFocus
          value={value}
          today={today}
          min={min}
          max={max}
          onSelect={(d) => {
            onChange(d);
            setOpen(false);
            ref.current?.focus();
          }}
        />
      </Floating>
    </>
  );
}
