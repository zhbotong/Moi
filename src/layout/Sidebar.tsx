import { useEffect, useRef, useState } from 'react';
import { Link, useLocation, useNavigate } from 'react-router-dom';
import { MENU, type MenuItem } from '../config/menu';
import { Icon, Logo } from '../icons';
import { cn } from '../lib/cn';
import { IconButton } from '../ui/Button';
import { Floating } from '../ui/Floating';
import { useFocusTrap } from '../ui/hooks';
import { Menu, type MenuEntry } from '../ui/Menu';
import { Tooltip } from '../ui/Tooltip';
import { Badge } from '../ui/misc';
import { useLayout } from './layoutStore';

export function Sidebar() {
  const { isMobile, collapsed, mobileNavOpen, setMobileNavOpen } = useLayout();
  const { pathname } = useLocation();

  // 手机上侧栏是抽屉：打开时要像对话框一样——焦点关在里面、Esc 能关、关了焦点回到原处
  const drawerOpen = isMobile && mobileNavOpen;
  const panel = useRef<HTMLElement>(null);
  useFocusTrap(panel, drawerOpen);
  useEffect(() => {
    if (!drawerOpen) return;
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && setMobileNavOpen(false);
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [drawerOpen, setMobileNavOpen]);

  const [openKeys, setOpenKeys] = useState<Record<string, boolean>>({});
  // 路由进入某个二级菜单时，自动展开它所在的父级
  useEffect(() => {
    const parent = MENU.flatMap((g) => g.items).find((i) => i.children?.some((c) => c.path === pathname));
    if (parent) setOpenKeys((o) => (o[parent.key] ? o : { ...o, [parent.key]: true }));
  }, [pathname]);

  return (
    <>
      <aside ref={panel} id="sidebar" className="sb" data-collapsed={collapsed} data-open={mobileNavOpen} aria-label="侧边栏" role={drawerOpen ? 'dialog' : undefined} aria-modal={drawerOpen || undefined}>
        <div className="sb-brand">
          <Link to="/" className="sb-logo" aria-label="Moi · 回到总览">
            <Logo size={22} />
            <span className="sb-name">Moi</span>
          </Link>
          {isMobile && <IconButton icon="x" label="关闭菜单" tip={false} className="sb-close" onClick={() => setMobileNavOpen(false)} />}
        </div>

        <nav className="sb-nav" aria-label="主导航">
          {MENU.map((g) => (
            <div className="sb-group" key={g.key}>
              <div className="sb-group-title">{g.title}</div>
              <ul>
                {g.items.map((it) => (
                  <li key={it.key}>
                    <SbItem item={it} collapsed={collapsed} open={!!openKeys[it.key]} onToggle={() => setOpenKeys((o) => ({ ...o, [it.key]: !o[it.key] }))} />
                  </li>
                ))}
              </ul>
            </div>
          ))}
        </nav>
      </aside>
      <div className="sb-mask" data-open={mobileNavOpen} onClick={() => setMobileNavOpen(false)} aria-hidden="true" />
    </>
  );
}

interface SbItemProps {
  item: MenuItem;
  collapsed: boolean;
  open: boolean;
  onToggle: () => void;
}

function SbItem({ item, collapsed, open, onToggle }: SbItemProps) {
  const { pathname } = useLocation();
  const children = item.children;

  if (!children) {
    const active = item.path === pathname;
    return (
      <Tooltip content={item.label} placement="right" offset={16} disabled={!collapsed} block>
        <Link to={item.path!} className="sb-item" data-active={active || undefined} aria-current={active ? 'page' : undefined} aria-label={collapsed ? item.label : undefined}>
          <Icon name={item.icon} size={17} />
          <span className="sb-label">{item.label}</span>
          {item.badge && <Badge className="sb-badge">{item.badge}</Badge>}
        </Link>
      </Tooltip>
    );
  }

  const branchActive = children.some((c) => c.path === pathname);
  if (collapsed) return <CollapsedParent item={item} branchActive={branchActive} />;

  return (
    <>
      <button type="button" className="sb-item" data-branch={branchActive || undefined} aria-expanded={open} onClick={onToggle}>
        <Icon name={item.icon} size={17} />
        <span className="sb-label">{item.label}</span>
        <Icon name="chevronDown" size={14} className="sb-chev" />
      </button>
      <div className="sb-sub" data-open={open || undefined}>
        <ul className="sb-sub-inner">
          {children.map((c) => {
            const active = c.path === pathname;
            return (
              <li key={c.key}>
                <Link to={c.path} className="sb-subitem" data-active={active || undefined} aria-current={active ? 'page' : undefined} tabIndex={open ? 0 : -1}>
                  {c.label}
                </Link>
              </li>
            );
          })}
        </ul>
      </div>
    </>
  );
}

/** 侧栏收起后，带二级菜单的项点击弹出飞出菜单 */
function CollapsedParent({ item, branchActive }: { item: MenuItem; branchActive: boolean }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLButtonElement>(null);
  const navigate = useNavigate();
  const { pathname } = useLocation();

  const entries: MenuEntry[] = [
    { type: 'label', key: '__title', label: item.label },
    ...item.children!.map((c) => ({ key: c.key, label: c.label, checked: c.path === pathname, onSelect: () => navigate(c.path) })),
  ];

  return (
    <>
      <Tooltip content={item.label} placement="right" offset={16} disabled={open} block>
        <button
          ref={ref}
          type="button"
          className={cn('sb-item')}
          data-branch={branchActive || undefined}
          aria-haspopup="menu"
          aria-expanded={open}
          aria-label={item.label}
          onClick={() => setOpen((o) => !o)}
        >
          <Icon name={item.icon} size={17} />
        </button>
      </Tooltip>
      <Floating open={open} anchor={ref} placement="right-start" offset={16} onClose={() => setOpen(false)} className="pop menu-pop">
        <Menu items={entries} onClose={() => setOpen(false)} />
      </Floating>
    </>
  );
}
