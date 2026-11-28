import { useNavigate } from 'react-router-dom';
import { useVenues } from '../lib/venues';
import { summarize } from '../pages/dashboard/useOverview';
import { useGlobalStatus } from './globalStatus';

interface Chip {
  key: string;
  tone: 'bad' | 'warn' | 'neutral';
  text: string;
  to?: string;
}

/**
 * 顶栏的全局状态芯片：**只有出了值得看的事才出现**，一切正常时顶栏和平时一样干净。
 * 展示实盘运行数、全局 / 分交易所 Kill、断开的行情源、异常/受限 Bot、密钥库锁定状态。
 */
export function StatusChips() {
  const { data, phase, staleSince } = useGlobalStatus();
  const { venueShort } = useVenues();
  const navigate = useNavigate();
  const chips: Chip[] = [];
  if (phase === 'down') chips.push({ key: 'down', tone: 'bad', text: '后端未连接' });
  else if (staleSince != null) chips.push({ key: 'stale', tone: 'warn', text: '数据已过期' });
  if (data) {
    const live = data.bots.filter((b) => b.mode === 'live' && b.state === 'running').length;
    if (live > 0) chips.push({ key: 'live', tone: 'bad', text: `实盘 ${live} 个运行中`, to: '/bots' });
    const kill = data.risk?.kills?.global ?? data.risk?.kill_level ?? 0;
    if (kill > 0) chips.push({ key: 'kill', tone: 'bad', text: `Kill L${kill}`, to: '/risk' });
    for (const [v, lv] of Object.entries(data.risk?.kills?.by_venue ?? {})) {
      if (lv > 0) chips.push({ key: `kill-${v}`, tone: 'bad', text: `Kill L${lv} · ${venueShort(v)}`, to: '/risk' });
    }
    const downVenues = [...new Set(data.runtime.feeds.filter((f) => !f.connected).map((f) => f.venue))];
    for (const v of downVenues) {
      chips.push({ key: `feed-${v}`, tone: 'warn', text: `${venueShort(v)} 行情断开`, to: '/risk' });
    }
    const s = summarize(data.bots);
    if (s.errored.length > 0) chips.push({ key: 'err', tone: 'bad', text: `${s.errored.length} 个 Bot 异常停止`, to: '/bots' });
    if (s.limited.length > 0) chips.push({ key: 'lim', tone: 'warn', text: `${s.limited.length} 个 Bot 受限或无成交`, to: '/bots' });
    if (data.vault.initialized && !data.vault.unlocked && data.bots.some((b) => b.mode === 'live')) chips.push({ key: 'vault', tone: 'warn', text: '密钥库已锁定', to: '/accounts' });
  }
  if (chips.length === 0) return null;
  return (
    <div className="hd-chips" role="status" aria-label="全局状态">
      {chips.map((c) => (
        <button key={c.key} type="button" className={`chip chip-${c.tone}`} disabled={!c.to} onClick={() => c.to && navigate(c.to)}>
          <i className="chip-dot" aria-hidden="true" />
          {c.text}
        </button>
      ))}
    </div>
  );
}
