import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { api, ApiError, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Icon } from '../../icons';
import { Checkbox, Input, Segmented } from '../../ui/controls';
import { Badge, Card } from '../../ui/misc';
import { Tooltip } from '../../ui/Tooltip';
import { Term } from '../../ui/Term';
import { getDraft, setDraftFor } from './drafts';
import { GROUP_HINT, getPath, nestPatch, type Change, type Preview, type SchemaField, type SchemaGroup } from './types';

/** 参数在输入框里的文本形式。浮点数用 JS 默认的最短表示（0.005 / 7200 / 1.5），不补多余的 0 */
const show = (v: unknown): string => (typeof v === 'number' ? String(v) : String(v ?? ''));

/** 解析输入框文本：只接受普通十进制数（不接受 `1e3`、`0x10`、空串） */
function parseNum(t: string): number | null {
  const s = t.trim();
  if (!/^[+-]?(\d+\.?\d*|\.\d+)$/.test(s)) return null;
  const n = Number(s);
  return Number.isFinite(n) ? n : null;
}

/** 这个文本值是不是等于参数的默认值（数值按数比较，选项按文本比较）。没有默认值的参数一律算“是默认” */
function isDefault(f: SchemaField, text: string): boolean {
  if (f.default == null) return true;
  return f.choices ? text === String(f.default) : parseNum(text) === f.default;
}

/** 折叠的分组（记在这个浏览器里；localStorage 不可用就当全部展开） */
const COLLAPSE_KEY = 'moi.pe.collapsed';
function loadCollapsed(): Set<string> {
  try {
    const v = JSON.parse(localStorage.getItem(COLLAPSE_KEY) ?? '[]');
    return new Set(Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : []);
  } catch {
    return new Set();
  }
}
function saveCollapsed(s: Set<string>) {
  try {
    localStorage.setItem(COLLAPSE_KEY, JSON.stringify([...s]));
  } catch {
    /* 记不住折叠状态而已 */
  }
}

/** 本地校验（后端会再校验一遍，这里只是让人在点“预览”之前就看到红框） */
function validate(f: SchemaField, text: string): string | null {
  if (f.choices) return f.choices.includes(text) ? null : `只能是 ${f.choices.join(' / ')}`;
  const n = parseNum(text);
  if (n == null) return '请输入数字';
  if (f.int && !Number.isInteger(n)) return '必须是整数';
  if (n < f.min || n > f.max) return `范围 ${f.min} – ${f.max}`;
  return null;
}

/** 文本输入的数值框（不用原生 number 输入）：编辑的是原始文本，解析与校验由调用方做 */
function NumInput({ text, onChange, invalid, label, disabled }: { text: string; onChange: (t: string) => void; invalid: boolean; label: string; disabled?: boolean }) {
  return <Input mono size="sm" aria-label={label} value={text} onChange={onChange} invalid={invalid} disabled={disabled} className="pe-input" />;
}

function ParamRow({ f, current, draft, onDraft, disabled }: { f: SchemaField; current: unknown; draft: string | undefined; onDraft: (path: string, text: string) => void; disabled: boolean }) {
  const text = draft ?? show(current);
  const custom = !isDefault(f, text);
  const err = draft === undefined ? null : validate(f, draft);
  const changed = draft !== undefined;
  return (
    <div className={`pe-row${changed ? ' is-changed' : ''}${custom ? ' is-custom' : ''}`}>
      <div className="pe-name">
        <div className="pe-label">{f.label}</div>
        <div className="pe-key mono-sm muted">{f.path.replace(/^(strategy|trade)\./, '')}</div>
        {f.default != null && (
          <div className="pe-def muted">
            默认 <span className="mono-sm">{show(f.default)}{f.unit && !f.choices ? ` ${f.unit}` : ''}</span>
            {custom && (
              <>
                <Badge tone="info">与默认不同</Badge>
                {!disabled && (
                  <button type="button" className="pe-reset" aria-label={`${f.label} 恢复默认值 ${show(f.default)}`} onClick={() => onDraft(f.path, show(f.default))}>
                    恢复默认
                  </button>
                )}
              </>
            )}
          </div>
        )}
      </div>
      <div className="pe-ctl">
        {f.choices ? (
          <Segmented<string> size="sm" aria-label={f.label} value={text} onChange={(v) => onDraft(f.path, v)} options={f.choices.map((c) => ({ value: c, label: c }))} />
        ) : (
          <NumInput text={text} onChange={(t) => onDraft(f.path, t)} invalid={err != null} label={f.label} disabled={disabled} />
        )}
        {f.unit && !f.choices && <span className="pe-unit muted">{f.unit === 'bp' ? <Term k="bp">bp</Term> : f.unit}</span>}
      </div>
      <div className="pe-meta">
        {err ? (
          <span className="pe-err">{err}</span>
        ) : (
          <>
            {!f.choices && (
              <span className="muted pe-range">
                {f.min} – {f.max}
                {f.int ? ' · 整数' : ''}
              </span>
            )}
            <Tooltip content={f.hot ? '应用后立刻推给正在运行的监控 / Bot' : '改了要重建估计器状态：存进模板，下次启动监控 / Bot 时才生效'}>
              <span>
                <Badge tone={f.hot ? 'good' : 'warn'}>{f.hot ? '热更新' : '需重启'}</Badge>
              </span>
            </Tooltip>
          </>
        )}
      </div>
    </div>
  );
}

/** 参数编辑器编辑的对象：策略模板或全局风控——两者共用同一个编辑器，只是接口和版本不同 */
export interface EditorTarget {
  /** 弹窗标题里的名字，例如「美股基础」「全局风控」 */
  name: string;
  version: number;
  /** 完整参数（按 `fields[].path` 取值） */
  params: unknown;
  readOnly?: boolean;
  readOnlyNote?: string;
  previewUrl: string;
  applyUrl: string;
}

export function ParamsEditor({ target, draftKey, fields, groups, onApplied, footnote }: { target: EditorTarget; /** 草稿存哪儿（见 `drafts.ts`）：同一个 key 的改动在切标签 / 换模板再换回来之后还在 */ draftKey: string; fields: SchemaField[]; groups: SchemaGroup[]; onApplied: () => Promise<void> | void; footnote?: ReactNode }) {
  /** 只存“和当前值不同”的字段的原始文本（路径 → 文本）。同步到外面的草稿仓库，组件卸载也不丢 */
  const [draft, setDraft] = useState<Record<string, string>>(() => ({ ...getDraft(draftKey) }));
  const lastKey = useRef(draftKey);
  useEffect(() => {
    // 换了编辑对象（没卸载组件）：把新对象的草稿取出来
    if (lastKey.current !== draftKey) {
      lastKey.current = draftKey;
      setDraft({ ...getDraft(draftKey) });
    }
  }, [draftKey]);
  useEffect(() => {
    if (lastKey.current === draftKey) setDraftFor(draftKey, draft);
  }, [draftKey, draft]);
  const [serverErrors, setServerErrors] = useState<string[]>([]);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const label = useMemo(() => new Map(fields.map((f) => [f.path, f.label])), [fields]);
  const byPath = useMemo(() => new Map(fields.map((f) => [f.path, f])), [fields]);
  const archived = target.readOnly ?? false;
  const [q, setQ] = useState('');
  const [onlyCustom, setOnlyCustom] = useState(false);
  const [collapsed, setCollapsed] = useState(loadCollapsed);
  const toggleGroup = (id: string) =>
    setCollapsed((c) => {
      const n = new Set(c);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      saveCollapsed(n);
      return n;
    });

  const setField = (path: string, text: string) => {
    const f = byPath.get(path);
    if (!f) return;
    const cur = getPath(target.params, path);
    // 改回当前值 = 没有改：从草稿里去掉，避免“已修改 1 项”但其实什么都没变
    const same = f.choices ? text === cur : parseNum(text) === cur;
    setDraft((d) => {
      const n = { ...d };
      if (same) delete n[path];
      else n[path] = text;
      return n;
    });
    setServerErrors([]);
  };

  // 草稿里可能有当前参数表里没有的路径（参数表还没加载出来、或者版本换了字段）：不认识的不校验、不提交，更不能让页面崩
  const entries = Object.entries(draft).filter(([p]) => byPath.has(p));
  const invalid = entries.filter(([p, t]) => validate(byPath.get(p)!, t) != null).length;
  const patch = () => nestPatch(entries.map(([p, t]) => [p, byPath.get(p)!.choices ? t : (parseNum(t) as number)]));

  const doPreview = async () => {
    setBusy(true);
    setServerErrors([]);
    try {
      const r = await api.post<Partial<Preview> & { changes: Change[] }>(target.previewUrl, { patch: patch() });
      setPreview({ version: r.version ?? target.version, changes: r.changes, needs_restart: r.needs_restart ?? [] });
    } catch (e) {
      const errs = e instanceof ApiError ? (e.details?.errors as string[] | undefined) : undefined;
      setServerErrors(errs ?? [errorMessage(e)]);
    } finally {
      setBusy(false);
    }
  };

  const doApply = async (confirmLive = false) => {
    setBusy(true);
    try {
      const r = await api.post<{ needs_restart?: string[]; strategy?: { version: number }; risk?: { version: number } }>(target.applyUrl, { patch: patch(), expect_version: target.version, note, confirm_live: confirmLive });
      const restart = r.needs_restart ?? [];
      toast.success({
        title: `已应用，版本 v${r.strategy?.version ?? r.risk?.version ?? target.version + 1}`,
        description: restart.length ? `${restart.map((p) => label.get(p) ?? p).join('、')} 需要重启监控 / Bot 后才生效` : '已推给正在运行的监控和 Bot',
      });
      setPreview(null);
      setNote('');
      setDraft({});
      await onApplied();
    } catch (e) {
      if (e instanceof ApiError && e.code === 'live_bots_affected' && !confirmLive) {
        // 这个改动会立刻推给正在运行的实盘 Bot：必须显式确认
        const names = (e.details?.bots as string[] | undefined) ?? [];
        setBusy(false);
        const ok = await confirm({
          title: '这个改动会立刻影响运行中的实盘 Bot',
          description: `${names.map((n) => `「${n}」`).join('、')} 正在用真钱交易，应用后新参数 / 新限额会立刻生效（热更新），不需要重启。确定要应用吗？`,
          confirmText: '确认应用到实盘',
          danger: true,
        });
        if (ok) await doApply(true);
        return;
      }
      if (e instanceof ApiError && e.code === 'version_conflict') {
        toast.warning({ title: '刚刚被别处改过', description: `现在是 v${(e.details?.current_version as number) ?? '?'}，已刷新，请在最新版本上重新修改` });
        setPreview(null);
        setDraft({});
        await onApplied();
      } else {
        const errs = e instanceof ApiError ? (e.details?.errors as string[] | undefined) : undefined;
        setPreview(null);
        setServerErrors(errs ?? [errorMessage(e)]);
      }
    } finally {
      setBusy(false);
    }
  };

  // 当前显示的值：有草稿用草稿，没有用已应用的值
  const textOf = (f: SchemaField) => draft[f.path] ?? show(getPath(target.params, f.path));
  const visible = fields.filter((f) => !f.hidden);
  const customCount = visible.filter((f) => !isDefault(f, textOf(f))).length;
  const needle = q.trim().toLowerCase();
  const filtering = needle !== '' || onlyCustom;
  const matches = (f: SchemaField) => (!needle || `${f.label} ${f.path} ${f.unit}`.toLowerCase().includes(needle)) && (!onlyCustom || !isDefault(f, textOf(f)));
  const shown = groups.filter((g) => visible.some((f) => f.group === g.id));

  return (
    <div className="pe">
      {archived && <div className="callout callout-warn">{target.readOnlyNote ?? '参数只读。'}</div>}
      <div className="pe-tools" role="search">
        <Input icon="search" clearable aria-label="搜索参数" placeholder="搜索参数名、路径或单位…" value={q} onChange={setQ} className="pe-search" />
        <label className="pe-only">
          <Checkbox aria-label="只看与默认不同的参数" checked={onlyCustom} onChange={setOnlyCustom} />
          <span>只看与默认不同的（{customCount}）</span>
        </label>
      </div>
      {filtering && visible.filter(matches).length === 0 && <p className="muted pe-none">没有符合条件的参数。</p>}
      {shown.map((g) => {
        const all = visible.filter((f) => f.group === g.id);
        const list = filtering ? all.filter(matches) : all;
        // 过滤时只留有匹配的分组，并且一律展开；平时按记住的折叠状态
        if (filtering && list.length === 0) return null;
        const open = filtering || !collapsed.has(g.id);
        const diff = all.filter((f) => !isDefault(f, textOf(f))).length;
        return (
          <Card
            key={g.id}
            title={
              <button type="button" className="pe-gh" aria-expanded={open} disabled={filtering} onClick={() => toggleGroup(g.id)}>
                <Icon name={open ? 'chevronDown' : 'chevronRight'} size={15} />
                {g.label}
                <span className="muted pe-count">
                  {all.length} 项{diff > 0 ? ` · ${diff} 项与默认不同` : ''}
                </span>
              </button>
            }
            extra={open ? <span className="muted pe-hint">{GROUP_HINT[g.id]}</span> : undefined}
            flush
          >
            {open && (
              <div className="pe-grid">
                {list.map((f) => (
                  <ParamRow key={f.path} f={f} current={getPath(target.params, f.path)} draft={draft[f.path]} onDraft={setField} disabled={archived} />
                ))}
              </div>
            )}
          </Card>
        );
      })}
      {footnote && <p className="muted pe-foot">{footnote}</p>}

      {entries.length > 0 && (
        <div className="pe-bar" role="region" aria-label="待应用的修改">
          <div className="pe-bar-text">
            已修改 <b>{entries.length}</b> 项{invalid > 0 && <span className="pe-err"> · {invalid} 项不合法</span>}
          </div>
          {serverErrors.length > 0 && (
            <ul className="pe-errs" role="alert">
              {serverErrors.map((m) => (
                <li key={m}>{m}</li>
              ))}
            </ul>
          )}
          <div className="pe-bar-btns">
            <Button variant="ghost" onClick={() => (setDraft({}), setServerErrors([]))} disabled={busy}>
              还原
            </Button>
            <Button variant="primary" icon="check" loading={busy} disabled={invalid > 0} onClick={() => void doPreview()}>
              预览并应用
            </Button>
          </div>
        </div>
      )}

      <Modal
        open={preview != null}
        onClose={() => !busy && setPreview(null)}
        width={560}
        title={`应用到「${target.name}」`}
        description={`当前是 v${target.version}，应用后成为 v${target.version + 1}。`}
        footer={
          <>
            <Button variant="ghost" onClick={() => setPreview(null)} disabled={busy}>
              取消
            </Button>
            <Button variant="primary" loading={busy} onClick={() => void doApply()}>
              应用
            </Button>
          </>
        }
      >
        {preview && (
          <div className="form-stack">
            <ChangeList changes={preview.changes} label={label} restart={preview.needs_restart} />
            {preview.needs_restart.length > 0 && <div className="callout callout-warn">标「需重启」的参数会存进模板，但正在运行的监控 / Bot 要重启后才用上它们。</div>}
            <Field label="备注（可选）" hint="写进变更历史，方便以后回头看为什么改">
              <Input aria-label="备注" value={note} onChange={setNote} placeholder="例如：把单层规模调小，先观察一周" />
            </Field>
          </div>
        )}
      </Modal>
    </div>
  );
}

/** 变更清单：中文名、旧值 → 新值，需重启的带标记 */
export function ChangeList({ changes, label, restart = [] }: { changes: Change[]; label: Map<string, string>; restart?: string[] }) {
  return (
    <ul className="chg">
      {changes.map((c) => (
        <li key={c.path}>
          <span className="chg-name">
            {label.get(c.path) ?? c.path}
            {restart.includes(c.path) && (
              <Badge tone="warn" className="chg-badge">
                需重启
              </Badge>
            )}
          </span>
          <span className="chg-val mono-sm">
            <span className="muted">{show(c.old)}</span> → <b>{show(c.new)}</b>
          </span>
        </li>
      ))}
    </ul>
  );
}
