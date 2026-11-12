import { alertBody, alertLink } from '../bots/alerts';
import { botHealth } from '../bots/status';
import { killText } from '../risk/killActions';
import type { Overview } from './useOverview';

const DAY_MS = 24 * 3600_000;

export interface AttentionItem {
  key: string;
  tone: 'bad' | 'warn';
  title: string;
  detail: string;
  to: string;
  cta: string;
}

/**
 * 「需要你处理」：把散在各页的异常收到一处——Kill 生效、Bot 异常停止 / 系统自停 / 受限 / 无成交、24 小时内的实盘告警。
 * 纸面 Bot 的告警不算（模拟持仓出的事，在“最近的告警”里看就行），但纸面 Bot 自己的状态异常（受限、无成交）算。
 * 严重的排前面。没有 Bot 时不出这一块（Bot 卡片的空状态会告诉你下一步）。
 */
export function attentionItems(data: Overview, now = Date.now()): AttentionItem[] {
  const out: AttentionItem[] = [];
  const kill = data.risk?.kill_level ?? 0;
  if (kill > 0) out.push({ key: 'kill', tone: 'bad', title: `Kill L${kill} 生效中`, detail: `${killText(kill)}。所有 Bot 都不能恢复交易，直到解除。`, to: '/risk', cta: '去全局风控' });
  for (const b of data.bots) {
    const h = botHealth(b, now);
    if (h.attention == null || h.kind === 'kill') continue; // Kill 已经有上面那一条
    out.push({ key: `bot-${b.id}`, tone: h.attention, title: `${b.name}（${b.mode === 'live' ? '实盘' : '纸面'}）· ${h.text}`, detail: h.reason ?? '', to: `/bots?bot=${b.id}`, cta: '查看' });
  }
  const live = data.alerts.filter((a) => a.live && now - a.ts < DAY_MS);
  if (live.length > 0) {
    const newest = live[0];
    const capped = data.alerts.length >= 30 && live.length === data.alerts.length;
    out.push({ key: 'alerts', tone: 'bad', title: `24 小时内有 ${live.length}${capped ? '+' : ''} 条实盘告警`, detail: `最新：${newest.bot_name} · ${alertBody(newest)}`, to: alertLink(newest), cta: '查看最新一条' });
  }
  return out.sort((a, b) => (a.tone === b.tone ? 0 : a.tone === 'bad' ? -1 : 1));
}
