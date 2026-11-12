import { createContext, useCallback, useContext, useEffect, useMemo, useState, type ReactNode } from 'react';
import { useMediaQuery } from '../ui/hooks';

export type ThemePref = 'dark' | 'light' | 'system';

/**
 * 第一项是默认强调色。强调色要避开语义色：绿（涨 / 成功）和红（跌 / 危险）。
 * 以前有荧光绿和玫红，选了之后主按钮和涨跌 / 危险的颜色就分不开了，所以去掉；换成不撞语义的紫和中性灰。
 * 存着旧的 `rose` / `lime` 的浏览器，下次打开会回到默认靛蓝。
 */
export const ACCENTS = [
  { id: 'indigo', label: '靛蓝', color: '#7c86ff' },
  { id: 'cyan', label: '青碧', color: '#4fe0c8' },
  { id: 'amber', label: '琥珀', color: '#ffc247' },
  { id: 'violet', label: '紫', color: '#b78cff' },
  { id: 'slate', label: '石墨', color: '#a9afbf' },
] as const;
export type AccentId = (typeof ACCENTS)[number]['id'];

export interface Prefs {
  theme: ThemePref;
  /** 侧栏收起为 60px 图标栏（仅桌面端） */
  collapsed: boolean;
  showTabs: boolean;
  /** 内容区定宽（居中，最大 1240px） */
  boxed: boolean;
  compact: boolean;
  accent: AccentId;
}

// 标签栏默认关：一共 6 个页面，标签栏占 40px 高度，和侧栏做的是同一件事
const DEFAULTS: Prefs = { theme: 'dark', collapsed: false, showTabs: false, boxed: false, compact: false, accent: 'indigo' };
// v2：默认强调色从荧光绿改成靛蓝。旧版会在首次挂载时就把默认值写进 localStorage，只改默认值不会生效，所以升 key
const KEY = 'moi.layout.v2';
const MIGRATED = 'moi.layout.tabs-off';

/** localStorage 在隐私模式 / 被禁用时会抛错，所有读写都包 try/catch，页面照常渲染 */
function load(): Prefs {
  try {
    const raw = localStorage.getItem(KEY);
    if (raw) {
      const p = { ...DEFAULTS, ...JSON.parse(raw) } as Prefs;
      if (!ACCENTS.some((a) => a.id === p.accent)) p.accent = DEFAULTS.accent;
      if (!['dark', 'light', 'system'].includes(p.theme)) p.theme = DEFAULTS.theme;
      // 一次性迁移：默认值从“显示标签栏”改成“隐藏”，但旧版把默认值也写进了 localStorage，只改默认值对老浏览器不生效。
      // 迁移只做一次（之后你自己在设置里开回来的就保持开着）
      try {
        if (!localStorage.getItem(MIGRATED)) {
          p.showTabs = false;
          localStorage.setItem(MIGRATED, '1');
        }
      } catch {
        /* 迁移不了就算了 */
      }
      return p;
    }
  } catch {
    /* ignore */
  }
  return DEFAULTS;
}

interface LayoutCtx {
  prefs: Prefs;
  resolvedTheme: 'dark' | 'light';
  isMobile: boolean;
  /** 侧栏现在是不是收成图标栏：桌面按你的设置；平板宽度（768–1024px）自动收起，点按钮临时展开；手机是抽屉，不算 */
  collapsed: boolean;
  setPref: <K extends keyof Prefs>(k: K, v: Prefs[K]) => void;
  resetPrefs: () => void;
  toggleCollapsed: () => void;
  mobileNavOpen: boolean;
  setMobileNavOpen: (v: boolean) => void;
  settingsOpen: boolean;
  setSettingsOpen: (v: boolean) => void;
  paletteOpen: boolean;
  setPaletteOpen: (v: boolean | ((o: boolean) => boolean)) => void;
}

const Ctx = createContext<LayoutCtx | null>(null);

export function useLayout() {
  const c = useContext(Ctx);
  if (!c) throw new Error('useLayout 需要在 <LayoutProvider> 内使用');
  return c;
}

export function LayoutProvider({ children }: { children: ReactNode }) {
  const [prefs, setPrefs] = useState<Prefs>(load);
  const [mobileNavOpen, setMobileNavOpen] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const isMobile = useMediaQuery('(max-width: 767px)');
  const isTablet = useMediaQuery('(max-width: 1024px)') && !isMobile;
  /** 平板宽度下用户临时展开了侧栏（只在这个会话里，不写进偏好） */
  const [tabletOpen, setTabletOpen] = useState(false);
  const collapsed = !isMobile && (isTablet ? !tabletOpen : prefs.collapsed);
  const systemLight = useMediaQuery('(prefers-color-scheme: light)');
  const resolvedTheme = prefs.theme === 'system' ? (systemLight ? 'light' : 'dark') : prefs.theme;

  useEffect(() => {
    const root = document.documentElement;
    root.dataset.theme = resolvedTheme;
    root.dataset.density = prefs.compact ? 'compact' : 'comfortable';
    root.dataset.boxed = String(prefs.boxed);
    root.style.setProperty('--accent', ACCENTS.find((a) => a.id === prefs.accent)?.color ?? ACCENTS[0].color);
  }, [resolvedTheme, prefs.compact, prefs.boxed, prefs.accent]);

  useEffect(() => {
    try {
      localStorage.setItem(KEY, JSON.stringify(prefs));
    } catch {
      /* ignore */
    }
  }, [prefs]);

  useEffect(() => {
    if (!isMobile) setMobileNavOpen(false);
  }, [isMobile]);

  const setPref = useCallback(<K extends keyof Prefs>(k: K, v: Prefs[K]) => setPrefs((p) => ({ ...p, [k]: v })), []);
  const resetPrefs = useCallback(() => setPrefs(DEFAULTS), []);
  const toggleCollapsed = useCallback(() => (isTablet ? setTabletOpen((o) => !o) : setPrefs((p) => ({ ...p, collapsed: !p.collapsed }))), [isTablet]);

  const value = useMemo<LayoutCtx>(
    () => ({ prefs, resolvedTheme, isMobile, collapsed, setPref, resetPrefs, toggleCollapsed, mobileNavOpen, setMobileNavOpen, settingsOpen, setSettingsOpen, paletteOpen, setPaletteOpen }),
    [prefs, resolvedTheme, isMobile, collapsed, setPref, resetPrefs, toggleCollapsed, mobileNavOpen, settingsOpen, paletteOpen],
  );
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
