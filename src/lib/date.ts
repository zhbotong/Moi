const pad = (n: number) => String(n).padStart(2, '0');

/** 本地时区的 YYYY-MM-DD，用作日历标记的 key */
export const dayKey = (d: Date) => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;

export const startOfDay = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate());
export const startOfMonth = (d: Date) => new Date(d.getFullYear(), d.getMonth(), 1);
export const addDays = (d: Date, n: number) => new Date(d.getFullYear(), d.getMonth(), d.getDate() + n);
export const addMonths = (d: Date, n: number) => new Date(d.getFullYear(), d.getMonth() + n, 1);
export const sameDay = (a: Date, b: Date) => dayKey(a) === dayKey(b);
export const sameMonth = (a: Date, b: Date) => a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth();

export const fmtMD = (d: Date) => `${d.getMonth() + 1}/${d.getDate()}`;
export const fmtCN = (d: Date) => `${d.getMonth() + 1} 月 ${d.getDate()} 日`;
export const fmtMonthCN = (d: Date) => `${d.getFullYear()} 年 ${d.getMonth() + 1} 月`;
export const WEEKDAYS = ['一', '二', '三', '四', '五', '六', '日'];

/** 以周一为首列的 6×7 日期网格 */
export function monthGrid(month: Date): Date[] {
  const first = startOfMonth(month);
  const offset = (first.getDay() + 6) % 7; // 周一 = 0
  const start = addDays(first, -offset);
  return Array.from({ length: 42 }, (_, i) => addDays(start, i));
}
