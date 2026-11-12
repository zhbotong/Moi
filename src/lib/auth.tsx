import { createContext, useCallback, useContext, useEffect, useMemo, useState, type ReactNode } from 'react';
import { api, BackendDownError, UNAUTHENTICATED_EVENT } from './api';

interface Me {
  authenticated: boolean;
  username?: string;
  /** 还在用内置的默认口令：界面提醒修改 */
  default_password?: boolean;
}

/** loading：还没问过后端；in / out：已登录 / 没登录；down：后端连不上 */
export type AuthPhase = 'loading' | 'in' | 'out' | 'down';

interface AuthCtx {
  phase: AuthPhase;
  username: string;
  defaultPassword: boolean;
  /** 刚才是登录态、被后端踢回来的（会话过期 / 重启过 / 被改口令踢下线）：登录页要说明，别让人一头雾水 */
  expired: boolean;
  login: (username: string, password: string) => Promise<void>;
  logout: () => Promise<void>;
  /** 改口令成功后清掉「还在用默认口令」的提醒 */
  passwordChanged: () => void;
  retry: () => void;
}

const Ctx = createContext<AuthCtx | null>(null);

export function useAuth(): AuthCtx {
  const c = useContext(Ctx);
  if (!c) throw new Error('useAuth 必须在 AuthProvider 里使用');
  return c;
}

/** 登录状态：启动时问一次 `/api/auth/me`；之后任何接口回 401 `unauthenticated`（会话过期 / moid 重启过）都会回到登录页 */
export function AuthProvider({ children }: { children: ReactNode }) {
  const [phase, setPhase] = useState<AuthPhase>('loading');
  const [username, setUsername] = useState('');
  const [defaultPassword, setDefaultPassword] = useState(false);
  const [expired, setExpired] = useState(false);

  const apply = useCallback((m: Me) => {
    setUsername(m.authenticated ? (m.username ?? '') : '');
    setDefaultPassword(!!m.authenticated && !!m.default_password);
    if (m.authenticated) setExpired(false);
    setPhase(m.authenticated ? 'in' : 'out');
  }, []);

  const check = useCallback(() => {
    setPhase('loading');
    api
      .get<Me>('/api/auth/me')
      .then(apply)
      .catch((e) => setPhase(e instanceof BackendDownError ? 'down' : 'out'));
  }, [apply]);

  useEffect(check, [check]);

  useEffect(() => {
    const onOut = () => {
      setUsername('');
      setDefaultPassword(false);
      // 只有“正在用着”时被踢才算过期；本来就在登录页的不用提示
      setPhase((p) => {
        if (p === 'in') setExpired(true);
        return 'out';
      });
    };
    window.addEventListener(UNAUTHENTICATED_EVENT, onOut);
    return () => window.removeEventListener(UNAUTHENTICATED_EVENT, onOut);
  }, []);

  const login = useCallback(async (u: string, p: string) => apply(await api.post<Me>('/api/auth/login', { username: u, password: p })), [apply]);

  const logout = useCallback(async () => {
    try {
      await api.post('/api/auth/logout');
    } finally {
      // 不管后端有没有回应，前端都回到登录页（cookie 过不过期由后端管）
      setExpired(false);
      setUsername('');
      setDefaultPassword(false);
      setPhase('out');
    }
  }, []);

  const value = useMemo<AuthCtx>(
    () => ({ phase, username, defaultPassword, expired, login, logout, passwordChanged: () => setDefaultPassword(false), retry: check }),
    [phase, username, defaultPassword, expired, login, logout, check],
  );
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}
