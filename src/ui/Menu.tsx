import { useEffect, useId, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';
import { Kbd } from './misc';

export interface MenuItemDef {
  type?: 'item';
  key: string;
  label: ReactNode;
  icon?: IconName;
  shortcut?: string;
  danger?: boolean;
  disabled?: boolean;
  checked?: boolean;
  onSelect?: () => void;
}
export type MenuEntry = MenuItemDef | { type: 'separator'; key: string } | { type: 'label'; key: string; label: ReactNode };

const isItem = (e: MenuEntry): e is MenuItemDef => e.type === undefined || e.type === 'item';

/** 自绘菜单：↑↓ Home End 导航，Enter / 空格选择，Tab 关闭。焦点在容器上，用 aria-activedescendant 指向当前项 */
export function Menu({ items, onClose, className }: { items: MenuEntry[]; onClose: () => void; className?: string }) {
  const ref = useRef<HTMLDivElement>(null);
  const uid = useId();
  const enabled = useMemo(() => items.flatMap((e, i) => (isItem(e) && !e.disabled ? [i] : [])), [items]);
  const [active, setActive] = useState(enabled[0] ?? -1);
  const hasIcon = items.some((e) => isItem(e) && e.icon);

  useEffect(() => {
    ref.current?.focus({ preventScroll: true });
  }, []);
  useEffect(() => {
    ref.current?.querySelector('[data-active="true"]')?.scrollIntoView({ block: 'nearest' });
  }, [active]);

  const move = (to: 1 | -1 | 'first' | 'last') => {
    if (!enabled.length) return;
    if (to === 'first') return setActive(enabled[0]);
    if (to === 'last') return setActive(enabled[enabled.length - 1]);
    const pos = enabled.indexOf(active);
    setActive(enabled[(pos + to + enabled.length) % enabled.length]);
  };

  const select = (it: MenuItemDef) => {
    if (it.disabled) return;
    onClose();
    it.onSelect?.();
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault();
        return move(1);
      case 'ArrowUp':
        e.preventDefault();
        return move(-1);
      case 'Home':
        e.preventDefault();
        return move('first');
      case 'End':
        e.preventDefault();
        return move('last');
      case 'Enter':
      case ' ': {
        e.preventDefault();
        const it = items[active];
        if (it && isItem(it)) select(it);
        return;
      }
      case 'Tab':
        return onClose();
    }
  };

  return (
    <div
      ref={ref}
      role="menu"
      tabIndex={-1}
      className={cn('menu', className)}
      aria-activedescendant={active >= 0 ? `${uid}-${active}` : undefined}
      onKeyDown={onKeyDown}
    >
      {items.map((it, i) => {
        if (it.type === 'separator') return <div key={it.key} role="separator" className="mi-sep" />;
        if (it.type === 'label') {
          return (
            <div key={it.key} className="mi-group">
              {it.label}
            </div>
          );
        }
        return (
          <div
            key={it.key}
            id={`${uid}-${i}`}
            role={it.checked !== undefined ? 'menuitemradio' : 'menuitem'}
            aria-checked={it.checked}
            aria-disabled={it.disabled || undefined}
            data-active={i === active}
            data-danger={it.danger || undefined}
            className="mi"
            onMouseMove={() => active !== i && !it.disabled && setActive(i)}
            onClick={() => select(it)}
          >
            {it.icon ? <Icon name={it.icon} size={15} className="mi-icon" /> : hasIcon ? <span className="mi-icon" /> : null}
            <span className="mi-label">{it.label}</span>
            {it.shortcut && <Kbd>{it.shortcut}</Kbd>}
            {it.checked && <Icon name="check" size={15} className="mi-check" />}
          </div>
        );
      })}
    </div>
  );
}
