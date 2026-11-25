import type { SessionKind } from '../strategies/types';
import type { HedgeCfg, PaperCfg } from './types';

/** 从别处（回测报告）带过来的「新建 Bot」初始值 */
export interface BotPreset {
  name: string;
  note: string;
  strategy_id: number;
  /** 回测用的是模板的哪个版本（Bot 启动时用的是模板的当前版本，两者不同要提醒） */
  version: number;
  pairs: { pair_id: number; kind: SessionKind }[];
  paper: PaperCfg;
  /** 跨所对冲的回测：带上它的对冲配置 */
  hedge?: HedgeCfg | null;
  fromBacktest: number;
}

const KEY = 'moi.bot.preset';

/** 跨页面交接：回测报告里点「新建 Bot」时存一下，Bots 页打开表单时取走（取一次就删）。sessionStorage 不可用就没有预填，照常新建 */
export function stashPreset(p: BotPreset) {
  try {
    sessionStorage.setItem(KEY, JSON.stringify(p));
  } catch {
    /* 没有预填而已 */
  }
}

export function takePreset(): BotPreset | null {
  try {
    const raw = sessionStorage.getItem(KEY);
    sessionStorage.removeItem(KEY);
    const p = raw ? (JSON.parse(raw) as BotPreset & { algo?: string }) : null;
    if (p?.algo != null && p.algo !== 'e1') return null;
    return p && typeof p.strategy_id === 'number' && Array.isArray(p.pairs) ? p : null;
  } catch {
    return null;
  }
}
