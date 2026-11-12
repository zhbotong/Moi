import { Component, type ErrorInfo, type ReactNode } from 'react';
import { Button } from './Button';
import { Empty } from './misc';

interface Props {
  children: ReactNode;
  /** 出错时的说明范围：`page` 只有当前页面坏了（侧栏和顶栏还在）；`app` 整个界面都坏了 */
  scope?: 'page' | 'app';
}

/**
 * 渲染出错时别白屏：React 遇到未捕获的渲染错误会把整棵树卸掉，剩一个空白页——盯盘的人连“实盘在不在跑”都看不到。
 * 这里把错误框起来，说清楚坏了什么、后台没受影响，给一个「重试」和一个「刷新页面」。
 */
export class ErrorBoundary extends Component<Props, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    // 留在控制台里，排查要用
    console.error('界面渲染出错：', error, info.componentStack);
  }

  render() {
    const { error } = this.state;
    if (!error) return this.props.children;
    const app = this.props.scope === 'app';
    return (
      <div className={app ? 'eb eb-app' : 'eb'} role="alert">
        <Empty
          icon="alert"
          title={app ? '界面出错了' : '这一页出错了'}
          description={
            <>
              渲染时抛了个错：<code>{error.message || String(error)}</code>。这只是界面的问题——Bot 和后台服务照常在跑，状态以服务器为准。
              {app ? '' : '换个页面试试，或者重试 / 刷新。'}
            </>
          }
          actions={
            <>
              <Button icon="refresh" onClick={() => this.setState({ error: null })}>
                重试
              </Button>
              <Button variant="primary" onClick={() => window.location.reload()}>
                刷新页面
              </Button>
            </>
          }
        />
      </div>
    );
  }
}
