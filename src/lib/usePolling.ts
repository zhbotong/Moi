import { useEffect, useRef } from 'react';

/**
 * 定时轮询：立即跑一次，之后每 `ms` 毫秒一次。
 * 页面不可见（切到别的标签页 / 最小化）时暂停，重新可见时马上补一次——后台标签页不该一直打后端。
 * 上一次还没返回时不会叠加新的一次（后端慢的时候不会堆请求）。`enabled=false` 时完全停止。
 */
export function usePolling(fn: () => Promise<unknown> | void, ms: number, enabled = true) {
  const ref = useRef(fn);
  ref.current = fn;
  useEffect(() => {
    if (!enabled) return;
    let busy = false;
    let timer: number | undefined;
    let stopped = false;
    const run = async () => {
      if (busy || document.hidden) return;
      busy = true;
      try {
        await ref.current();
      } catch {
        /* 轮询的错误由调用方自己处理；这里不能让一次失败停掉后面的轮询 */
      } finally {
        busy = false;
      }
    };
    const loop = () => {
      if (stopped) return;
      timer = window.setTimeout(async () => {
        await run();
        loop();
      }, ms);
    };
    void run();
    loop();
    const onVis = () => {
      if (!document.hidden) void run();
    };
    document.addEventListener('visibilitychange', onVis);
    return () => {
      stopped = true;
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', onVis);
    };
  }, [ms, enabled]);
}
