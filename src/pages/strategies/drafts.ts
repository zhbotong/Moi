import { useSyncExternalStore } from 'react';

/**
 * 参数编辑器的草稿，按“编辑对象”存（例如 `strategy:3`、`risk`）。
 * 放在组件外面：切到别的标签、换一个模板再换回来、去别的页面再回来，改到一半的参数都还在。
 * 以前草稿是组件自己的 state，卸载就没了——88 个字段，改了十几项被一次误点清空，代价太高。
 * 只存在这个浏览器页面的内存里，刷新页面就没了（这是有意的：草稿不该悄悄跨会话存活）。
 */
const drafts = new Map<string, Record<string, string>>();
const subs = new Set<() => void>();
const notify = () => subs.forEach((f) => f());
const EMPTY: Record<string, string> = {};

export const getDraft = (key: string): Record<string, string> => drafts.get(key) ?? EMPTY;

export function setDraftFor(key: string, d: Record<string, string>) {
  if (Object.keys(d).length === 0) {
    if (!drafts.delete(key)) return;
  } else {
    drafts.set(key, d);
  }
  notify();
}

/** 这个对象有几项没应用的修改（标签上的小点用） */
export function useDraftSize(key: string | null): number {
  return useSyncExternalStore(
    (f) => {
      subs.add(f);
      return () => {
        subs.delete(f);
      };
    },
    () => (key ? Object.keys(drafts.get(key) ?? EMPTY).length : 0),
  );
}
