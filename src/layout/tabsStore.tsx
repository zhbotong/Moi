import { createContext, useCallback, useContext, useEffect, useMemo, useState, type ReactNode } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { findByPath, HOME } from '../config/menu';

const KEY = 'moi.tabs.v1';

function load(): string[] {
  try {
    const arr = JSON.parse(localStorage.getItem(KEY) ?? '[]');
    if (Array.isArray(arr)) return arr.filter((p): p is string => typeof p === 'string' && p !== HOME && !!findByPath(p));
  } catch {
    /* ignore */
  }
  return [];
}

interface TabsCtx {
  tabs: string[];
  /** 递增后让当前页面重新挂载（刷新） */
  refreshKey: number;
  close: (path: string) => void;
  closeOthers: (path: string) => void;
  closeRight: (path: string) => void;
  closeAll: () => void;
  refresh: (path?: string) => void;
}

const Ctx = createContext<TabsCtx | null>(null);

export function useTabs() {
  const c = useContext(Ctx);
  if (!c) throw new Error('useTabs 需要在 <TabsProvider> 内使用');
  return c;
}

/** 多标签页：路由访问即开标签，首页固定；状态持久化到 localStorage */
export function TabsProvider({ children }: { children: ReactNode }) {
  const { pathname } = useLocation();
  const navigate = useNavigate();
  const [tabs, setTabs] = useState<string[]>(() => [HOME, ...load()]);
  const [refreshKey, setRefreshKey] = useState(0);

  useEffect(() => {
    if (findByPath(pathname)) setTabs((t) => (t.includes(pathname) ? t : [...t, pathname]));
  }, [pathname]);

  useEffect(() => {
    try {
      localStorage.setItem(KEY, JSON.stringify(tabs.filter((p) => p !== HOME)));
    } catch {
      /* ignore */
    }
  }, [tabs]);

  const close = useCallback(
    (path: string) => {
      if (path === HOME) return;
      const i = tabs.indexOf(path);
      if (i < 0) return;
      const next = tabs.filter((p) => p !== path);
      setTabs(next);
      if (path === pathname) navigate(next[i] ?? next[i - 1] ?? HOME);
    },
    [tabs, pathname, navigate],
  );

  const closeOthers = useCallback(
    (path: string) => {
      setTabs(path === HOME ? [HOME] : [HOME, path]);
      if (pathname !== path) navigate(path);
    },
    [pathname, navigate],
  );

  const closeRight = useCallback(
    (path: string) => {
      const next = tabs.slice(0, tabs.indexOf(path) + 1);
      setTabs(next);
      if (!next.includes(pathname)) navigate(path);
    },
    [tabs, pathname, navigate],
  );

  const closeAll = useCallback(() => {
    setTabs([HOME]);
    if (pathname !== HOME) navigate(HOME);
  }, [pathname, navigate]);

  const refresh = useCallback(
    (path?: string) => {
      if (path && path !== pathname) navigate(path);
      setRefreshKey((k) => k + 1);
    },
    [pathname, navigate],
  );

  const value = useMemo(() => ({ tabs, refreshKey, close, closeOthers, closeRight, closeAll, refresh }), [tabs, refreshKey, close, closeOthers, closeRight, closeAll, refresh]);
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
