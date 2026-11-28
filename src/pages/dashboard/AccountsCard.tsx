import { useCallback, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { VenueBadge } from '../../components/VenueBadge';
import { api, errorMessage } from '../../lib/api';
import { fmtTime, fmtUsd } from '../../lib/format';
import { usePolling } from '../../lib/usePolling';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Select } from '../../ui/Select';
import { Tooltip } from '../../ui/Tooltip';
import { Segmented } from '../../ui/controls';
import { Card, Empty, Skeleton } from '../../ui/misc';
import type { Account, Overview } from '../accounts/types';

interface Row {
  account: Account;
  ov: Overview | null;
  error: string | null;
}

/**
 * 交易所账户的实时权益 / 保证金 / 持仓（只读，不需要解锁密钥库）。
 * 支持按交易所聚合权益/保证金摘要条与交易所筛选。
 */
export function AccountsCard() {
  const navigate = useNavigate();
  const { venueName } = useVenues();
  const [rows, setRows] = useState<Row[] | null>(null);
  const [none, setNone] = useState(false);
  const [busy, setBusy] = useState(false);
  const [venueFilter, setVenueFilter] = useState<string>('all');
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

  const byVenue = useMemo(() => {
    const m = new Map<string, { venue: string; equity: number; margin: number; avail: number; count: number }>();
    for (const r of rows ?? []) {
      const v = r.account.exchange;
      const cur = m.get(v) ?? { venue: v, equity: 0, margin: 0, avail: 0, count: 0 };
      cur.equity += r.ov?.equity_usd ?? 0;
      cur.margin += r.ov?.margin_used_usd ?? 0;
      cur.avail += r.ov?.available_usd ?? 0;
      cur.count += 1;
      m.set(v, cur);
    }
    return [...m.values()];
  }, [rows]);

  const shownRows = useMemo(() => (venueFilter === 'all' ? (rows ?? []) : (rows ?? []).filter((r) => r.account.exchange === venueFilter)), [rows, venueFilter]);
  const total = useMemo(() => shownRows.reduce((a, r) => a + (r.ov?.equity_usd ?? 0), 0), [shownRows]);
  const failed = shownRows.filter((r) => !r.ov || r.ov.errors.length > 0).length;
  const venueOptions = [{ value: 'all', label: '全部' }, ...byVenue.map((v) => ({ value: v.venue, label: venueName(v.venue) }))];

  return (
    <Card
      title="交易所账户"
      flush
      extra={
        <>
          {rows && rows.length > 0 && (
            <span className="muted ov-acc-total">
              合计权益 {fmtUsd(total, 0)}
              {failed > 0 ? `（${failed} 个账户没取全）` : ''}
            </span>
          )}
          {byVenue.length > 1 &&
            (venueOptions.length > 4 ? (
              <Select<string> size="sm" aria-label="按交易所筛选账户" value={venueFilter} onChange={setVenueFilter} options={venueOptions} />
            ) : (
              <Segmented<string> size="sm" aria-label="按交易所筛选账户" value={venueFilter} onChange={setVenueFilter} options={venueOptions} />
            ))}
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
        <Empty icon="wallet" title="没有启用的账户" description="在「账户管理」里添加交易所账户后，这里会显示它们的实时权益和持仓。" actions={<Button onClick={() => navigate('/accounts')}>去账户管理</Button>} />
      ) : (
        <>
          {byVenue.length > 1 && venueFilter === 'all' && (
            <div className="venue-summary-strip" aria-label="分交易所权益汇总">
              {byVenue.map((v) => (
                <button key={v.venue} type="button" className="venue-summary-item" onClick={() => setVenueFilter(v.venue)}>
                  <VenueBadge venue={v.venue} compact />
                  <span>
                    权益 <b>{fmtUsd(v.equity, 0)}</b>
                  </span>
                  <span className="muted">
                    保证金 {fmtUsd(v.margin, 0)} · 可用 {fmtUsd(v.avail, 0)}
                  </span>
                </button>
              ))}
            </div>
          )}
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
                {shownRows.map(({ account: a, ov, error }) => (
                  <tr key={a.id} className="is-clickable" onClick={() => navigate('/accounts')}>
                    <td>
                      {a.label} <VenueBadge venue={a.exchange} />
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
        </>
      )}
    </Card>
  );
}
