import { useState } from 'react';
import { Icon } from '../../icons';
import { CHECK_LABEL, isDirectional } from './signal';
import type { Check } from './types';

/** “为什么没交易”：没通过的检查项在前、带原因；通过的默认折叠 */
export function ChecksList({ checks }: { checks: Check[] }) {
  const [showOk, setShowOk] = useState(false);
  const failed = checks.filter((c) => !c.ok);
  const passed = checks.filter((c) => c.ok);
  const row = (c: Check) => (
    <li key={c.code} className={c.ok ? 'ck-ok' : isDirectional(c) ? 'ck-dir' : 'ck-bad'}>
      <Icon name={c.ok ? 'checkCircle' : 'xCircle'} size={15} />
      <span className="ck-name">{CHECK_LABEL[c.code] ?? c.code}</span>
      <span className="ck-detail muted mono-sm">{c.detail}</span>
    </li>
  );
  return (
    <div className="ck">
      {failed.length === 0 ? <p className="muted ck-none">全部检查都通过了。</p> : <ul className="ck-list">{failed.map(row)}</ul>}
      {passed.length > 0 && (
        <>
          <button type="button" className="ck-toggle" aria-expanded={showOk} onClick={() => setShowOk((v) => !v)}>
            {showOk ? '收起' : '查看'}通过的 {passed.length} 项
          </button>
          {showOk && <ul className="ck-list">{passed.map(row)}</ul>}
        </>
      )}
    </div>
  );
}
