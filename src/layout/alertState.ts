import { useSyncExternalStore } from 'react';

/**
 * 「已读到哪」：存最新一条已读告警的时间。只是这个浏览器的便利（localStorage），不在后端；
 * localStorage 不可用时退回内存，每次刷新页面都当作未读。铃铛和页面标题（未读数）共用这一份。
 */
const KEY = 'moi.alerts.seenTs';
let seen = read();
const subs = new Set<() => void>();

function read(): number {
  try {
    return Number(localStorage.getItem(KEY)) || 0;
  } catch {
    return 0;
  }
}

export function markAlertsSeen(ts: number) {
  if (ts <= seen) return;
  seen = ts;
  try {
    localStorage.setItem(KEY, String(ts));
  } catch {
    /* 存不了就算了 */
  }
  subs.forEach((f) => f());
}

export function useAlertsSeen(): number {
  return useSyncExternalStore(
    (f) => {
      subs.add(f);
      return () => {
        subs.delete(f);
      };
    },
    () => seen,
  );
}
