import { useCallback, useEffect, useRef, useState } from 'react';
import { api, BackendDownError, errorMessage } from '../../lib/api';
import type { Pair, Source } from './types';

type Phase = 'loading' | 'down' | 'ready';

/** 市场目录页的数据：数据源 + 匹配对（市场列表按需在各标签页里分页加载） */
export function useMarketsData() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [sources, setSources] = useState<Source[]>([]);
  const [pairs, setPairs] = useState<Pair[]>([]);
  const [threshold, setThreshold] = useState(300);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      const [s, p] = await Promise.all([api.get<{ sources: Source[] }>('/api/market-sources'), api.get<{ pairs: Pair[]; threshold_bp: number }>('/api/market-pairs')]);
      if (!alive.current) return;
      setSources(s.sources);
      setPairs(p.pairs);
      setThreshold(p.threshold_bp);
      setError(null);
      setPhase('ready');
    } catch (e) {
      if (!alive.current) return;
      if (e instanceof BackendDownError) setPhase('down');
      else {
        setError(errorMessage(e));
        setPhase('ready');
      }
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  return { phase, error, sources, pairs, threshold, reload };
}
