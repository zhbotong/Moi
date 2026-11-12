import { useCallback, useMemo, useState } from 'react';
import { api, errorMessage } from '../lib/api';
import { PageHeader } from '../layout/PageContainer';
import { BackendDown } from '../ui/BackendDown';
import { Button } from '../ui/Button';
import { toast } from '../ui/Toast';
import { confirm } from '../ui/confirm';
import { Card, Empty, Skeleton } from '../ui/misc';
import { AccountDetail } from './accounts/AccountDetail';
import { AccountForm } from './accounts/AccountForm';
import { AccountsTable } from './accounts/AccountsTable';
import { AuditCard } from './accounts/AuditCard';
import { VaultBar, VaultModal, type VaultMode } from './accounts/VaultBar';
import type { Account } from './accounts/types';
import { useAccountsData } from './accounts/useAccountsData';

interface VerifyResp {
  ok: boolean;
  account: Account;
}

/** 账户管理：交易所 API 凭证的增删改查、连接校验与实时概览。密钥由后端加密保存，页面永远拿不到明文。 */
export default function Accounts() {
  const { phase, error, vault, setVault, accounts, presets, reload, replaceAccount } = useAccountsData();
  const [vaultMode, setVaultMode] = useState<VaultMode | null>(null);
  const [formOpen, setFormOpen] = useState(false);
  const [editing, setEditing] = useState<Account | null>(null);
  const [detailId, setDetailId] = useState<number | null>(null);
  const [verifying, setVerifying] = useState<Set<number>>(new Set());
  const [auditTick, setAuditTick] = useState(0);
  const bump = () => setAuditTick((t) => t + 1);

  const detail = useMemo(() => accounts.find((a) => a.id === detailId) ?? null, [accounts, detailId]);

  const askUnlock = useCallback(() => {
    if (!vault) return;
    setVaultMode(vault.initialized ? 'unlock' : 'init');
  }, [vault]);

  const openCreate = () => {
    setEditing(null);
    setFormOpen(true);
  };
  const openEdit = (a: Account) => {
    setEditing(a);
    setFormOpen(true);
  };

  const verify = async (a: Account) => {
    if (!vault?.unlocked) {
      toast.warning({ title: '需要先解锁密钥库', description: '校验要读取已保存的私钥。' });
      askUnlock();
      return;
    }
    setVerifying((s) => new Set(s).add(a.id));
    try {
      const r = await api.post<VerifyResp>(`/api/accounts/${a.id}/verify`);
      replaceAccount(r.account);
      setDetailId(a.id);
      if (r.ok) toast.success({ title: `「${a.label}」校验通过`, description: '各项检查的结果见右侧详情。' });
      else toast.error({ title: `「${a.label}」校验未通过`, description: '见右侧详情里标红的检查项。' });
    } catch (e) {
      toast.error({ title: '校验失败', description: errorMessage(e) });
    } finally {
      setVerifying((s) => {
        const n = new Set(s);
        n.delete(a.id);
        return n;
      });
      bump();
    }
  };

  const toggle = async (a: Account, enabled: boolean) => {
    try {
      replaceAccount(await api.patch<Account>(`/api/accounts/${a.id}`, { enabled }));
      bump();
    } catch (e) {
      toast.error({ title: '修改失败', description: errorMessage(e) });
    }
  };

  const remove = async (a: Account) => {
    const ok = await confirm({
      title: `删除「${a.label}」？`,
      description: `${a.keys.length ? `已加密保存的 ${a.keys.length} 把密钥会一并删除，无法恢复。` : '这个账户没有保存密钥。'}交易所那边的 API key / agent 授权不会被撤销，需要你自己去交易所处理。`,
      confirmText: '删除',
      danger: true,
    });
    if (!ok) return;
    try {
      await api.delete(`/api/accounts/${a.id}`);
      toast.success(`已删除「${a.label}」`);
      if (detailId === a.id) setDetailId(null);
      await reload();
    } catch (e) {
      toast.error({ title: '删除失败', description: errorMessage(e) });
    }
    bump();
  };

  const header = (
    <PageHeader
      title="账户管理"
      description="管理交易所 API 凭证：私钥加密保存在本机数据库，页面和接口都拿不到明文，只有解锁密钥库后才能校验和使用。这里加的账户会自动为「市场目录」派生数据源；只想跑纸面 Bot 的话不需要私钥——加一个只读账户（不填私钥）就够了。"
      actions={
        phase === 'ready' && (
          <Button variant="primary" icon="plus" onClick={openCreate}>
            添加账户
          </Button>
        )
      }
    />
  );

  if (phase === 'loading') {
    return (
      <>
        {header}
        <Card>
          <div className="ov-skel">
            <Skeleton h={54} />
            <Skeleton h={54} />
            <Skeleton h={54} />
          </div>
        </Card>
      </>
    );
  }

  if (phase === 'down' || !vault) {
    return (
      <>
        {header}
        <Card>
          {phase === 'down' ? (
            <BackendDown what="账户管理" onRetry={() => void reload()} />
          ) : (
            <Empty
              icon="plug"
              title="加载失败"
              description={error}
              actions={
                <Button icon="refresh" onClick={() => void reload()}>
                  重试
                </Button>
              }
            />
          )}
        </Card>
      </>
    );
  }

  return (
    <>
      {header}
      <div className="acct-stack">
        {error && <p className="form-err">{error}</p>}
        <VaultBar vault={vault} onInit={() => setVaultMode('init')} onUnlock={() => setVaultMode('unlock')} onLocked={(v) => (setVault(v), bump())} />
        <AccountsTable accounts={accounts} verifying={verifying} onOpen={(a) => setDetailId(a.id)} onAdd={openCreate} onEdit={openEdit} onVerify={(a) => void verify(a)} onDelete={(a) => void remove(a)} onToggle={(a, v) => void toggle(a, v)} />
        <AuditCard tick={auditTick} />
      </div>

      <VaultModal
        mode={vaultMode}
        onClose={() => setVaultMode(null)}
        onDone={(v) => {
          setVault(v);
          setVaultMode(null);
          bump();
        }}
      />
      <AccountForm
        open={formOpen}
        account={editing}
        presets={presets}
        vault={vault}
        onClose={() => setFormOpen(false)}
        onNeedUnlock={askUnlock}
        onSaved={(a) => {
          setFormOpen(false);
          void reload();
          setDetailId(a.id);
          bump();
        }}
      />
      <AccountDetail
        account={detail}
        open={detail !== null}
        unlocked={vault.unlocked}
        verifying={detail ? verifying.has(detail.id) : false}
        onClose={() => setDetailId(null)}
        onVerify={(a) => void verify(a)}
        onEdit={(a) => {
          setDetailId(null);
          openEdit(a);
        }}
      />
    </>
  );
}
