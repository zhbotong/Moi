import type { IconName } from '../icons';

/** 菜单 / 路由 / 面包屑 / 标签标题 / 命令面板 的唯一数据源：新增页面只改这里（菜单里只放真正做完的页面，不放占位页） */
export interface MenuItem {
  key: string;
  label: string;
  icon: IconName;
  path?: string;
  badge?: string;
  keywords?: string;
  children?: MenuLeaf[];
}
export interface MenuLeaf {
  key: string;
  label: string;
  path: string;
  icon?: IconName;
  keywords?: string;
}
export interface MenuGroup {
  key: string;
  title: string;
  items: MenuItem[];
}

export const HOME = '/';

/**
 * 分组按“怎么用”排，不按模块排：
 * - 运营：每天盯盘的页面（总览、Bot、风控），高频，放前面；
 * - 配置：一次性搭建 / 偶尔调整的页面，**自上而下就是搭建顺序**——账户（数据源）→ 市场目录（确认匹配对）→ 策略管理（模板、观察对、回测）。
 *   顺序本身就是最便宜的引导：缺了前一步，后一步的空状态会带你回去。
 */
export const MENU: MenuGroup[] = [
  {
    key: 'ops',
    title: '运营',
    items: [
      { key: 'dashboard', label: '总览', icon: 'dashboard', path: '/', keywords: 'dashboard overview home 首页 概览 仪表盘 总览 运营' },
      { key: 'bots', label: 'Bot 管理', icon: 'bot', path: '/bots', keywords: 'bot bots 机器人 实例 运行 模拟 纸面 实盘 启动 停止 运营' },
      { key: 'risk', label: '全局风控', icon: 'shield', path: '/risk', keywords: 'risk control 风控 风险 熔断 kill 止损 限额 冻结 解冻 停用 紧急 运营' },
      { key: 'agent', label: 'Agent 中心', icon: 'sparkles', path: '/agent', keywords: 'agent copilot mcp ai llm 智能 助手 审批 提案 信号 巡检 诊断 运营' },
    ],
  },
  {
    key: 'setup',
    title: '配置（按搭建顺序）',
    items: [
      { key: 'accounts', label: '账户管理', icon: 'wallet', path: '/accounts', keywords: 'account accounts 账户 钱包 资金 api key 交易所 venue exchange 密钥 私钥 数据源 配置 第一步' },
      { key: 'markets', label: '市场目录', icon: 'bookOpen', path: '/markets', keywords: 'market markets catalog 市场 交易对 合约 symbol 匹配 配对 映射 交易所 venue exchange 数据源 套利 配置 第二步' },
      { key: 'strategies', label: '策略管理', icon: 'workflow', path: '/strategies', keywords: 'strategy strategies 策略 模板 参数 信号 价差 套利 阈值 回测 spread 配置 第三步' },
    ],
  },
];

export interface FlatEntry {
  path: string;
  label: string;
  icon: IconName;
  group: string;
  parent?: string;
  keywords: string;
}

/** 所有可导航页面（叶子节点），用于路由注册、标签、命令面板 */
export const FLAT: FlatEntry[] = MENU.flatMap((g) =>
  g.items.flatMap<FlatEntry>((it) =>
    it.children
      ? it.children.map((c) => ({ path: c.path, label: c.label, icon: c.icon ?? it.icon, group: g.title, parent: it.label, keywords: `${it.label} ${it.keywords ?? ''} ${c.keywords ?? ''}` }))
      : it.path
        ? [{ path: it.path, label: it.label, icon: it.icon, group: g.title, keywords: it.keywords ?? '' }]
        : [],
  ),
);

export const findByPath = (path: string) => FLAT.find((f) => f.path === path);

export interface Crumb {
  label: string;
  to?: string;
}

export function getTrail(path: string): Crumb[] {
  const f = findByPath(path);
  if (!f) return [{ label: '页面未找到' }];
  return [{ label: f.group }, ...(f.parent ? [{ label: f.parent }] : []), { label: f.label, to: f.path }];
}
