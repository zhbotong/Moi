import { useEffect, useState, useSyncExternalStore } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';

export type ToastKind = 'success' | 'error' | 'info' | 'warning';
export interface ToastOptions {
  title: string;
  description?: string;
  /** 毫秒。默认：成功 / 提示 3.6 秒，警告 6 秒，错误 9 秒（出错的信息要来得及读完） */
  duration?: number;
  /** 一个跟进按钮（例如告警 toast 的「查看 Bot」）。点了会关掉这条 toast */
  action?: { label: string; onClick: () => void };
}
interface ToastItem extends Required<Pick<ToastOptions, 'title' | 'duration'>> {
  id: number;
  kind: ToastKind;
  description?: string;
  action?: ToastOptions['action'];
  leaving: boolean;
}

const DEFAULT_MS: Record<ToastKind, number> = { success: 3600, info: 3600, warning: 6000, error: 9000 };

let items: ToastItem[] = [];
let seq = 0;
const subs = new Set<() => void>();
const emit = () => subs.forEach((f) => f());
const subscribe = (f: () => void) => {
  subs.add(f);
  return () => {
    subs.delete(f);
  };
};

function dismiss(id: number) {
  if (!items.some((t) => t.id === id && !t.leaving)) return;
  items = items.map((t) => (t.id === id ? { ...t, leaving: true } : t));
  emit();
  window.setTimeout(() => {
    items = items.filter((t) => t.id !== id);
    emit();
  }, 220);
}

function push(kind: ToastKind, input: string | ToastOptions) {
  const o = typeof input === 'string' ? { title: input } : input;
  const id = ++seq;
  items = [...items.filter((t) => !t.leaving).slice(-3), { id, kind, title: o.title, description: o.description, action: o.action, duration: o.duration ?? DEFAULT_MS[kind], leaving: false }];
  emit();
  return id;
}

/** 命令式 Toast：toast.success('已保存')，替代 alert */
export const toast = {
  info: (o: string | ToastOptions) => push('info', o),
  success: (o: string | ToastOptions) => push('success', o),
  error: (o: string | ToastOptions) => push('error', o),
  warning: (o: string | ToastOptions) => push('warning', o),
  dismiss,
};

const ICONS: Record<ToastKind, IconName> = { success: 'checkCircle', error: 'xCircle', info: 'info', warning: 'alert' };

function ToastView({ t }: { t: ToastItem }) {
  const [paused, setPaused] = useState(false);
  useEffect(() => {
    if (paused || t.leaving) return;
    const h = window.setTimeout(() => dismiss(t.id), t.duration);
    return () => window.clearTimeout(h);
  }, [paused, t.id, t.duration, t.leaving]);

  return (
    <div
      role={t.kind === 'error' ? 'alert' : 'status'}
      className={cn('toast', `toast-${t.kind}`)}
      data-leaving={t.leaving || undefined}
      onMouseEnter={() => setPaused(true)}
      onMouseLeave={() => setPaused(false)}
      onFocus={() => setPaused(true)}
      onBlur={() => setPaused(false)}
    >
      <Icon name={ICONS[t.kind]} size={17} className="toast-icon" />
      <div className="toast-body">
        <div className="toast-title">{t.title}</div>
        {t.description && <div className="toast-desc">{t.description}</div>}
        {t.action && (
          <button
            type="button"
            className="toast-act"
            onClick={() => {
              t.action?.onClick();
              dismiss(t.id);
            }}
          >
            {t.action.label}
          </button>
        )}
      </div>
      <button type="button" className="toast-x" aria-label="关闭提示" onClick={() => dismiss(t.id)}>
        <Icon name="x" size={14} />
      </button>
    </div>
  );
}

export function ToastHost() {
  const list = useSyncExternalStore(subscribe, () => items);
  return (
    <div className="toasts" aria-live="polite">
      {list.map((t) => (
        <ToastView key={t.id} t={t} />
      ))}
    </div>
  );
}
