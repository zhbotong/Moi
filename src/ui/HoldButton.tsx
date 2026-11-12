import { useEffect, useRef, useState } from 'react';
import { cn } from '../lib/cn';
import { Button, type ButtonProps } from './Button';

interface HoldButtonProps extends Omit<ButtonProps, 'onClick' | 'onPointerDown' | 'onPointerUp' | 'onPointerLeave' | 'onPointerCancel' | 'onKeyDown' | 'onKeyUp' | 'onBlur'> {
  /** 按满 `holdMs` 才触发 */
  onHold: () => void;
  holdMs?: number;
}

/**
 * 「按住才生效」的按钮：用来挡住不可逆操作（Kill L3 / L4）的误触——它仍然只是一个手势、不是确认框，
 * 所以紧急时几乎不慢。鼠标 / 触屏：按住不放；键盘：按住 Enter 或空格。中途松开、移开、失焦都取消。
 * 点一下（没按满）会提示「再按住一会儿」。
 */
export function HoldButton({ onHold, holdMs = 600, children, disabled, loading, className, ...rest }: HoldButtonProps) {
  const [holding, setHolding] = useState(false);
  const [tapped, setTapped] = useState(false);
  const timer = useRef(0);
  const tapTimer = useRef(0);
  const cb = useRef(onHold);
  cb.current = onHold;
  useEffect(
    () => () => {
      window.clearTimeout(timer.current);
      window.clearTimeout(tapTimer.current);
    },
    [],
  );

  const start = () => {
    if (disabled || loading || timer.current) return;
    window.clearTimeout(tapTimer.current);
    setTapped(false);
    setHolding(true);
    timer.current = window.setTimeout(() => {
      timer.current = 0;
      setHolding(false);
      cb.current();
    }, holdMs);
  };
  const cancel = () => {
    if (!timer.current) return;
    window.clearTimeout(timer.current);
    timer.current = 0;
    setHolding(false);
    setTapped(true);
    window.clearTimeout(tapTimer.current);
    tapTimer.current = window.setTimeout(() => setTapped(false), 1800);
  };

  return (
    <Button
      {...rest}
      className={cn('hold-btn', className)}
      data-holding={holding || undefined}
      disabled={disabled}
      loading={loading}
      onPointerDown={(e) => {
        if (e.button === 0) start();
      }}
      onPointerUp={cancel}
      onPointerLeave={cancel}
      onPointerCancel={cancel}
      onKeyDown={(e) => {
        if ((e.key === 'Enter' || e.key === ' ') && !e.repeat) {
          e.preventDefault();
          start();
        }
      }}
      onKeyUp={(e) => {
        if (e.key === 'Enter' || e.key === ' ') cancel();
      }}
      onBlur={cancel}
      onContextMenu={(e) => e.preventDefault()}
    >
      <i className="hold-fill" aria-hidden="true" style={{ transitionDuration: holding ? `${holdMs}ms` : '120ms' }} />
      {tapped ? '再按住一会儿' : children}
    </Button>
  );
}
