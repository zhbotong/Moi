import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { api, BackendDownError, errorMessage } from '../lib/api';
import { useFreshness } from '../lib/useFreshness';
import { usePolling } from '../lib/usePolling';
import type { VaultStatus } from '../pages/accounts/types';
import type { AlertRow } from '../pages/bots/alerts';
import type { Bot } from '../pages/bots/types';
import type { Overview } from '../pages/dashboard/useOverview';
import type { RiskData } from '../pages/risk/useRiskData';
import type { RuntimeStatus } from '../pages/strategies/types';

type Phase = 'loading' | 'down' | 'ready';

interface GlobalStatus {
  phase: Phase;
  error: string | null;
  data: Overview | null;
  /** 超过 10 秒没成功刷新过：最后一次成功的时间 */
  staleSince: number | null;
  /** 重新加载（页面里的“重试”按钮用；失败会回到“后端未连接”） */
  reload: () => Promise<void>;
  /** 立刻刷新一次（做完操作后用；失败不打扰） */
  refresh: () => Promise<void>;
}

const Ctx = createContext<GlobalStatus | null>(null);

export function useGlobalStatus(): GlobalStatus {
  const c = useContext(Ctx);
  if (!c) throw new Error('useGlobalStatus 必须在 GlobalStatusProvider 里使用');
  return c;
}

/**
 * 全局状态：Bot 列表、全局风控、运行时、密钥库、告警，整个后台共用一份、每 3 秒一次（页面不可见时 `usePolling` 会暂停）。
 * 总览、顶栏的状态芯片和紧急控制、铃铛都读它——以前总览自己拉一遍、铃铛另拉一遍告警，别的页面里什么都看不到。
 */
export function GlobalStatusProvider({ children }: { children: ReactNode }) {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<Overview | null>(null);
  // 3 秒一轮：10 秒没成功刷新过就算过期
  const { staleSince, ok } = useFreshness(10_000);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const load = useCallback(
    async (first: boolean) => {
      try {
        const [bots, runtime, vault, alerts, risk] = await Promise.all([
          api.get<Bot[]>('/api/bots'),
          api.get<RuntimeStatus>('/api/runtime'),
          api.get<VaultStatus>('/api/vault'),
          api.get<{ alerts: AlertRow[] }>('/api/alerts?limit=30'),
          // 策略运行时没启用时 `/api/risk` 是 503：没有风控数据，其余照常
          api.get<RiskData>('/api/risk').catch((e) => {
            if (e instanceof BackendDownError) throw e;
            return null;
          }),
        ]);
        if (!alive.current) return;
        setData({ bots, runtime, vault, alerts: alerts.alerts, risk });
        setError(null);
        setPhase('ready');
        ok();
      } catch (e) {
        if (!alive.current) return;
        if (e instanceof BackendDownError) {
          if (first) setPhase('down');
        } else if (first) {
          setError(errorMessage(e));
          setPhase('ready');
        }
        // 轮询中的失败不打扰：下一次再试，一直不成功 `staleSince` 会亮起来
      }
    },
    [ok],
  );

  useEffect(() => {
    void load(true);
  }, [load]);

  usePolling(() => load(false), 3000, phase === 'ready');
  // 后端没连上时每 5 秒自己试一次：后端回来后各页面自动恢复，不用手点“重试”
  usePolling(() => load(true), 5000, phase === 'down');

  const value = useMemo<GlobalStatus>(
    () => ({ phase, error, data, staleSince, reload: () => load(true), refresh: () => load(false) }),
    [phase, error, data, staleSince, load],
  );
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
