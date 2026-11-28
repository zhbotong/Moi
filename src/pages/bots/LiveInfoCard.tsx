import { api, errorMessage } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { useVenues } from '../../lib/venues';
import { Button } from '../../ui/Button';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Badge, Card } from '../../ui/misc';
import { botVenues, liveStreams, type Bot } from './types';

/** 实盘 Bot 的详情卡：网关状态、做过的钳制、启动对账的问题、实盘配置 */
export function LiveInfoCard({ bot, onChanged }: { bot: Bot; onChanged: () => Promise<void> | void }) {
  const { venueName, venueShort, byId } = useVenues();
  const l = bot.live;
  if (bot.mode !== 'live' || !l) return null;
  const st = l.status;
  const [va, vb] = botVenues(bot);
  const streams = liveStreams(st, [va, vb]);
  const brokenRequired = streams.filter((s) => s.required && !s.up);
  const legA = l.config.legs?.leg_a;
  const legB = l.config.legs?.leg_b;
  const tierLabel = byId(vb)?.capabilities.fee_tiers.find((t) => t.id === (legB?.fee_tier ?? l.config.lt_tier))?.label ?? (legB?.fee_tier ?? l.config.lt_tier);

  const forget = async () => {
    const ok = await confirm({
      title: `清除已保存的 ${l.open_lots} 个 lot？`,
      description: '只在你已经**在交易所上手工处理掉了**对应的真实持仓之后才这么做。清除之后这个 Bot 就不再知道它们存在了；如果交易所上其实还有仓位，下次启动会被当成来历不明的持仓而冻结。',
      confirmText: '我已处理，清除',
      danger: true,
    });
    if (!ok) return;
    try {
      await api.post(`/api/bots/${bot.id}/live/forget-lots`, { confirm: true });
      toast.success('已清除保存的 lot');
    } catch (e) {
      toast.error({ title: '没能清除', description: errorMessage(e) });
    }
    await onChanged();
  };

  return (
    <Card title="实盘" extra={<Badge tone="bad">LIVE</Badge>}>
      <dl className="kv bd-kv">
        <dt>实盘配置</dt>
        <dd className="mono-sm">
          账户 #{legA?.account_id ?? l.config.hl_account_id}（{venueShort(va)}）· #{legB?.account_id ?? l.config.lt_account_id}（{venueShort(vb)}
          {tierLabel ? ` · ${tierLabel}` : ''}）
          {l.config.key_open != null && l.config.key_guard != null && (byId(vb)?.account_schema.secrets.kind === 'indexed_keys' || !l.config.legs) ? ` · API key 开仓 #${l.config.key_open} / 守护 #${l.config.key_guard}` : ''}
          {' '}· 杠杆 {l.config.leverage}×
        </dd>
        {l.open_lots > 0 && (
          <>
            <dt>未平 lot</dt>
            <dd>
              <Badge tone="warn">{l.open_lots} 个</Badge>　<span className="muted">交易所上有对应的真实持仓。在它们平掉之前，不能改匹配对、不能删除、不能切回纸面。下次启动会先和交易所持仓对账。</span>
              <div className="lc-btn">
                <Button size="sm" variant="ghost" disabled={bot.state === 'running'} onClick={() => void forget()}>
                  清除已保存的 lot…
                </Button>
              </div>
            </dd>
          </>
        )}
        <dt>首次实盘</dt>
        <dd>{l.config.live_since ? fmtTime(l.config.live_since) : <span className="muted">还没有</span>}</dd>
        {st && (
          <>
            <dt>私有流</dt>
            <dd>
              {streams.map((s) => (
                <span key={s.venue} style={{ marginRight: 6 }}>
                  <Badge tone={s.up ? 'good' : s.required ? 'bad' : 'neutral'} dot>
                    {venueName(s.venue)} 私有流 {s.up ? '已连接' : s.required ? '断开' : '未连接（非必需）'}
                  </Badge>
                </span>
              ))}
              {brokenRequired.length > 0 && (
                <div className="lc-note pe-err">
                  {brokenRequired.map((s) => venueName(s.venue)).join(' / ')} 订单流断开期间不能恢复交易，运行中的 Bot 会被自动暂停。
                </div>
              )}
            </dd>
            {st.clamps.length > 0 && (
              <>
                <dt>启动时的钳制</dt>
                <dd>
                  <ul className="bd-pairs">
                    {st.clamps.map((c, i) => (
                      <li key={i}>{c}</li>
                    ))}
                  </ul>
                </dd>
              </>
            )}
            {st.startup_issues.length > 0 && (
              <>
                <dt>启动对账</dt>
                <dd>
                  <div className="callout callout-bad">
                    启动对账发现来历不明的持仓，相关 lane 已冻结（不会下任何单）：
                    <ul className="bd-pairs">
                      {st.startup_issues.map((c, i) => (
                        <li key={i}>{c}</li>
                      ))}
                    </ul>
                    去交易所处理（平掉或确认）后，再在这里解冻。
                  </div>
                </dd>
              </>
            )}
          </>
        )}
      </dl>
    </Card>
  );
}
