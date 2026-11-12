import type { ReactNode } from 'react';
import { Button } from './Button';
import { Empty } from './misc';

/**
 * 「后端未连接」空状态，所有页面共用。
 * 开发时（vite dev）告诉你怎么把后端起起来；线上站点上看到 `cargo run` 毫无意义，改成排查提示。
 */
export function BackendDown({ what, onRetry, auto = false }: { what?: ReactNode; onRetry: () => void; auto?: boolean }) {
  return (
    <Empty
      icon="plug"
      title="后端未连接"
      description={
        import.meta.env.DEV ? (
          <>
            {what}需要后端服务。在项目的 <code>server</code> 目录里运行：
            <code className="cmd">cargo run -p moid -- config/moi.toml</code>
            默认监听 <code>127.0.0.1:8787</code>，开发时 Vite 会把 <code>/api</code> 代理过去。
          </>
        ) : (
          <>
            {what}需要后端服务，但现在连不上它。看看 <code>moi</code> 服务是否在运行（<code>systemctl status moi</code>），或者等几秒{auto ? '——这个页面会自动重试' : '再重试'}。
          </>
        )
      }
      actions={
        <Button icon="refresh" onClick={onRetry}>
          重试
        </Button>
      }
    />
  );
}
