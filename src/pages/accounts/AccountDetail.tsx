import { Fragment, useCallback, useEffect, useState } from 'react';
import { VenueBadge } from '../../components/VenueBadge';
import { Icon, type IconName } from '../../icons';
import { api, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { fmt, fmtSigned, fmtTime, fmtUsd, shortAddr } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Drawer } from '../../ui/Modal';
import { Badge, Skeleton } from '../../ui/misc';
import { slotLabel, type Account, type CheckStatus, type Overview } from './types';

const CHECK_ICON: Record<CheckStatus, IconName> = { ok: 'checkCircle', warn: 'alert', fail: 'xCircle', skip: 'info' };
const CHECK_LABEL: Record<CheckStatus, string> = { ok: '通过', warn: '注意', fail: '失败', skip: '跳过' };

interface Props {
  account: Account | null;
  open: boolean;
  unlocked: boolean;
  verifying: boolean;
  onClose: () => void;
  onVerify: (a: Account) => void;
  onEdit: (a: Account) => void;
}

export function AccountDetail({ account, open, unlocked, verifying, onClose, onVerify, onEdit }: Props) {
  const { byId } = useVenues();
  // 关闭动画期间 account 可能已经被置空：保留最后一个，避免内容闪没
  const [shown, setShown] = useState<Account | null>(account);
  useEffect(() => {
    if (account) setShown(account);
  }, [account]);
  const a = account ?? shown;

  const [ov, setOv] = useState<Overview | null>(null);
  const [ovErr, setOvErr] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  const id = a?.id;
  const loadOverview = useCallback(async () => {
    if (id == null) return;
    setLoading(true);
    setOvErr(null);
    try {
      setOv(await api.get<Overview>(`/api/accounts/${id}/overview`));
    } catch (e) {
      setOvErr(errorMessage(e));
    } finally {
      setLoading(false);
    }
  }, [id]);

  useEffect(() => {
    if (!open || id == null) return;
    setOv(null);
    void loadOverview();
  }, [open, id, loadOverview]);

  if (!a) return null;
  const p = a.params ?? {};
  const last = a.last_check;
  const venue = byId(a.exchange);
  const schema = venue?.account_schema;
  const availLabel = venue?.capabilities.available_label ?? '可用余额';

  // 详情底部的地址显示：从 schema 的 address 类型参数里取第一个非空值
  const addrParam = schema?.params.find((f) => f.kind === 'address' && typeof p[f.key] === 'string' && p[f.key]);
  const footerAddr = addrParam ? String(p[addrParam.key]) : null;

  return (
    <Drawer
      open={open}
      onClose={onClose}
      width={600}
      title={
        <span className="detail-title">
          {a.label}
          <VenueBadge venue={a.exchange} />
          {!a.enabled && <Badge tone="warn">已停用</Badge>}
        </span>
      }
      description={a.notes || undefined}
      footer={
        <>
          <Button variant="ghost" icon="pencil" onClick={() => onEdit(a)}>
            编辑
          </Button>
          <Button variant="primary" icon="checkCircle" loading={verifying} disabled={!unlocked} onClick={() => onVerify(a)}>
            {last ? '重新校验' : '校验连接'}
          </Button>
        </>
      }
    >
      <section className="dsec">
        <h3 className="dsec-title">基本信息</h3>
        <dl className="kv">
          <dt>网络</dt>
          <dd>{a.network}</dd>
          <dt>REST</dt>
          <dd>
            <code>{a.resolved_rest ?? '—'}</code>
          </dd>
          {(schema?.params ?? []).map((f) => {
            if (f.key === 'chain_id') return null; // 下面统一用 resolved_chain_id 显示
            const raw = p[f.key];
            const empty = raw == null || String(raw) === '';
            if (empty && !f.required && f.kind !== 'scope') return null;
            const unit = f.kind === 'number' && f.key.endsWith('_bp') ? ' bp' : '';
            return (
              <Fragment key={f.key}>
                <dt>{f.label.replace(/（可选）$/, '').replace(/\s*\(bp，可选\)$/, '')}</dt>
                <dd>{empty ? <span className="muted">{f.kind === 'scope' ? '默认' : '未填写'}</span> : <code>{`${String(raw)}${unit}`}</code>}</dd>
              </Fragment>
            );
          })}
          {(schema?.readonly_params ?? []).map((f) => {
            const raw = p[f.key];
            const empty = raw == null || String(raw) === '';
            return (
              <Fragment key={f.key}>
                <dt>{f.label}</dt>
                <dd>{empty ? <span className="muted">未保存</span> : <code>{String(raw)}</code>}</dd>
              </Fragment>
            );
          })}
          {a.resolved_chain_id != null && (
            <>
              <dt>chain_id</dt>
              <dd>
                <code>{a.resolved_chain_id}</code>
              </dd>
            </>
          )}
          <dt>密钥</dt>
          <dd>
            {a.keys.length === 0 ? (
              <span className="muted">没有保存密钥（只读账户）</span>
            ) : (
              <span className="key-chips">
                {a.keys.map((k) => (
                  <span key={k.slot} className="key-chip">
                    <Icon name="key" size={12} />
                    <span className="key-chip-name">{slotLabel(k.slot)}</span>
                    <code>{k.hint}</code>
                  </span>
                ))}
              </span>
            )}
          </dd>
          <dt>创建 / 更新</dt>
          <dd className="muted">
            {fmtTime(a.created_at)} / {fmtTime(a.updated_at)}
          </dd>
        </dl>
      </section>

      <section className="dsec">
        <div className="dsec-head">
          <h3 className="dsec-title">连接校验</h3>
          {last && <span className="muted">{fmtTime(last.at)}</span>}
        </div>
        {!last ? (
          <p className="muted dsec-empty">还没有校验过。{unlocked ? '点右下角「校验连接」。' : '先解锁密钥库，再校验连接。'}</p>
        ) : (
          <ul className="checks">
            {last.checks.map((c) => (
              <li key={c.name} className={cn('check', `check-${c.status}`)}>
                <Icon name={CHECK_ICON[c.status]} size={16} className="check-icon" />
                <div className="check-body">
                  <div className="check-name">
                    {c.name}
                    <span className="check-tag">{CHECK_LABEL[c.status]}</span>
                  </div>
                  <div className="check-detail">{c.detail}</div>
                </div>
              </li>
            ))}
          </ul>
        )}
      </section>

      <section className="dsec">
        <div className="dsec-head">
          <h3 className="dsec-title">实时概览</h3>
          <Button size="sm" variant="ghost" icon="refresh" loading={loading} onClick={() => void loadOverview()}>
            刷新
          </Button>
        </div>
        {ovErr && <p className="form-err">{ovErr}</p>}
        {!ov && loading && (
          <div className="ov-skel">
            <Skeleton h={54} />
            <Skeleton h={54} />
            <Skeleton h={54} />
          </div>
        )}
        {ov && (
          <>
            <div className="mini-kpis">
              <div className="mini-kpi">
                <span className="mini-kpi-l">权益</span>
                <span className="mini-kpi-v">{fmtUsd(ov.equity_usd)}</span>
              </div>
              <div className="mini-kpi">
                <span className="mini-kpi-l">保证金占用</span>
                <span className="mini-kpi-v">{fmtUsd(ov.margin_used_usd)}</span>
              </div>
              <div className="mini-kpi">
                <span className="mini-kpi-l">{availLabel}</span>
                <span className="mini-kpi-v">{fmtUsd(ov.available_usd)}</span>
              </div>
              {ov.rate_limit && (
                <div className="mini-kpi">
                  <span className="mini-kpi-l">请求额度</span>
                  <span className="mini-kpi-v">
                    {fmt(ov.rate_limit.used)} / {fmt(ov.rate_limit.cap)}
                  </span>
                </div>
              )}
            </div>
            {ov.account_mode && <p className="muted">账户模式：{ov.account_mode}</p>}
            {ov.errors.map((e) => (
              <p key={e} className="form-err">
                {e}
              </p>
            ))}
            {ov.positions.length > 0 ? (
              <div className="tbl-wrap">
                <table className="tbl tbl-mini">
                  <thead>
                    <tr>
                      <th>品种</th>
                      <th className="num">数量</th>
                      <th className="num">开仓价</th>
                      <th className="num">强平价</th>
                      <th className="num">未实现盈亏</th>
                    </tr>
                  </thead>
                  <tbody>
                    {ov.positions.map((x) => (
                      <tr key={x.symbol}>
                        <td>
                          {x.symbol}
                          {x.leverage != null && <span className="muted"> · {x.leverage}x</span>}
                        </td>
                        <td className={cn('num', x.size >= 0 ? 'up' : 'down')}>{fmtSigned(x.size, 4)}</td>
                        <td className="num">{x.entry_px != null ? fmt(x.entry_px, 2) : '—'}</td>
                        <td className="num">{x.liq_px != null ? fmt(x.liq_px, 2) : '—'}</td>
                        <td className={cn('num', x.unrealized_pnl != null && (x.unrealized_pnl >= 0 ? 'up' : 'down'))}>{x.unrealized_pnl != null ? fmtSigned(x.unrealized_pnl, 2) : '—'}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              !ov.errors.length && <p className="muted dsec-empty">当前没有持仓。</p>
            )}
            <p className="muted ov-time">
              更新于 {fmtTime(ov.fetched_at)}
              {footerAddr ? ` · 地址 ${shortAddr(footerAddr)}` : ''}
            </p>
          </>
        )}
      </section>
    </Drawer>
  );
}
