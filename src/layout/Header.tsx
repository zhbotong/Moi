import { useEffect, useState } from 'react';
import { Icon, type IconName } from '../icons';
import { useAuth } from '../lib/auth';
import { hotkey } from '../lib/platform';
import { IconButton } from '../ui/Button';
import { Dropdown } from '../ui/Dropdown';
import type { MenuEntry } from '../ui/Menu';
import { toast } from '../ui/Toast';
import { confirm } from '../ui/confirm';
import { Avatar, Kbd } from '../ui/misc';
import { Breadcrumb } from './Breadcrumb';
import { ChangePasswordModal } from './ChangePasswordModal';
import { CopilotDrawer } from './CopilotDrawer';
import { EmergencyMenu } from './EmergencyMenu';
import { Notifications } from './Notifications';
import { StatusChips } from './StatusChips';
import { useLayout, type ThemePref } from './layoutStore';

const THEMES: Array<{ id: ThemePref; label: string; icon: IconName }> = [
  { id: 'light', label: '浅色', icon: 'sun' },
  { id: 'dark', label: '深色', icon: 'moon' },
  { id: 'system', label: '跟随系统', icon: 'monitor' },
];

export function Header() {
  const { prefs, collapsed, setPref, toggleCollapsed, isMobile, setMobileNavOpen, setPaletteOpen, setSettingsOpen, resolvedTheme } = useLayout();
  const { username, defaultPassword, logout } = useAuth();
  const [pwOpen, setPwOpen] = useState(false);
  const [copilotOpen, setCopilotOpen] = useState(false);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'j') {
        e.preventDefault();
        setCopilotOpen((v) => !v);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  // 还在用内置的默认口令：每个标签页只提醒一次
  useEffect(() => {
    if (!defaultPassword) return;
    try {
      if (sessionStorage.getItem('moi.defaultPwNotice')) return;
      sessionStorage.setItem('moi.defaultPwNotice', '1');
    } catch {
      /* 没有 sessionStorage 就每次都提醒，无伤大雅 */
    }
    toast.warning({ title: '你还在使用默认口令', description: '建议现在就改：右上角账户菜单 → 修改口令。', duration: 12000 });
  }, [defaultPassword]);

  const themeItems: MenuEntry[] = THEMES.map((t) => ({ key: t.id, label: t.label, icon: t.icon, checked: prefs.theme === t.id, onSelect: () => setPref('theme', t.id) }));

  const userItems: MenuEntry[] = [
    { type: 'label', key: 'who', label: `已登录：${username}` },
    { key: 'password', label: '修改口令', icon: 'key', onSelect: () => setPwOpen(true) },
    { type: 'separator', key: 's1' },
    {
      key: 'logout',
      label: '退出登录',
      icon: 'logOut',
      onSelect: async () => {
        const ok = await confirm({ title: '退出登录？', description: '退出后需要重新输入口令才能进来。密钥库的解锁状态和正在运行的 Bot 不受影响，它们在后台照常跑。', confirmText: '退出' });
        if (ok) await logout();
      },
    },
  ];

  return (
    <header className="hd">
      <div className="hd-left">
        {isMobile ? (
          <IconButton icon="menu" label="打开菜单" tipPlacement="bottom" aria-controls="sidebar" onClick={() => setMobileNavOpen(true)} />
        ) : (
          <IconButton
            icon="panelLeft"
            label={collapsed ? '展开侧栏' : '收起侧栏'}
            shortcut={hotkey('B')}
            aria-controls="sidebar"
            aria-expanded={!collapsed}
            onClick={toggleCollapsed}
          />
        )}
        <Breadcrumb />
      </div>

      <div className="hd-right">
        <StatusChips />
        <EmergencyMenu />
        <button type="button" className="hd-search" aria-label="打开命令面板" onClick={() => setPaletteOpen(true)}>
          <Icon name="search" size={15} />
          <span className="hd-search-text">搜索页面或操作…</span>
          <Kbd>{hotkey('K')}</Kbd>
        </button>
        <Notifications />
        <IconButton icon="sparkles" label="Moi Copilot" shortcut={hotkey('J')} onClick={() => setCopilotOpen(true)} />
        <Dropdown trigger={<IconButton icon={resolvedTheme === 'dark' ? 'moon' : 'sun'} label="切换主题" />} items={themeItems} />
        <IconButton icon="sliders" label="布局设置" onClick={() => setSettingsOpen(true)} />
        <Dropdown
          trigger={
            <button type="button" className="hd-user" aria-label="账户菜单">
              <Avatar name={username || 'Moi'} size={28} />
            </button>
          }
          items={userItems}
        />
      </div>
      <ChangePasswordModal open={pwOpen} onClose={() => setPwOpen(false)} />
      <CopilotDrawer open={copilotOpen} onClose={() => setCopilotOpen(false)} />
    </header>
  );
}
