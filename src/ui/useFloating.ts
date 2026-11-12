import { useCallback, useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type RefObject } from 'react';

export type Side = 'top' | 'bottom' | 'left' | 'right';
export type Placement = Side | `${Side}-start` | `${Side}-end`;

interface Options {
  open: boolean;
  anchor?: RefObject<HTMLElement | null>;
  /** 虚拟锚点（右键菜单用）。请传稳定引用 */
  point?: { x: number; y: number } | null;
  placement?: Placement;
  offset?: number;
  /** 最小宽度跟随锚点（Select 用） */
  matchWidth?: boolean;
}

const OPP: Record<Side, Side> = { top: 'bottom', bottom: 'top', left: 'right', right: 'left' };
const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));
const PAD = 8;
const FLOAT_Z = 110;

/** 轻量定位：贴合锚点、空间不足自动翻转、始终收在视口内 */
export function useFloating({ open, anchor, point, placement = 'bottom-start', offset = 6, matchWidth }: Options) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number; side: Side; width?: number } | null>(null);

  const update = useCallback(() => {
    const el = ref.current;
    if (!el) return;
    const a = point
      ? { top: point.y, bottom: point.y, left: point.x, right: point.x, width: 0, height: 0 }
      : anchor?.current?.getBoundingClientRect();
    if (!a) return;
    const fw = el.offsetWidth;
    const fh = el.offsetHeight;
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const [s, align] = placement.split('-') as [Side, 'start' | 'end' | undefined];
    let side = s;
    const space: Record<Side, number> = { top: a.top - PAD, bottom: vh - a.bottom - PAD, left: a.left - PAD, right: vw - a.right - PAD };
    const need = (side === 'top' || side === 'bottom' ? fh : fw) + offset;
    if (space[side] < need && space[OPP[side]] > space[side]) side = OPP[side];

    let left: number;
    let top: number;
    if (side === 'top' || side === 'bottom') {
      top = side === 'top' ? a.top - fh - offset : a.bottom + offset;
      left = align === 'start' ? a.left : align === 'end' ? a.right - fw : a.left + a.width / 2 - fw / 2;
    } else {
      left = side === 'left' ? a.left - fw - offset : a.right + offset;
      top = align === 'start' ? a.top : align === 'end' ? a.bottom - fh : a.top + a.height / 2 - fh / 2;
    }
    left = Math.round(clamp(left, PAD, Math.max(PAD, vw - fw - PAD)));
    top = Math.round(clamp(top, PAD, Math.max(PAD, vh - fh - PAD)));
    const width = matchWidth ? Math.round(a.width) : undefined;
    setPos((p) => (p && p.left === left && p.top === top && p.side === side && p.width === width ? p : { left, top, side, width }));
  }, [anchor, point, placement, offset, matchWidth]);

  useLayoutEffect(() => {
    if (!open) {
      setPos(null);
      return;
    }
    update();
  }, [open, update]);

  useEffect(() => {
    if (!open) return;
    const on = () => update();
    window.addEventListener('resize', on);
    window.addEventListener('scroll', on, true);
    const ro = new ResizeObserver(on);
    if (ref.current) ro.observe(ref.current);
    return () => {
      window.removeEventListener('resize', on);
      window.removeEventListener('scroll', on, true);
      ro.disconnect();
    };
  }, [open, update]);

  // 未定位的第一帧不能用 visibility:hidden —— 隐藏元素无法获得焦点，
  // 而菜单 / 日历会在挂载时立刻聚焦自己。opacity:0 仍可聚焦，且定位在绘制前（layout effect）同步完成，不会闪烁。
  // 层级：Modal / Drawer 的 .ov 是 100、Toast 是 120。浮层必须压在弹窗之上，
  // 否则弹窗里的 Select / Dropdown / Tooltip 会被弹窗自己盖住（选项渲染了但看不见）。
  const style: CSSProperties = pos
    ? { position: 'fixed', left: pos.left, top: pos.top, minWidth: pos.width, zIndex: FLOAT_Z }
    : { position: 'fixed', left: 0, top: 0, opacity: 0, pointerEvents: 'none', zIndex: FLOAT_Z };

  return { ref, style, side: pos?.side ?? (placement.split('-')[0] as Side) };
}
