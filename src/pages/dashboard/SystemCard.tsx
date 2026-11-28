import type { ReactNode } from 'react';
import { useNavigate } from 'react-router-dom';
import { VenueBadge } from '../../components/VenueBadge';
import type { VaultSignerRow } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { Badge, Card, type BadgeTone } from '../../ui/misc';
import type { Overview } from './useOverview';

function Row({ label, tone, children }: { label: string; tone: BadgeTone; children: ReactNode }) {
  return (
    <li>
      <span className="ov-sys-l">{label}</span>
      <Badge tone={tone}>{children}</Badge>
    </li>
  );
}

/** 系统状态：行情连接、实盘总闸、对外告警、密钥库、落库。一眼看出“有没有哪里在悄悄坏着” */
export function SystemCard({ data }: { data: Overview }) {
  const navigate = useNavigate();
  const { runtime, vault } = data;
  const feeds = runtime.feeds;
  const up = feeds.filter((f) => f.connected).length;
  const alerts = runtime.alerts;
  const signers: VaultSignerRow[] =
    vault.signers && vault.signers.length > 0
      ? vault.signers.filter((s) => s.required)
      : vault.lighter_signer
        ? [{ venue: 'lighter', name: 'Lighter', required: true, state: vault.lighter_signer.state, detail: vault.lighter_signer.detail }]
        : [];
  return (
    <Card
      title="系统状态"
      extra={
        <Button size="sm" variant="ghost" onClick={() => navigate('/risk')}>
          全局风控
        </Button>
      }
    >
      <ul className="ov-sys">
        {!runtime.enabled ? (
          <Row label="策略运行时" tone="warn">
            没有启用
          </Row>
        ) : feeds.length === 0 ? (
          <Row label="行情连接" tone="neutral">
            没有订阅
          </Row>
        ) : (
          <li>
            <span className="ov-sys-l">
              行情连接（{up}/{feeds.length}）
            </span>
            <span className="ov-sys-feeds">
              {feeds.map((f) => (
                <VenueBadge key={`${f.venue}${f.rest_url}`} venue={f.venue} compact tone={f.connected ? 'good' : 'warn'} dot />
              ))}
            </span>
          </li>
        )}
        <Row label="实盘总闸" tone={runtime.live?.allow ? 'bad' : 'good'}>
          {runtime.live?.allow ? '开放' : '关闭'}
        </Row>
        <Row label="对外告警" tone={alerts?.configured ? (alerts.last_error ? 'bad' : 'good') : 'warn'}>
          {alerts?.configured ? (alerts.last_error ? '最近一次推送失败' : 'Telegram 正常') : '未配置'}
        </Row>
        {runtime.calendar && runtime.calendar.state !== 'unlimited' && (
          <Row label="休市日历" tone={runtime.calendar.state === 'ok' ? 'good' : runtime.calendar.state === 'expired' ? 'bad' : 'warn'}>
            {runtime.calendar.state === 'ok' ? `覆盖到 ${runtime.calendar.through_year} 年底` : runtime.calendar.state === 'expired' ? '已过期' : `${runtime.calendar.days_left} 天后到期`}
          </Row>
        )}
        <Row label="密钥库" tone={!vault.initialized ? 'warn' : vault.unlocked ? 'good' : 'neutral'}>
          {!vault.initialized ? '未初始化' : vault.unlocked ? '已解锁' : '已锁定'}
        </Row>
        {signers.map((s) => (
          <Row key={s.venue} label={`${s.name} 签名库`} tone={s.state === 'loaded' ? 'good' : s.state === 'missing' ? 'bad' : 'neutral'}>
            {s.state === 'loaded' ? '已加载' : s.state === 'missing' ? '加载失败' : '未配置（只读校验）'}
          </Row>
        ))}
        <Row label="数据落库" tone={runtime.persist_dropped > 0 ? 'warn' : 'good'}>
          {runtime.persist_dropped > 0 ? `丢弃了 ${runtime.persist_dropped} 条` : '正常'}
        </Row>
      </ul>
      {runtime.calendar?.warning && <p className="form-err ov-foot">{runtime.calendar.warning}</p>}
      {!alerts?.configured && <p className="muted ov-foot">没配置对外告警：Bot 的 P0 / P1 告警只出现在右上角的铃铛和这里，没人盯着页面就看不到。配置方法见 README「对外告警」。</p>}
    </Card>
  );
}
