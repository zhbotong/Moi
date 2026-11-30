import { useCallback, useEffect, useRef, useState } from 'react';
import { api, BackendDownError, errorMessage } from '../../lib/api';
import { useFreshness } from '../../lib/useFreshness';
import type { Market } from '../markets/types';
import type { Pair, RuntimeStatus, Strategy } from '../strategies/types';
import type { Bot } from './types';

type Phase = 'loading' | 'down' | 'ready';

/** Bot 管理页的数据：Bot 列表 + 策略模板 + 匹配对 + 单市场列表 + 运行时状态 */
export function useBotsData() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [bots, setBots] = useState<Bot[]>([]);
  const [strategies, setStrategies] = useState<Strategy[]>([]);
  const [pairs, setPairs] = useState<Pair[]>([]);
  const [markets, setMarkets] = useState<Market[]>([]);
  const [runtime, setRuntime] = useState<RuntimeStatus | null>(null);
  // 列表每 2 秒轮询一次：8 秒没成功刷新过就算过期
  const { staleSince, ok } = useFreshness(8000);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      const [b, s, p, mk, rt] = await Promise.all([
        api.get<Bot[]>('/api/bots'),
        api.get<Strategy[]>('/api/strategies?archived=true'),
        api.get<{ pairs: Pair[] }>('/api/market-pairs'),
        api.get<{ items: Market[] }>('/api/markets?limit=500').catch(() => ({ items: [] })),
        api.get<RuntimeStatus>('/api/runtime'),
      ]);
      if (!alive.current) return;
      setBots(b);
      setStrategies(s);
      setPairs(p.pairs);
      setMarkets(mk.items ?? []);
      setRuntime(rt);
      setError(null);
      setPhase('ready');
      ok();
    } catch (e) {
      if (!alive.current) return;
      if (e instanceof BackendDownError) setPhase('down');
      else {
        setError(errorMessage(e));
        setPhase('ready');
      }
    }
  }, [ok]);

  /** 只刷新会变的部分（Bot 列表里的状态与汇总）：轮询用 */
  const refresh = useCallback(async () => {
    try {
      const b = await api.get<Bot[]>('/api/bots');
      if (!alive.current) return;
      setBots(b);
      ok();
    } catch {
      /* 单次失败不打扰，下一次再试；一直不成功的话 `staleSince` 会亮起来，页面据此提示数据已过期 */
    }
  }, [ok]);

  useEffect(() => {
    void reload();
  }, [reload]);

  return { phase, error, bots, strategies, pairs, markets, runtime, staleSince, reload, refresh };
}
