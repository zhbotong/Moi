import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react';
import { niceRange } from './path';

export interface LineSeries {
  key: string;
  label: string;
  /** CSS 颜色（支持 var(--x)） */
  color: string;
  /** 与 times 等长；null = 这一刻没有数据（线在这里断开，不会连过去） */
  values: (number | null)[];
  dashed?: boolean;
  width?: number;
}

/** 带状区间（例如 μ ± σ） */
export interface LineBand {
  key: string;
  color: string;
  lo: (number | null)[];
  hi: (number | null)[];
}

interface LineChartProps {
  series: LineSeries[];
  bands?: LineBand[];
  /** 毫秒时间戳，升序，与每条序列等长 */
  times: number[];
  height?: number;
  ariaLabel: string;
  /** 悬浮提示与刻度里数值的单位，例如 `bp` */
  unit?: string;
  /** 悬浮提示里数值的小数位 */
  digits?: number;
}

const M = { top: 12, right: 12, bottom: 26, left: 46 };
const p2 = (n: number) => String(n).padStart(2, '0');

/** 手写 SVG 折线图：支持负值（零线加粗）、多序列、虚线、带状区间、时间轴、悬浮十字线 + 提示、←→ 键盘浏览 */
export function LineChart({ series, bands = [], times, height = 220, ariaLabel, unit = '', digits = 1 }: LineChartProps) {
  const wrap = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(640);
  const [hover, setHover] = useState<number | null>(null);

  useEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const ro = new ResizeObserver(([e]) => setWidth(Math.max(240, Math.round(e.contentRect.width))));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const n = times.length;
  const innerW = width - M.left - M.right;
  const innerH = height - M.top - M.bottom;
  const t0 = times[0] ?? 0;
  const t1 = times[n - 1] ?? 1;

  const range = useMemo(() => {
    let lo = Infinity;
    let hi = -Infinity;
    const take = (v: number | null) => {
      if (v != null && Number.isFinite(v)) {
        lo = Math.min(lo, v);
        hi = Math.max(hi, v);
      }
    };
    series.forEach((s) => s.values.forEach(take));
    bands.forEach((b) => {
      b.lo.forEach(take);
      b.hi.forEach(take);
    });
    return niceRange(lo, hi);
  }, [series, bands]);

  const x = (t: number) => M.left + (t1 > t0 ? ((t - t0) / (t1 - t0)) * innerW : innerW / 2);
  const y = (v: number) => M.top + innerH - ((v - range.min) / (range.max - range.min)) * innerH;

  const yTicks = useMemo(() => {
    const out: number[] = [];
    for (let v = range.min; v <= range.max + range.step / 2; v += range.step) out.push(Math.abs(v) < range.step / 1e6 ? 0 : v);
    return out;
  }, [range]);

  const spanMs = t1 - t0;
  const label = (t: number) => {
    const d = new Date(t);
    if (spanMs > 36 * 3_600_000) return `${p2(d.getMonth() + 1)}-${p2(d.getDate())} ${p2(d.getHours())}:${p2(d.getMinutes())}`;
    // 范围只有几分钟时，只到分钟的刻度会全是同一个标签，补上秒
    if (spanMs < 10 * 60_000) return `${p2(d.getHours())}:${p2(d.getMinutes())}:${p2(d.getSeconds())}`;
    return `${p2(d.getHours())}:${p2(d.getMinutes())}`;
  };
  // 刻度个数按标签的实际宽度算（带日期的 11 个字符比只有时分的 5 个字符宽得多），每个标签两侧至少留 24px，窄窗口下不会挤成一团
  const labelW = Math.max(label(t0).length, label(t1).length) * 6.8 + 24;
  const xTickCount = Math.max(2, Math.min(7, Math.floor(innerW / labelW)));
  const xTicks = n < 2 ? [] : Array.from({ length: xTickCount }, (_, i) => t0 + ((t1 - t0) * i) / (xTickCount - 1));

  /** 把一条序列拆成连续的线段（遇到 null 断开） */
  const lines = useMemo(
    () =>
      series.map((s) => {
        let d = '';
        let pen = false;
        s.values.forEach((v, i) => {
          if (v == null || !Number.isFinite(v)) {
            pen = false;
            return;
          }
          d += `${pen ? 'L' : 'M'}${x(times[i]).toFixed(1)},${y(v).toFixed(1)}`;
          pen = true;
        });
        return d;
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [series, times, width, range],
  );

  const bandPaths = useMemo(
    () =>
      bands.map((b) => {
        // 每段连续（两头都有值）的区间画成一个多边形：先沿上沿走，再沿下沿折回
        const parts: string[] = [];
        let run: number[] = [];
        const flush = () => {
          if (run.length > 1) {
            const up = run.map((i) => `${x(times[i]).toFixed(1)},${y(b.hi[i] as number).toFixed(1)}`);
            const down = [...run].reverse().map((i) => `${x(times[i]).toFixed(1)},${y(b.lo[i] as number).toFixed(1)}`);
            parts.push(`M${up.join('L')}L${down.join('L')}Z`);
          }
          run = [];
        };
        b.hi.forEach((hi, i) => (hi != null && b.lo[i] != null ? run.push(i) : flush()));
        flush();
        return parts.join('');
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [bands, times, width, range],
  );

  const onMove = (e: PointerEvent<SVGRectElement>) => {
    if (n === 0) return;
    const r = e.currentTarget.getBoundingClientRect();
    const t = t0 + ((e.clientX - r.left) / r.width) * (t1 - t0);
    // 二分找最近的时间点
    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (times[mid] < t) lo = mid + 1;
      else hi = mid;
    }
    setHover(lo > 0 && Math.abs(times[lo - 1] - t) < Math.abs(times[lo] - t) ? lo - 1 : lo);
  };
  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      e.preventDefault();
      const d = e.key === 'ArrowRight' ? 1 : -1;
      setHover((h) => Math.max(0, Math.min(n - 1, (h ?? (d > 0 ? -1 : n)) + d)));
    } else if (e.key === 'Escape') setHover(null);
  };

  const flip = hover !== null && x(times[hover]) > width * 0.58;
  const fmtV = (v: number | null) => (v == null ? '—' : `${v.toFixed(digits)}${unit}`);
  const hasData = n > 1 && series.some((s) => s.values.some((v) => v != null));

  return (
    <div ref={wrap} className="chart" tabIndex={0} role="img" aria-label={ariaLabel} onKeyDown={onKey} onBlur={() => setHover(null)} onPointerLeave={() => setHover(null)}>
      <svg width={width} height={height} viewBox={`0 0 ${width} ${height}`}>
        {yTicks.map((t) => (
          <g key={t}>
            <line x1={M.left} x2={width - M.right} y1={y(t)} y2={y(t)} className={t === 0 ? 'ch-axis' : 'ch-grid'} />
            <text x={M.left - 8} y={y(t) + 4} className="ch-text" textAnchor="end">
              {Number.isInteger(range.step) ? t : t.toFixed(1)}
            </text>
          </g>
        ))}
        {xTicks.map((t, i) => (
          <text key={i} x={x(t)} y={height - 7} className="ch-text" textAnchor={i === 0 ? 'start' : i === xTicks.length - 1 ? 'end' : 'middle'}>
            {label(t)}
          </text>
        ))}

        {bands.map((b, i) => (
          <path key={b.key} d={bandPaths[i]} fill={b.color} className="lc-band" />
        ))}
        {series.map((s, i) => (
          <path key={s.key} d={lines[i]} fill="none" stroke={s.color} strokeWidth={s.width ?? 1.75} strokeDasharray={s.dashed ? '5 4' : undefined} className="lc-line" />
        ))}

        {hover !== null && (
          <g pointerEvents="none">
            <line x1={x(times[hover])} x2={x(times[hover])} y1={M.top} y2={M.top + innerH} className="ch-cross" />
            {series.map((s) => {
              const v = s.values[hover];
              return v == null ? null : <circle key={s.key} cx={x(times[hover])} cy={y(v)} r={4} fill="var(--surface)" stroke={s.color} strokeWidth={2} />;
            })}
          </g>
        )}
        <rect x={M.left} y={M.top} width={innerW} height={innerH} fill="transparent" onPointerMove={onMove} onPointerDown={onMove} />
        {!hasData && (
          <text x={M.left + innerW / 2} y={M.top + innerH / 2} className="ch-text" textAnchor="middle">
            暂无数据
          </text>
        )}
      </svg>

      {hover !== null && (
        <div className="chart-tip" data-flip={flip || undefined} style={{ left: x(times[hover]), top: M.top + 6 }}>
          <div className="chart-tip-title">{new Date(times[hover]).toLocaleString('zh-CN', { hour12: false })}</div>
          {series.map((s) => (
            <div className="chart-tip-row" key={s.key}>
              <i style={{ background: s.color }} />
              <span>{s.label}</span>
              <b>{fmtV(s.values[hover])}</b>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
