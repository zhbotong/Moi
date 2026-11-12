import { describeEvent } from './status';
import type { BotEvent } from './types';

/** `GET /api/alerts` 的一行：一条告警级的 Bot 事件，带上它属于哪个 Bot */
export interface AlertRow extends BotEvent {
  bot_id: number;
  bot_name: string;
  /** 实盘 Bot（真钱）的告警 */
  live: boolean;
  /** 事件里的品种下标对应的品种名（没有下标就是 null） */
  symbol: string | null;
}

export const alertText = (a: AlertRow) => describeEvent(a, (idx) => a.symbol ?? `品种 #${String(idx)}`);

/** 告警级别 `P0` / `P1`（来自 `Alert` 事件；冻结等其它告警事件没有级别） */
export function alertLevel(a: AlertRow): string | null {
  const v = (a.data?.[a.kind] ?? {}) as Record<string, unknown>;
  return a.kind === 'Alert' && typeof v.level === 'string' ? v.level : null;
}

/** 告警正文（`Alert` 事件去掉“P0 ”前缀，级别另外用徽标显示） */
export function alertBody(a: AlertRow): string {
  if (a.kind !== 'Alert') return alertText(a);
  const v = (a.data?.Alert ?? {}) as Record<string, unknown>;
  return String(v.msg ?? '');
}

/** 打开某条告警：Bot 详情的「事件」标签，并高亮那一条 */
export const alertLink = (a: AlertRow) => `/bots?bot=${a.bot_id}&tab=events&event=${a.id}`;
