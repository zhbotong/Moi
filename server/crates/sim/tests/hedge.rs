//! 跨所对冲策略的端到端测试：纸面 Runner（引擎 + 交易核心 + 带保证金模型的模拟交易所）+ 合成行情。
//!
//! 1. 一整轮走完：选标的 → 按标的设杠杆 → 分批建仓 → 持有 → 分批平仓 → 等待 → 下一轮换标的；全程两腿基本对冲；
//! 2. 价格单边走、空腿逼近爆仓：预警 → 两腿等比减仓 → 再次逼近时整轮平仓，交易所（模拟）一次都没强平；
//! 3. 余额不够时不开新一轮，暂停时也不开。

use moi_accounts::{Algo, FirstLeg, LaneCfg};
use moi_core::trade::LaneId;
use moi_core::{CtxUpdate, Event, Level, LinkState, PairCfg, Payload, Px, Qty, Venue};
use moi_sim::{MarginModel, Runner, SimConfig, SimExchange};
use moi_strategy::{Calendar, Engine, LighterTier, PairMeta, Params, SessionKind};
use moi_trader::{Control, HedgeCfg, HedgeParams, TradeEvent, TradeParams, Trader};

/// 2026-11-06 16:00 UTC（整点）
const T0: i64 = 1_793_980_800_000;
const LANE: LaneId = LaneId(0);
const HL_MMR: f64 = 1.0 / 30.0;
const LT_MMR: f64 = 0.03;

struct Mkt {
    /// 每个品种的中间价（两所一样）
    mid: Vec<f64>,
    /// 每个品种 Hyperliquid / Lighter 的资金费（bp/h）
    funding: Vec<(f64, f64)>,
}

fn lv(p: f64, q: f64) -> Level {
    Level { px: Px::from_f64(p), qty: Qty::from_f64(q) }
}
fn ev(venue: Venue, pair: u16, ts: i64, payload: Payload) -> Event {
    Event { ts_mono_ns: 0, ts_wall_ms: ts, ts_exch_ms: Some(ts), venue, pair, payload }
}

fn lane() -> LaneCfg {
    LaneCfg {
        id: LANE, name: "lane0".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xAgent".into(), lighter_l1: "0xL1".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    }
}

fn runner(symbols: &[&str], cfg: HedgeCfg, hp: HedgeParams, equity: f64) -> Runner {
    let pairs = symbols
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let cfg = PairCfg { symbol: s.to_string(), hl_coin: format!("io:{s}"), lighter_market_id: 10 + i as u32, enabled: true, qty_step: "0.001".into() };
            let meta = PairMeta {
                hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 3, lighter_min_base: 0.01, qty_step: 0.001, mapping_ok: true,
                session_kind: SessionKind::Continuous, hl_max_leverage: 15, hl_cross_supported: true, lighter_max_leverage: 10.0, hl_mmr: Some(HL_MMR), lighter_mmr: Some(LT_MMR), ..Default::default()
            };
            (cfg, meta)
        })
        .collect::<Vec<_>>();
    let n = pairs.len();
    let engine = Engine::new(pairs, Params::default(), Calendar::nyse_default());
    let mut params = TradeParams::default();
    // 这些测试要覆盖 5–10x 的按标的杠杆；生产默认的全局 3x 上限会挡住它们。
    params.risk.max_leg_leverage = 10.0;
    let mut trader = Trader::new(params, vec![lane()]);
    trader.enable_hedge(cfg, hp);
    let mut cmds = vec![];
    trader.control(Control::Resume, T0, &mut cmds);
    let sim = SimExchange::new(SimConfig { jitter_ms: 0, init_equity_usd: equity, margin: Some(MarginModel { mmr: vec![(HL_MMR, LT_MMR); n], hl_cross: vec![true; n], liq_penalty_frac: 0.005 }), ..Default::default() }, vec![LANE]);
    Runner::new(engine, trader, sim)
}

/// 两所的盘口：中间价两边各 1bp，每边 5 档、每档 4 个，档距 1bp
fn books(r: &mut Runner, m: &Mkt, ts: i64) {
    for (i, mid) in m.mid.iter().enumerate() {
        let tick = mid * 1e-4;
        let bids: Vec<Level> = (0..5).map(|k| lv(mid - tick * (1 + k) as f64, 4.0)).collect();
        let asks: Vec<Level> = (0..5).map(|k| lv(mid + tick * (1 + k) as f64, 4.0)).collect();
        r.market(&ev(Venue::Hyperliquid, i as u16, ts, Payload::BookSnapshot { bids: bids.clone(), asks: asks.clone(), nonce: None }));
        r.market(&ev(Venue::Lighter, i as u16, ts, Payload::BookSnapshot { bids, asks, nonce: Some(ts as u64) }));
        let (fa, fb) = m.funding[i];
        r.market(&ev(Venue::Hyperliquid, i as u16, ts, Payload::Ctx(CtxUpdate { oracle: Some(*mid), mark: Some(*mid), funding_bp_h: Some(fa), ..Default::default() })));
        r.market(&ev(Venue::Lighter, i as u16, ts, Payload::Ctx(CtxUpdate { index: Some(*mid), mark: Some(*mid), funding_bp_h: Some(fb), ..Default::default() })));
    }
}

fn link_up(r: &mut Runner) {
    r.market(&ev(Venue::Hyperliquid, 0, T0, Payload::Link(LinkState::Up)));
    r.market(&ev(Venue::Lighter, 0, T0, Payload::Link(LinkState::Up)));
}

/// 净敞口（两所持仓之和，基础币）里最大的那个
fn max_net(r: &Runner, n: usize) -> f64 {
    (0..n as u16).map(|p| (r.sim.position(LANE, Venue::Hyperliquid, p).to_f64() + r.sim.position(LANE, Venue::Lighter, p).to_f64()).abs()).fold(0.0, f64::max)
}

fn rounds(r: &Runner) -> Vec<moi_trader::RoundRecord> {
    r.log.iter().filter_map(|e| if let TradeEvent::RoundEnded { record } = e { Some(record.clone()) } else { None }).collect()
}

fn texts(r: &Runner) -> Vec<String> {
    r.log
        .iter()
        .filter_map(|e| match e {
            TradeEvent::Hedge { msg, .. } => Some(msg.clone()),
            TradeEvent::Alert { level, msg } => Some(format!("[{level}] {msg}")),
            _ => None,
        })
        .collect()
}

#[test]
fn a_round_builds_in_slices_holds_unwinds_waits_and_the_next_round_switches_symbol() {
    let cfg = HedgeCfg { hold_min_minutes: 2.0, hold_max_minutes: 3.0, wait_min_minutes: 1.0, wait_max_minutes: 2.0, leverage: 5.0, liq_threshold_pct: 5.0, max_leg_usd: 1000.0, seed: 7 };
    let hp = HedgeParams { slice_gap_s: 1.0, slice_jitter_s: 0.5, unwind_max_min: 2.0, ..Default::default() };
    let mut r = runner(&["SNDK", "NVDA"], cfg, hp, 5000.0);
    let m = Mkt { mid: vec![100.0, 50.0], funding: vec![(0.0, 0.0), (0.0, 0.0)] };
    link_up(&mut r);
    let (mut t, mut worst_net) = (T0, 0.0f64);
    let mut built_seen: Vec<(u64, u16, f64, f64, f64, u32, f64)> = Vec::new();
    while t < T0 + 16 * 60_000 {
        t += 200;
        if t % 1000 == 0 {
            books(&mut r, &m, t);
        }
        r.tick(t);
        worst_net = worst_net.max(max_net(&r, 2));
        // 建满的那一刻：记下两腿持仓和杠杆
        if let Some(v) = r.trader.hedge_view(&r.engine, t).and_then(|h| h.round) {
            if v.phase == "holding" && !built_seen.iter().any(|(no, ..)| *no == v.no) {
                let p = v.pair;
                built_seen.push((v.no, p, r.sim.position(LANE, Venue::Hyperliquid, p).to_f64(), r.sim.position(LANE, Venue::Lighter, p).to_f64(), r.sim.leverage_of(LANE, Venue::Hyperliquid, p), v.slices, v.target_qty));
            }
        }
    }
    let rs = rounds(&r);
    assert!(rs.len() >= 2, "16 分钟里至少走完两轮：{:#?}", texts(&r));
    assert_ne!(rs[0].random_seed, 0);
    assert_ne!(rs[0].random_seed, rs[1].random_seed, "历史轮次要记各轮抽签前的随机状态");
    // 换标的：两个标的轮着来
    for w in rs.windows(2) {
        assert_ne!(w[0].pair, w[1].pair, "下一轮要换一个标的：{rs:#?}");
    }
    for (no, pair, hl, lt, lev, slices, target) in &built_seen {
        assert!(*slices >= 3, "第 {no} 轮不是一次开满，而是分了 {slices} 片");
        assert!((hl + lt).abs() < 1e-9, "第 {no} 轮建满时两腿同量反向：HL {hl} / Lighter {lt}");
        assert!((hl.abs() - target).abs() < 0.02 * target, "第 {no} 轮建到了目标数量 {target}（实际 {hl}）");
        // 杠杆 = min(用户 5, HL 上限 15, Lighter 上限 10) = 5，按标的在开仓前设好。
        assert_eq!(*lev, 5.0, "第 {no} 轮（品种 {pair}）的 Hyperliquid 杠杆");
    }
    for rec in &rs {
        assert!(rec.end_reason.contains("持有时间到") || rec.end_reason.contains("平仓完成"), "正常到点平仓：{rec:#?}");
        assert!((2.0..=3.0).contains(&rec.hold_planned_min), "持有时间在配置范围里随机：{}", rec.hold_planned_min);
        let (built, unwind) = (rec.built_ms.unwrap(), rec.unwind_started_ms.unwrap());
        assert!(((unwind - built) as f64 / 60_000.0 - rec.hold_planned_min).abs() < 0.05, "到点才开始平：持有 {} 分钟", (unwind - built) as f64 / 60_000.0);
        assert!((rec.volume_usd - 4.0 * rec.target_usd).abs() < 0.05 * 4.0 * rec.target_usd && rec.fees_usd > 0.0, "两所开平各一次，成交量约 4 × 每腿名义额：{rec:#?}");
        assert_eq!(rec.reduce_steps, 0);
    }
    // 两轮之间的等待落在配置范围里
    for w in rs.windows(2) {
        let gap = (w[1].started_ms - w[0].ended_ms) as f64 / 60_000.0;
        assert!((1.0..=2.05).contains(&gap), "等待 {gap} 分钟");
    }
    // 两腿之间最多差一片（第二腿在路上的那几百毫秒），从来没有大的裸敞口
    assert!(worst_net <= 2.5, "最大净敞口 {worst_net}");
    assert_eq!(r.sim.liquidations, 0);
    assert_eq!(r.trader.stats.freezes, 0, "{:#?}", texts(&r));
}

#[test]
fn a_leg_approaching_liquidation_is_reduced_on_both_sides_and_then_the_round_is_closed() {
    // 全仓用账户权益控制名义额。较小的账户权益让价格上涨时逼近空头爆仓线。
    // 等待设成 60 分钟：测试窗口里只看这一轮
    let cfg = HedgeCfg { hold_min_minutes: 30.0, hold_max_minutes: 40.0, wait_min_minutes: 60.0, wait_max_minutes: 60.0, leverage: 10.0, liq_threshold_pct: 5.0, max_leg_usd: 1000.0, seed: 3 };
    let hp = HedgeParams { slice_gap_s: 1.0, slice_jitter_s: 0.0, ..Default::default() };
    let mut r = runner(&["SNDK"], cfg, hp, 300.0);
    let mut m = Mkt { mid: vec![100.0], funding: vec![(1.0, 0.0)] };
    link_up(&mut r);
    let mut t = T0;
    let mut worst_net = 0.0f64;
    let mut peak_held = 0.0f64;
    let mut first_reduction_held = None;
    let mut ramp_from = None;
    let mut shock_applied = false;
    while t < T0 + 10 * 60_000 {
        t += 200;
        let holding = r.trader.hedge_view(&r.engine, t).and_then(|h| h.round).is_some_and(|v| v.phase != "building");
        if holding && ramp_from.is_none() {
            ramp_from = Some(t);
        }
        if t % 1000 == 0 {
            // 建完仓以后价格每秒涨 0.1%。首次减仓后再跳涨 5%，测试紧急整轮平仓。
            if ramp_from.is_some() && rounds(&r).is_empty() {
                if first_reduction_held.is_some() && !shock_applied {
                    m.mid[0] *= 1.05;
                    shock_applied = true;
                } else {
                    m.mid[0] *= 1.001;
                }
            }
            books(&mut r, &m, t);
        }
        r.tick(t);
        if let Some(v) = r.trader.hedge_view(&r.engine, t).and_then(|h| h.round) {
            peak_held = peak_held.max(v.held_qty);
            if v.reduce_steps >= 1 && first_reduction_held.is_none() {
                first_reduction_held = Some(v.held_qty);
            }
        }
        worst_net = worst_net.max(max_net(&r, 1));
    }
    let log = texts(&r);
    if std::env::var("MOI_TEST_LOG").is_ok() {
        eprintln!("{log:#?}\n{:#?}", rounds(&r));
    }
    assert!(ramp_from.is_some(), "建出了仓位：{log:#?}");
    let first = log.iter().find(|s| s.starts_with("第 1 轮")).unwrap();
    assert!(first.contains("空 Hyperliquid / 多 Lighter") && first.contains("Hyperliquid 10x"), "{first}");
    assert!(log.iter().any(|s| s.contains("低于预警线")), "先预警、停止加仓：{log:#?}");
    assert!(log.iter().any(|s| s.starts_with("[P1]") && s.contains("两腿等比减仓")), "低于阈值两腿等比减仓：{log:#?}");
    assert!(shock_applied && log.iter().any(|s| s.starts_with("[P0]") && s.contains("整轮平仓")), "再次逼近爆仓线触发整轮平仓：{log:#?}");
    let rs = rounds(&r);
    assert_eq!(rs.len(), 1, "{log:#?}");
    let rec = &rs[0];
    assert!(rec.reduce_steps >= 1, "{rec:#?}");
    assert!(first_reduction_held.is_some_and(|q| q <= peak_held * 0.75 + 0.002), "一次减仓应跨 lot 达到约 25%：峰值 {peak_held}，减仓后 {first_reduction_held:?}");
    assert!(rec.end_reason.contains("离爆仓") || rec.end_reason.contains("没有改善") || rec.end_reason.contains("都没改善"), "{rec:#?}");
    assert!(rec.min_dist_pct.unwrap() < 5.0 && rec.min_dist_pct.unwrap() > 1.0, "在离爆仓 5% 以内、交易所强平之前处理掉：{rec:#?}");
    // 交易所（模拟）一次都没有强平，最后两所都是空仓
    assert_eq!(r.sim.liquidations, 0, "{log:#?}");
    assert_eq!(r.sim.position(LANE, Venue::Hyperliquid, 0), Qty::ZERO);
    assert_eq!(r.sim.position(LANE, Venue::Lighter, 0), Qty::ZERO);
    // 减仓是两腿一起减：任何时候净敞口都不超过一片
    assert!(worst_net <= 2.5, "最大净敞口 {worst_net}");
    let reasons: Vec<String> = r.trader.port.closed().map(|c| c.reason.clone()).collect();
    assert!(reasons.iter().any(|x| x == "hedge-emergency"), "{reasons:?}");
}

#[test]
fn no_round_starts_while_paused_or_when_a_venue_has_too_little_free_balance() {
    let cfg = HedgeCfg { hold_min_minutes: 2.0, hold_max_minutes: 3.0, leverage: 5.0, max_leg_usd: 1000.0, seed: 5, ..Default::default() };
    // 余额 40 美元 < 每所最低可用余额 50
    let mut r = runner(&["SNDK"], cfg.clone(), HedgeParams::default(), 40.0);
    let m = Mkt { mid: vec![100.0], funding: vec![(0.0, 0.0)] };
    link_up(&mut r);
    let mut t = T0;
    while t < T0 + 30_000 {
        t += 200;
        if t % 1000 == 0 {
            books(&mut r, &m, t);
        }
        r.tick(t);
    }
    let v = r.trader.hedge_view(&r.engine, t).unwrap();
    assert_eq!(v.phase, "blocked");
    assert!(v.blocked_reason.as_deref().unwrap_or("").contains("可用余额"), "{v:#?}");
    assert_eq!(r.trader.port.lot_count(), 0);

    // 余额够，但暂停着：不开
    let mut r = runner(&["SNDK"], cfg, HedgeParams::default(), 5000.0);
    r.control(Control::Pause, T0);
    link_up(&mut r);
    let mut t = T0;
    while t < T0 + 30_000 {
        t += 200;
        if t % 1000 == 0 {
            books(&mut r, &m, t);
        }
        r.tick(t);
    }
    assert_eq!(r.trader.hedge_view(&r.engine, t).unwrap().phase, "idle");
    assert_eq!(r.sim.fills, 0);
    // 恢复交易后立刻开始第一轮
    r.control(Control::Resume, t);
    let t2 = t + 5_000;
    while t < t2 {
        t += 200;
        if t % 1000 == 0 {
            books(&mut r, &m, t);
        }
        r.tick(t);
    }
    assert_eq!(r.trader.hedge_view(&r.engine, t).unwrap().phase, "building");
    assert!(r.sim.fills > 0);
}

#[test]
fn an_empty_building_round_reconfirms_leverage_after_restore() {
    let cfg = HedgeCfg { leverage: 5.0, max_leg_usd: 500.0, seed: 91, ..Default::default() };
    let hp = HedgeParams::default();
    let m = Mkt { mid: vec![100.0], funding: vec![(1.0, 0.0)] };
    let mut first = runner(&["SNDK"], cfg.clone(), hp.clone(), 5000.0);
    link_up(&mut first);
    let mut t = T0;
    let state = loop {
        t += 200;
        if t % 1000 == 0 { books(&mut first, &m, t); }
        first.tick(t);
        if first.trader.hedge_view(&first.engine, t).unwrap().phase == "building" {
            assert_eq!(first.trader.port.lot_count(), 0);
            break first.trader.hedge_state_json().unwrap();
        }
        assert!(t < T0 + 10_000);
    };
    let mut restored = runner(&["SNDK"], cfg, hp, 5000.0);
    link_up(&mut restored);
    restored.trader.restore_hedge_json(&state, &restored.engine).unwrap();
    let end = t + 30_000;
    while t < end && restored.sim.fills == 0 {
        t += 200;
        if t % 1000 == 0 { books(&mut restored, &m, t); }
        restored.tick(t);
    }
    assert!(restored.sim.fills > 0, "恢复后要重新取得两所杠杆回执，再继续建仓：{:#?}", texts(&restored));
}

#[test]
fn a_one_minute_round_has_only_twelve_seconds_to_build() {
    let cfg = HedgeCfg { hold_min_minutes: 1.0, hold_max_minutes: 1.0, leverage: 2.0, max_leg_usd: 500.0, ..Default::default() };
    let mut r = runner(&["SNDK"], cfg, HedgeParams::default(), 5000.0);
    let m = Mkt { mid: vec![100.0], funding: vec![(1.0, 0.0)] };
    link_up(&mut r);
    let mut t = T0;
    loop {
        t += 200;
        if t % 1000 == 0 { books(&mut r, &m, t); }
        r.tick(t);
        if let Some(round) = r.trader.hedge_view(&r.engine, t).and_then(|h| h.round) {
            assert_eq!(round.build_deadline_ms - round.started_ms, 12_000);
            break;
        }
        assert!(t < T0 + 10_000);
    }
}

#[test]
fn one_times_leverage_caps_target_by_the_sixty_percent_margin_limit() {
    let cfg = HedgeCfg { leverage: 1.0, max_leg_usd: 1000.0, ..Default::default() };
    let mut r = runner(&["SNDK"], cfg, HedgeParams::default(), 1000.0);
    let m = Mkt { mid: vec![100.0], funding: vec![(1.0, 0.0)] };
    link_up(&mut r);
    let mut t = T0;
    loop {
        t += 200;
        if t % 1000 == 0 { books(&mut r, &m, t); }
        r.tick(t);
        if let Some(round) = r.trader.hedge_view(&r.engine, t).and_then(|h| h.round) {
            assert!(round.target_usd <= 600.0 + 0.1, "1x 下 1000 美元权益，60% 保证金线最多允许 600 美元：{round:#?}");
            break;
        }
        assert!(t < T0 + 10_000);
    }
}

#[test]
fn stopping_during_an_inflight_first_leg_waits_until_the_round_is_flat() {
    let cfg = HedgeCfg { leverage: 5.0, max_leg_usd: 500.0, seed: 37, ..Default::default() };
    let mut r = runner(&["SNDK"], cfg, HedgeParams::default(), 5000.0);
    let m = Mkt { mid: vec![100.0], funding: vec![(1.0, 0.0)] };
    link_up(&mut r);
    let mut t = T0;
    loop {
        t += 200;
        if t % 1000 == 0 { books(&mut r, &m, t); }
        r.tick(t);
        if r.orders_placed > 0 && r.trader.port.lot_count() == 0 { break; }
        assert!(t < T0 + 10_000);
    }
    assert!(!r.trader.stop_flat(&r.engine, t), "第一腿在途，lot 还没生成时不能把 Bot 当作空仓");
    r.control(Control::Flatten, t);
    while t < T0 + 60_000 && (!r.trader.stop_flat(&r.engine, t) || r.trader.hedge_round_active()) {
        t += 200;
        if t % 1000 == 0 { books(&mut r, &m, t); }
        r.tick(t);
    }
    assert!(r.trader.stop_flat(&r.engine, t) && !r.trader.hedge_round_active(), "停止后仍有在途订单或仓位：{:#?}", texts(&r));
    assert!(rounds(&r).iter().any(|x| x.end_reason.contains("停止")), "空仓但已开始的轮次也要记为停止");
}

#[test]
fn bot_sizing_limits_every_hedge_slice_and_the_total_position() {
    let cfg = HedgeCfg { hold_min_minutes: 1.0, hold_max_minutes: 1.0, wait_min_minutes: 30.0, wait_max_minutes: 30.0, leverage: 5.0, max_leg_usd: 300.0, seed: 7, ..Default::default() };
    let mut r = runner(&["NVDA"], cfg, HedgeParams::default(), 5000.0);
    r.trader.p.sizing = Some(moi_trader::BotSizing { leverage: 5, max_order_usd: 50.0, max_position_usd: 300.0 });
    let m = Mkt { mid: vec![100.0], funding: vec![(0.0, 0.0)] };
    link_up(&mut r);
    for t in (T0..T0 + 5 * 60_000).step_by(200) {
        if t % 1000 == 0 { books(&mut r, &m, t); }
        r.tick(t);
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            assert!(r.sim.position(LANE, venue, 0).to_f64().abs() * 100.0 <= 300.0 + 1e-6);
        }
    }
    assert!(!rounds(&r).is_empty(), "应完成开平仓：{:?}", texts(&r));
    let mut fills = 0;
    for e in &r.log {
        if let TradeEvent::Fill { qty, px, .. } = e {
            fills += 1;
            assert!(qty * px <= 50.0 + 1e-6, "{e:?}");
        }
    }
    assert!(fills >= 12, "确实分多片成交");
}
