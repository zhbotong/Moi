import { Fragment, useCallback, useEffect, useMemo, useState } from 'react';
import { api, ApiError, errorMessage } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { Button } from '../../ui/Button';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Badge, Card, Empty, Skeleton } from '../../ui/misc';
import { ChangeList } from './ParamsEditor';
import { nestPatch, type Change, type HistoryItem, type SchemaField } from './types';

/**
 * 要恢复到版本 `target` 需要改哪些参数：把比它新的版本的变更倒着撤销。
 * 同一个参数在新版本里改过好几次时，目标值是**最早那次变更之前**的值；撤销之后和现在一样的参数不用动。
 * `items` 是新的在前。后端的回滚只能撤销最新一版，这里用已有的「应用」接口拼出任意版本。
 */
export function changesToRestore(items: HistoryItem[], target: number): Change[] {
  const newer = items.filter((h) => h.version > target); // 新 → 旧
  const current = new Map<string, unknown>();
  for (const h of newer) for (const c of h.changes) if (!current.has(c.path)) current.set(c.path, c.new);
  const goal = new Map<string, unknown>();
  for (const h of [...newer].reverse()) for (const c of h.changes) if (!goal.has(c.path)) goal.set(c.path, c.old);
  const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
  return [...goal].filter(([path, v]) => !same(v, current.get(path))).map(([path, v]) => ({ path, old: current.get(path), new: v }));
}

/** 变更历史：每个版本一行，可展开看改了什么；最新一个版本可以回滚，更早的版本可以「恢复到此版本」（都是一个新版本，历史里留痕）。
 * 策略模板和全局风控共用：`historyUrl` / `rollbackUrl` / `applyUrl` 指向各自的接口，`version` 是当前版本 */
export function HistoryPanel({ version, historyUrl, rollbackUrl, applyUrl, readOnly, fields, onChanged }: { version: number; historyUrl: string; rollbackUrl: string; applyUrl: string; readOnly?: boolean; fields: SchemaField[]; onChanged: () => Promise<void> | void }) {
  const [items, setItems] = useState<HistoryItem[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [open, setOpen] = useState<Set<number>>(new Set());
  const [busy, setBusy] = useState(false);
  const label = useMemo(() => new Map(fields.map((f) => [f.path, f.label])), [fields]);

  const load = useCallback(async () => {
    try {
      setItems(await api.get<HistoryItem[]>(historyUrl));
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    }
  }, [historyUrl]);
  // 版本变了（自己或别处应用了新参数）就重新拉
  useEffect(() => {
    void load();
  }, [load, version]);

  const toggle = (v: number) =>
    setOpen((s) => {
      const n = new Set(s);
      if (n.has(v)) n.delete(v);
      else n.add(v);
      return n;
    });

  const rollback = async (confirmLive = false) => {
    const ok = confirmLive || await confirm({
      title: `回滚 v${version} 的变更？`,
      description: `把 v${version} 改过的参数恢复成改之前的值，作为一个新版本（v${version + 1}）。历史不会被删除。`,
      confirmText: '回滚',
    });
    if (!ok) return;
    setBusy(true);
    try {
      await api.post(rollbackUrl, { expect_version: version, confirm_live: confirmLive });
      toast.success(`已回滚，现在是 v${version + 1}`);
    } catch (e) {
      if (e instanceof ApiError && e.code === 'live_bots_affected' && !confirmLive) {
        const names = (e.details?.bots as string[] | undefined) ?? [];
        const again = await confirm({ title: '回滚会立刻影响运行中的实盘 Bot', description: `${names.map((n) => `「${n}」`).join('、')} 正在用真钱交易，回滚后的参数会立刻生效。确定吗？`, confirmText: '确认回滚到实盘', danger: true });
        if (again) await rollback(true);
        return;
      }
      if (e instanceof ApiError && e.code === 'version_conflict') toast.warning({ title: '刚刚被别处改过', description: '已刷新，请看最新版本再决定要不要回滚' });
      else toast.error({ title: '回滚失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
      await onChanged();
      await load();
    }
  };

  /** 恢复到某个更早的版本：先列出会改哪些参数让你确认，再用「应用」接口提交，成为一个新版本 */
  const restore = async (target: number, confirmLive = false) => {
    if (!items) return;
    const changes = changesToRestore(items, target);
    if (changes.length === 0) {
      toast.info(`现在的参数和 v${target} 一样，没有要改的`);
      return;
    }
    if (!confirmLive) {
      const ok = await confirm({
        title: `恢复到 v${target} 的参数？`,
        description: (
          <>
            会把下面 {changes.length} 项改回 v{target} 时的值，作为一个新版本（v{version + 1}），历史不会被删除。
            <ChangeList changes={changes} label={label} />
          </>
        ),
        confirmText: '恢复',
      });
      if (!ok) return;
    }
    setBusy(true);
    try {
      await api.post(applyUrl, { patch: nestPatch(changes.map((c) => [c.path, c.new])), expect_version: version, note: `恢复到 v${target}`, confirm_live: confirmLive });
      toast.success(`已恢复到 v${target} 的参数，现在是 v${version + 1}`);
    } catch (e) {
      if (e instanceof ApiError && e.code === 'live_bots_affected' && !confirmLive) {
        const names = (e.details?.bots as string[] | undefined) ?? [];
        const again = await confirm({ title: '恢复会立刻影响运行中的实盘 Bot', description: `${names.map((n) => `「${n}」`).join('、')} 正在用真钱交易，恢复后的参数会立刻生效。确定吗？`, confirmText: '确认恢复到实盘', danger: true });
        if (again) await restore(target, true);
        return;
      }
      if (e instanceof ApiError && e.code === 'version_conflict') toast.warning({ title: '刚刚被别处改过', description: '已刷新，请看最新版本再决定要不要恢复' });
      else toast.error({ title: '恢复失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
      await onChanged();
      await load();
    }
  };

  if (error && !items) return <div className="callout callout-bad">{error}</div>;
  if (!items)
    return (
      <Card>
        <div className="ov-skel">
          <Skeleton h={40} />
          <Skeleton h={40} />
        </div>
      </Card>
    );
  if (items.length === 0) return <Card><Empty icon="history" title="还没有历史" description="创建模板和每次应用参数都会在这里留下一个版本。" /></Card>;

  return (
    <Card title={`变更历史 · ${items.length}`} flush>
      <div className="tbl-wrap">
        <table className="tbl hist-tbl">
          <thead>
            <tr>
              <th>版本</th>
              <th>时间</th>
              <th>操作者</th>
              <th>备注</th>
              <th className="num">变更项</th>
              <th aria-label="操作" />
            </tr>
          </thead>
          <tbody>
            {items.map((h, i) => {
              const isOpen = open.has(h.version);
              return (
                <Fragment key={h.version}>
                  <tr tabIndex={0} onClick={() => h.changes.length > 0 && toggle(h.version)} onKeyDown={(e) => (e.key === 'Enter' || e.key === ' ') && h.changes.length > 0 && (e.preventDefault(), toggle(h.version))} style={{ cursor: h.changes.length > 0 ? 'pointer' : 'default' }}>
                    <td>
                      <Badge tone={i === 0 ? 'accent' : 'neutral'}>v{h.version}</Badge>
                    </td>
                    <td className="muted">{fmtTime(h.ts)}</td>
                    <td className="mono-sm muted">{h.actor}</td>
                    <td>{h.note || <span className="muted">—</span>}</td>
                    <td className="num">{h.changes.length || <span className="muted">初始</span>}</td>
                    <td className="c-act" onClick={(e) => e.stopPropagation()}>
                      {i === 0 && h.changes.length > 0 && !readOnly && (
                        <Button size="sm" variant="ghost" icon="undo" loading={busy} onClick={() => void rollback(false)}>
                          回滚
                        </Button>
                      )}
                      {i > 0 && !readOnly && (
                        <Button size="sm" variant="ghost" icon="history" loading={busy} onClick={() => void restore(h.version)}>
                          恢复到此版本
                        </Button>
                      )}
                    </td>
                  </tr>
                  {isOpen && (
                    <tr className="hist-detail">
                      <td colSpan={6}>
                        <ChangeList changes={h.changes} label={label} />
                      </td>
                    </tr>
                  )}
                </Fragment>
              );
            })}
          </tbody>
        </table>
      </div>
    </Card>
  );
}
