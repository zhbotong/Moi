import { useEffect, useRef, useState } from 'react';
import { Logo } from '../icons';
import { ApiError, errorMessage } from '../lib/api';
import { useAuth } from '../lib/auth';
import { BackendDown } from '../ui/BackendDown';
import { Button } from '../ui/Button';
import { Field } from '../ui/Field';
import { Input } from '../ui/controls';
import { Empty } from '../ui/misc';

const LAST_USER = 'moi.login.user';

/** localStorage 在隐私模式 / 被禁用时会抛错：只当个便利，读写都包 try/catch */
function lastUser(): string {
  try {
    return localStorage.getItem(LAST_USER) ?? '';
  } catch {
    return '';
  }
}

/** 登录页：没登录时整个应用只显示这一页 */
export default function Login() {
  const { login, expired } = useAuth();
  const [username, setUsername] = useState(lastUser);
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const passRef = useRef<HTMLInputElement>(null);
  const userRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    document.title = '登录 · Moi';
    (username ? passRef : userRef).current?.focus();
    // 只在挂载时决定聚焦哪一个
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const submit = async () => {
    if (busy) return;
    if (!username.trim() || !password) {
      setErr('请输入用户名和口令');
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      await login(username.trim(), password);
      try {
        localStorage.setItem(LAST_USER, username.trim());
      } catch {
        /* 记不住用户名而已 */
      }
    } catch (e) {
      setErr(e instanceof ApiError ? e.message : errorMessage(e));
      setPassword('');
      passRef.current?.focus();
    } finally {
      setBusy(false);
    }
  };

  return (
    <main className="login">
      <form
        className="login-card"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
        aria-labelledby="login-title"
      >
        <div className="login-brand">
          <Logo size={30} />
          <span>Moi</span>
        </div>
        <h1 id="login-title" className="login-title">
          登录
        </h1>
        <p className="login-sub muted">登录后才能查看和操作账户、策略与 Bot。</p>
        {expired && (
          <p className="login-expired" role="status">
            登录已过期，请重新登录。会话超时、服务重启过、或在别处改了口令，都会这样。
          </p>
        )}

        <Field label="用户名">
          <Input value={username} onChange={setUsername} inputRef={userRef} icon="user" placeholder="用户名" autoComplete="username" name="username" aria-label="用户名" invalid={!!err} disabled={busy} />
        </Field>
        <Field label="口令" error={err}>
          <Input value={password} onChange={setPassword} inputRef={passRef} icon="lock" secret placeholder="口令" autoComplete="current-password" name="password" aria-label="口令" invalid={!!err} disabled={busy} />
        </Field>

        <Button type="submit" variant="primary" className="login-submit" loading={busy}>
          登录
        </Button>
      </form>
    </main>
  );
}

/** 启动时先问后端有没有登录：问的时候给一个安静的占位，后端没起来给启动提示 */
export function AuthWaiting({ down, onRetry }: { down: boolean; onRetry: () => void }) {
  return (
    <main className="login">
      {down ? (
        <div className="login-card">
          <BackendDown onRetry={onRetry} />
        </div>
      ) : (
        <span className="spin login-spin" aria-label="正在加载" role="status" />
      )}
    </main>
  );
}
