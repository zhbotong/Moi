import { api, errorMessage } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { Button } from '../../ui/Button';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Badge, Card } from '../../ui/misc';
import type { Bot } from './types';

const TIER = { standard: 'Standard', plus: 'Plus', premium: 'Premium' } as const;

/** 实盘 Bot 的详情卡：网关状态、做过的钳制、启动对账的问题、实盘配置 */
export function LiveInfoCard({ bot, onChanged }: { bot: Bot; onChanged: () => Promise<void> | void }) {
  const l = bot.live;
  if (bot.mode !== 'live' || !l) return null;
  const st = l.status;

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
          账户 #{l.config.hl_account_id}（HL）· #{l.config.lt_account_id}（Lighter · {TIER[l.config.lt_tier]}）· API key 开仓 #{l.config.key_open} / 守护 #{l.config.key_guard} · 杠杆 {l.config.leverage}×{bot.kind === 'hedge' ? '（每轮按标的设置，HIP-3 全仓）' : l.config.set_leverage ? '（主 dex 启动时设置；HIP-3 全仓）' : '（主 dex 不改；HIP-3 启动时设置全仓）'}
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
              <Badge tone={st.lighter_stream_up ? 'good' : 'bad'} dot>
                Lighter 订单流 {st.lighter_stream_up ? '已连接' : '断开'}
              </Badge>{' '}
              <Badge tone="neutral" dot>
                Hyperliquid 私有流 {st.hl_stream_up ? '已连接' : '未连接（E1 不依赖它）'}
              </Badge>
              {!st.lighter_stream_up && <div className="lc-note pe-err">Lighter 下单的结果只来自这条流：断开期间不能恢复交易，运行中的 Bot 会被自动暂停。</div>}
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
