import type { ReactNode } from 'react';

/** 页面容器：内边距、定宽模式、进入动画由 layout.css 控制 */
export function PageContainer({ children }: { children: ReactNode }) {
  return <div className="page">{children}</div>;
}

/** 页面标题区：标题 + 描述 + 右侧操作区插槽 */
export function PageHeader({ title, description, actions }: { title: ReactNode; description?: ReactNode; actions?: ReactNode }) {
  return (
    <div className="ph">
      <div className="ph-text">
        <h1 className="ph-title">{title}</h1>
        {description && <p className="ph-desc">{description}</p>}
      </div>
      {actions && <div className="ph-actions">{actions}</div>}
    </div>
  );
}
