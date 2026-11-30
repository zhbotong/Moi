import { useCallback, useEffect, useRef, useState } from 'react';
import { api, BackendDownError, errorMessage } from '../../lib/api';
import type { Pair, RuntimeStatus, SchemaField, SchemaGroup, Strategy, StrategyKindDesc } from './types';

type Phase = 'loading' | 'down' | 'ready';

/** 策略管理页的数据：模板列表 + 策略类型注册表 + 参数表 + 已确认的匹配对 + 运行时状态 */
export function useStrategiesData() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [strategies, setStrategies] = useState<Strategy[]>([]);
  const [kinds, setKinds] = useState<StrategyKindDesc[]>([]);
  const [fields, setFields] = useState<SchemaField[]>([]);
  const [groups, setGroups] = useState<SchemaGroup[]>([]);
  const [pairs, setPairs] = useState<Pair[]>([]);
  const [runtime, setRuntime] = useState<RuntimeStatus | null>(null);
  const alive = useRef(true);
  /** 参数表等“不常变的部分”是否成功加载过一次 */
  const loaded = useRef(false);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      const [s, ks, sc, p, rt] = await Promise.all([
        api.get<Strategy[]>('/api/strategies?archived=true'),
        api.get<StrategyKindDesc[]>('/api/strategy-kinds').catch(() => []),
        api.get<{ fields: SchemaField[]; groups: SchemaGroup[] }>('/api/strategies/schema'),
        api.get<{ pairs: Pair[] }>('/api/market-pairs'),
        api.get<RuntimeStatus>('/api/runtime'),
      ]);
      if (!alive.current) return;
      setStrategies(s);
      setKinds(ks);
      setFields(sc.fields);
      setGroups(sc.groups);
      setPairs(p.pairs);
      setRuntime(rt);
      loaded.current = true;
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

  /** 只刷新会变的部分（模板列表里的监控状态 + 行情连接状态）：轮询用，不重复拉参数表和匹配对 */
  const refresh = useCallback(async () => {
    // 第一次加载就失败过：参数表还是空的，只刷新“会变的部分”会让模板列表出来了、编辑器却是空的。先把全部加载一遍
    if (!loaded.current) return reload();
    try {
      const [s, rt] = await Promise.all([api.get<Strategy[]>('/api/strategies?archived=true'), api.get<RuntimeStatus>('/api/runtime')]);
      if (!alive.current) return;
      setStrategies(s);
      setRuntime(rt);
    } catch {
      /* 轮询失败不打扰：下一次再试；后端真的挂了，用户操作时会看到明确的报错 */
    }
  }, [reload]);

  useEffect(() => {
    void reload();
  }, [reload]);

  return { phase, error, strategies, kinds, fields, groups, pairs, runtime, reload, refresh };
}
