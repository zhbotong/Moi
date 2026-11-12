import { useCallback, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { api, errorMessage } from '../../lib/api';
import { fmtTime, fmtUsd } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { Button } from '../../ui/Button';
import { Tooltip } from '../../ui/Tooltip';
import { Badge, Card, Empty, Skeleton } from '../../ui/misc';
import { EXCHANGE_NAME, type Account, type Overview } from '../accounts/types';

interface Row {
  account: Account;
  /** `null` = 这个账户的概览没取到（`error` 里有原因） */
  ov: Overview | null;
  error: string | null;
}

/**
 * 交易所账户的实时权益 / 保证金 / 持仓（只读，不需要解锁密钥库）。每个账户一次交易所请求，所以 60 秒才刷一次。
 * 取不到的账户明说原因，不让它悄悄消失。
 */
export function AccountsCard() {
  const navigate = useNavigate();
  const [rows, setRows] = useState<Row[] | null>(null);
  const [none, setNone] = useState(false);
  const [busy, setBusy] = useState(false);
  /** 账户列表都没取到：已经有数据就保持上一次的样子，从没成功过就明说（不能让骨架屏永远转） */
  const [loadError, setLoadError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setBusy(true);
    try {
      const { accounts } = await api.get<{ accounts: Account[] }>('/api/accounts');
      const enabled = accounts.filter((a) => a.enabled);
      setNone(enabled.length === 0);
      const res = await Promise.all(
        enabled.map(async (account): Promise<Row> => {
          try {
            return { account, ov: await api.get<Overview>(`/api/accounts/${account.id}/overview`), error: null };
          } catch (e) {
            return { account, ov: null, error: e instanceof Error ? e.message : '没取到' };
          }
        }),
      );
      setRows(res);
      setLoadError(null);
    } catch (e) {
      setLoadError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  }, []);
  usePolling(load, 60_000);

  const total = useMemo(() => (rows ?? []).reduce((a, r) => a + (r.ov?.equity_usd ?? 0), 0), [rows]);
  const failed = (rows ?? []).filter((r) => !r.ov || r.ov.errors.length > 0).length;

  return (
    <Card
      title="交易所账户"
      flush
      extra={
        <>
          {rows && rows.length > 0 && <span className="muted ov-acc-total">合计权益 {fmtUsd(total, 0)}{failed > 0 ? `（${failed} 个账户没取全）` : ''}</span>}
          <Button size="sm" variant="ghost" icon="refresh" loading={busy} onClick={() => void load()}>
            刷新
          </Button>
        </>
      }
    >
      {rows == null && loadError ? (
        <Empty icon="wallet" title="账户列表没取到" description={loadError} actions={<Button icon="refresh" loading={busy} onClick={() => void load()}>重试</Button>} />
      ) : rows == null ? (
        <div className="ov-skel">
          <Skeleton h={28} />
          <Skeleton h={28} />
        </div>
      ) : none ? (
        <Empty icon="wallet" title="没有启用的账户" description="在「账户管理」里添加 Hyperliquid / Lighter 账户后，这里会显示它们的实时权益和持仓。" actions={<Button onClick={() => navigate('/accounts')}>去账户管理</Button>} />
      ) : (
        <div className="tbl-wrap">
          <table className="tbl">
            <thead>
              <tr>
                <th>账户</th>
                <th className="num">权益</th>
                <th className="num">已用保证金</th>
                <th className="num">可用</th>
                <th className="num">持仓</th>
                <th>状态</th>
              </tr>
            </thead>
            <tbody>
              {rows.map(({ account: a, ov, error }) => (
                <tr key={a.id} className="is-clickable" onClick={() => navigate('/accounts')}>
                  <td>
                    {a.label} <Badge tone="neutral">{EXCHANGE_NAME[a.exchange]}</Badge>
                  </td>
                  <td className="num">{fmtUsd(ov?.equity_usd, 0)}</td>
                  <td className="num">{fmtUsd(ov?.margin_used_usd, 0)}</td>
                  <td className="num">{fmtUsd(ov?.available_usd, 0)}</td>
                  <td className="num">{ov ? ov.positions.length : '—'}</td>
                  <td>
                    {error ? (
                      <Tooltip content={error} placement="left">
                        <span className="ov-acc-err" data-tone="bad">
                          {error}
                        </span>
                      </Tooltip>
                    ) : ov && ov.errors.length > 0 ? (
                      <Tooltip content={ov.errors.join('；')} placement="left">
                        <span className="ov-acc-err" data-tone="warn">
                          {ov.errors[0]}
                        </span>
                      </Tooltip>
                    ) : (
                      <span className="muted">{ov ? fmtTime(ov.fetched_at) : ''}</span>
                    )}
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
