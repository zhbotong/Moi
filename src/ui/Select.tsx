import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import { Icon, type IconName } from '../icons';
import { cn } from '../lib/cn';
import { Floating } from './Floating';

export interface SelectOption<T extends string = string> {
  value: T;
  label: ReactNode;
  icon?: IconName;
  hint?: ReactNode;
}

interface SelectProps<T extends string> {
  value: T;
  onChange: (v: T) => void;
  options: SelectOption<T>[];
  placeholder?: string;
  size?: 'sm' | 'md';
  disabled?: boolean;
  className?: string;
  'aria-label'?: string;
  /** 触发器前缀文案，例如「赛道」 */
  prefix?: ReactNode;
}

/** 自绘下拉选择（替代原生 <select>）：combobox + listbox，键盘 ↑↓ Home End Enter Esc */
export function Select<T extends string>({ value, onChange, options, placeholder = '请选择', size = 'md', disabled, className, prefix, ...aria }: SelectProps<T>) {
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const ref = useRef<HTMLButtonElement>(null);
  const uid = useId();
  const listId = `${uid}-list`;
  const selected = options.find((o) => o.value === value);

  const openMenu = () => {
    setActive(Math.max(0, options.findIndex((o) => o.value === value)));
    setOpen(true);
  };
  const choose = (o: SelectOption<T>) => {
    onChange(o.value);
    setOpen(false);
    ref.current?.focus();
  };

  useEffect(() => {
    if (!open) return;
    document.getElementById(`${uid}-${active}`)?.scrollIntoView({ block: 'nearest' });
  }, [active, open, uid]);

  const onKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    if (!open) {
      if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
        e.preventDefault();
        openMenu();
      }
      return;
    }
    const n = options.length;
    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault();
        return setActive((i) => (i + 1) % n);
      case 'ArrowUp':
        e.preventDefault();
        return setActive((i) => (i - 1 + n) % n);
      case 'Home':
        e.preventDefault();
        return setActive(0);
      case 'End':
        e.preventDefault();
        return setActive(n - 1);
      case 'Enter':
      case ' ':
        e.preventDefault();
        return choose(options[active]);
      case 'Tab':
        return setOpen(false);
    }
  };

  return (
    <>
      <button
        ref={ref}
        type="button"
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={listId}
        aria-activedescendant={open ? `${uid}-${active}` : undefined}
        aria-label={aria['aria-label']}
        disabled={disabled}
        className={cn('select', `select-${size}`, open && 'is-open', className)}
        onClick={() => (open ? setOpen(false) : openMenu())}
        onKeyDown={onKeyDown}
        onKeyUp={(e) => e.key === ' ' && e.preventDefault()}
      >
        {prefix && <span className="select-prefix">{prefix}</span>}
        {selected?.icon && <Icon name={selected.icon} size={15} />}
        <span className={cn('select-val', !selected && 'is-placeholder')}>{selected ? selected.label : placeholder}</span>
        <Icon name="chevronDown" size={15} className="select-chev" />
      </button>
      <Floating
        open={open}
        anchor={ref}
        onClose={() => setOpen(false)}
        matchWidth
        placement="bottom-start"
        className="pop select-pop"
        role="listbox"
        id={listId}
        onMouseDown={(e) => e.preventDefault()}
      >
        {options.map((o, i) => (
          <div
            key={o.value}
            id={`${uid}-${i}`}
            role="option"
            aria-selected={o.value === value}
            data-active={i === active}
            className="opt"
            onMouseMove={() => active !== i && setActive(i)}
            onClick={() => choose(o)}
          >
            {o.icon && <Icon name={o.icon} size={15} />}
            <span className="opt-label">{o.label}</span>
            {o.hint && <span className="opt-hint">{o.hint}</span>}
            {o.value === value && <Icon name="check" size={15} className="opt-check" />}
          </div>
        ))}
      </Floating>
    </>
  );
}
