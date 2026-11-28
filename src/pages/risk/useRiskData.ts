import { useCallback, useEffect, useRef, useState } from 'react';
import { api, BackendDownError, errorMessage } from '../../lib/api';
import { useFreshness } from '../../lib/useFreshness';
import type { Pair, RuntimeStatus, SchemaField } from '../strategies/types';

export interface VenueExposureRow {
  venue: string;
  live_notional_usd: number;
  paper_notional_usd: number;
  bots: number;
}

export interface AccountExposureRow {
  account_id: number;
  label: string;
  venue: string;
  notional_usd: number;
  equity_usd?: number | null;
}

/** 与 `GET /api/risk` 一一对应 */
export interface RiskData {
  limits: Record<string, unknown>;
  version: number;
  /** 0 = 没有 kill；1–4 = 全局 kill 等级 */
  kill_level: number;
  /** 可选：分范围 kill 状态（含单交易所熔断） */
  kills?: {
    global: number;
    by_venue?: Record<string, number>;
  };
  fields: SchemaField[];
  exposure: {
    bots: { id: number; name: string; live: boolean; state: string; notional_usd: number; paused: boolean; kill: string }[];
    total_notional_usd: number;
    live_notional_usd: number;
    paper_notional_usd: number;
    max_total_notional_usd: number;
    /** 实盘的上限：风控里设的总名义额，再被配置文件的 live_max_total_notional_usd 压低 */
    max_live_total_notional_usd: number;
    by_venue?: VenueExposureRow[];
    by_account?: AccountExposureRow[];
  };
  disabled_pairs: { market_pair_id: number; symbol: string | null; reason: string; updated_at: number }[];
}

type Phase = 'loading' | 'down' | 'ready';

/** 全局风控页的数据：限额 / kill / 敞口 / 停用的匹配对 + 全部已确认的匹配对（停用选择器用） */
export function useRiskData() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<RiskData | null>(null);
  const [pairs, setPairs] = useState<Pair[]>([]);
  const [runtime, setRuntime] = useState<RuntimeStatus | null>(null);
  // 每 3 秒轮询一次：10 秒没成功刷新过就算过期
  const { staleSince, ok } = useFreshness(10_000);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      const [d, p, rt] = await Promise.all([api.get<RiskData>('/api/risk'), api.get<{ pairs: Pair[] }>('/api/market-pairs'), api.get<RuntimeStatus>('/api/runtime')]);
      if (!alive.current) return;
      setData(d);
      setPairs(p.pairs);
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

  /** 轮询用：只刷新风控本身 */
  const refresh = useCallback(async () => {
    try {
      const [d, rt] = await Promise.all([api.get<RiskData>('/api/risk'), api.get<RuntimeStatus>('/api/runtime')]);
      if (alive.current) {
        setData(d);
        setRuntime(rt);
        ok();
      }
    } catch {
      /* 单次失败下一次再试；一直不成功的话 `staleSince` 会亮起来 */
    }
  }, [ok]);

  useEffect(() => {
    void reload();
  }, [reload]);

  return { phase, error, data, pairs, runtime, staleSince, reload, refresh, setData };
}
