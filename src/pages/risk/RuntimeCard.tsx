import { useState } from 'react';
import { api, errorMessage } from '../../lib/api';
import { fmtTime } from '../../lib/format';
import { toast } from '../../ui/Toast';
import { confirm } from '../../ui/confirm';
import { Switch } from '../../ui/controls';
import { Badge, Card } from '../../ui/misc';
import type { RuntimeStatus } from '../strategies/types';

const VENUE: Record<string, string> = { hyperliquid: 'Hyperliquid', lighter: 'Lighter' };
const fmtBytes = (n: number) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : n >= 1e6 ? `${(n / 1e6).toFixed(1)} MB` : `${Math.max(0, Math.round(n / 1e3))} KB`);

/** 运行时：行情连接状态 + 行情录制开关。录制默认关；开关会让正在跑的行情连接重建一次。 */
export function RuntimeCard({ runtime, onChanged }: { runtime: RuntimeStatus; onChanged: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const rec = runtime.recorder;

  const toggle = async (on: boolean) => {
    // 打开 / 关闭会让正在跑的行情连接重建一次：有订阅在用的时候先说一声，别一点就断线
    if (runtime.feeds.some((f) => f.subscribers > 0)) {
      const ok = await confirm({
        title: on ? '打开行情录制？' : '关闭行情录制？',
        description: '这会让正在跑的行情连接重建一次：Bot 和监控会短暂看到一次断线，引擎按陈旧度挡住开仓，连接恢复后继续。',
        confirmText: on ? '打开录制' : '关闭录制',
      });
      if (!ok) return;
    }
    setBusy(true);
    try {
      await api.put('/api/recorder', { enabled: on });
      toast.success(on ? '行情录制已打开' : '行情录制已关闭');
    } catch (e) {
      toast.error({ title: on ? '打开录制失败' : '关闭录制失败', description: errorMessage(e) });
    } finally {
      setBusy(false);
      await onChanged();
    }
  };

  return (
    <Card title="运行时" extra={runtime.persist_dropped > 0 ? <Badge tone="warn">落库队列丢弃了 {runtime.persist_dropped} 条</Badge> : undefined}>
      <div className="rk-rt">
        <section>
          <h3 className="rk-rt-h">行情连接</h3>
          {runtime.feeds.length === 0 ? (
            <p className="muted rk-none">没有在订阅行情：监控了匹配对或者有 Bot 在跑，才会连交易所。</p>
          ) : (
            <ul className="rk-feeds">
              {runtime.feeds.map((f) => (
                <li key={`${f.venue}${f.rest_url}`}>
                  <Badge tone={f.connected ? 'good' : 'warn'} dot>
                    {VENUE[f.venue] ?? f.venue}
                  </Badge>
                  <span className="mono-sm">{f.rest_url.replace(/^https?:\/\//, '')}</span>
                  <span className="muted">
                    {f.markets} 个市场 · {f.subscribers} 个订阅{f.connected ? '' : ' · 连接中断，在重连'}
                  </span>
                </li>
              ))}
            </ul>
          )}
        </section>

        <section>
          <h3 className="rk-rt-h">实盘</h3>
          {runtime.live?.allow ? (
            <>
              <p className="rk-none">
                <Badge tone="bad">已开放</Badge>　配置文件里 <code>allow_live = true</code>。总名义额上限 ${runtime.live.max_total_notional_usd ?? '—'}（压在风控限额之上）· {runtime.live.require_probation === false ? '试用期已关闭（不钳制层数和单笔额）' : `试用期单笔额 ≤ $${runtime.live.probation_u_usd ?? '—'}`} · 实盘前纸面至少 {runtime.live.require_paper_days ?? 0} 天
                {runtime.live.secret_required ? ' · 启动需要口令' : ' · 没有设置启动口令'}。
              </p>
              <p className="muted rk-none">实盘路径从未在真实交易所上跑过。{(runtime.live_bots ?? []).length > 0 ? `现在有 ${(runtime.live_bots ?? []).length} 个实盘 Bot 在运行。` : ''}</p>
            </>
          ) : (
            <p className="muted rk-none">
              <Badge tone="good">关闭</Badge>　配置文件 <code>[strategy] allow_live = false</code>（默认）：实盘的配置 / 预检 / 武装 / 启动一律被拒绝。这个总闸只能改配置文件并重启 moid，界面和 API 都改不了。
            </p>
          )}
        </section>

        {runtime.calendar?.warning && (
          <section>
            <h3 className="rk-rt-h">休市日历</h3>
            <p className="form-err rk-none">{runtime.calendar.warning}</p>
          </section>
        )}

        <section>
          <h3 className="rk-rt-h">对外告警</h3>
          {runtime.alerts?.configured ? (
            <>
              <p className="rk-none">
                <Badge tone={runtime.alerts.last_error ? 'bad' : 'good'}>{runtime.alerts.last_error ? '最近一次推送失败' : 'Telegram 已配置'}</Badge>　实盘 Bot 的 P0 / P1 告警、冻结、崩溃会推送到你的 Telegram（纸面 Bot 不推）：一阵告警合并成一条，每小时最多 {runtime.alerts.max_per_hour} 条。已推送 {runtime.alerts.sent} 条
                {runtime.alerts.last_sent_at ? `（最近一次 ${fmtTime(runtime.alerts.last_sent_at)}）` : ''}
                {runtime.alerts.failed > 0 ? ` · 失败 ${runtime.alerts.failed} 次` : ''}
                {runtime.alerts.suppressed > 0 ? ` · 因限流压掉 ${runtime.alerts.suppressed} 条告警` : ''}
                {runtime.alerts.dropped > 0 ? ` · 队列满丢掉 ${runtime.alerts.dropped} 条` : ''}。
              </p>
              {runtime.alerts.last_error && <p className="form-err rk-none">{runtime.alerts.last_error}</p>}
              <p className="muted rk-none">
                纸面 Bot 的告警和被压掉 / 没推出去的告警，在右上角的铃铛里都有。检查通道通不通：在服务器上运行 <code>moid test-alert 配置文件</code>。
              </p>
            </>
          ) : (
            <p className="muted rk-none">
              <Badge tone="warn">未配置</Badge>　配置文件里没有 <code>[alerts.telegram]</code>：Bot 的 P0 / P1 告警（未对冲冻结、引擎崩溃、熔断……）只出现在右上角的铃铛里，<b>没人盯着页面就看不到</b>。配置方法见 README「对外告警」。
            </p>
          )}
        </section>

        <section>
          <h3 className="rk-rt-h">行情录制</h3>
          {!rec || !rec.available ? (
            <p className="muted rk-none">没有配置录制目录（配置文件 <code>[strategy] rec_dir</code>），所以不提供录制和回测。</p>
          ) : (
            <>
              <div className="rk-rec">
                <Switch checked={rec.enabled} disabled={busy} onChange={(v) => void toggle(v)} aria-label="行情录制" />
                <span>{rec.enabled ? '录制中' : '已关闭'}</span>
                {rec.stats && rec.enabled && (
                  <span className="muted">
                    已写 {rec.stats.frames.toLocaleString()} 帧 · 磁盘 {fmtBytes(rec.stats.disk_bytes)}
                  </span>
                )}
                {rec.stats && rec.stats.write_errors > 0 && <Badge tone="bad">{rec.stats.write_errors} 次写入失败</Badge>}
              </div>
              <p className="muted rk-none">
                把交易所的原始行情帧按小时压缩存到 <code>{rec.dir}</code>，保留 {rec.retention_days} 天，之后可以在「策略管理 → 回测」里回放。默认关闭，写磁盘是有成本的。
                打开 / 关闭会让正在跑的行情连接<b>重建一次</b>——Bot 和监控会短暂看到一次断线，引擎按陈旧度挡住开仓，连接恢复后继续。
              </p>
            </>
          )}
        </section>
      </div>
    </Card>
  );
}
