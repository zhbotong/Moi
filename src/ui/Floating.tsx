import type { MouseEventHandler, ReactNode, RefObject } from 'react';
import { createPortal } from 'react-dom';
import { cn } from '../lib/cn';
import { useDismiss, type DismissReason } from './hooks';
import { useFloating, type Placement } from './useFloating';

export interface FloatingProps {
  open: boolean;
  onClose: (reason: DismissReason) => void;
  anchor?: RefObject<HTMLElement | null>;
  point?: { x: number; y: number } | null;
  placement?: Placement;
  offset?: number;
  matchWidth?: boolean;
  /** false：不监听外部点击 / Esc（Tooltip 用） */
  dismiss?: boolean;
  className?: string;
  role?: string;
  id?: string;
  'aria-label'?: string;
  children: ReactNode;
  onMouseDown?: MouseEventHandler<HTMLDivElement>;
}

/** 所有下拉 / 气泡 / 菜单 / Tooltip 的通用浮层：Portal + 自动定位 + 外部点击关闭 */
export function Floating({
  open,
  onClose,
  anchor,
  point,
  placement,
  offset,
  matchWidth,
  dismiss = true,
  className,
  role,
  id,
  'aria-label': ariaLabel,
  children,
  onMouseDown,
}: FloatingProps) {
  const { ref, style, side } = useFloating({ open, anchor, point, placement, offset, matchWidth });
  useDismiss(open && dismiss, anchor ? [ref, anchor] : [ref], onClose);
  if (!open) return null;
  return createPortal(
    <div
      ref={ref}
      id={id}
      role={role}
      aria-label={ariaLabel}
      className={cn('float', className)}
      data-side={side}
      style={style}
      onMouseDown={onMouseDown}
      onContextMenu={(e) => e.preventDefault()}
    >
      {children}
    </div>,
    document.body,
  );
}
