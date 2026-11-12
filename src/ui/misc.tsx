import type { ReactNode } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';

export function Kbd({ children, className }: { children: ReactNode; className?: string }) {
  return <kbd className={cn('kbd', className)}>{children}</kbd>;
}

export type BadgeTone = 'neutral' | 'accent' | 'good' | 'bad' | 'warn' | 'info';

export function Badge({ tone = 'neutral', dot, children, className }: { tone?: BadgeTone; dot?: boolean; children: ReactNode; className?: string }) {
  return (
    <span className={cn('badge', `badge-${tone}`, className)}>
      {dot && <i className="badge-dot" />}
      {children}
    </span>
  );
}

export type Tier = 'S' | 'A' | 'B';

export function TierBadge({ tier }: { tier: Tier }) {
  return <span className={cn('tier', `tier-${tier}`)}>{tier}</span>;
}

interface CardProps {
  title?: ReactNode;
  extra?: ReactNode;
  children: ReactNode;
  className?: string;
  bodyClassName?: string;
  /** 去掉内边距（表格等需要贴边的内容） */
  flush?: boolean;
}

export function Card({ title, extra, children, className, bodyClassName, flush }: CardProps) {
  return (
    <section className={cn('card', className)}>
      {(title || extra) && (
        <header className="card-hd">
          <h3 className="card-title">{title}</h3>
          {extra && <div className="card-extra">{extra}</div>}
        </header>
      )}
      <div className={cn('card-bd', flush && 'flush', bodyClassName)}>{children}</div>
    </section>
  );
}

export function Skeleton({ w = '100%', h = 14, r }: { w?: number | string; h?: number | string; r?: number }) {
  return <span className="skeleton" style={{ width: w, height: h, borderRadius: r }} aria-hidden="true" />;
}

function hue(name: string) {
  let h = 0;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) % 360;
  return h;
}

export function Avatar({ name, size = 28 }: { name: string; size?: number }) {
  const h = hue(name);
  return (
    <span
      className="avatar"
      aria-hidden="true"
      style={{
        width: size,
        height: size,
        fontSize: size * 0.4,
        background: `linear-gradient(135deg, hsl(${h} 38% 42%), hsl(${(h + 48) % 360} 42% 26%))`,
      }}
    >
      {name.slice(0, 1).toUpperCase()}
    </span>
  );
}

export function Empty({ icon = 'inbox', title, description, actions }: { icon?: IconName; title: ReactNode; description?: ReactNode; actions?: ReactNode }) {
  return (
    <div className="empty">
      <span className="empty-icon">
        <Icon name={icon} size={20} />
      </span>
      <div className="empty-title">{title}</div>
      {description && <p className="empty-desc">{description}</p>}
      {actions && <div className="empty-actions">{actions}</div>}
    </div>
  );
}
