/** 回测作业与录制的类型（对应 /api/backtests、/api/recordings、/api/recorder） */

export type JobStatus = 'queued' | 'running' | 'done' | 'failed' | 'cancelled';

export const JOB_STATUS_LABEL: Record<JobStatus, string> = { queued: '排队中', running: '运行中', done: '已完成', failed: '失败', cancelled: '已取消' };

export interface PaperConfig {
  init_equity_usd: number;
  hl_latency_ms: number;
  lighter_latency_ms: number;
  /** 新接口：按交易所 id 指定的模拟延迟（毫秒） */
  latencies_ms?: Record<string, number>;
  jitter_ms: number;
  depth_haircut: number;
  seed: number;
}

export interface JobConfig {
  pairs: { pair_id: number; symbol: string; session_kind: 'nyse' | '24x7' }[];
  from_ms: number;
  to_ms: number;
  algo: 'e1';
  first_leg: string;
  paper: PaperConfig;
  venue_a?: VenueId;
  venue_b?: VenueId;
  hl_feed: string;
  lt_feed: string;
  feeds?: Record<string, string>;
}

export interface Job {
  id: number;
  strategy_id: number | null;
  strategy_name: string;
  strategy_version: number;
  status: JobStatus;
  /** 0..1 */
  progress: number;
  error: string | null;
  created_at: number;
  started_at: number | null;
  finished_at: number | null;
  summary: { frames: number; trades: number; net_usd: number } | null;
  config: JobConfig | null;
}

export interface ReportPair {
  symbol: string;
  trades: number;
  wins: number;
  net_usd: number;
  avg_net_bp: number;
  avg_hold_min: number;
}

export interface ReportLot {
  pair: string;
  dir: string;
  open_ts: number;
  close_ts: number;
  qty: number;
  entry_edge_bp: number;
  close_cost_bp: number;
  gross_bp: number;
  fees_bp: number;
  funding_bp: number;
  net_bp: number;
  net_usd: number;
  reason: string;
}

export interface Report {
  frames: number;
  events: number;
  start_ms: number;
  end_ms: number;
  trades: number;
  wins: number;
  win_rate: number;
  net_usd: number;
  gross_bp_avg: number;
  fees_bp_avg: number;
  funding_bp_avg: number;
  net_bp_avg: number;
  avg_hold_min: number;
  realized_over_expected: number | null;
  open_lots_at_end: number;
  max_drawdown_usd: number;
  guard_interventions: number;
  by_pair: ReportPair[];
  by_reason: Record<string, number>;
  equity_curve: [number, number][];
  closed: ReportLot[];
  closed_total: number;
  closed_truncated: boolean;
}

export interface JobDetail extends Job {
  report: Report | null;
}

import type { VenueId } from '../../../lib/venues';

export interface Recording {
  feed: string;
  venue: VenueId;
  first_ms: number;
  last_ms: number;
  files: number;
  bytes: number;
}

export type { RecorderStatus } from '../types';

/** 一次回测最长覆盖多久（服务端也限制） */
export const MAX_RANGE_HOURS = 24;
