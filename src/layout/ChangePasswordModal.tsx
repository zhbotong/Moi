import { useRef, useState } from 'react';
import { api, errorMessage } from '../lib/api';
import { useAuth } from '../lib/auth';
import { Button } from '../ui/Button';
import { Field } from '../ui/Field';
import { Modal } from '../ui/Modal';
import { toast } from '../ui/Toast';
import { Input } from '../ui/controls';

/** 和后端 `MIN_NEW_PASSWORD` 一致；后端才是最终的校验 */
const MIN_LEN = 10;

/** 修改登录口令。改成功后，其它已登录的会话会被后端全部退出，当前这个保留 */
export function ChangePasswordModal({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { passwordChanged } = useAuth();
  const [cur, setCur] = useState('');
  const [next, setNext] = useState('');
  const [again, setAgain] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const curRef = useRef<HTMLInputElement>(null);

  const close = () => {
    setCur('');
    setNext('');
    setAgain('');
    setErr(null);
    onClose();
  };

  const problem = !cur ? '请输入当前口令' : next.length < MIN_LEN ? `新口令至少 ${MIN_LEN} 个字符` : next === cur ? '新口令不能和当前口令一样' : next !== again ? '两次输入的新口令不一致' : null;

  const submit = async () => {
    if (busy) return;
    if (problem) {
      setErr(problem);
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      await api.post('/api/auth/password', { current_password: cur, new_password: next });
      passwordChanged();
      toast.success({ title: '口令已修改', description: '其它已登录的会话都已退出，当前这个保留。' });
      close();
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const onEnter = (e: { key: string }) => e.key === 'Enter' && void submit();

  return (
    <Modal
      open={open}
      onClose={busy ? () => undefined : close}
      dirty={!busy && (cur !== '' || next !== '' || again !== '')}
      title="修改登录口令"
      description="这是登录 Moi 用的口令，和密钥库的口令是两回事。"
      initialFocus={curRef}
      footer={
        <>
          <Button variant="ghost" onClick={close} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" loading={busy} onClick={() => void submit()}>
            修改口令
          </Button>
        </>
      }
    >
      <div className="form-stack">
        <Field label="当前口令">
          <Input value={cur} onChange={setCur} inputRef={curRef} secret icon="key" autoComplete="current-password" aria-label="当前口令" onKeyDown={onEnter} disabled={busy} />
        </Field>
        <Field label="新口令" hint={`至少 ${MIN_LEN} 个字符`}>
          <Input value={next} onChange={setNext} secret icon="key" aria-label="新口令" onKeyDown={onEnter} disabled={busy} />
        </Field>
        <Field label="再输入一次新口令">
          <Input value={again} onChange={setAgain} secret icon="key" aria-label="再输入一次新口令" onKeyDown={onEnter} disabled={busy} />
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
