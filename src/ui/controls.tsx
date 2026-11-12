import { useRef, useState, type KeyboardEvent, type ReactNode, type Ref } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';

/* ───────── Switch：自绘开关（role=switch） ───────── */
export function Switch({ checked, onChange, disabled, 'aria-label': ariaLabel, 'aria-labelledby': labelledBy }: {
  checked: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  'aria-label'?: string;
  'aria-labelledby'?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      aria-labelledby={labelledBy}
      disabled={disabled}
      className="switch"
      onClick={() => onChange(!checked)}
    >
      <span className="switch-thumb" />
    </button>
  );
}

/* ───────── Checkbox：自绘复选框（role=checkbox，支持半选） ───────── */
export function Checkbox({ checked, indeterminate, onChange, disabled, 'aria-label': ariaLabel, className }: {
  checked: boolean;
  indeterminate?: boolean;
  onChange: (v: boolean) => void;
  disabled?: boolean;
  'aria-label': string;
  className?: string;
}) {
  return (
    <button
      type="button"
      role="checkbox"
      aria-checked={indeterminate ? 'mixed' : checked}
      aria-label={ariaLabel}
      disabled={disabled}
      className={cn('checkbox', className)}
      data-state={indeterminate ? 'mixed' : checked ? 'on' : 'off'}
      onClick={(e) => {
        e.stopPropagation();
        onChange(indeterminate ? true : !checked);
      }}
    >
      {indeterminate ? <span className="checkbox-dash" /> : checked ? <Icon name="check" size={12} strokeWidth={3} /> : null}
    </button>
  );
}

/* ───────── Segmented：分段选择器，←→ 切换，滑块跟随 ───────── */
export interface SegOption<T extends string> {
  value: T;
  label: ReactNode;
  icon?: IconName;
}

export function Segmented<T extends string>({ value, onChange, options, size = 'md', 'aria-label': ariaLabel, className }: {
  value: T;
  onChange: (v: T) => void;
  options: SegOption<T>[];
  size?: 'sm' | 'md';
  'aria-label': string;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const idx = Math.max(0, options.findIndex((o) => o.value === value));

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const d = e.key === 'ArrowRight' || e.key === 'ArrowDown' ? 1 : e.key === 'ArrowLeft' || e.key === 'ArrowUp' ? -1 : 0;
    if (!d) return;
    e.preventDefault();
    const next = options[(idx + d + options.length) % options.length];
    onChange(next.value);
    requestAnimationFrame(() => ref.current?.querySelector<HTMLElement>('[aria-checked="true"]')?.focus());
  };

  return (
    <div
      ref={ref}
      role="radiogroup"
      aria-label={ariaLabel}
      className={cn('seg', `seg-${size}`, className)}
      style={{ ['--n' as string]: options.length, ['--i' as string]: idx }}
      onKeyDown={onKeyDown}
    >
      <span className="seg-thumb" aria-hidden="true" />
      {options.map((o) => (
        <button
          key={o.value}
          type="button"
          role="radio"
          aria-checked={o.value === value}
          tabIndex={o.value === value ? 0 : -1}
          className="seg-opt"
          onClick={() => onChange(o.value)}
        >
          {o.icon && <Icon name={o.icon} size={14} />}
          <span>{o.label}</span>
        </button>
      ))}
    </div>
  );
}

/* ───────── Input：纯文本输入（不使用 type=search/date 等原生控件），带自绘清除按钮 ───────── */
export function Input({ value, onChange, placeholder, icon, clearable, className, inputRef, onKeyDown, autoFocus, size = 'md', secret, mono, disabled, invalid, autoComplete, name, 'aria-label': ariaLabel }: {
  value: string;
  onChange: (v: string) => void;
  placeholder?: string;
  icon?: IconName;
  clearable?: boolean;
  className?: string;
  inputRef?: Ref<HTMLInputElement>;
  onKeyDown?: (e: KeyboardEvent<HTMLInputElement>) => void;
  autoFocus?: boolean;
  size?: 'sm' | 'md';
  /** 机密输入：默认以 type=password 遮住，右侧自绘「显示 / 隐藏」按钮；不显示清除按钮 */
  secret?: boolean;
  /** 等宽字体（地址、私钥） */
  mono?: boolean;
  disabled?: boolean;
  invalid?: boolean;
  /** 默认：机密输入 `new-password`（不让浏览器乱填），其余 `off`。登录表单要显式传 `username` / `current-password` */
  autoComplete?: string;
  name?: string;
  'aria-label'?: string;
}) {
  const [shown, setShown] = useState(false);
  return (
    <label className={cn('input', `input-${size}`, mono && 'input-mono', invalid && 'is-invalid', disabled && 'is-disabled', className)}>
      {icon && <Icon name={icon} size={15} className="input-icon" />}
      <input
        ref={inputRef}
        type={secret && !shown ? 'password' : 'text'}
        value={value}
        placeholder={placeholder}
        aria-label={ariaLabel}
        aria-invalid={invalid || undefined}
        autoFocus={autoFocus}
        disabled={disabled}
        name={name}
        autoComplete={autoComplete ?? (secret ? 'new-password' : 'off')}
        autoCorrect="off"
        autoCapitalize="off"
        spellCheck={false}
        onChange={(e) => onChange(e.target.value)}
        onKeyDown={onKeyDown}
      />
      {secret ? (
        <button type="button" className="input-clear input-reveal" aria-label={shown ? '隐藏内容' : '显示内容'} aria-pressed={shown} onClick={() => setShown((v) => !v)}>
          <Icon name={shown ? 'eyeOff' : 'eye'} size={14} />
        </button>
      ) : (
        clearable &&
        value && (
          <button type="button" className="input-clear" aria-label="清除" onClick={() => onChange('')}>
            <Icon name="x" size={13} />
          </button>
        )
      )}
    </label>
  );
}
