import { useId, type ReactNode } from 'react';
import { cn } from '../lib/cn';

/** 表单行：标签 + 控件 + 说明 / 错误。控件自己用 aria-label 标注（Input 外层本身就是 <label>，不能再嵌套） */
export function Field({ label, hint, error, required, children, className }: { label: ReactNode; hint?: ReactNode; error?: ReactNode; required?: boolean; children: ReactNode; className?: string }) {
  const id = useId();
  return (
    <div className={cn('field', !!error && 'has-error', className)} role="group" aria-labelledby={id}>
      <div className="field-label" id={id}>
        {label}
        {required && <span className="field-req" aria-hidden="true">*</span>}
      </div>
      {children}
      {error ? (
        <p className="field-msg field-err" role="alert">
          {error}
        </p>
      ) : (
        hint && <p className="field-msg">{hint}</p>
      )}
    </div>
  );
}
