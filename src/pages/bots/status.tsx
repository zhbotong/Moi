import { fmtDuration } from '../../lib/format';
import { Tooltip } from '../../ui/Tooltip';
import { Badge } from '../../ui/misc';
import { SESSION_LABEL } from '../strategies/signal';
import type { Bot, BotEvent, HealthIssue } from './types';

type Tone = 'good' | 'warn' | 'bad' | 'neutral';

/** “可以开仓、却一直没有开 / 平仓”超过这么久，就提示一下（暂定值） */
export const IDLE_WARN_MS = 60 * 60_000;

/** 一个 Bot 现在的健康状态。`state === 'running'` 只说明进程活着，不说明它在交易 */
export type HealthKind =
  | 'error'
  | 'stopped'
  | 'stopping'
  | 'kill'
  | 'auto_paused'
  | 'paused'
  | 'nopairs'
  | 'starting'
  | 'limited'
  | 'partial'
  | 'idle'
  | 'closed'
  | 'warmup'
  | 'waiting'
  | 'hedge_waiting'
  | 'hedge_blocked'
  | 'hedge_balance'
  | 'hedge_liquidation'
  | 'ok';

export interface BotHealthView {
  kind: HealthKind;
  tone: Tone;
  /** 徽标上的字 */
  text: string;
  /** 徽标下面的一行原因（没有就不显示） */
  reason?: string;
  /** 悬停提示：完整原因 */
  detail?: string;
  /** 是否该有人看一眼：总览的“需要你处理”只收这些 */
  attention: 'bad' | 'warn' | null;
}

const ISSUE_SHORT: Record<HealthIssue['code'], string> = {
  risk_disabled: '被风控停用',
  data: '行情或映射异常',
  closed: '不在可开仓时段',
  warmup: '预热中',
  gate: '暂不满足开仓条件',
};

const issueLine = (i: HealthIssue) => `${i.symbol}：${i.code === 'risk_disabled' ? i.detail : `${ISSUE_SHORT[i.code]}（${i.detail}）`}`;

/** 休市原因的中文：后端给的是引擎里的时段代码（`WEEKEND`、`PRE（开收盘窗口，只平不开）`…） */
export function closedText(detail: string): string {
  const [state, ...rest] = detail.split('（');
  return `${SESSION_LABEL[state] ?? state}${rest.length ? `（${rest.join('（')}` : ''}，现在不开仓`;
}

function issueReason(issues: HealthIssue[]): string {
  const first = issues[0];
  return `${first.symbol} ${ISSUE_SHORT[first.code]}${issues.length > 1 ? ` 等 ${issues.length} 个` : ''}`;
}

/**
 * Bot 的健康状态：停止 / 异常 / 停止中 / Kill / 暂停（等你恢复或系统自停）/ 运行中的各种情形。
 * 旧后端没有 `summary.health` 时退回“运行中”，不乱猜。
 */
export function botHealth(b: Pick<Bot, 'state' | 'summary' | 'stopping'> & Partial<Pick<Bot, 'live' | 'pairs'>>, now = Date.now()): BotHealthView {
  if (b.state === 'error') return { kind: 'error', tone: 'bad', text: '异常停止', reason: b.summary?.error ?? undefined, attention: 'bad' };
  if (b.state === 'stopped') return { kind: 'stopped', tone: 'neutral', text: '已停止', attention: null };
  if (b.stopping) return { kind: 'stopping', tone: 'warn', text: '停止中（先平仓）', attention: null };
  const s = b.summary;
  if (s && s.kill !== 'None') {
    return { kind: 'kill', tone: 'bad', text: `Kill ${s.kill}`, reason: '所有 Bot 不能开新仓，直到在「全局风控」解除', attention: 'bad' };
  }
  const hedge = s?.hedge;
  if (hedge?.warned) return { kind: 'hedge_liquidation', tone: 'bad', text: '爆仓预警', reason: hedge.min_dist_pct == null ? '爆仓距离未知，已停止加仓' : `最近一条腿离爆仓 ${hedge.min_dist_pct.toFixed(2)}%`, attention: 'bad' };
  if (s?.paused) {
    const auto = b.live?.status?.auto_pause;
    if (auto) return { kind: 'auto_paused', tone: 'bad', text: '暂停·系统自停', reason: auto, detail: `系统自动暂停了开仓（已有仓位照常管理）：${auto}。排查完再手动「恢复交易」。`, attention: 'bad' };
    return { kind: 'paused', tone: 'warn', text: '暂停·等你恢复', reason: '启动后默认暂停：先看一会儿信号，再点「恢复交易」', attention: null };
  }
  if (hedge?.phase === 'waiting') return { kind: 'hedge_waiting', tone: 'neutral', text: '等待下一轮', reason: hedge.until_ms == null ? undefined : `预计 ${new Date(hedge.until_ms).toLocaleString()} 再选标的`, attention: null };
  if (hedge?.phase === 'blocked') {
    const balance = /余额|权益|名义额|最小下单/.test(hedge.blocked_reason ?? '');
    return { kind: balance ? 'hedge_balance' : 'hedge_blocked', tone: 'warn', text: balance ? '余额不足' : '没有合格的标的', reason: hedge.blocked_reason ?? undefined, attention: 'warn' };
  }
  const h = s?.health;
  if (!h) return { kind: 'ok', tone: 'good', text: '运行中', attention: null };
  if (h.pairs_total === 0) {
    // 快照里还没有匹配对：刚启动；或者这个 Bot 里的匹配对全都没启用
    if (b.pairs && b.pairs.length > 0 && b.pairs.every((p) => !p.enabled)) return { kind: 'nopairs', tone: 'warn', text: '运行·没有启用的匹配对', reason: '这个 Bot 里的匹配对全都没启用，只看信号、不会开仓', attention: 'warn' };
    return { kind: 'starting', tone: 'neutral', text: '运行·连接行情…', attention: null };
  }
  const broken = h.issues.filter((i) => i.code === 'risk_disabled' || i.code === 'data');
  const detail = h.issues.map(issueLine).join('\n');
  if (h.pairs_ready === 0) {
    if (broken.length > 0) return { kind: 'limited', tone: 'warn', text: '运行·受限', reason: `${issueReason(broken)}，现在不会开仓`, detail, attention: 'warn' };
    const kinds = new Set(h.issues.map((i) => i.code));
    if (kinds.size === 1 && kinds.has('closed')) return { kind: 'closed', tone: 'neutral', text: '运行·休市', reason: closedText(h.issues[0].detail), detail: h.issues.map((i) => `${i.symbol}：${closedText(i.detail)}`).join('\n'), attention: null };
    if (kinds.size === 1 && kinds.has('warmup')) return { kind: 'warmup', tone: 'neutral', text: '运行·预热中', reason: h.issues[0].detail, detail, attention: null };
    return { kind: 'waiting', tone: 'neutral', text: '运行·暂不开仓', reason: issueReason(h.issues), detail, attention: null };
  }
  if (broken.length > 0) return { kind: 'partial', tone: 'warn', text: `运行·部分受限 ${h.pairs_ready}/${h.pairs_total}`, reason: issueReason(broken), detail, attention: 'warn' };
  if (h.idle_since_ms != null && now - h.idle_since_ms >= IDLE_WARN_MS) {
    const span = fmtDuration(now - h.idle_since_ms);
    return { kind: 'idle', tone: 'warn', text: '运行·无成交', reason: `可以开仓，但已 ${span}没有开 / 平仓`, detail: `有 ${h.pairs_ready} 个匹配对满足开仓条件，最近一次开 / 平仓（或进入可开仓状态）在 ${span}前。没有价差机会是正常的；如果你预期它该有动静，去「信号」里看边际。`, attention: 'warn' };
  }
  return { kind: 'ok', tone: 'good', text: '运行中', attention: null };
}

/** 排序用的“该不该先看”：越小越要先看。异常 / 自停 / Kill → 受限 / 无成交 → 暂停等你 → 正常 → 已停止 */
export function healthRank(b: Parameters<typeof botHealth>[0]): number {
  const h = botHealth(b);
  if (h.kind === 'stopped') return 5;
  if (h.attention === 'bad') return 0;
  if (h.attention === 'warn') return 1;
  if (h.kind === 'paused' || h.kind === 'stopping') return 2;
  if (h.tone === 'neutral') return 4;
  return 3;
}

/** 状态徽标。`withReason`：在徽标下面再写一行原因（表格里用）；悬停有完整原因 */
export function StatusBadge({ b, withReason = false }: { b: Pick<Bot, 'state' | 'summary' | 'stopping'> & Partial<Pick<Bot, 'live' | 'pairs'>>; withReason?: boolean }) {
  const h = botHealth(b);
  const badge = (
    <Badge tone={h.tone} dot={b.state === 'running'}>
      {h.text}
    </Badge>
  );
  return (
    <>
      {h.detail ? <Tooltip content={<span className="hs-tip">{h.detail}</span>}>{badge}</Tooltip> : badge}
      {withReason && h.reason && <div className={`hs-reason${h.attention ? ` is-${h.attention}` : ''}`}>{h.reason}</div>}
    </>
  );
}

export const CLOSE_REASON: Record<string, string> = {
  'take-profit': '止盈',
  stop: '止损',
  'time-stop': '时间止损',
  'kill-flatten': 'Kill 平仓',
};

export const EVENT_KIND_LABEL: Record<string, string> = {
  Control: '控制',
  IntentStarted: '开始下单',
  Execution: '执行诊断',
  Fill: '成交',
  LotOpened: '开仓',
  LotClosed: '平仓',
  IntentAborted: '下单中止',
  Handover: '移交守护',
  GuardOrder: '守护单',
  GuardFreeze: '冻结',
  GuardResolved: '解冻',
  Risk: '风控',
  Alert: '告警',
};

const n = (v: unknown, d = 2) => (typeof v === 'number' && Number.isFinite(v) ? v.toFixed(d) : '—');

/** 一条事件的一句话描述。`symbolOf` 把引擎里的本地品种序号换成品种名 */
export function describeEvent(e: BotEvent, symbolOf: (idx: unknown) => string): string {
  const v = (e.data[e.kind] ?? {}) as Record<string, unknown>;
  const dir = (d: unknown) => (d === '+' ? '卖 HL 买 Lighter' : '买 HL 卖 Lighter');
  switch (e.kind) {
    case 'Control':
    case 'Risk':
      return String(e.data[e.kind] ?? '');
    case 'Alert':
      return `${String(v.level ?? '')} ${String(v.msg ?? '')}`;
    case 'LotOpened':
      return `${symbolOf(v.pair)} ${dir(v.dir)} · 数量 ${n(v.qty, 4)} · 入场边际 ${n(v.entry_edge_bp, 1)}bp`;
    case 'LotClosed': {
      const c = (v.closed ?? {}) as Record<string, unknown>;
      return `${symbolOf(c.pair)} ${CLOSE_REASON[String(c.reason)] ?? String(c.reason)} · 净 ${n(c.net_bp, 1)}bp（${typeof c.net_usd === 'number' ? (c.net_usd >= 0 ? '+' : '−') + '$' + Math.abs(c.net_usd).toFixed(2) : '—'}）`;
    }
    case 'Fill':
      return `${symbolOf(v.pair)} ${v.venue === 'hyperliquid' ? 'Hyperliquid' : 'Lighter'} ${v.side === 'buy' || v.side === 'Buy' ? '买' : '卖'} ${n(v.qty, 4)} @ ${n(v.px, 2)}${v.guard ? '（守护单）' : ''}`;
    case 'Execution': {
      if (v.stage === 'close_budget_blocked') return `${symbolOf(v.pair)} 暂缓止盈 · 当前可执行价格和成本预算无法满足净收益底线 ${n(v.target_bp, 1)}bp`;
      if (v.stage === 'close_budget') return `${symbolOf(v.pair)} 止盈预算 · 计划净收益 $${n(v.planned_net_usd, 4)} / 要求 $${n(v.target_usd, 4)} · 首腿限价 ${n(v.first_limit)} · 常态补腿预留 ${n(v.hedge_slip_bp, 1)}bp + 延迟余量 ${n(v.latency_buffer_bp, 1)}bp`;
      if (v.stage === 'close_decision') return `${symbolOf(v.pair)} ${CLOSE_REASON[String(v.reason)] ?? String(v.reason)} · 首腿限价 ${n(v.first_limit)}`;
      const stage = ({ decision: '决策', send: '发送', arrival: '模拟到达评估', response: '回报', overflow: '记录溢出' } as Record<string, string>)[String(v.stage)] ?? String(v.stage);
      const outcome = ({ filled: '有成交', no_fill: '未即时匹配', price_outside_limit: '限价未覆盖当前盘口', insufficient_depth_or_step: '可成交深度或数量步长不足', stale_book: '盘口过期或不可用，未模拟成交', no_reducible_position: '没有可减仓位', rejected: '被拒绝', accepted: '已接受，等待成交回报', resting: '已挂出', transport_error: '传输异常，待对账', invalid_response: '响应无法识别', sign_error: '签名失败', prepare_error: '准备失败' } as Record<string, string>)[String(v.outcome)] ?? '';
      return `${symbolOf(v.pair)} ${String(v.venue ?? '')} · ${stage}${outcome ? ` · ${outcome}` : ''} · 限价 ${n(v.limit_px)} · 盘口年龄 ${n(v.book_age_ms, 0)}ms · 累计 ${n(v.elapsed_ms, 0)}ms`;
    }
    case 'IntentStarted':
      return `${symbolOf(v.pair)} ${dir(v.dir)} · 数量 ${n(v.qty, 4)} · 边际 ${n(v.margin_bp, 1)}bp / 阈值 ${n(v.threshold_bp, 1)}bp`;
    case 'IntentAborted':
    case 'Handover':
      return String(v.reason ?? '');
    case 'GuardOrder':
      return `${symbolOf(v.pair)} ${v.plan === 'Complete' || v.plan === 'complete' ? '补腿' : '回滚'} · ${String(v.venue)} ${n(v.qty, 4)} · 第 ${String(v.attempt)} 次 · 滑点 ${n(v.slip_bp, 0)}bp`;
    case 'GuardFreeze':
      return `${symbolOf(v.pair)} 已冻结：${String(v.reason ?? '')}`;
    case 'GuardResolved':
      return `${symbolOf(v.pair)} 对冲敞口已处理`;
    default:
      return JSON.stringify(e.data[e.kind] ?? e.data).slice(0, 160);
  }
}
