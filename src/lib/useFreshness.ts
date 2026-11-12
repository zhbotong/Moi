import { useCallback, useEffect, useRef, useState } from 'react';

/**
 * 轮询数据的“新鲜度”：超过 `maxAgeMs` 没有成功刷新过，就认为页面上的数据过期了。
 *
 * 为什么要有：轮询失败是静默的（下一次再试），后端挂掉或网络断开之后，页面会一直停在最后一次成功时的样子——
 * Bot 仍然显示“运行中”、敞口和盈亏不再变——看的人却不知道那已经是旧数据。按“多久没成功”而不是“失败了几次”判断，
 * 连接挂着既不成功也不失败的情况也能发现。
 *
 * 用法：每次成功刷新后调 `ok()`；`staleSince` 非空时（值是最后一次成功的时间）在页面上提示。
 * 页面在后台时轮询本来就是停的（见 `usePolling`），回到前台后重新计时，不会误报。
 */
export function useFreshness(maxAgeMs: number) {
  const lastOk = useRef(Date.now());
  const [staleSince, setStaleSince] = useState<number | null>(null);

  const ok = useCallback(() => {
    lastOk.current = Date.now();
    setStaleSince(null);
  }, []);

  useEffect(() => {
    let visibleSince = Date.now();
    const onVis = () => {
      if (!document.hidden) visibleSince = Date.now();
    };
    document.addEventListener('visibilitychange', onVis);
    const timer = window.setInterval(() => {
      if (document.hidden) return;
      if (Date.now() - Math.max(lastOk.current, visibleSince) > maxAgeMs) setStaleSince((s) => s ?? lastOk.current);
    }, 1000);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVis);
    };
  }, [maxAgeMs]);

  return { staleSince, ok };
}
