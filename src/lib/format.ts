/** 千分位数字。负零（`-0`）显示成 `0`，不要出现“$-0”这种东西 */
export const fmt = (n: number, decimals = 0) =>
  (Object.is(n, -0) ? 0 : n).toLocaleString('en-US', { minimumFractionDigits: decimals, maximumFractionDigits: decimals });

export const fmtSigned = (n: number, decimals = 0) => `${n >= 0 ? '+' : '−'}${fmt(Math.abs(n), decimals)}`;

export function fmtAgo(minutes: number): string {
  if (minutes < 1) return '刚刚';
  if (minutes < 60) return `${Math.round(minutes)} 分钟前`;
  if (minutes < 60 * 24) return `${Math.round(minutes / 60)} 小时前`;
  return `${Math.round(minutes / 1440)} 天前`;
}

/** 一段时间（毫秒）→「不到 1 分钟 / 12 分钟 / 3 小时 / 2 天」 */
export function fmtDuration(ms: number): string {
  const m = ms / 60_000;
  if (m < 1) return '不到 1 分钟';
  if (m < 60) return `${Math.round(m)} 分钟`;
  if (m < 60 * 24) return `${m < 600 ? (m / 60).toFixed(1).replace(/\.0$/, '') : Math.round(m / 60)} 小时`;
  return `${Math.round(m / 1440)} 天`;
}

/** 毫秒时间戳 → 本地时间「MM-DD HH:mm」（真实后端数据用，演示 mock 的固定「今天」不适用） */
export function fmtTime(ms: number): string {
  const d = new Date(ms);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** 0x1234…abcd */
export function shortAddr(a: string | null | undefined, head = 6, tail = 4): string {
  if (!a) return '—';
  return a.length <= head + tail + 1 ? a : `${a.slice(0, head)}…${a.slice(-tail)}`;
}

export const fmtUsd = (n: number | null | undefined, decimals = 2) => (n == null ? '—' : `$${fmt(n, decimals)}`);

/** 价格：大价格留 2 位小数，小价格保留约 5 位有效数字（0.036190 / 4,072.90 / 75,731） */
export function fmtPrice(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '—';
  const a = Math.abs(n);
  if (a >= 10000) return fmt(n, 0);
  if (a >= 100) return fmt(n, 2);
  if (a >= 1) return fmt(n, 4);
  if (a === 0) return '0';
  const digits = Math.min(10, Math.max(4, 5 - Math.floor(Math.log10(a)) - 1));
  return n.toFixed(digits);
}

/** 价差：+12.3bp / −0.8bp；超过 100bp 不留小数 */
export function fmtBp(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '—';
  return `${n >= 0 ? '+' : '−'}${Math.abs(n).toFixed(Math.abs(n) < 100 ? 1 : 0)}bp`;
}

/** 大数缩写：1.2K / 3.4M / 5.6B（用于成交额、未平仓量） */
export function fmtCompact(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '—';
  const a = Math.abs(n);
  if (a >= 1e9) return `${(n / 1e9).toFixed(2)}B`;
  if (a >= 1e6) return `${(n / 1e6).toFixed(2)}M`;
  if (a >= 1e3) return `${(n / 1e3).toFixed(1)}K`;
  return n.toFixed(a >= 100 ? 0 : 2);
}

/** 带正负号的美元盈亏：+$12.34 / −$5.00 */
export function fmtPnl(n: number | null | undefined, decimals = 2): string {
  if (n == null || !Number.isFinite(n)) return '—';
  return `${n >= 0 ? '+' : '−'}$${fmt(Math.abs(n), decimals)}`;
}

/** 盈亏的文字颜色类（沿用全局的 .up / .down） */
export const pnlClass = (n: number | null | undefined): string => (n == null || n === 0 ? '' : n > 0 ? 'up' : 'down');
