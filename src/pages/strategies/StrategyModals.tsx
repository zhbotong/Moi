import { useEffect, useRef, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { Select } from '../../ui/Select';
import { toast } from '../../ui/Toast';
import { Input } from '../../ui/controls';
import { STRATEGY_KIND_LABEL, type Strategy, type StrategyKind } from './types';

/** 新建模板：从起步默认值，或复制一个已有模板的参数 */
export function CreateModal({ open, copyFrom, strategies, onClose, onCreated }: { open: boolean; copyFrom: number | null; strategies: Strategy[]; onClose: () => void; onCreated: (id: number) => Promise<void> | void }) {
  const [name, setName] = useState('');
  const [note, setNote] = useState('');
  const [from, setFrom] = useState('0');
  const [kind, setKind] = useState<StrategyKind>('spread');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  // 页面每几秒会刷新一次模板列表（新数组）：表单只能在“打开”时初始化，不能跟着列表重置，否则正在输入的内容会被清掉
  const latest = useRef(strategies);
  latest.current = strategies;

  useEffect(() => {
    if (!open) return;
    setErr(null);
    setNote('');
    setFrom(String(copyFrom ?? 0));
    const src = latest.current.find((s) => s.id === copyFrom);
    setName(src ? `${src.name} 副本` : '');
    setKind(src?.kind ?? 'spread');
  }, [open, copyFrom]);

  const submit = async () => {
    setBusy(true);
    setErr(null);
    try {
      const r = await api.post<Strategy>('/api/strategies', { name, note, copy_from: from === '0' ? null : Number(from), kind });
      toast.success(`已创建「${r.name}」`);
      await onCreated(r.id);
      onClose();
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={() => !busy && onClose()}
      width={460}
      title="新建策略模板"
      description="模板就是一整套参数：信号、成本、平仓、执行、守护。可以复制、热更新、回滚。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" icon="plus" loading={busy} disabled={name.trim() === ''} onClick={() => void submit()}>
            创建
          </Button>
        </>
      }
    >
      <div className="form-stack">
        <Field label="策略类型" required hint="创建后不能修改类型">
          <Select<StrategyKind> aria-label="策略类型" value={kind} onChange={setKind} options={(Object.keys(STRATEGY_KIND_LABEL) as StrategyKind[]).map((value) => ({ value, label: STRATEGY_KIND_LABEL[value] }))} />
        </Field>
        <Field label="名称" required>
          <Input aria-label="名称" value={name} onChange={setName} placeholder="例如：美股基础" autoFocus />
        </Field>
        <Field label="参数来源" hint="复制会带上那个模板当前的全部参数，之后两边各改各的">
          <Select<string>
            aria-label="参数来源"
            value={from}
            onChange={(value) => { setFrom(value); setKind(latest.current.find((s) => String(s.id) === value)?.kind ?? 'spread'); }}
            options={[{ value: '0', label: '起步默认值（出厂参数）' }, ...strategies.filter((s) => !s.archived).map((s) => ({ value: String(s.id), label: `复制「${s.name}」（v${s.version}）` }))]}
          />
        </Field>
        <Field label="备注（可选）">
          <Input aria-label="备注" value={note} onChange={setNote} />
        </Field>
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Modal>
  );
}

/** 改名 / 备注（不产生新版本） */
export function MetaModal({ strategy, onClose, onSaved }: { strategy: Strategy | null; onClose: () => void; onSaved: () => Promise<void> | void }) {
  const [shown, setShown] = useState<Strategy | null>(strategy);
  const [name, setName] = useState('');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  // 同上：只在“打开 / 换了目标模板”时初始化表单，列表刷新带来的新对象不能重置输入
  const latest = useRef(strategy);
  latest.current = strategy;
  const id = strategy?.id ?? null;
  useEffect(() => {
    const s = latest.current;
    if (id != null && s) {
      setShown(s);
      setName(s.name);
      setNote(s.note);
      setErr(null);
    }
  }, [id]);

  const submit = async () => {
    if (!shown) return;
    setBusy(true);
    setErr(null);
    try {
      await api.patch(`/api/strategies/${shown.id}`, { name, note });
      toast.success('已保存');
      await onSaved();
      onClose();
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      open={strategy != null}
      onClose={() => !busy && onClose()}
      width={440}
      title="名称与备注"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" loading={busy} disabled={name.trim() === ''} onClick={() => void submit()}>
            保存
          </Button>
        </>
      }
    >
      <div className="form-stack">
        <Field label="名称" required>
          <Input aria-label="名称" value={name} onChange={setName} autoFocus />
        </Field>
        <Field label="备注">
          <Input aria-label="备注" value={note} onChange={setNote} />
        </Field>
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Modal>
  );
}
