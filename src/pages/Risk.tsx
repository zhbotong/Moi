import { useMemo, useState } from 'react';
import { VenueBadge } from '../components/VenueBadge';
import { api, errorMessage } from '../lib/api';
import { fmtTime, fmtUsd } from '../lib/format';
import { usePolling } from '../lib/usePolling';
import { useVenues } from '../lib/venues';
import { useGlobalStatus } from '../layout/globalStatus';
import { PageHeader } from '../layout/PageContainer';
import { BackendDown } from '../ui/BackendDown';
import { Button } from '../ui/Button';
import { StaleBanner } from '../ui/StaleBanner';
import { Field } from '../ui/Field';
import { HoldButton } from '../ui/HoldButton';
import { Select } from '../ui/Select';
import { clearKill, KILLS, KILL_HOLD_MS, killText, pauseAllBots, sendKill } from './risk/killActions';
import { toast } from '../ui/Toast';
import { Input, Segmented } from '../ui/controls';
import { Badge, Card, Empty, Skeleton } from '../ui/misc';
import { StatusBadge } from './bots/status';
import { botVenues } from './bots/types';
import { pairLegA, pairLegB, type Pair } from './markets/types';
import { HistoryPanel } from './strategies/HistoryPanel';
import { LimitsUsage } from './risk/LimitsUsage';
import { RuntimeCard } from './risk/RuntimeCard';
import { ParamsEditor } from './strategies/ParamsEditor';
import { useRiskData, type RiskData, type VenueExposureRow } from './risk/useRiskData';

type Tab = 'overview' | 'limits' | 'history';

function KillPanel({ data, onChanged }: { data: RiskData; onChanged: () => Promise<void> }) {
  const { venues } = useVenues();
  const [busy, setBusy] = useState(false);
  const level = data.kills?.global ?? data.kill_level;
  const byVenue = data.kills?.by_venue ?? {};
  const run = async (f: () => Promise<boolean>) => {
    setBusy(true);
    try {
      await f();
    } finally {
      setBusy(false);
      await onChanged();
    }
  };
  return (
    <Card
      title="总开关"
      extra={level > 0 ? <Badge tone="bad" dot>Kill L{level} 生效中</Badge> : <Badge tone="good" dot>没有 Kill</Badge>}
    >
      <div className="rk-kill">
        <div className="rk-kill-btns">
          {KILLS.map((k) =>
            k.hold ? (
              <HoldButton key={k.level} variant="danger" icon="siren" loading={busy} disabled={level >= k.level} holdMs={KILL_HOLD_MS} onHold={() => void run(() => sendKill(k.level))}>
                {k.label}
              </HoldButton>
            ) : (
              <Button key={k.level} variant="secondary" icon="siren" loading={busy} disabled={level >= k.level} onClick={() => void run(() => sendKill(k.level))}>
                {k.label}
              </Button>
            ),
          )}
        </div>
        <ul className="rk-kill-hint muted">
          {KILLS.map((k) => (
            <li key={k.level}>
              <b>L{k.level}</b> {k.hint}
              {k.hold && <span className="rk-hold-tag">按住 {KILL_HOLD_MS / 1000} 秒</span>}
            </li>
          ))}
        </ul>
        <div className="rk-kill-foot">
          <Button icon="pause" onClick={() => void run(pauseAllBots)}>
            暂停所有 Bot 的开仓
          </Button>
          {level > 0 && (
            <Button variant="primary" icon="unlock" loading={busy} onClick={() => void run(() => clearKill())}>
              解除全局 Kill
            </Button>
          )}
          <span className="muted">L1 / L2 一击生效；L3 / L4 不可逆，按住 {KILL_HOLD_MS / 1000} 秒才触发。Kill 会落库，重启后依然有效；顶栏的「紧急」按钮在任何页面都能用。</span>
        </div>

        {venues.length > 0 && (
          <div className="rk-venue-kill">
            <h4 className="rk-rt-h">按交易所熔断</h4>
            <div className="tbl-wrap">
              <table className="tbl">
                <thead>
                  <tr>
                    <th>交易所</th>
                    <th>状态</th>
                    <th aria-label="操作" />
                  </tr>
                </thead>
                <tbody>
                  {venues.map((v) => {
                    const vLv = byVenue[v.id] ?? 0;
                    const target = { scope: 'venue' as const, target_id: v.id, label: v.name };
                    return (
                      <tr key={v.id}>
                        <td>
                          <VenueBadge venue={v.id} />
                        </td>
                        <td>
                          {vLv > 0 ? (
                            <Badge tone="bad" dot>
                              Kill L{vLv}
                            </Badge>
                          ) : (
                            <Badge tone="good" dot>
                              正常
                            </Badge>
                          )}
                        </td>
                        <td className="c-act">
                          <span className="rk-vk-acts">
                            <Button size="sm" variant="secondary" disabled={busy || vLv >= 1} onClick={() => void run(() => sendKill(1, target))}>
                              L1
                            </Button>
                            <Button size="sm" variant="secondary" disabled={busy || vLv >= 2} onClick={() => void run(() => sendKill(2, target))}>
                              L2
                            </Button>
                            {vLv > 0 && (
                              <Button size="sm" variant="ghost" disabled={busy} onClick={() => void run(() => clearKill(target))}>
                                解除
                              </Button>
                            )}
                          </span>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </div>
        )}
      </div>
    </Card>
  );
}

function Bar({ label, total, cap }: { label: string; total: number; cap: number }) {
  const pct = cap > 0 ? Math.min(100, (total / cap) * 100) : 0;
  return (
    <>
      <div className="rk-exp-hd">
        <span>
          {label} <b>{fmtUsd(total, 0)}</b> / 上限 {fmtUsd(cap, 0)}
        </span>
        <span className="muted">{pct.toFixed(0)}%</span>
      </div>
      <div className="rk-bar" role="progressbar" aria-label={`${label}占上限的比例`} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(pct)}>
        <i className={pct >= 90 ? 'is-hot' : pct >= 70 ? 'is-warn' : undefined} style={{ width: `${pct}%` }} />
      </div>
    </>
  );
}

type ExposureView = 'bots' | 'venues' | 'accounts';

function Exposure({ data }: { data: RiskData }) {
  const { data: global } = useGlobalStatus();
  const [view, setView] = useState<ExposureView>('bots');
  const { bots, live_notional_usd: liveTotal, paper_notional_usd: paperTotal, max_total_notional_usd: cap, max_live_total_notional_usd: liveCap, by_venue: serverByVenue, by_account: byAccount } = data.exposure;
  const hasLive = bots.some((b) => b.live);

  // 后端未返回 by_venue 时，按全局 Bot 列表聚合一个按交易所的近似视图
  const byVenue = useMemo<VenueExposureRow[]>(() => {
    if (serverByVenue && serverByVenue.length > 0) return serverByVenue;
    const map = new Map<string, VenueExposureRow>();
    for (const b of bots) {
      const full = global?.bots.find((x) => x.id === b.id);
      const vs = full ? botVenues(full) : ['hyperliquid', 'lighter'];
      for (const v of new Set(vs)) {
        const cur = map.get(v) ?? { venue: v, live_notional_usd: 0, paper_notional_usd: 0, bots: 0 };
        if (b.live) cur.live_notional_usd += b.notional_usd;
        else cur.paper_notional_usd += b.notional_usd;
        cur.bots += 1;
        map.set(v, cur);
      }
    }
    return [...map.values()];
  }, [serverByVenue, bots, global?.bots]);

  const viewOptions: { value: ExposureView; label: string }[] = [
    { value: 'bots', label: '按 Bot' },
    { value: 'venues', label: '按交易所' },
    ...(byAccount && byAccount.length > 0 ? [{ value: 'accounts' as const, label: '按账户' }] : []),
  ];

  return (
    <Card
      title="敞口"
      extra={bots.length > 0 && <Segmented<ExposureView> size="sm" aria-label="敞口维度" value={view} onChange={setView} options={viewOptions} />}
    >
      <div className="rk-exp">
        <Bar label={hasLive ? '纸面 Bot 未平名义额' : '全部 Bot 未平名义额'} total={paperTotal} cap={cap} />
        {hasLive && <Bar label="实盘 Bot 未平名义额" total={liveTotal} cap={liveCap} />}
        {bots.length === 0 ? (
          <p className="muted rk-none">没有运行中的 Bot。</p>
        ) : view === 'venues' ? (
          <div className="tbl-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>交易所</th>
                  <th className="num">参与 Bot</th>
                  <th className="num">实盘名义额</th>
                  <th className="num">纸面名义额</th>
                </tr>
              </thead>
              <tbody>
                {byVenue.map((v) => (
                  <tr key={v.venue}>
                    <td>
                      <VenueBadge venue={v.venue} />
                    </td>
                    <td className="num">{v.bots}</td>
                    <td className="num">{fmtUsd(v.live_notional_usd, 0)}</td>
                    <td className="num">{fmtUsd(v.paper_notional_usd, 0)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : view === 'accounts' && byAccount ? (
          <div className="tbl-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>账户</th>
                  <th>交易所</th>
                  <th className="num">未平名义额</th>
                  <th className="num">权益</th>
                </tr>
              </thead>
              <tbody>
                {byAccount.map((a) => (
                  <tr key={a.account_id}>
                    <td>{a.label}</td>
                    <td>
                      <VenueBadge venue={a.venue} compact />
                    </td>
                    <td className="num">{fmtUsd(a.notional_usd, 0)}</td>
                    <td className="num">{a.equity_usd != null ? fmtUsd(a.equity_usd, 0) : '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <div className="tbl-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>Bot</th>
                  <th>状态</th>
                  <th className="num">未平名义额</th>
                </tr>
              </thead>
              <tbody>
                {bots.map((b) => (
                  <tr key={b.id}>
                    <td>
                      {b.name} {b.live && <Badge tone="bad">实盘</Badge>}
                    </td>
                    <td>
                      <StatusBadge b={global?.bots.find((x) => x.id === b.id) ?? { state: b.state as 'running' | 'error' | 'stopped', summary: { paused: b.paused, kill: b.kill } as never }} withReason />
                    </td>
                    <td className="num">{fmtUsd(b.notional_usd, 0)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        <p className="muted rk-none">总名义额上限对同一类 Bot 合计生效：一个 Bot 占满了，同类的其它 Bot 就开不了仓。<b>实盘和纸面分开算</b>——纸面的模拟敞口不占实盘的额度；实盘的上限还被配置文件里的 <code>live_max_total_notional_usd</code> 压低。</p>
      </div>
    </Card>
  );
}

function Disabled({ data, pairs, onChanged }: { data: RiskData; pairs: Pair[]; onChanged: () => Promise<void> }) {
  const { venueShort } = useVenues();
  const [pick, setPick] = useState('');
  const [reason, setReason] = useState('');
  const [busy, setBusy] = useState(false);
  const off = new Set(data.disabled_pairs.map((d) => d.market_pair_id));
  const options = pairs
    .filter((p) => !off.has(p.id))
    .map((p) => {
      const a = pairLegA(p);
      const b = pairLegB(p);
      return { value: String(p.id), label: `${p.symbol}（${venueShort(a.exchange)} ${a.symbol} ↔ ${venueShort(b.exchange)} ${b.symbol}）` };
    });
  const disable = async () => {
    setBusy(true);
    try {
      await api.post(`/api/risk/pairs/${pick}/disable`, { reason });
      toast.success('已全局停用：所有 Bot 都不会再开这个匹配对');
      setPick('');
      setReason('');
    } catch (e) {
      toast.error({ title: '停用失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
      await onChanged();
    }
  };
  const enable = async (id: number) => {
    try {
      await api.post(`/api/risk/pairs/${id}/enable`);
      toast.success('已重新启用');
    } catch (e) {
      toast.error({ title: '启用失败', description: errorMessage(e) });
    }
    await onChanged();
  };
  return (
    <Card title={`停用的匹配对 · ${data.disabled_pairs.length}`} flush={data.disabled_pairs.length > 0}>
      {data.disabled_pairs.length > 0 && (
        <div className="tbl-wrap">
          <table className="tbl">
            <thead>
              <tr>
                <th>匹配对</th>
                <th>原因</th>
                <th>时间</th>
                <th aria-label="操作" />
              </tr>
            </thead>
            <tbody>
              {data.disabled_pairs.map((d) => (
                <tr key={d.market_pair_id}>
                  <td>{d.symbol ?? `#${d.market_pair_id}`}</td>
                  <td>{d.reason || <span className="muted">—</span>}</td>
                  <td className="muted">{fmtTime(d.updated_at)}</td>
                  <td className="c-act">
                    <Button size="sm" onClick={() => void enable(d.market_pair_id)}>
                      重新启用
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <div className={`rk-add${data.disabled_pairs.length > 0 ? ' rk-add-pad' : ''}`}>
        <Field label="全局停用一个匹配对" hint="所有 Bot 都不会再开这个匹配对（已有仓位照常管理）。数据有问题、想暂时避开时用。">
          <div className="rk-add-row">
            <Select<string> aria-label="选择匹配对" value={pick} onChange={setPick} options={options} placeholder={options.length ? '选择匹配对' : '没有可停用的匹配对'} disabled={options.length === 0} />
            <Input aria-label="原因" value={reason} onChange={setReason} placeholder="原因（可选）" />
            <Button variant="danger" loading={busy} disabled={pick === ''} onClick={() => void disable()}>
              停用
            </Button>
          </div>
        </Field>
      </div>
    </Card>
  );
}

/** 全局风控：Kill 总开关、限额（总名义额按同一类 Bot 合计）、敞口、停用的匹配对 */
export default function Risk() {
  const { phase, error, data, pairs, runtime, staleSince, reload, refresh } = useRiskData();
  const [tab, setTab] = useState<Tab>('overview');
  usePolling(refresh, 3000, phase === 'ready');

  const header = (
    <PageHeader title="全局风控" description="对所有 Bot 生效：Kill 总开关、单品种和总名义额等限额、停用的匹配对。限额和策略模板的参数分开，同样带版本号、历史和回滚。" />
  );

  if (phase === 'loading')
    return (
      <>
        {header}
        <Card>
          <div className="ov-skel">
            <Skeleton h={54} />
            <Skeleton h={54} />
          </div>
        </Card>
      </>
    );

  if (phase === 'down' || !data)
    return (
      <>
        {header}
        <Card>
          {phase === 'down' ? (
            <BackendDown what="全局风控" onRetry={() => void reload()} />
          ) : (
            <Empty
              icon="plug"
              title="风控暂时不可用"
              description={error ?? '策略运行时没有启用（配置里 [strategy] enabled = false）'}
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

  const target = { name: '全局风控', version: data.version, params: { strategy: {}, trade: { risk: data.limits } }, previewUrl: '/api/risk/preview', applyUrl: '/api/risk/apply' };
  return (
    <>
      {header}
      <StaleBanner since={staleSince} />
      {error && <p className="form-err">{error}</p>}
      {(runtime?.live_bots ?? []).length > 0 && (
        <div className="callout callout-bad rk-banner" role="alert">
          <b>实盘运行中：</b>有 {(runtime?.live_bots ?? []).length} 个实盘 Bot 正在（或随时可能）用真钱下单。这里的 Kill 对它们立刻生效；L3 会发 reduce-only 平仓单，L4 会撤掉全部挂单并停机。
        </div>
      )}
      {data.kill_level > 0 && <div className="callout callout-bad rk-banner">Kill L{data.kill_level} 生效中：{killText(data.kill_level)}。所有 Bot 都不能恢复交易，直到解除。</div>}
      <div className="rk-tabs">
        <Segmented<Tab>
          aria-label="全局风控"
          value={tab}
          onChange={setTab}
          options={[
            { value: 'overview', label: '总览', icon: 'siren' },
            { value: 'limits', label: '限额', icon: 'shield' },
            { value: 'history', label: `历史 v${data.version}`, icon: 'history' },
          ]}
        />
      </div>
      {tab === 'overview' && (
        <div className="acct-stack">
          <KillPanel data={data} onChanged={refresh} />
          <Exposure data={data} />
          <LimitsUsage data={data} />
          <Disabled data={data} pairs={pairs} onChanged={refresh} />
          {runtime && <RuntimeCard runtime={runtime} onChanged={refresh} />}
        </div>
      )}
      {tab === 'limits' && (
        <ParamsEditor
          draftKey="risk"
          target={target}
          fields={data.fields}
          groups={[{ id: 'risk', label: '风控限额' }]}
          onApplied={refresh}
          footnote="限额对 Bot 合计生效（总名义额按同一类 Bot 加起来算，实盘和纸面分开），应用后立刻推给运行中的 Bot，不需要重启。"
        />
      )}
      {tab === 'history' && <HistoryPanel version={data.version} historyUrl="/api/risk/history" rollbackUrl="/api/risk/rollback" applyUrl="/api/risk/apply" fields={data.fields} onChanged={refresh} />}
    </>
  );
}
