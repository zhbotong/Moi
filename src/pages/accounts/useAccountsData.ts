import { useCallback, useEffect, useRef, useState } from 'react';
import { api, BackendDownError, errorMessage } from '../../lib/api';
import type { Account, ExchangePreset, VaultStatus } from './types';

type Phase = 'loading' | 'down' | 'ready';

/** 账户页的数据：密钥库状态 + 账户列表 + 交易所预设。后端连不上时 phase = 'down' */
export function useAccountsData() {
  const [phase, setPhase] = useState<Phase>('loading');
  const [error, setError] = useState<string | null>(null);
  const [vault, setVault] = useState<VaultStatus | null>(null);
  const [accounts, setAccounts] = useState<Account[]>([]);
  const [presets, setPresets] = useState<ExchangePreset[]>([]);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    try {
      const [v, a, p] = await Promise.all([api.get<VaultStatus>('/api/vault'), api.get<{ accounts: Account[] }>('/api/accounts'), api.get<ExchangePreset[]>('/api/exchanges')]);
      if (!alive.current) return;
      setVault(v);
      setAccounts(a.accounts);
      setPresets(p);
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

  /** 只替换列表里的一条（校验 / 启停之后，不必整页重载） */
  const replaceAccount = useCallback((a: Account) => setAccounts((list) => list.map((x) => (x.id === a.id ? a : x))), []);

  return { phase, error, vault, setVault, accounts, presets, reload, replaceAccount };
}
