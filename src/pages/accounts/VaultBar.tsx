import { useRef, useState } from 'react';
import { Icon } from '../../icons';
import { api, ApiError, errorMessage } from '../../lib/api';
import type { VaultSignerRow } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { Tooltip } from '../../ui/Tooltip';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Input } from '../../ui/controls';
import { Badge } from '../../ui/misc';
import type { VaultStatus } from './types';

const MIN_LEN = 12;

export type VaultMode = 'init' | 'unlock';

/** 设置口令（首次）/ 解锁 对话框 */
export function VaultModal({ mode, onClose, onDone }: { mode: VaultMode | null; onClose: () => void; onDone: (v: VaultStatus) => void }) {
  const [pass, setPass] = useState('');
  const [again, setAgain] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const passRef = useRef<HTMLInputElement>(null);
  const init = mode === 'init';

  const close = () => {
    setPass('');
    setAgain('');
    setErr(null);
    onClose();
  };

  const problem = init ? (pass.length < MIN_LEN ? `口令至少 ${MIN_LEN} 个字符` : pass !== again ? '两次输入的口令不一致' : null) : pass.length === 0 ? '请输入口令' : null;

  const submit = async () => {
    if (problem || busy) {
      setErr(problem);
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      const v = await api.post<VaultStatus>(init ? '/api/vault/init' : '/api/vault/unlock', { passphrase: pass });
      toast.success(init ? '密钥库已创建并解锁' : '密钥库已解锁');
      setPass('');
      setAgain('');
      onDone(v);
    } catch (e) {
      setErr(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const onEnter = (e: { key: string }) => e.key === 'Enter' && void submit();

  return (
    <Modal
      open={mode !== null}
      onClose={close}
      initialFocus={passRef}
      width={440}
      title={init ? '设置密钥库口令' : '解锁密钥库'}
      description={init ? '口令用来加密保存交易所的 agent / API 私钥。它不会被保存，忘记后无法找回已保存的密钥。' : '输入口令后，才能校验账户或写入新的密钥。关闭服务或点「锁定」会重新锁上。'}
      footer={
        <>
          <Button variant="ghost" onClick={close}>
            取消
          </Button>
          <Button variant="primary" icon={init ? 'lock' : 'unlock'} loading={busy} onClick={() => void submit()}>
            {init ? '创建并解锁' : '解锁'}
          </Button>
        </>
      }
    >
      <div className="form-stack">
        <Field label="口令" hint={init ? `至少 ${MIN_LEN} 个字符；建议用一段话而不是单词` : undefined}>
          <Input secret inputRef={passRef} size="md" aria-label="口令" value={pass} onChange={setPass} onKeyDown={onEnter} placeholder="输入口令" icon="key" />
        </Field>
        {init && (
          <Field label="再输入一次">
            <Input secret aria-label="再输入一次口令" value={again} onChange={setAgain} onKeyDown={onEnter} placeholder="再输入一次" icon="key" />
          </Field>
        )}
        {err && (
          <p className="form-err" role="alert">
            {err}
          </p>
        )}
      </div>
    </Modal>
  );
}

/** 页面顶部的密钥库状态条 */
export function VaultBar({ vault, onInit, onUnlock, onLocked }: { vault: VaultStatus; onInit: () => void; onUnlock: () => void; onLocked: (v: VaultStatus) => void }) {
  const [busy, setBusy] = useState(false);
  const lock = async (stopBots = false) => {
    setBusy(true);
    try {
      onLocked(await api.post<VaultStatus>(stopBots ? '/api/vault/lock?stop_bots=true' : '/api/vault/lock'));
      toast.success('密钥库已锁定');
    } catch (e) {
      if (e instanceof ApiError && e.code === 'live_bots_running' && !stopBots) {
        // 上锁不会让实盘网关停下（私钥已经交给它）：不能悄悄上锁，要先停
        setBusy(false);
        const ok = await confirm({
          title: '有实盘 Bot 正在运行',
          description: '上锁不会让它们停下——它们已经拿到私钥在下单。要上锁就得先停止它们：会先暂停开仓并平掉真实仓位（最多等 20 秒），再上锁。',
          confirmText: '停止实盘 Bot 并上锁',
          danger: true,
        });
        if (ok) await lock(true);
        return;
      }
      toast.error({ title: '锁定失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
    }
  };

  const signers: VaultSignerRow[] =
    vault.signers && vault.signers.length > 0
      ? vault.signers.filter((s) => s.required)
      : vault.lighter_signer
        ? [{ venue: 'lighter', name: 'Lighter', required: true, state: vault.lighter_signer.state, detail: vault.lighter_signer.detail }]
        : [];

  const signerBadges = signers.map((signer) => {
    if (signer.state === 'loaded') {
      return (
        <Badge key={signer.venue} tone="good" dot>
          {signer.name} 签名库已加载
        </Badge>
      );
    }
    if (signer.state === 'missing') {
      return (
        <Tooltip key={signer.venue} content={signer.detail ?? '加载失败'}>
          <span>
            <Badge tone="warn" dot>
              {signer.name} 签名库加载失败
            </Badge>
          </span>
        </Tooltip>
      );
    }
    return (
      <Tooltip key={signer.venue} content={signer.detail ?? `未配置 ${signer.name} 外部签名库：该交易所账户只做只读校验，不检查 API 私钥能否签名`}>
        <span>
          <Badge tone="neutral">{signer.name} 签名库未配置</Badge>
        </span>
      </Tooltip>
    );
  });

  return (
    <div className={`vault-bar ${vault.unlocked ? 'is-open' : ''}`}>
      <div className="vault-state">
        <span className="vault-icon" aria-hidden="true">
          <Icon name={vault.unlocked ? 'unlock' : 'lock'} size={17} />
        </span>
        <div className="vault-text">
          <div className="vault-title">
            密钥库
            {!vault.initialized ? (
              <Badge tone="warn">未初始化</Badge>
            ) : vault.unlocked ? (
              <Badge tone="good" dot>
                已解锁
              </Badge>
            ) : (
              <Badge tone="neutral">已锁定</Badge>
            )}
          </div>
          <p className="vault-desc">
            {!vault.initialized
              ? '先设置一个口令。私钥会用它加密后保存在本机数据库里，接口永远不会把私钥发回页面。'
              : vault.unlocked
                ? '主密钥只在内存里。校验账户、写入或替换密钥时会用到它；用完建议锁定。'
                : '锁定时仍然可以添加只读账户、查看余额与持仓；校验连接和写入私钥需要先解锁。'}
          </p>
        </div>
      </div>
      <div className="vault-actions">
        {signerBadges}
        {!vault.initialized ? (
          <Button variant="primary" icon="lock" onClick={onInit}>
            设置口令
          </Button>
        ) : vault.unlocked ? (
          <Button icon="lock" loading={busy} onClick={() => void lock(false)}>
            锁定
          </Button>
        ) : (
          <Button variant="primary" icon="unlock" onClick={onUnlock}>
            解锁
          </Button>
        )}
      </div>
    </div>
  );
}
