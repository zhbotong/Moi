import type { Check, PairSignal } from './types';

/** 检查项的中文名。方向性检查只有末尾的四项。 */
export const CHECK_LABEL: Record<string, string> = {
  LINK: '行情连接',
  FRESH_A: 'Hyperliquid 行情新鲜度',
  DEPTH_A_FRESH: 'Hyperliquid 整本盘口新鲜度',
  FRESH_B: 'Lighter 行情新鲜度',
  BOOK: '订单簿',
  ORACLE: '预言机 / 指数价',
  WARMUP: '估计器预热',
  SANITY: '价差合理性',
  SESSION: '交易时段',
  MIN_SIZE: '最小下单量',
  LULD: 'LULD 价格带',
  MAPPING: '匹配对可用',
  'DEPTH+': '深度（卖 HL 买 Lighter）',
  'EDGE+': '边际（卖 HL 买 Lighter）',
  'DEPTH−': '深度（买 HL 卖 Lighter）',
  'EDGE−': '边际（买 HL 卖 Lighter）',
};

export const isDirectional = (c: Check) => /^(DEPTH|EDGE)[+−]$/.test(c.code);

export type ChipTone = 'good' | 'warn' | 'bad' | 'neutral';

/** 一个对当前的状态：先看硬性准入，再看两个方向有没有机会 */
export function signalOf(p: PairSignal): { tone: ChipTone; text: string; failed: Check[] } {
  const hard = p.checks.filter((c) => !isDirectional(c) && !c.ok);
  if (!p.meta.mapping_ok) return { tone: 'bad', text: '匹配对不可用', failed: hard };
  if (hard.length > 0) return { tone: 'warn', text: `受限：${CHECK_LABEL[hard[0].code] ?? hard[0].code}${hard.length > 1 ? ` 等 ${hard.length} 项` : ''}`, failed: hard };
  if (p.tradable_plus && p.tradable_minus) return { tone: 'good', text: '双向可开', failed: [] };
  if (p.tradable_plus) return { tone: 'good', text: '可开：卖 HL 买 Lighter', failed: [] };
  if (p.tradable_minus) return { tone: 'good', text: '可开：买 HL 卖 Lighter', failed: [] };
  return { tone: 'neutral', text: '没有机会', failed: [] };
}

/** 时段的中文名 */
export const SESSION_LABEL: Record<string, string> = {
  RTH: '正常交易',
  PRE: '盘前',
  POST: '盘后',
  OVN: '夜盘',
  WEEKEND: '周末休市',
  HOLIDAY: '节假日休市',
  '24X7': '全天候',
};
