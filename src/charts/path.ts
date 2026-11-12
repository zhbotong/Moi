/** 单调三次插值（Fritsch–Carlson / Steffen）：曲线平滑且不会在数据点之间“冲出”真实范围 */
export function monotonePath(pts: ReadonlyArray<readonly [number, number]>): string {
  const n = pts.length;
  if (n === 0) return '';
  if (n === 1) return `M${pts[0][0]},${pts[0][1]}`;
  const dx: number[] = [];
  const m: number[] = [];
  for (let i = 0; i < n - 1; i++) {
    dx.push(pts[i + 1][0] - pts[i][0]);
    m.push((pts[i + 1][1] - pts[i][1]) / dx[i]);
  }
  const t: number[] = new Array(n);
  t[0] = m[0];
  t[n - 1] = m[n - 2];
  for (let i = 1; i < n - 1; i++) {
    t[i] = m[i - 1] * m[i] <= 0 ? 0 : (3 * (dx[i - 1] + dx[i])) / ((2 * dx[i] + dx[i - 1]) / m[i - 1] + (dx[i] + 2 * dx[i - 1]) / m[i]);
  }
  let d = `M${pts[0][0].toFixed(2)},${pts[0][1].toFixed(2)}`;
  for (let i = 0; i < n - 1; i++) {
    const h = dx[i] / 3;
    d += `C${(pts[i][0] + h).toFixed(2)},${(pts[i][1] + t[i] * h).toFixed(2)} ${(pts[i + 1][0] - h).toFixed(2)},${(pts[i + 1][1] - t[i + 1] * h).toFixed(2)} ${pts[i + 1][0].toFixed(2)},${pts[i + 1][1].toFixed(2)}`;
  }
  return d;
}

/** 让 y 轴落在好看的刻度上：返回 { max, step }，约 3–5 格 */
export function niceScale(rawMax: number): { max: number; step: number } {
  const target = Math.max(rawMax, 1);
  const pow = 10 ** Math.floor(Math.log10(target / 4));
  const step = [1, 2, 2.5, 5, 10].map((k) => k * pow).find((s) => Math.ceil(target / s) <= 5) ?? pow * 10;
  return { max: Math.ceil(target / step) * step, step };
}

/** 带负值的 y 轴：返回 { min, max, step }，把 [lo, hi] 包进好看的刻度（约 3–6 格），范围总是包含 0 附近的真实数据 */
export function niceRange(lo: number, hi: number): { min: number; max: number; step: number } {
  let a = Number.isFinite(lo) ? lo : 0;
  let b = Number.isFinite(hi) ? hi : 1;
  if (a === b) {
    a -= 1;
    b += 1;
  }
  const pad = (b - a) * 0.08;
  a -= pad;
  b += pad;
  const span = b - a;
  const pow = 10 ** Math.floor(Math.log10(span / 4));
  const step = [1, 2, 2.5, 5, 10].map((k) => k * pow).find((s) => span / s <= 6) ?? pow * 10;
  return { min: Math.floor(a / step) * step, max: Math.ceil(b / step) * step, step };
}

