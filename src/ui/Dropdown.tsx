import { useEffect, useRef, useState, type ReactNode } from 'react';
import { cn } from '../lib/cn';
import { Floating } from './Floating';
import type { DismissReason } from './hooks';
import { Menu, type MenuEntry } from './Menu';
import type { Placement } from './useFloating';

interface DropdownProps {
  trigger: ReactNode;
  items: MenuEntry[];
  placement?: Placement;
  className?: string;
}

/** 点击触发器弹出自绘菜单（替代原生 <select> / 右键菜单） */
export function Dropdown({ trigger, items, placement = 'bottom-end', className }: DropdownProps) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);

  const trigger$ = () => ref.current?.querySelector<HTMLElement>('button, [tabindex]');
  const close = (reason?: DismissReason) => {
    setOpen(false);
    if (reason === 'escape') trigger$()?.focus();
  };
  // aria-haspopup / aria-expanded 要在真正的按钮上，读屏才会把它报成“菜单按钮，已展开 / 已折叠”（放在外面那层 span 上没人读）
  useEffect(() => {
    const b = trigger$();
    b?.setAttribute('aria-haspopup', 'menu');
    b?.setAttribute('aria-expanded', String(open));
  });

  return (
    <>
      <span ref={ref} className={cn('dd', className)} onClick={() => setOpen((o) => !o)}>
        {trigger}
      </span>
      <Floating open={open} onClose={close} anchor={ref} placement={placement} className="pop menu-pop">
        <Menu
          items={items}
          onClose={() => {
            setOpen(false);
            // 选完（或按 Tab）之后焦点回到触发按钮，别丢到 body 上；选项要是打开了对话框，对话框会接管焦点
            trigger$()?.focus({ preventScroll: true });
          }}
        />
      </Floating>
    </>
  );
}
