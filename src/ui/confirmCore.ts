import type { ReactNode } from 'react';

export interface ConfirmOptions {
  title: string;
  description?: ReactNode;
  confirmText?: string;
  cancelText?: string;
  /**
   * 危险操作：确认按钮标红，默认焦点落在「取消」。
   * 只给“动真钱（实盘下单 / 平仓 / 改实盘参数）”或“数据删了回不来”的操作。退出登录、关标签、回滚参数这类随时能撤回的不要标——
   * 红色用得越滥，真正危险的那几个越没人当回事。
   */
  danger?: boolean;
}

export interface ConfirmState {
  open: boolean;
  opts: ConfirmOptions;
}

let state: ConfirmState = { open: false, opts: { title: '' } };
let resolver: ((v: boolean) => void) | null = null;
const subs = new Set<() => void>();
const emit = () => subs.forEach((f) => f());

export const subscribeConfirm = (f: () => void) => {
  subs.add(f);
  return () => {
    subs.delete(f);
  };
};
export const getConfirmState = () => state;

export function settleConfirm(v: boolean) {
  const r = resolver;
  resolver = null;
  state = { ...state, open: false };
  emit();
  r?.(v);
}

/** 命令式确认框，返回 Promise<boolean>，替代 window.confirm（对话框本体是 `confirm.tsx` 里的 `ConfirmHost`）。
 *  状态放在这个不依赖 Modal 的文件里，这样 Modal 自己也能调它（脏表单关闭前的“放弃修改？”），不会循环引用。 */
export function confirm(opts: ConfirmOptions): Promise<boolean> {
  resolver?.(false);
  return new Promise<boolean>((resolve) => {
    resolver = resolve;
    state = { open: true, opts };
    emit();
  });
}
