import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { cn } from '../lib/cn';
import { Floating } from './Floating';
import { Kbd } from './misc';
import type { Placement } from './useFloating';

interface TooltipProps {
  content: ReactNode;
  children: ReactNode;
  placement?: Placement;
  shortcut?: string;
  disabled?: boolean;
  /** 包裹元素占满父级宽度（侧栏菜单项用） */
  block?: boolean;
  delay?: number;
  /** 与触发元素的间距，默认 8 */
  offset?: number;
  className?: string;
  style?: CSSProperties;
}

/** 自绘 Tooltip，替代 title 属性（会触发浏览器原生提示） */
export function Tooltip({ content, children, placement = 'top', shortcut, disabled, block, delay = 350, offset = 8, className, style }: TooltipProps) {
  const ref = useRef<HTMLSpanElement>(null);
  const [open, setOpen] = useState(false);
  const timer = useRef(0);
  const active = !disabled && content != null && content !== '';

  const show = () => {
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setOpen(true), delay);
  };
  const hide = () => {
    window.clearTimeout(timer.current);
    setOpen(false);
  };
  useEffect(() => () => window.clearTimeout(timer.current), []);

  return (
    <span
      ref={ref}
      className={cn('tt', block && 'tt-block', className)}
      style={style}
      onMouseEnter={active ? show : undefined}
      onMouseLeave={hide}
      onPointerDown={hide}
      onFocusCapture={(e) => {
        if (active && (e.target as HTMLElement).matches(':focus-visible')) show();
      }}
      onBlurCapture={hide}
    >
      {children}
      <Floating open={open && active} onClose={hide} dismiss={false} anchor={ref} placement={placement} offset={offset} className="tip" role="tooltip">
        <span>{content}</span>
        {shortcut && <Kbd>{shortcut}</Kbd>}
      </Floating>
    </span>
  );
}
