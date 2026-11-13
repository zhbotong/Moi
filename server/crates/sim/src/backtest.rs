//! 回测：把录制的原始帧按时间顺序回放给引擎、交易核心与模拟交易所，输出报告。
//! 与纸面/实盘用同一个 `Trader`；差别只在成交由 `SimExchange`（保守成交模型）给出。

use crate::paper::Runner;
use crate::replay::Replayer;
use moi_core::trade::Dir;
use moi_core::PairCfg;
use moi_portfolio::ClosedLot;
use moi_recorder::FrameRec;
use moi_trader::{Control, TradeStats, Trader};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize, Default, Clone)]
pub struct PairReport {
    pub symbol: String,
    pub trades: u32,
    pub wins: u32,
    pub net_usd: f64,
    pub avg_net_bp: f64,
    pub avg_hold_min: f64,
}

#[derive(Debug, Serialize, Default, Clone)]
pub struct Report {
    pub frames: usize,
    pub events: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub trades: u32,
    pub wins: u32,
    pub win_rate: f64,
    pub net_usd: f64,
    pub gross_bp_avg: f64,
    pub fees_bp_avg: f64,
    pub funding_bp_avg: f64,
    pub net_bp_avg: f64,
    pub avg_hold_min: f64,
    /// 实现边际 / 预期边际（边际衰减检测用）
    pub realized_over_expected: Option<f64>,
    pub open_lots_at_end: usize,
    pub max_drawdown_usd: f64,
    pub guard_interventions: u64,
    pub stats: TradeStats,
    pub by_pair: Vec<PairReport>,
    pub by_reason: BTreeMap<String, u32>,
    /// (时间戳 ms, 已实现 + 未实现 USD)，每分钟一个点
    pub equity_curve: Vec<(i64, f64)>,
    pub closed: Vec<ClosedLotOut>,
    /// 跨所对冲：每一轮的结果（价差套利为空，不输出）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rounds: Vec<moi_trader::RoundRecord>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ClosedLotOut {
    pub pair: String,
    pub dir: &'static str,
    pub open_ts: i64,
    pub close_ts: i64,
    pub qty: f64,
    pub entry_edge_bp: f64,
    pub close_cost_bp: f64,
    pub gross_bp: f64,
    pub fees_bp: f64,
    pub funding_bp: f64,
    pub net_bp: f64,
    pub net_usd: f64,
    pub reason: String,
}

/// 回放全部帧；`tick_ms` 与实盘的 200ms 一致。
pub fn run_backtest(runner: Runner, pairs: &[PairCfg], frames: &[FrameRec], tick_ms: i64) -> Report {
    run_backtest_with(runner, pairs, frames, tick_ms, &mut |_, _| true)
}

/// 同 `run_backtest`，多一个进度钩子：每处理一批帧调用一次 `hook(已处理帧数, 总帧数)`，返回 `false` 就提前结束
/// （取消；已经跑出来的部分照常汇总进报告）。钩子只读不改状态，所以不影响结果的确定性。
pub fn run_backtest_with(mut runner: Runner, pairs: &[PairCfg], frames: &[FrameRec], tick_ms: i64, hook: &mut dyn FnMut(usize, usize) -> bool) -> Report {
    let mut rp = Replayer::new(pairs);
    let mut rep = Report { frames: frames.len(), ..Default::default() };
    if frames.is_empty() {
        return rep;
    }
    rep.start_ms = frames[0].ts_ms;
    runner.control(Control::Resume, rep.start_ms);
    let mut next_tick = (rep.start_ms / tick_ms + 1) * tick_ms;
    let mut next_eq = rep.start_ms + 60_000;
    let (mut peak, mut max_dd) = (0.0f64, 0.0f64);
    for (i, f) in frames.iter().enumerate() {
        if i % 512 == 0 && !hook(i, frames.len()) {
            break;
        }
        let evs = rp.ingest(f);
        if evs.is_empty() {
            continue;
        }
        while next_tick <= f.ts_ms {
            runner.tick(next_tick);
            if next_tick >= next_eq {
                let snap = runner.trader.snapshot(&runner.engine, next_tick);
                let eq = snap.realized_total_usd + snap.unrealized_usd;
                rep.equity_curve.push((next_tick, eq));
                peak = peak.max(eq);
                max_dd = max_dd.max(peak - eq);
                next_eq += 60_000;
            }
            next_tick += tick_ms;
        }
        for ev in &evs {
            runner.market(ev);
            rep.events += 1;
        }
        rep.end_ms = f.ts_ms;
    }
    // 收尾：再走几秒让在途订单落地
    for _ in 0..50 {
        runner.tick(next_tick);
        next_tick += tick_ms;
    }
    // 终点再记一个权益点：范围不足一分钟、或者最后一个整分钟之后才平的仓，曲线也要有它们的结果
    let snap = runner.trader.snapshot(&runner.engine, next_tick);
    let eq = snap.realized_total_usd + snap.unrealized_usd;
    if rep.equity_curve.last().map_or(true, |(t, _)| *t < rep.end_ms) {
        rep.equity_curve.push((rep.end_ms.max(rep.start_ms), eq));
    }
    peak = peak.max(eq);
    max_dd = max_dd.max(peak - eq);
    rep.max_drawdown_usd = max_dd;
    summarize(&mut rep, &runner);
    rep.rounds = runner.log.iter().filter_map(|e| if let moi_trader::TradeEvent::RoundEnded { record } = e { Some(record.clone()) } else { None }).collect();
    rep
}

fn summarize(rep: &mut Report, r: &Runner) {
    let closed: Vec<&ClosedLot> = r.trader.port.closed().collect();
    rep.trades = closed.len() as u32;
    rep.wins = closed.iter().filter(|c| c.net_usd > 0.0).count() as u32;
    rep.win_rate = if rep.trades > 0 { rep.wins as f64 / rep.trades as f64 } else { 0.0 };
    rep.net_usd = closed.iter().map(|c| c.net_usd).sum();
    let n = closed.len().max(1) as f64;
    rep.gross_bp_avg = closed.iter().map(|c| c.gross_bp).sum::<f64>() / n;
    rep.fees_bp_avg = closed.iter().map(|c| c.fees_bp).sum::<f64>() / n;
    rep.funding_bp_avg = closed.iter().map(|c| c.funding_bp).sum::<f64>() / n;
    rep.net_bp_avg = closed.iter().map(|c| c.net_bp).sum::<f64>() / n;
    rep.avg_hold_min = closed.iter().map(|c| (c.close_ts - c.open_ts) as f64 / 60_000.0).sum::<f64>() / n;
    let (mut e, mut x) = (0.0, 0.0);
    for c in &closed {
        e += c.expected_margin_bp;
        x += c.realized_margin_bp;
    }
    rep.realized_over_expected = (e > 0.0).then(|| x / e);
    rep.open_lots_at_end = r.trader.port.lot_count();
    rep.guard_interventions = r.trader.guard.interventions;
    rep.stats = r.trader.stats.clone();
    let mut by: BTreeMap<u16, PairReport> = BTreeMap::new();
    for c in &closed {
        let p = by.entry(c.pair).or_insert_with(|| PairReport { symbol: r.engine.symbol(c.pair as usize).to_string(), ..Default::default() });
        p.trades += 1;
        p.wins += (c.net_usd > 0.0) as u32;
        p.net_usd += c.net_usd;
        p.avg_net_bp += c.net_bp;
        p.avg_hold_min += (c.close_ts - c.open_ts) as f64 / 60_000.0;
        *rep.by_reason.entry(c.reason.clone()).or_insert(0) += 1;
    }
    rep.by_pair = by
        .into_values()
        .map(|mut p| {
            let n = p.trades.max(1) as f64;
            p.avg_net_bp /= n;
            p.avg_hold_min /= n;
            p
        })
        .collect();
    rep.closed = closed
        .iter()
        .map(|c| ClosedLotOut {
            pair: r.engine.symbol(c.pair as usize).to_string(),
            dir: match c.dir {
                Dir::Plus => "+",
                Dir::Minus => "-",
            },
            open_ts: c.open_ts,
            close_ts: c.close_ts,
            qty: c.qty,
            entry_edge_bp: c.entry_edge_bp,
            close_cost_bp: c.close_cost_bp,
            gross_bp: c.gross_bp,
            fees_bp: c.fees_bp,
            funding_bp: c.funding_bp,
            net_bp: c.net_bp,
            net_usd: c.net_usd,
            reason: c.reason.clone(),
        })
        .collect();
}

#[allow(dead_code)]
fn _t(_: Trader) {}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_strategy::Engine;
    use crate::exchange::{SimConfig, SimExchange};
    use moi_accounts::{Algo, FirstLeg, LaneCfg};
    use moi_core::trade::LaneId;
    use moi_core::Venue;
    use moi_strategy::{Calendar, LighterTier, PairMeta, Params};
    use moi_trader::TradeParams;

    const T0: i64 = 1_793_980_800_000; // 2026-11-06 16:00 UTC（美东 11:00，RTH）

    fn pair() -> PairCfg {
        PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() }
    }
    fn runner() -> Runner {
        let meta = PairMeta { hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 4, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
        let engine = Engine::new(vec![(pair(), meta)], Params::default(), Calendar::nyse_default());
        let lane = LaneCfg {
            id: LaneId(0), name: "l0".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
            hl_account: String::new(), hl_signer: String::new(), lighter_l1: String::new(), lighter_account_index: 0, bucket_hl: 0, bucket_lighter: 1,
        };
        let trader = Trader::new(TradeParams { layers: 1, ..Default::default() }, vec![lane]);
        Runner::new(engine, trader, SimExchange::new(SimConfig { jitter_ms: 0, ..Default::default() }, vec![LaneId(0)]))
    }

    fn fr(ts: i64, venue: Venue, text: String) -> FrameRec {
        FrameRec { ts_ms: ts, venue, text }
    }
    fn hl_book(ts: i64, bid: f64, ask: f64) -> FrameRec {
        fr(ts, Venue::Hyperliquid, format!(r#"{{"channel":"l2Book","data":{{"coin":"io:NVDA","time":{ts},"levels":[[{{"px":"{bid:.2}","sz":"100","n":1}}],[{{"px":"{ask:.2}","sz":"100","n":1}}]]}}}}"#))
    }
    fn hl_ctx(ts: i64) -> FrameRec {
        fr(ts, Venue::Hyperliquid, r#"{"channel":"activeAssetCtx","data":{"coin":"io:NVDA","ctx":{"funding":"0.0","oraclePx":"100.01","markPx":"100.01","premium":"0.0","openInterest":"1"}}}"#.into())
    }
    fn lt_book(ts: i64, bid: f64, ask: f64, nonce: u64) -> FrameRec {
        fr(ts, Venue::Lighter, format!(r#"{{"channel":"order_book:15","offset":{nonce},"order_book":{{"code":0,"asks":[{{"price":"{ask:.2}","size":"100.0"}}],"bids":[{{"price":"{bid:.2}","size":"100.0"}}],"offset":{nonce},"nonce":{nonce},"begin_nonce":0}},"timestamp":{ts},"type":"subscribed/order_book"}}"#))
    }
    fn lt_ctx(ts: i64) -> FrameRec {
        fr(ts, Venue::Lighter, format!(r#"{{"channel":"market_stats:15","market_stats":{{"index_price":"100.01","mark_price":"100.01","current_funding_rate":"0.0","premium":"0.0","open_interest":"1"}},"timestamp":{ts},"type":"update/market_stats"}}"#))
    }

    /// 40 分钟平稳 → 价差拉开 30bp 持续 12 秒 → 收敛，再走 40 秒
    fn scenario() -> Vec<FrameRec> {
        let mut v = vec![fr(T0 - 1, Venue::Lighter, r#"{"session_id":"s","type":"connected"}"#.into())];
        let mut nonce = 1u64;
        let end = T0 + 40 * 60_000 + 60_000;
        let mut t = T0;
        while t < end {
            let (a, b) = if t >= T0 + 40 * 60_000 && t < T0 + 40 * 60_000 + 12_000 { ((100.30, 100.32), (100.00, 100.02)) } else { ((100.00, 100.02), (100.00, 100.02)) };
            v.push(hl_book(t, a.0, a.1));
            nonce += 1;
            v.push(lt_book(t, b.0, b.1, nonce));
            v.push(hl_ctx(t));
            v.push(lt_ctx(t));
            t += 1000;
        }
        v
    }

    #[test]
    fn backtest_reports_a_profitable_round_trip_and_is_deterministic() {
        let frames = scenario();
        let rep = run_backtest(runner(), &[pair()], &frames, 200);
        assert_eq!(rep.trades, 1, "{rep:#?}");
        assert_eq!(rep.wins, 1);
        assert!(rep.net_usd > 0.0 && rep.gross_bp_avg > 15.0, "{rep:#?}");
        assert_eq!(rep.open_lots_at_end, 0);
        assert_eq!(rep.by_reason.get("take-profit"), Some(&1));
        assert_eq!(rep.by_pair[0].symbol, "NVDA");
        assert!(rep.equity_curve.len() >= 35);
        assert!(rep.realized_over_expected.unwrap() > 0.5);
        assert_eq!(rep.guard_interventions, 0);
        // 报告可序列化，且同一数据两次回测结果逐字节一致
        let j1 = serde_json::to_string(&rep).unwrap();
        let j2 = serde_json::to_string(&run_backtest(runner(), &[pair()], &frames, 200)).unwrap();
        assert_eq!(j1, j2);
    }

    #[test]
    fn empty_input_gives_empty_report() {
        let rep = run_backtest(runner(), &[pair()], &[], 200);
        assert_eq!(rep.trades, 0);
        assert!(rep.closed.is_empty());
    }
}
