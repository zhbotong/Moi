import { cn } from '../lib/cn';

const clock = (ms: number) => {
  const d = new Date(ms);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
};

/** 轮询的数据过期了（见 `useFreshness`）：明说下面显示的是旧状态。`since` 是最后一次成功刷新的时间 */
export function StaleBanner({ since, className }: { since: number | null; className?: string }) {
  if (since == null) return null;
  return (
    <div className={cn('callout callout-bad stale-banner', className)} role="alert">
      <b>数据已过期：</b>后端从 {clock(since)} 起没有响应，下面显示的是那之前的状态——Bot、持仓和敞口现在可能已经不是这样了。页面会继续自动重试，恢复后这条提示会自己消失。
    </div>
  );
}
