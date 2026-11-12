import { useEffect, useState } from 'react';
import { api } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { Button } from '../../ui/Button';
import { Card } from '../../ui/misc';
import { AUDIT_LABEL, type AuditRow } from './types';

/** 最近的操作记录。后端不记录任何密钥内容，只记「谁（登录用户@来源地址）在什么时候做了什么」 */
export function AuditCard({ tick }: { tick: number }) {
  const [rows, setRows] = useState<AuditRow[] | null>(null);
  const [err, setErr] = useState(false);
  const [more, setMore] = useState(false);

  useEffect(() => {
    let live = true;
    api
      .get<{ audit: AuditRow[] }>(`/api/audit?limit=${more ? 50 : 8}`)
      .then((r) => {
        if (live) {
          setRows(r.audit);
          setErr(false);
        }
      })
      .catch(() => live && setErr(true));
    return () => {
      live = false;
    };
  }, [tick, more]);

  return (
    <Card
      title="最近操作"
      flush
      extra={
        <Button size="sm" variant="ghost" onClick={() => setMore((m) => !m)}>
          {more ? '收起' : '显示更多'}
        </Button>
      }
    >
      {err ? (
        <p className="muted audit-empty">记录加载失败。</p>
      ) : !rows ? (
        <p className="muted audit-empty">加载中…</p>
      ) : rows.length === 0 ? (
        <p className="muted audit-empty">还没有操作记录。</p>
      ) : (
        <ul className="audit">
          {rows.map((r) => (
            <li key={r.id} className="audit-row">
              <span className="audit-time muted">{fmtTime(r.ts)}</span>
              <span className="audit-act">{AUDIT_LABEL[r.action] ?? r.action}</span>
              {r.target && <span className="audit-target">{r.target}</span>}
              {r.detail && <span className="audit-detail muted">{r.detail}</span>}
              {r.remote_addr && <span className="audit-who muted">{r.remote_addr}</span>}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}
