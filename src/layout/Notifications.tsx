import { useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { VenueBadge } from '../components/VenueBadge';
import { fmtTime } from '../lib/format';
import { useVenues } from '../lib/venues';
import { alertBody, alertLevel, alertLink } from '../pages/bots/alerts';
import { botVenues } from '../pages/bots/types';
import { Button, IconButton } from '../ui/Button';
import { Floating } from '../ui/Floating';
import { Select } from '../ui/Select';
import { toast } from '../ui/Toast';
import { Segmented } from '../ui/controls';
import { Term } from '../ui/Term';
import { Badge, Empty } from '../ui/misc';
import { markAlertsSeen, useAlertsSeen } from './alertState';
import { useGlobalStatus } from './globalStatus';

/** 实盘告警 toast 停留多久：要来得及看到，又不能永远挡着 */
const LIVE_TOAST_MS = 30_000;

/**
 * 右上角的通知：所有 Bot 的告警级事件（未对冲冻结、引擎异常、持仓不一致、自动暂停……）。
 * 数据来自全局状态（每 3 秒一次，和总览共用）。
 * - 实盘告警：弹 toast（30 秒，带「查看」按钮）；铃铛红点。
 * - 纸面告警：不弹 toast（模拟持仓出的事，不该打断你），只进铃铛列表，灰点。
 * - 数据没刷新出来（后端失联 >10 秒）：铃铛橙点——不用打开才知道。
 */
export function Notifications() {
  const { data, staleSince } = useGlobalStatus();
  const { venues } = useVenues();
  const list = data?.alerts ?? [];
  const seen = useAlertsSeen();
  const [open, setOpen] = useState(false);
  const [onlyLive, setOnlyLive] = useState(false);
  const [venueFilter, setVenueFilter] = useState<string>('all');
  /** 上一次看到的最大事件 id；null = 还没成功拉过（第一次拿到的都是旧的，不弹）。按 id 不按时间：id 严格递增 */
  const newest = useRef<number | null>(null);
  const ref = useRef<HTMLSpanElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const navigate = useNavigate();

  useEffect(() => {
    if (!data) return;
    const prev = newest.current;
    if (prev != null) {
      // 最多弹 3 条（Toast 同时也只留几条），旧的先弹，最新的留在最上面
      const fresh = list
        .filter((a) => a.id > prev && a.live)
        .sort((a, b) => b.id - a.id)
        .slice(0, 3);
      for (const a of fresh.reverse()) {
        toast.error({ title: `实盘 Bot「${a.bot_name}」告警`, description: `${alertLevel(a) ?? ''} ${alertBody(a)}`.trim(), duration: LIVE_TOAST_MS, action: { label: '查看', onClick: () => navigate(alertLink(a)) } });
      }
    }
    newest.current = Math.max(prev ?? 0, ...list.map((a) => a.id));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data]);

  // 打开时把焦点移进弹层：键盘用户不必先 Tab 过整个页面才够得到告警
  useEffect(() => {
    if (open) panel.current?.focus({ preventScroll: true });
  }, [open]);

  const botVenueMap = useMemo(() => {
    const m = new Map<number, [string, string]>();
    for (const b of data?.bots ?? []) m.set(b.id, botVenues(b));
    return m;
  }, [data?.bots]);

  const unreadLive = list.filter((a) => a.live && a.ts > seen).length;
  const unreadPaper = list.filter((a) => !a.live && a.ts > seen).length;
  const stale = staleSince != null;
  const dot = unreadLive > 0 ? 'bad' : stale ? 'warn' : unreadPaper > 0 ? 'muted' : false;
  const label = [unreadLive ? `${unreadLive} 条实盘告警未读` : '', unreadPaper ? `${unreadPaper} 条纸面告警未读` : '', stale ? '数据没有刷新' : ''].filter(Boolean).join('，');
  const shown = list.filter((a) => {
    if (onlyLive && !a.live) return false;
    if (venueFilter !== 'all') {
      const vs = botVenueMap.get(a.bot_id);
      if (!vs || !vs.includes(venueFilter)) return false;
    }
    return true;
  });
  const venueOptions = [{ value: 'all', label: '全部交易所' }, ...venues.map((v) => ({ value: v.id, label: v.short_name }))];

  return (
    <>
      <span ref={ref} className="dd">
        <IconButton icon="bell" label={label ? `告警（${label}）` : '告警'} badge={dot} aria-haspopup="dialog" aria-expanded={open} onClick={() => setOpen((o) => !o)} />
      </span>
      <Floating
        open={open}
        anchor={ref}
        placement="bottom-end"
        role="dialog"
        aria-label="告警"
        className="pop notif-pop"
        onClose={(r) => {
          setOpen(false);
          if (r === 'escape') ref.current?.querySelector('button')?.focus();
        }}
      >
        <div ref={panel} tabIndex={-1} className="notif-panel">
          <div className="notif-hd">
            <strong>告警</strong>
            <Segmented<'all' | 'live'> size="sm" aria-label="告警范围" value={onlyLive ? 'live' : 'all'} onChange={(v) => setOnlyLive(v === 'live')} options={[{ value: 'all', label: '全部' }, { value: 'live', label: '只看实盘' }]} />
            {venues.length > 1 && <Select<string> size="sm" aria-label="按交易所筛选告警" value={venueFilter} onChange={setVenueFilter} options={venueOptions} />}
            <Button size="sm" variant="ghost" disabled={unreadLive + unreadPaper === 0} onClick={() => markAlertsSeen(Math.max(0, ...list.map((a) => a.ts)))}>
              全部已读
            </Button>
          </div>
          {stale && <p className="notif-note">告警没有刷新出来：后端从 {new Date(staleSince).toLocaleTimeString('zh-CN', { hour12: false })} 起没有响应。下面是上一次拿到的内容。</p>}
          {shown.length ? (
            <ul className="notif-list">
              {shown.map((a) => {
                const lv = alertLevel(a);
                return (
                  <li key={a.id}>
                    <button
                      type="button"
                      className="notif-item"
                      data-unread={a.ts > seen || undefined}
                      onClick={() => {
                        markAlertsSeen(a.ts);
                        setOpen(false);
                        navigate(alertLink(a));
                      }}
                    >
                      <span className="notif-dot" />
                      <span className="notif-text">
                        <span className="notif-title">
                          {a.bot_name} <Badge tone={a.live ? 'bad' : 'neutral'}>{a.live ? '实盘' : '纸面'}</Badge>
                          {botVenueMap.get(a.bot_id)?.map((v) => (
                            <VenueBadge key={v} venue={v} compact />
                          ))}
                          {lv && <Badge tone={lv === 'P0' ? 'bad' : lv === 'P1' ? 'warn' : 'neutral'}>{lv === 'P0' ? <Term k="p0">P0</Term> : lv === 'P1' ? <Term k="p1">P1</Term> : lv}</Badge>}
                        </span>
                        <span className="notif-body">{alertBody(a)}</span>
                        <span className="notif-time">{fmtTime(a.ts)}</span>
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          ) : (
            <Empty icon="bell" title={onlyLive ? '没有实盘告警' : '没有告警'} description="Bot 的 P0 / P1 告警和冻结会出现在这里（保留 14 天）" />
          )}
        </div>
      </Floating>
    </>
  );
}
