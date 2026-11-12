import type { VaultStatus } from '../accounts/types';
import type { AlertRow } from '../bots/alerts';
import { botHealth } from '../bots/status';
import type { Bot } from '../bots/types';
import type { RiskData } from '../risk/useRiskData';
import type { RuntimeStatus } from '../strategies/types';

/** 总览（以及顶栏、铃铛）用的全局数据：由 `layout/globalStatus` 每 3 秒拉一次，全部来自后端已有的只读接口 */
export interface Overview {
  bots: Bot[];
  /** 策略运行时没启用时 `/api/risk` 是 503：没有风控数据 */
  risk: RiskData | null;
  runtime: RuntimeStatus;
  vault: VaultStatus;
  alerts: AlertRow[];
}

/** 从 Bot 列表算出总览要用的汇总。实盘和纸面**分开算**：纸面是模拟盈亏，不能和真钱加在一起 */
export function summarize(bots: Bot[]) {
  const running = bots.filter((b) => b.state === 'running');
  const live = running.filter((b) => b.mode === 'live');
  const paper = running.filter((b) => b.mode !== 'live');
  const sum = (xs: Bot[], f: (s: NonNullable<Bot['summary']>) => number) => xs.reduce((a, b) => a + (b.summary ? f(b.summary) : 0), 0);
  return {
    running,
    live,
    paper,
    errored: bots.filter((b) => b.state === 'error'),
    paused: running.filter((b) => b.summary?.paused ?? true),
    /** 在运行、没暂停，但被限制得开不了仓 / 一直没动静的（运行·受限 / 部分受限 / 无成交 / 没有启用的匹配对） */
    limited: running.filter((b) => {
      const h = botHealth(b);
      return h.attention === 'warn' && h.kind !== 'paused';
    }),
    liveToday: sum(live, (s) => s.realized_today_usd),
    paperToday: sum(paper, (s) => s.realized_today_usd),
    liveUnrealized: sum(live, (s) => s.unrealized_usd),
  };
}
