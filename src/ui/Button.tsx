import { forwardRef, type ButtonHTMLAttributes } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';
import { Tooltip } from './Tooltip';
import type { Placement } from './useFloating';

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: 'primary' | 'secondary' | 'ghost' | 'danger';
  size?: 'sm' | 'md';
  icon?: IconName;
  iconRight?: IconName;
  loading?: boolean;
}

export const Button = forwardRef<HTMLButtonElement, ButtonProps>(function Button(
  { variant = 'secondary', size = 'md', icon, iconRight, loading, className, children, disabled, type = 'button', ...rest },
  ref,
) {
  const s = size === 'sm' ? 14 : 16;
  return (
    <button
      ref={ref}
      type={type}
      className={cn('btn', `btn-${variant}`, `btn-${size}`, className)}
      disabled={disabled || loading}
      data-loading={loading || undefined}
      {...rest}
    >
      {loading ? <span className="spin" aria-hidden="true" /> : icon && <Icon name={icon} size={s} />}
      {children != null && <span className="btn-label">{children}</span>}
      {iconRight && <Icon name={iconRight} size={s} />}
    </button>
  );
});

export interface IconButtonProps extends Omit<ButtonHTMLAttributes<HTMLButtonElement>, 'title'> {
  icon: IconName;
  /** 同时作为 aria-label 与自绘 Tooltip 文案 */
  label: string;
  shortcut?: string;
  tip?: boolean;
  tipPlacement?: Placement;
  size?: 'sm' | 'md';
  active?: boolean;
  /** 右上角的点（未读等）：true = 强调（红）；'muted' = 灰（只有不重要的未读）；'warn' = 橙（出了问题，例如数据没刷新出来） */
  badge?: boolean | 'muted' | 'warn' | 'bad';
}

export const IconButton = forwardRef<HTMLButtonElement, IconButtonProps>(function IconButton(
  { icon, label, shortcut, tip = true, tipPlacement = 'bottom', size = 'md', active, badge, className, type = 'button', ...rest },
  ref,
) {
  return (
    <Tooltip content={label} shortcut={shortcut} placement={tipPlacement} disabled={!tip}>
      <button ref={ref} type={type} aria-label={label} className={cn('ibtn', `ibtn-${size}`, active && 'is-active', className)} {...rest}>
        <Icon name={icon} size={size === 'sm' ? 15 : 17} />
        {badge && <span className={cn('ibtn-dot', badge === 'muted' && 'is-muted', badge === 'warn' && 'is-warn', badge === 'bad' && 'is-bad')} />}
      </button>
    </Tooltip>
  );
});
