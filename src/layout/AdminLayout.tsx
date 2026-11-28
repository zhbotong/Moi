import { useEffect, useRef } from 'react';
import { Outlet, useLocation } from 'react-router-dom';
import { CommandPalette } from '../components/CommandPalette';
import { findByPath } from '../config/menu';
import { VenueProvider } from '../lib/venues';
import { ErrorBoundary } from '../ui/ErrorBoundary';
import { ToastHost } from '../ui/Toast';
import { ConfirmHost } from '../ui/confirm';
import { useAlertsSeen } from './alertState';
import { GlobalStatusProvider, useGlobalStatus } from './globalStatus';
import { Header } from './Header';
import { LayoutSettingsDrawer } from './LayoutSettingsDrawer';
import { PageContainer } from './PageContainer';
import { Sidebar } from './Sidebar';
import { TabsBar } from './TabsBar';
import { LayoutProvider, useLayout } from './layoutStore';
import { TabsProvider, useTabs } from './tabsStore';
import { useHotkeys } from './useHotkeys';

export default function AdminLayout() {
  return (
    <LayoutProvider>
      <TabsProvider>
        <VenueProvider>
          <GlobalStatusProvider>
            <Shell />
          </GlobalStatusProvider>
        </VenueProvider>
      </TabsProvider>
    </LayoutProvider>
  );
}

/**
 * 后台壳：Sidebar | (Header / TabsBar / Content)。
 * 菜单、面包屑、标签标题统一从 config/menu.ts 派生。
 */
function Shell() {
  const { prefs, isMobile, collapsed, setMobileNavOpen, setPaletteOpen, toggleCollapsed } = useLayout();
  const { refreshKey } = useTabs();
  const { pathname } = useLocation();
  const content = useRef<HTMLElement>(null);

  useHotkeys({
    k: () => setPaletteOpen((o) => !o),
    b: () => (isMobile ? setMobileNavOpen(true) : toggleCollapsed()),
  });

  // 切换页面：关闭移动端抽屉、内容区回到顶部
  useEffect(() => {
    setMobileNavOpen(false);
    content.current?.scrollTo({ top: 0 });
  }, [pathname, setMobileNavOpen]);

  // 文档标题：页面名；有没看的实盘告警时前面加个数，标签页切到后台也能从标题看出来
  const { data } = useGlobalStatus();
  const seen = useAlertsSeen();
  const unread = (data?.alerts ?? []).filter((a) => a.live && a.ts > seen).length;
  useEffect(() => {
    const page = findByPath(pathname);
    document.title = `${unread > 0 ? `(${unread}) ` : ''}${page ? `${page.label} · Moi` : 'Moi · 后台'}`;
  }, [pathname, unread]);

  return (
    <div className="app" data-collapsed={collapsed}>
      <a className="skip-link" href="#main" onClick={(e) => { e.preventDefault(); content.current?.focus(); }}>
        跳到主要内容
      </a>
      <Sidebar />
      <div className="main">
        <Header />
        {prefs.showTabs && <TabsBar />}
        <main id="main" ref={content} tabIndex={-1} className="content">
          <PageContainer key={`${pathname}:${refreshKey}`}>
            <ErrorBoundary>
              <Outlet />
            </ErrorBoundary>
          </PageContainer>
        </main>
      </div>
      <CommandPalette />
      <LayoutSettingsDrawer />
      <ToastHost />
      <ConfirmHost />
    </div>
  );
}
