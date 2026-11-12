import type { ReactNode } from 'react';
import { GLOSSARY, type TermKey } from '../lib/glossary';
import { Tooltip } from './Tooltip';

/**
 * 术语就地解释：词下面一条虚线，鼠标悬停或键盘聚焦（Tab 到它）就出解释。解释集中写在 `lib/glossary.ts`，一处维护。
 * 用法：`<Term k="bp">bp</Term>`；不传 children 就显示术语的全称。
 */
export function Term({ k, children }: { k: TermKey; children?: ReactNode }) {
  const t = GLOSSARY[k];
  return (
    <Tooltip
      placement="top"
      content={
        <span className="term-tip">
          <b>{t.name}</b>
          {t.text}
        </span>
      }
    >
      <span className="term" tabIndex={0} aria-description={`${t.name}：${t.text}`}>
        {children ?? t.name}
      </span>
    </Tooltip>
  );
}
