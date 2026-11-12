import { useMemo, useState } from 'react';
import { Icon } from '../../icons';
import { cn } from '../../lib/cn';
import { fmtTime, shortAddr } from '../../lib/format';
import { Button, IconButton } from '../../ui/Button';
import { Dropdown } from '../../ui/Dropdown';
import { Switch, Input, Segmented } from '../../ui/controls';
import { Badge, Card, Empty } from '../../ui/misc';
import { EXCHANGE_NAME, accountRef, slotLabel, type Account, type ExchangeId } from './types';

interface Props {
  accounts: Account[];
  verifying: Set<number>;
  onOpen: (a: Account) => void;
  onAdd: () => void;
  onEdit: (a: Account) => void;
  onVerify: (a: Account) => void;
  onDelete: (a: Account) => void;
  onToggle: (a: Account, enabled: boolean) => void;
}

function StatusCell({ a, busy }: { a: Account; busy: boolean }) {
  if (busy) return <Badge tone="info">校验中…</Badge>;
  const c = a.last_check;
  if (!c) return <Badge tone="neutral">未校验</Badge>;
  const warn = c.checks.some((x) => x.status === 'warn');
  return (
    <span className="status-cell">
      {!c.ok ? (
        <Badge tone="bad" dot>
          异常
        </Badge>
      ) : warn ? (
        <Badge tone="warn" dot>
          有提示
        </Badge>
      ) : (
        <Badge tone="good" dot>
          正常
        </Badge>
      )}
      <span className="muted status-time">{fmtTime(c.at)}</span>
    </span>
  );
}

export function AccountsTable({ accounts, verifying, onOpen, onAdd, onEdit, onVerify, onDelete, onToggle }: Props) {
  const [q, setQ] = useState('');
  const [ex, setEx] = useState<'all' | ExchangeId>('all');

  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    return accounts.filter((a) => (ex === 'all' || a.exchange === ex) && (!s || `${a.label} ${a.notes} ${accountRef(a)} ${a.network}`.toLowerCase().includes(s)));
  }, [accounts, q, ex]);

  return (
    <Card
      title={`交易所账户 · ${accounts.length}`}
      flush
      extra={
        <>
          <Input icon="search" size="sm" clearable value={q} onChange={setQ} placeholder="搜索名称 / 地址" aria-label="搜索账户" className="rank-search" />
          <Segmented<'all' | ExchangeId>
            size="sm"
            aria-label="按交易所筛选"
            value={ex}
            onChange={setEx}
            options={[
              { value: 'all', label: '全部' },
              { value: 'hyperliquid', label: 'Hyperliquid' },
              { value: 'lighter', label: 'Lighter' },
            ]}
          />
        </>
      }
    >
      {accounts.length === 0 ? (
        <Empty
          icon="wallet"
          title="还没有交易所账户"
          description="添加 Hyperliquid 或 Lighter 的账户，保存它们的 agent / API 私钥，并校验连接是否可用。"
          actions={
            <Button variant="primary" icon="plus" onClick={onAdd}>
              添加账户
            </Button>
          }
        />
      ) : rows.length === 0 ? (
        <Empty
          icon="search"
          title="没有匹配的账户"
          actions={
            <Button
              onClick={() => {
                setQ('');
                setEx('all');
              }}
            >
              清除筛选
            </Button>
          }
        />
      ) : (
        <div className="tbl-wrap">
          <table className="tbl acct-tbl">
            <thead>
              <tr>
                <th>账户</th>
                <th>交易所</th>
                <th>网络</th>
                <th>标识</th>
                <th>密钥</th>
                <th>连接状态</th>
                <th>启用</th>
                <th aria-label="操作" />
              </tr>
            </thead>
            <tbody>
              {rows.map((a) => (
                <tr
                  key={a.id}
                  tabIndex={0}
                  className={cn(!a.enabled && 'is-off')}
                  onClick={() => onOpen(a)}
                  onKeyDown={(e) => {
                    if (e.target === e.currentTarget && (e.key === 'Enter' || e.key === ' ')) {
                      e.preventDefault();
                      onOpen(a);
                    }
                  }}
                >
                  <td>
                    <div className="acct-name">{a.label}</div>
                    {a.notes && <div className="acct-note muted">{a.notes}</div>}
                  </td>
                  <td>
                    <Badge tone="neutral">{EXCHANGE_NAME[a.exchange]}</Badge>
                  </td>
                  <td className="muted">{a.network}</td>
                  <td>
                    <code className="mono-sm">{a.exchange === 'hyperliquid' ? shortAddr(a.params.address) : accountRef(a)}</code>
                    {a.exchange === 'hyperliquid' && a.params.dex && <span className="muted"> · {a.params.dex}</span>}
                  </td>
                  <td>
                    {a.keys.length === 0 ? (
                      <span className="muted">只读</span>
                    ) : (
                      <span className="key-chips">
                        {a.keys.map((k) => (
                          <span key={k.slot} className="key-chip">
                            <Icon name="key" size={12} />
                            <span className="key-chip-name">{slotLabel(k.slot)}</span>
                          </span>
                        ))}
                      </span>
                    )}
                  </td>
                  <td>
                    <StatusCell a={a} busy={verifying.has(a.id)} />
                  </td>
                  <td onClick={(e) => e.stopPropagation()}>
                    <Switch aria-label={`${a.enabled ? '停用' : '启用'} ${a.label}`} checked={a.enabled} onChange={(v) => onToggle(a, v)} />
                  </td>
                  <td className="c-act" onClick={(e) => e.stopPropagation()}>
                    <Dropdown
                      trigger={<IconButton icon="more" label={`${a.label} 的操作`} size="sm" />}
                      items={[
                        { key: 'view', label: '查看概览', icon: 'eye', onSelect: () => onOpen(a) },
                        { key: 'verify', label: '校验连接', icon: 'checkCircle', onSelect: () => onVerify(a) },
                        { key: 'edit', label: '编辑', icon: 'pencil', onSelect: () => onEdit(a) },
                        { type: 'separator', key: 's' },
                        { key: 'del', label: '删除', icon: 'trash', danger: true, onSelect: () => onDelete(a) },
                      ]}
                    />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}
