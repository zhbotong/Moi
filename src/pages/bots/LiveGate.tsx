import { useCallback, useEffect, useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { Button } from '../../ui/Button';
import { Field } from '../../ui/Field';
import { Modal } from '../../ui/Modal';
import { toast } from '../../ui/Toast';
import { Checkbox, Input } from '../../ui/controls';
import { Badge, type BadgeTone, Skeleton } from '../../ui/misc';
import type { Bot, PreflightCheck, PreflightResult } from './types';

const STATUS: Record<PreflightCheck['status'], { label: string; tone: BadgeTone }> = {
  ok: { label: '通过', tone: 'good' },
  warn: { label: '警告', tone: 'warn' },
  fail: { label: '失败', tone: 'bad' },
  skip: { label: '跳过', tone: 'neutral' },
};

/**
 * 进入实盘的门：预检 → 逐条确认风险 → 逐字输入确认语（→ 口令）→ 武装 → 启动。
 * 每一道都由服务端把关（这里只是界面）：登录之后（或拿到了会话 cookie / 登录口令的）任何调用方都能直接调 API，
 * 所以服务端自己检查预检结果、确认语、口令，并发出单次、60 秒有效、绑定配置的 token。
 */
export function LiveGate({ bot, probationUsd, probationRequired = true, onClose, onStarted }: { bot: Bot | null; probationUsd: number | undefined; probationRequired?: boolean; onClose: () => void; onStarted: () => Promise<void> | void }) {
  const [pre, setPre] = useState<PreflightResult | null>(null);
  const [loadErr, setLoadErr] = useState<{ code?: string; message: string } | null>(null);
  const [loading, setLoading] = useState(false);
  const [acks, setAcks] = useState([false, false, false]);
  const [phrase, setPhrase] = useState('');
  const [secret, setSecret] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const id = bot?.id ?? null;
  const runPreflight = useCallback(async () => {
    if (id == null) return;
    setLoading(true);
    setLoadErr(null);
    setPre(null);
    try {
      setPre(await api.post<PreflightResult>(`/api/bots/${id}/live/preflight`, {}));
    } catch (e) {
      setLoadErr({ code: (e as { code?: string }).code, message: errorMessage(e) });
    } finally {
      setLoading(false);
    }
  }, [id]);

  // 打开时预检一次；每次打开都重置确认状态（上一次的勾选 / 确认语不能带过来）
  useEffect(() => {
    if (id == null) return;
    setAcks([false, false, false]);
    setPhrase('');
    setSecret('');
    setErr(null);
    void runPreflight();
  }, [id, runPreflight]);

  if (!bot) return null;
  const allAcked = acks.every(Boolean);
  const phraseOk = pre != null && phrase === pre.confirm_phrase;
  const secretOk = !pre?.secret_required || secret.length > 0;
  const canGo = !!pre?.ok && allAcked && phraseOk && secretOk && !busy;

  const go = async () => {
    if (!pre) return;
    setBusy(true);
    setErr(null);
    try {
      const armed = await api.post<{ live_token: string }>(`/api/bots/${bot.id}/live/arm`, { confirm: phrase, secret: pre.secret_required ? secret : undefined });
      await api.post(`/api/bots/${bot.id}/start`, { live_token: armed.live_token });
      toast.warning({ title: `实盘 Bot「${bot.name}」已启动`, description: '暂停状态：先看信号和对账结果，确认没问题再点「恢复交易」。' });
      setSecret('');
      await onStarted();
      onClose();
    } catch (e) {
      setErr(errorMessage(e));
      // 失败后 token 已作废（单次有效），预检结果也可能变了：重新来过
      setPhrase('');
    } finally {
      setBusy(false);
    }
  };

  const order = { fail: 0, warn: 1, ok: 2, skip: 3 } as const;
  const checks = pre ? [...pre.checks].sort((a, b) => order[a.status] - order[b.status]) : [];
  const counts = { fail: checks.filter((c) => c.status === 'fail').length, warn: checks.filter((c) => c.status === 'warn').length };

  return (
    <Modal
      open
      onClose={() => !busy && onClose()}
      width={720}
      title={
        <span className="lg-title">
          <Badge tone="bad">实盘</Badge> 启动「{bot.name}」
        </span>
      }
      description="这会用保险库里的私钥向 Hyperliquid 和 Lighter 下真单。先预检，再逐条确认，最后逐字输入确认语。"
      footer={
        <>
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="danger" icon="siren" loading={busy} disabled={!canGo} onClick={() => void go()}>
            武装并启动（暂停状态）
          </Button>
        </>
      }
    >
      <div className="lg">
        <div className="callout callout-bad">
          <b>实盘路径从未在真实交易所上跑过。</b>所有测试都用本地 mock 交易所；Lighter 是否接受我们的签名、Hyperliquid 的授权查询格式、订单状态对账等都没有用真实账户验证过。请用你输得起的小额，并盯着它。
        </div>

        <section>
          <div className="lg-hd">
            <b>1 · 预检</b>
            <Button size="sm" variant="ghost" icon="refresh" loading={loading} onClick={() => void runPreflight()}>
              重新预检
            </Button>
          </div>
          {loading && !pre && (
            <div className="ov-skel">
              <Skeleton h={28} />
              <Skeleton h={28} />
              <Skeleton h={28} />
            </div>
          )}
          {loadErr && (
            <div className="callout callout-bad">
              {loadErr.code === 'vault_locked' ? '保险库还锁着：先去「账户管理」解锁。' : loadErr.message}
            </div>
          )}
          {pre && (
            <>
              <p className={pre.ok ? 'lg-sum ok' : 'lg-sum bad'}>
                {pre.ok ? `预检通过${counts.warn ? `（${counts.warn} 项警告，请看一眼）` : ''}` : `预检没有通过：${counts.fail} 项失败，必须先解决`}
              </p>
              <ul className="lg-checks" aria-label="预检结果">
                {checks.map((c, i) => (
                  <li key={`${c.name}-${i}`} className={`lg-${c.status}`}>
                    <Badge tone={STATUS[c.status].tone}>{STATUS[c.status].label}</Badge>
                    <span className="lg-name">{c.name}</span>
                    <span className="lg-detail muted">{c.detail}</span>
                  </li>
                ))}
              </ul>
            </>
          )}
        </section>

        {pre?.ok && (
          <>
            <section>
              <div className="lg-hd">
                <b>2 · 确认风险</b>
              </div>
              <ul className="lg-acks">
                {[
                  '我知道实盘路径从未在真实交易所上跑过，所有验证都是在本地 mock 交易所上做的。',
                  '我知道登录只是第一道门：登录之后（或拿到了会话 / 登录口令的）任何调用方都能调这个 API；Bot 会用保险库里的私钥下真单。',
                  probationRequired
                    ? `我知道 Bot 以暂停状态启动、要我手动恢复交易；试用期内层数 = 1、单笔名义额 ≤ $${probationUsd ?? 25}；停止时默认先平仓。`
                    : '我知道 Bot 以暂停状态启动、要我手动恢复交易；试用期已在配置里关闭，层数和单笔名义额直接按策略模板跑；停止时默认先平仓。',
                ].map((t, i) => (
                  <li key={i}>
                    <label>
                      <Checkbox aria-label={`确认第 ${i + 1} 条`} checked={acks[i]} onChange={(v) => setAcks((a) => a.map((x, j) => (j === i ? v : x)))} />
                      <span>{t}</span>
                    </label>
                  </li>
                ))}
              </ul>
            </section>
            <section>
              <div className="lg-hd">
                <b>3 · 输入确认语</b>
              </div>
              <Field label={<>逐字输入 <code>{pre.confirm_phrase}</code></>} error={phrase !== '' && !phraseOk ? '和确认语不一致（区分大小写，不能有多余的空格）' : undefined}>
                <Input mono aria-label="确认语" value={phrase} onChange={setPhrase} disabled={!allAcked} placeholder={pre.confirm_phrase} />
              </Field>
              {pre.secret_required && (
                <Field label="进入实盘口令" hint="配置文件里设置了口令（live_start_secret_hash）：这是唯一能挡住本机其它进程直接调 API 启动实盘的东西">
                  <Input secret aria-label="进入实盘口令" value={secret} onChange={setSecret} disabled={!allAcked} />
                </Field>
              )}
            </section>
          </>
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
