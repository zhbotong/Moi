import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { findByPath, HOME } from '../config/menu';
import { Icon } from '../icons';
import { cn } from '../lib/cn';
import { ContextMenu } from '../ui/ContextMenu';
import { Dropdown } from '../ui/Dropdown';
import { IconButton } from '../ui/Button';
import type { MenuEntry } from '../ui/Menu';
import { useTabs } from './tabsStore';

export function TabsBar() {
  const { tabs, close, closeOthers, closeRight, closeAll, refresh } = useTabs();
  const { pathname } = useLocation();
  const navigate = useNavigate();
  const list = useRef<HTMLDivElement>(null);
  const [ctx, setCtx] = useState<{ x: number; y: number; path: string } | null>(null);
  const point = useMemo(() => (ctx ? { x: ctx.x, y: ctx.y } : null), [ctx]);

  // 当前标签滚动进可视区
  useEffect(() => {
    list.current?.querySelector<HTMLElement>('[aria-selected="true"]')?.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'smooth' });
  }, [pathname, tabs.length]);

  const itemsFor = (path: string): MenuEntry[] => {
    const i = tabs.indexOf(path);
    const closable = (p: string) => p !== HOME;
    return [
      { key: 'refresh', label: '刷新', icon: 'refresh', onSelect: () => refresh(path) },
      { type: 'separator', key: 's1' },
      { key: 'close', label: '关闭', icon: 'x', shortcut: 'Del', disabled: !closable(path), onSelect: () => close(path) },
      { key: 'others', label: '关闭其他', disabled: !tabs.some((p) => closable(p) && p !== path), onSelect: () => closeOthers(path) },
      { key: 'right', label: '关闭右侧', disabled: !tabs.slice(i + 1).some(closable), onSelect: () => closeRight(path) },
      { type: 'separator', key: 's2' },
      { key: 'all', label: '关闭全部', disabled: tabs.length <= 1, onSelect: closeAll },
    ];
  };

  const onListKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const i = tabs.indexOf(pathname);
    const d = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    if (d && i >= 0) {
      e.preventDefault();
      navigate(tabs[(i + d + tabs.length) % tabs.length]);
      requestAnimationFrame(() => list.current?.querySelector<HTMLElement>('[aria-selected="true"]')?.focus());
    }
  };

  return (
    <div className="tabsbar">
      <div ref={list} role="tablist" aria-label="已打开的页面" className="tabs" onKeyDown={onListKeyDown}>
        {tabs.map((p) => {
          const it = findByPath(p);
          if (!it) return null;
          const active = p === pathname;
          return (
            <div
              key={p}
              role="tab"
              aria-selected={active}
              tabIndex={active ? 0 : -1}
              className={cn('tab', active && 'is-active')}
              onClick={() => navigate(p)}
              onMouseDown={(e) => e.button === 1 && e.preventDefault()}
              onAuxClick={(e) => {
                if (e.button === 1) {
                  e.preventDefault();
                  close(p);
                }
              }}
              onContextMenu={(e) => {
                e.preventDefault();
                setCtx({ x: e.clientX, y: e.clientY, path: p });
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  navigate(p);
                } else if ((e.key === 'Delete' || e.key === 'Backspace') && p !== HOME) {
                  e.preventDefault();
                  close(p);
                }
              }}
            >
              <Icon name={it.icon} size={14} className="tab-icon" />
              <span className="tab-label">{it.label}</span>
              {p === HOME ? (
                <Icon name="pin" size={11} className="tab-pin" />
              ) : (
                <button
                  type="button"
                  className="tab-x"
                  tabIndex={-1}
                  aria-label={`关闭 ${it.label}`}
                  onClick={(e) => {
                    e.stopPropagation();
                    close(p);
                  }}
                >
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>
          );
        })}
      </div>
      <div className="tabs-actions">
        <Dropdown
          trigger={<IconButton icon="more" label="标签操作" size="sm" />}
          items={[
            { key: 'r', label: '刷新当前页', icon: 'refresh', onSelect: () => refresh() },
            { key: 'o', label: '关闭其他', disabled: !tabs.some((p) => p !== HOME && p !== pathname), onSelect: () => closeOthers(pathname) },
            { type: 'separator', key: 's' },
            { key: 'a', label: '关闭全部', disabled: tabs.length <= 1, onSelect: closeAll },
          ]}
        />
      </div>
      <ContextMenu point={point} items={ctx ? itemsFor(ctx.path) : []} onClose={() => setCtx(null)} />
    </div>
  );
}
