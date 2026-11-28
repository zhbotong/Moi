//! 2026-11-13 实盘事故：已成交后的滞后持仓、外部交易、尾仓及无成交依据的平账。
use super::*;
use moi_accounts::FirstLeg;
use moi_core::trade::{ClientId, OrderEventKind};
use moi_core::{Event, Level, LinkState, PairCfg, Payload, Px};
use moi_strategy::{Calendar, LighterTier, PairMeta, Params};

const T: i64 = 1_794_589_869_558;

fn setup() -> (Trader, Engine) { setup_steps("0.0001", 4, 4) }

#[test]
fn take_profit_reserves_realistic_hedge_cost_allows_normal_tp_and_keeps_stop_available() {
    let (mut t, e) = setup();
    // 只有 ~1.9bp 表观毛利：扣完吃单费与 2bp 常态补腿预留后无法满足 p_floor (1bp)，应暂缓止盈
    let tiny = t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.92, px_b: 850.08, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 5.0, mu_bp: 0.0,
    });
    positions(&mut t, 1.0, -1.0, T);
    let mut out = vec![];
    assert!(!t.start_close_qty(tiny, "take-profit", None, 3.0, T, &e, &mut out), "tiny apparent profit cannot fund fees + tp_hedge_reserve_bp + p_floor");
    assert!(out.is_empty());
    assert!(!t.start_close_qty(tiny, "take-profit", None, 3.0, T + 200, &e, &mut out));
    assert_eq!(t.drain_events().iter().filter(|e| matches!(e, TradeEvent::Execution(v) if v["stage"] == "close_budget_blocked")).count(), 1);
    assert!(t.start_close_qty(tiny, "stop", None, 40.0, T, &e, &mut out));
    assert!(out.iter().any(|c| matches!(c, Command::Place(r) if r.reduce_only)));

    // 正常 +15.3bp 毛利（扣完 9bp 非 growth 吃单费后净 ~6bp < 旧版 15bp 极端预留，但 > 2bp 常态预留 + 1bp 底线）：应放行止盈
    let (mut t2, e2) = setup();
    let normal = t2.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.35, px_b: 850.65, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 15.0, mu_bp: 0.0,
    });
    positions(&mut t2, 1.0, -1.0, T);
    let mut out2 = vec![];
    assert!(t2.start_close_qty(normal, "take-profit", None, 3.0, T, &e2, &mut out2), "normal take-profit should not be blocked by 15bp emergency hedge_slip_floor_bp");
    assert!(out2.iter().any(|c| matches!(c, Command::Place(r) if r.reduce_only)));
}

#[test]
fn a_take_profit_lead_fill_is_hedged_even_after_its_budget_is_exhausted() {
    let (mut t, mut e) = setup();
    let id = t.port.open_lot(OpenFill { lane:LaneId(0), pair:0, dir:Dir::Minus, layer:0,
        qty:Qty::from_f64(1.0), px_a:845.0, px_b:855.0, fees_usd:0.1,
        ts:T-60_000, expected_margin_bp:100.0, mu_bp:0.0 });
    positions(&mut t, 1.0, -1.0, T);
    let mut out = vec![];
    assert!(t.start_close_qty(id, "take-profit", None, 3.0, T, &e, &mut out));
    let lead = out.iter().find_map(|c| if let Command::Place(r)=c {Some(r.cid)} else {None}).unwrap();
    e.on_event(&Event { ts_mono_ns:0, ts_wall_ms:T+500, ts_exch_ms:Some(T+500), venue:Venue::Lighter, pair:0,
        payload:Payload::BookSnapshot { bids:vec![Level {px:Px::from_f64(899.0),qty:Qty::from_f64(100.0)}],
        asks:vec![Level {px:Px::from_f64(900.0),qty:Qty::from_f64(100.0)}], nonce:Some(2) } }, &mut vec![]);
    let hedge = fill(&mut t, &e, lead, 1.0, 849.99, 0.1, T+500);
    let req = hedge.iter().find_map(|c| if let Command::Place(r)=c {Some(r)} else {None}).expect("owned hedge must still be sent");
    assert_eq!(req.venue, Venue::Lighter);
    assert_eq!(req.qty, Qty::from_f64(1.0));
    assert!(req.reduce_only && req.limit_px.to_f64() >= 900.0);
    fill(&mut t, &e, req.cid, 1.0, 900.0, 0.2, T+1000);
    assert_eq!(t.port.lot_count(), 0);
    let closed = t.port.closed().next().unwrap();
    assert!((closed.net_usd - (849.99 - 845.0 + 855.0 - 900.0 - 0.4)).abs() < 1e-8, "actual adverse fill is accounted, never hidden");
}

#[test]
fn take_profit_carries_a_previous_partial_closes_loss_into_the_remaining_budget() {
    let (_, e) = setup();
    let mut p = Portfolio::new();
    let id = p.open_lot(OpenFill { lane:LaneId(0), pair:0, dir:Dir::Minus, layer:0,
        qty:Qty::from_f64(2.0), px_a:845.0, px_b:855.0, fees_usd:0.2,
        ts:T-60_000, expected_margin_bp:100.0, mu_bp:0.0 });
    p.close_fill(id, Qty::from_f64(1.0), 840.0, 851.0, 0.1, T-100, "take-profit");
    let (bound, trace) = execution_policy::profit_limit(&TradeParams::default(), p.lot(id).unwrap(), &e,
        Venue::Hyperliquid, Qty::from_f64(1.0), 840.0, T).unwrap();
    assert!(trace["carried_shortfall_usd"].as_f64().unwrap() > 1.2);
    let second = trace["second_price_bound"].as_f64().unwrap();
    let fees = e.pair_fees(0);
    let close_fee = (bound.to_f64()*fees.0.taker_bp + second*fees.1.taker_bp)/1e4;
    let closed = p.close_fill(id, Qty::from_f64(1.0), bound.to_f64(), second, close_fee, T, "take-profit").unwrap();
    assert!(closed.net_usd >= 0.17 - 1e-8, "{closed:?}");
}

#[test]
fn take_profit_budget_handles_both_directions_venues_and_partial_closes() {
    let (_, e) = setup();
    for dir in [Dir::Plus, Dir::Minus] {
        for first in [Venue::Hyperliquid, Venue::Lighter] {
            let mut p = Portfolio::new();
            let (a,b) = if dir == Dir::Plus { (855.0,845.0) } else { (845.0,855.0) };
            let id = p.open_lot(OpenFill { lane:LaneId(0), pair:0, dir, layer:0, qty:Qty::from_f64(2.0), px_a:a, px_b:b, fees_usd:0.4, ts:T-60_000, expected_margin_bp:100.0, mu_bp:0.0 });
            assert!(p.close_fill(id, Qty::from_f64(1.0), 850.0, 850.0, 0.2, T-100, "take-profit").is_none());
            let l=p.lot_mut(id).unwrap(); l.funding_bp=-1.0;
            let side=if first==Venue::Hyperliquid { dir.close_sides().0 } else { dir.close_sides().1 };
            let normal=if side==Side::Buy { 860.0 } else { 840.0 };
            let (limit,trace)=execution_policy::profit_limit(&TradeParams::default(),l,&e,first,l.qty,normal,T).unwrap();
            assert!(trace["planned_net_usd"].as_f64().unwrap()+1e-8>=trace["target_usd"].as_f64().unwrap());
            assert_eq!(trace["qty"],1.0);
            assert!(if side==Side::Buy { limit.to_f64()<normal } else { limit.to_f64()>normal });
        }
    }
}

#[test]
fn repeated_no_fill_is_paced_but_unknown_orders_and_emergency_closes_are_distinct() {
    let (mut t,e)=setup();
    let spec=IntentSpec { lane:LaneId(0), pair:0, dir:Dir::Minus, kind:IntentKind::Open { layer:0,expected_margin_bp:20.0,mu_bp:0.0 },qty:Qty::from_f64(1.0), first:Venue::Hyperliquid,first_limit:Px::from_f64(850.0),mode:ExecMode::Taker };
    let mut out=vec![];
    assert!(t.start_intent(spec.clone(),T,None,None,&mut out));
    let cid=out.iter().find_map(|c| if let Command::Place(r)=c {Some(r.cid)} else {None}).unwrap();
    assert!(!t.start_intent(spec.clone(),T+20_000,None,None,&mut vec![]), "unresolved order cannot be retried by elapsed time");
    t.on_order_event(&OrderEvent { ts_ms:T+100,cid,kind:OrderEventKind::Done {reason:moi_core::trade::DoneReason::Expired} },T+100,&e,&mut vec![]);
    assert!(!t.start_intent(spec.clone(),T+2000,None,None,&mut vec![]));
    let retry=t.no_fill_retry.get(&execution_policy::retry_key(&spec).unwrap()).unwrap();
    assert!(retry.permits(T+3200,&spec));
    let mut changed=spec.clone();changed.first_limit=Px::from_f64(851.0);
    assert!(retry.permits(T+2000,&changed));
    let mut urgent=spec;urgent.kind=IntentKind::Close {lot:1,reason:"stop".into()};
    assert!(execution_policy::retry_key(&urgent).is_none());
}

#[test]
fn stale_books_cannot_submit_a_new_close_even_if_socket_is_up() {
    let (mut t,e)=setup();
    let id=lot(&mut t,1.0);positions(&mut t,1.0,-1.0,T);
    assert!(!t.start_close_qty(id,"stop",None,40.0,T+4000,&e,&mut vec![]));
    assert!(!t.port.lot(id).unwrap().closing);
}

fn setup_steps(step: &str, hl_decimals: u32, lt_decimals: u32) -> (Trader, Engine) {
    let lane = LaneCfg {
        id: LaneId(0), name: "live".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1,
        first_leg: FirstLeg::Hyperliquid, enabled: true, hl_account: "a".into(), hl_signer: "s".into(),
        lighter_l1: "l".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut t = Trader::new(TradeParams::default(), vec![lane]);
    t.set_live_truth_only();
    let cfg = PairCfg { symbol: "SNDK".into(), hl_coin: "io:SNDK".into(), lighter_market_id: 32, enabled: true, qty_step: step.into() };
    let mut e = Engine::new(vec![(cfg, PairMeta { qty_step: step.parse().unwrap(), hl_sz_decimals: hl_decimals, lighter_size_decimals: lt_decimals, ..Default::default() })], Params::default(), Calendar::nyse_default());
    for venue in [Venue::Hyperliquid, Venue::Lighter] {
        for payload in [Payload::Link(LinkState::Up), Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(849.99), qty: Qty::from_f64(100.0) }],
            asks: vec![Level { px: Px::from_f64(850.01), qty: Qty::from_f64(100.0) }], nonce: Some(1),
        }] {
            e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue, pair: 0, payload }, &mut vec![]);
        }
    }
    positions(&mut t, 0.0, 0.0, T);
    (t, e)
}

fn positions(t: &mut Trader, a: f64, b: f64, ts: i64) {
    for (venue, size) in [(Venue::Hyperliquid, a), (Venue::Lighter, b)] {
        t.on_position(&PositionUpdate { ts_ms: ts, lane: LaneId(0), venue, pair: 0, size: Qty::from_f64(size) });
    }
}

fn lot(t: &mut Trader, qty: f64) -> u64 {
    t.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(qty), px_a: 849.77, px_b: 850.23, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 12.0, mu_bp: 0.0 })
}

fn fill(t: &mut Trader, e: &Engine, cid: ClientId, qty: f64, px: f64, fee: f64, ts: i64) -> Vec<Command> {
    let mut out = vec![];
    t.on_order_event(&OrderEvent { ts_ms: ts, cid, kind: OrderEventKind::Fill { qty: Qty::from_f64(qty), px: Px::from_f64(px), fee_usd: fee } }, ts, e, &mut out);
    out
}

#[test]
fn completed_lot_waits_for_positions_without_guard_or_duplicate_close() {
    let (mut t, e) = setup();
    let id = lot(&mut t, 3.091);
    positions(&mut t, 3.091, 0.0, T); // Lighter 快照尚未反映已成交的空仓
    let mut out = vec![];
    t.run_guard(T, &e, &mut out);
    t.run_guard(T + 800, &e, &mut out);
    assert!(!out.iter().any(|c| matches!(c, Command::Place(_))), "{out:?}");
    assert!(!t.start_close_qty(id, "stop", None, 40.0, T + 800, &e, &mut out));
    t.check_consistency(T + 800, &e);
    positions(&mut t, 3.091, -3.091, T + 1000);
    t.check_consistency(T + 1000, &e);
    assert!(t.start_close_qty(id, "stop", None, 40.0, T + 1000, &e, &mut out));
    assert!(!t.lane_frozen(LaneId(0)));
}

#[test]
fn manual_position_while_stopping_is_frozen_without_hedging_it() {
    let (mut t, e) = setup();
    t.control(Control::Flatten, T, &mut vec![]);
    positions(&mut t, 0.0, 32.8586, T);
    let mut out = vec![];
    for now in [T, T + 800, T + 10_001] {
        t.run_guard(now, &e, &mut out);
        t.check_consistency(now, &e);
    }
    assert!(!out.iter().any(|c| matches!(c, Command::Place(_))), "{out:?}");
    assert!(t.lane_frozen(LaneId(0)));
    assert!(!t.stop_flat(&e, T + 10_001));
    assert!(t.drain_events().iter().any(|e| matches!(e, TradeEvent::Alert { level: "P0", .. })));
    // 人工处理完外部仓位后，冻结仍然阻止恢复交易，但不能阻止已经确认空仓的停止。
    positions(&mut t, 0.0, 0.0, T + 11_000);
    assert!(t.stop_flat(&e, T + 11_000));
    assert!(t.auto_resume_blocker().is_some());
}

#[test]
fn missing_positions_never_fabricate_a_closed_lot_or_profit() {
    let (mut t, e) = setup();
    let id = lot(&mut t, 3.091);
    for now in [T, T + 10_001, T + 31_000] { t.on_tick(now, 1, &e, &mut vec![]); }
    assert!(t.port.lot(id).is_some(), "未知平仓价格不能按中间价销账");
    assert_eq!(t.port.realized_usd_total, 0.0);
    assert_eq!(t.port.closed().count(), 0);
    assert!(t.lane_frozen(LaneId(0)));
}

#[test]
fn small_remainder_is_kept_closed_by_real_fills_and_required_for_stop() {
    let (mut t, e) = setup();
    let id = lot(&mut t, 0.5845);
    positions(&mut t, 0.5845, -0.5845, T);
    let mut out = vec![];
    assert!(t.start_close_qty(id, "stop", Some(Qty::from_f64(0.5821)), 40.0, T, &e, &mut out));
    let first = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    let second = fill(&mut t, &e, first, 0.5821, 851.50, 0.04, T + 100);
    let hedge = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    fill(&mut t, &e, hedge, 0.5821, 854.48, 0.0, T + 200);
    assert_eq!(t.port.lot(id).unwrap().qty, Qty::from_f64(0.0024));
    assert_eq!(t.port.closed().count(), 0);
    positions(&mut t, 0.0024, -0.0024, T + 300);
    assert!(!t.stop_flat(&e, T + 300));
    out.clear();
    assert!(t.start_close_qty(id, "kill-flatten", None, 40.0, T + 2000, &e, &mut out));
    let close = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).unwrap();
    assert!(close.reduce_only);
    assert_eq!(close.qty, Qty::from_f64(0.0024));
    let second = fill(&mut t, &e, close.cid, 0.0024, 851.0, 0.0002, T + 2100);
    let hedge = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    fill(&mut t, &e, hedge, 0.0024, 853.0, 0.0, T + 2200);
    positions(&mut t, 0.0, 0.0, T + 2300);
    assert!(t.stop_flat(&e, T + 2300));
    let closed = t.port.closed().next().unwrap();
    let expected = (851.5 - 849.77 + 850.23 - 854.48) * 0.5821
        + (851.0 - 849.77 + 850.23 - 853.0) * 0.0024 - 0.0402;
    assert!((closed.net_usd - expected).abs() < 1e-8, "{closed:?}");
}

#[test]
fn owned_failed_hedge_is_still_completed_by_guard() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let out = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let cid = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    t.on_order_event(&OrderEvent { ts_ms: T, cid, kind: OrderEventKind::Rejected { reason: "test".into() } }, T, &e, &mut vec![]);
    positions(&mut t, 1.0, 0.0, T);
    let mut out = vec![];
    t.run_guard(T, &e, &mut out);
    t.run_guard(T + 800, &e, &mut out);
    assert!(out.iter().any(|c| matches!(c, Command::Place(r) if r.cid.intent == id && r.venue == Venue::Lighter && r.side == Side::Sell)), "{out:?}");
}

#[test]
fn an_unknown_order_is_not_settled_as_zero_after_sixty_seconds() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let mut out = vec![];
    let id = t.exec.start(spec, T, &mut out);
    let timer = out.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();
    t.on_timer(timer, T + 3000, &e, &mut vec![]);
    t.settle_quiescent(T + 61_000, &e);
    assert!(t.exec.intent(id).is_some(), "没有成交明细不能删除意图");
    assert!(t.lane_frozen(LaneId(0)));
    assert!(!t.stop_flat(&e, T + 61_000));
    assert_eq!(t.port.realized_usd_total, 0.0);
}

#[test]
fn a_fully_rolled_back_open_books_actual_fees_as_well_as_price_loss() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let second = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let cid = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    t.on_order_event(&OrderEvent { ts_ms: T, cid, kind: OrderEventKind::Rejected { reason: "test".into() } }, T, &e, &mut vec![]);
    let cid = t.exec.place_guard(GuardOrder { lane: LaneId(0), pair: 0, venue: Venue::Hyperliquid,
        side: Side::Sell, qty: Qty::from_f64(1.0), limit_px: Px::from_f64(849.0), reduce_only: true, attempt: 1, intent: id }, T, &mut vec![]);
    fill(&mut t, &e, cid, 1.0, 849.0, 0.2, T + 100);
    t.apply_settlement(id, T + 100, &e);
    assert_eq!(t.port.lot_count(), 0);
    assert!((t.port.realized_usd_total + 1.3).abs() < 1e-9);
    assert!((t.risk.realized_today_usd + 1.3).abs() < 1e-9);
}

#[test]
fn manual_trade_during_handover_must_not_be_hedged_as_bot_inventory() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let second = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let cid = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    t.on_order_event(&OrderEvent { ts_ms: T, cid, kind: OrderEventKind::Rejected { reason: "test".into() } }, T, &e, &mut vec![]);
    // Bot owns 1 HL long; a manual trade adds another 2 HL long.
    positions(&mut t, 3.0, 0.0, T);
    let mut out = vec![];
    t.run_guard(T, &e, &mut out);
    t.run_guard(T + 800, &e, &mut out);
    let guard = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r) } else { None });
    assert!(guard.is_none_or(|r| r.qty.0 <= Qty::from_f64(1.0).0), "guard must never hedge the external 2 units: {guard:?}");
    assert!(guard.is_none(), "持仓来源不明时不能下单，即使数量不超过自己的敞口");
    t.check_consistency(T, &e);
    t.check_consistency(T + 10_001, &e);
    assert!(t.lane_frozen(LaneId(0)));
    assert!(t.exec.intent(id).is_some(), "冻结不能丢掉本 Bot 的真实成交");
}

#[test]
fn late_fills_after_timeout_freeze_must_still_be_accounted() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let second = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let cid = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    let timer = second.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();
    t.on_timer(timer, T + 3000, &e, &mut vec![]);
    // Positions confirm the balanced trade, but Lighter fill details are missing.
    positions(&mut t, 1.0, -1.0, T + 4000);
    t.settle_quiescent(T + 61_000, &e);
    assert!(t.lane_frozen(LaneId(0)));
    fill(&mut t, &e, cid, 1.0, 850.1, 0.2, T + 62_000);
    t.control(Control::Kill(4), T + 62_000, &mut vec![]);
    t.on_tick(T + 62_001, 1, &e, &mut vec![]);
    assert_eq!(t.port.lot_count(), 1, "all actual fills arrived; freezing trading must not prevent accounting");
    assert!((t.port.lots().next().unwrap().fees_usd - 0.3).abs() < 1e-9);
    assert!(t.lane_frozen(LaneId(0)), "accounting must not unfreeze trading");
}

#[test]
fn confirmed_guard_fill_must_not_be_sent_twice_on_a_stale_position() {
    let (mut t, e) = setup();
    t.guard.params.min_attempt_gap_ms = 1200;
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let second = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let cid = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    t.on_order_event(&OrderEvent { ts_ms: T, cid, kind: OrderEventKind::Rejected { reason: "test".into() } }, T, &e, &mut vec![]);
    positions(&mut t, 1.0, 0.0, T);
    let mut out = vec![];
    t.run_guard(T, &e, &mut out);
    t.run_guard(T + 800, &e, &mut out);
    let cid = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    fill(&mut t, &e, cid, 1.0, 850.1, 0.1, T + 900);
    out.clear();
    t.run_guard(T + 2100, &e, &mut out);
    assert!(!out.iter().any(|c| matches!(c, Command::Place(_))), "already hedged by a confirmed real fill: {out:?}");
    t.settle_quiescent(T + 2100, &e);
    assert_eq!(t.port.lot_count(), 1);
    assert!(!t.positions_ready(LaneId(0), 0), "记账完成后仍要等快照，才能新开平仓");
}

#[test]
fn substep_partial_fill_retains_ownership_and_fees_until_real_rollback() {
    let (mut t, e) = setup_steps("0.001", 4, 3);
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let cid = ClientId { lane: 0, intent: id, leg: 0, attempt: 0 };
    fill(&mut t, &e, cid, 0.0004, 850.0, 0.0000306, T + 100);
    t.on_order_event(&OrderEvent { ts_ms: T + 200, cid,
        kind: OrderEventKind::Done { reason: moi_core::trade::DoneReason::Expired } }, T + 200, &e, &mut vec![]);
    assert_eq!(t.stats.aborted, 0);
    let it = t.exec.intent(id).unwrap();
    assert_eq!(it.state, IntentState::Handover);
    assert_eq!(it.legs[0].fees_usd, 0.0000306);
    positions(&mut t, 0.0004, 0.0, T + 200);
    t.settle_quiescent(T + 200, &e);
    assert!(t.exec.intent(id).is_some(), "小额真实敞口也不能按 dust 销账");
    let mut out = vec![];
    t.run_guard(T + 200, &e, &mut out);
    t.run_guard(T + 1000, &e, &mut out);
    let rollback = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r) } else { None }).unwrap();
    assert_eq!((rollback.venue, rollback.side, rollback.qty, rollback.reduce_only),
        (Venue::Hyperliquid, Side::Sell, Qty::from_f64(0.0004), true));
    fill(&mut t, &e, rollback.cid, 0.0004, 849.5, 0.00003058, T + 1100);
    positions(&mut t, 0.0, 0.0, T + 1200);
    t.settle_quiescent(T + 1200, &e);
    let expected = -0.5 * 0.0004 - 0.0000306 - 0.00003058;
    assert!((t.port.realized_usd_today - expected).abs() < 1e-12);
    assert!((t.risk.realized_today_usd - expected).abs() < 1e-12);
    assert!(t.exec.intent(id).is_none());
    assert_eq!(t.port.lot_count(), 0);
    t.run_guard(T + 1300, &e, &mut vec![]);
    t.settle_quiescent(T + 1300, &e);
    assert!((t.port.realized_usd_today - expected).abs() < 1e-12, "费用不可重复扣");
    assert!(t.stop_flat(&e, T + 1300));
}

#[test]
fn a_completed_hedge_does_not_discard_the_first_legs_rounding_remainder() {
    let (mut t, mut e) = setup_steps("0.001", 4, 3);
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(2.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let first = ClientId { lane: 0, intent: id, leg: 0, attempt: 0 };
    fill(&mut t, &e, first, 1.0004, 850.0, 0.1, T + 100);
    let mut out = vec![];
    t.on_order_event(&OrderEvent { ts_ms: T + 200, cid: first,
        kind: OrderEventKind::Done { reason: moi_core::trade::DoneReason::Expired } }, T + 200, &e, &mut out);
    let hedge = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r) } else { None }).unwrap();
    assert_eq!(hedge.qty, Qty::from_f64(1.0));
    fill(&mut t, &e, hedge.cid, 1.0, 850.1, 0.2, T + 300);
    assert_eq!(t.port.lot_count(), 0, "第一腿的尾仓尚未处理，不能丢掉它的归属");
    assert_eq!(t.exec.intent(id).unwrap().state, IntentState::Handover);
    positions(&mut t, 1.0004, -1.0, T + 300);
    out.clear();
    t.run_guard(T + 300, &e, &mut out);
    t.run_guard(T + 1100, &e, &mut out);
    let rollback = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r) } else { None }).unwrap();
    assert_eq!((rollback.venue, rollback.qty), (Venue::Hyperliquid, Qty::from_f64(0.0004)));
    fill(&mut t, &e, rollback.cid, 0.0004, 849.5, 0.00003058, T + 1200);
    t.settle_quiescent(T + 1200, &e);
    let l = t.port.lots().next().unwrap();
    assert_eq!(l.qty, Qty::from_f64(1.0));
    assert!((l.fees_usd - 0.30003058).abs() < 1e-12);
    assert!((t.port.realized_usd_today + 0.0002).abs() < 1e-12);
    // 最终平仓后总账必须等于每笔真实成交的现金流减全部费用。
    let lot_id = l.id;
    positions(&mut t, 1.0, -1.0, T + 1300);
    t.run_guard(T + 1300, &e, &mut vec![]);
    out.clear();
    for venue in [Venue::Hyperliquid, Venue::Lighter] {
        e.on_event(&Event { ts_mono_ns:0,ts_wall_ms:T+3000,ts_exch_ms:Some(T+3000),venue,pair:0,
            payload:Payload::BookSnapshot {bids:vec![Level {px:Px::from_f64(849.99),qty:Qty::from_f64(100.0)}],asks:vec![Level {px:Px::from_f64(850.01),qty:Qty::from_f64(100.0)}],nonce:Some(2)} },&mut vec![]);
    }
    assert!(t.start_close_qty(lot_id, "stop", None, 40.0, T + 3000, &e, &mut out));
    let first = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    let second = fill(&mut t, &e, first, 1.0, 851.0, 0.1, T + 3100);
    let second = second.iter().find_map(|c| if let Command::Place(r) = c { Some(r.cid) } else { None }).unwrap();
    fill(&mut t, &e, second, 1.0, 850.0, 0.2, T + 3200);
    let expected = 1.0 + 0.1 - 0.0002 - 0.60003058;
    assert!((t.port.realized_usd_today - expected).abs() < 1e-9);
}

#[test]
fn unknown_second_leg_blocks_guard_even_after_the_cover_window_expires() {
    let (mut t, e) = setup();
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Minus,
        kind: IntentKind::Open { layer: 0, expected_margin_bp: 1.0, mu_bp: 0.0 }, qty: Qty::from_f64(1.0),
        first: Venue::Hyperliquid, first_limit: Px::from_f64(850.0), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut vec![]);
    let second = fill(&mut t, &e, ClientId { lane: 0, intent: id, leg: 0, attempt: 0 }, 1.0, 850.0, 0.1, T);
    let timer = second.iter().find_map(|c| if let Command::Timer { token, .. } = c { Some(*token) } else { None }).unwrap();
    t.on_timer(timer, T + 3000, &e, &mut vec![]);
    positions(&mut t, 1.0, 0.0, T + 3000);
    let mut out = vec![];
    for now in [T + 4000, T + 5000, T + 61_000] {
        t.settle_quiescent(now, &e);
        t.run_guard(now, &e, &mut out);
    }
    assert!(!out.iter().any(|c| matches!(c, Command::Place(_))), "未知对冲单不能靠时间到期重下");
    assert!(t.lane_frozen(LaneId(0)));
    assert!(t.exec.intent(id).is_some());
}

#[test]
fn auto_first_leg_picks_thinner_book_or_slower_venue() {
    let (_t, mut e) = setup();
    let lane = LaneCfg {
        id: LaneId(0), name: "auto".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1,
        first_leg: FirstLeg::Auto, enabled: true, hl_account: "a".into(), hl_signer: "s".into(),
        lighter_l1: "l".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    // 延迟接近（ratio < 3）时：深度明显更薄的一侧优先，深度相当时打延迟更高的一侧
    let p = TradeParams { latency_hl_ms: 900, latency_lighter_ms: 400, ..TradeParams::default() };
    // 两边深度相等（各 100）：优先打延迟更高的 HL
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Plus, false, &p), Venue::Hyperliquid);
    // Lighter 卖盘深度很薄（10 vs HL 买盘 100）：Plus 开仓卖 HL 买 Lighter → 优先先打薄腿 Lighter
    e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T + 100, ts_exch_ms: Some(T + 100), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(849.99), qty: Qty::from_f64(100.0) }],
            asks: vec![Level { px: Px::from_f64(850.01), qty: Qty::from_f64(10.0) }], nonce: Some(2),
        } }, &mut vec![]);
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Plus, false, &p), Venue::Lighter);
    // Minus 开仓买 HL 卖 Lighter：Lighter 买盘深度 100 与 HL 卖盘 100 相当 → 回到延迟更高的 HL
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Minus, false, &p), Venue::Hyperliquid);
}

#[test]
fn best_open_scales_down_to_available_depth_under_bot_sizing() {
    let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.01".into() };
    let meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.05, mapping_ok: true, ..Default::default() };
    let mut sp = Params::default();
    sp.u_usd = 500.0;
    let mut e = Engine::new(vec![(cfg, meta)], sp, Calendar::nyse_default());
    // HL 买盘深度 = 100.30 * 8 = $802.4，按 depth_frac = 0.30 容量约 $240（小于 max_order_usd = $500）
    e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot { bids: vec![Level { px: Px::from_f64(100.30), qty: Qty::from_f64(8.0) }], asks: vec![Level { px: Px::from_f64(100.32), qty: Qty::from_f64(50.0) }], nonce: None } }, &mut vec![]);
    e.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot { bids: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(50.0) }], asks: vec![Level { px: Px::from_f64(100.02), qty: Qty::from_f64(50.0) }], nonce: Some(1) } }, &mut vec![]);
    let mut tp = TradeParams::default();
    tp.size_grid_max = 1;
    tp.sizing = Some(BotSizing { leverage: 3, max_order_usd: 500.0, max_position_usd: 2000.0 });
    let ch = decide::best_open(&tp, &e, 0, Dir::Plus, 0, 1.0, 1.0, T, |_| Ok(())).expect("深度不足 $500 时应自动缩量到 ~$240");
    let notional = ch.qty.to_f64() * 100.16;
    assert!(notional > 150.0 && notional <= 245.0, "notional={notional}");
}

#[test]
fn decide_close_exits_at_floor_after_mu_reversion_and_stop_is_per_lot() {
    let (mut t, e) = setup();
    // 1) 价差已回归穿过 μ=0（当前 mid_a == mid_b == 850），即便刚开仓 1 分钟（p0=8bp 尚未衰减），净利 ~6bp < p0(8bp) 但 >= p_floor(1bp) 就直接止盈
    let reverted_lot = t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.35, px_b: 850.65, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 15.0, mu_bp: 0.0,
    });
    assert_eq!(decide::decide_close(&t.p, &t.risk.limits, t.port.lot(reverted_lot).unwrap(), &e, T, e.session_info_of(0, T)), Some("take-profit"));

    // 2) 单 lot 独立止损：同一方向两个 lot，早开的 l_bad 触发 -stop，后开的 l_ok 仍健康 → 只平 l_bad，不连坐 l_ok
    let (mut t2, mut e2) = setup();
    // 把盘口拉宽到 Plus 亏 30bp 的位置（HL 涨到 853，Lighter 在 850）
    e2.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T + 100, ts_exch_ms: Some(T + 100), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot { bids: vec![Level { px: Px::from_f64(853.0), qty: Qty::from_f64(100.0) }], asks: vec![Level { px: Px::from_f64(853.02), qty: Qty::from_f64(100.0) }], nonce: None } }, &mut vec![]);
    let l_bad = t2.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.0), px_a: 850.0, px_b: 850.0, fees_usd: 0.0, ts: T - 60_000, expected_margin_bp: 10.0, mu_bp: 0.0 });
    let l_ok = t2.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 1, qty: Qty::from_f64(1.0), px_a: 852.5, px_b: 850.0, fees_usd: 0.0, ts: T - 10_000, expected_margin_bp: 25.0, mu_bp: 0.0 });
    positions(&mut t2, -2.0, 2.0, T + 100);
    let mut out = vec![];
    t2.decide_closes(T + 100, &e2, &mut out);
    assert!(t2.port.lot(l_bad).unwrap().closing, "触发止损的 lot 应被平仓");
    assert!(!t2.port.lot(l_ok).unwrap().closing, "同方向未触及止损的健康 lot 不应被连坐强平");
}

#[test]
fn close_does_not_slice_into_sub_10_usd_tail_and_blocks_partial_dust_close_on_hl() {
    let mut cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
    cfg.enabled = true;
    let meta = PairMeta { hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 4, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
    let mut eng = Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default());
    for v in [Venue::Hyperliquid, Venue::Lighter] {
        eng.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: v, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
        eng.on_event(&Event {
            ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: v, pair: 0,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(145.83), qty: Qty::from_f64(500.0) }],
                asks: vec![Level { px: Px::from_f64(145.84), qty: Qty::from_f64(500.0) }],
                nonce: Some(1),
            },
        }, &mut vec![]);
    }
    let lane = LaneCfg {
        id: LaneId(0), name: "l".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Lighter, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut tp = TradeParams::default();
    tp.sizing = Some(BotSizing { leverage: 4, max_order_usd: 500.0, max_position_usd: 2000.0 });
    let mut t = Trader::new(tp, vec![lane]);
    t.control(Control::Resume, T, &mut vec![]);

    // 复现 2026-11-25 23:01 事故：3.409 股 NVDA 在 145.84 平仓，capped_qty 会截出 3.408 + 0.001（$0.145）。
    // 修复后必须一次性全平 3.409，绝不能切出 <$10 的不可平尾仓。
    let l2 = t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 1, qty: Qty::from_f64(3.409),
        px_a: 145.95, px_b: 145.69, fees_usd: 0.04, ts: T - 10_000, expected_margin_bp: 18.0, mu_bp: 0.0,
    });
    positions(&mut t, -3.409, 3.409, T);
    let mut out = vec![];
    assert!(t.start_close_qty(l2, "take-profit", None, 3.0, T, &eng, &mut out));
    let placed = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r) } else { None }).expect("应发出平仓单");
    assert_eq!(placed.qty, Qty::from_f64(3.409), "平仓不能因滑点余量把 3.409 切成 3.408 + 0.001 碎渣");

    // 场景 2：如果账户里同时存在大 lot（1.715）和碎渣 lot（0.001，仅 $0.145），单独平 0.001 会被 HL $10 规则必拒，必须拒绝发单；
    // 等大 lot 平完只剩 0.001（此时是 HL 账户全平单）时才允许平掉。
    let mut t2 = Trader::new(TradeParams::default(), t.lanes.clone());
    t2.control(Control::Resume, T, &mut vec![]);
    let big = t2.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.715),
        px_a: 145.80, px_b: 145.80, fees_usd: 0.0, ts: T - 60_000, expected_margin_bp: 10.0, mu_bp: 0.0,
    });
    let dust = t2.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 1, qty: Qty::from_f64(0.001),
        px_a: 145.99, px_b: 145.69, fees_usd: 0.0, ts: T - 10_000, expected_margin_bp: 18.0, mu_bp: 0.0,
    });
    positions(&mut t2, -1.716, 1.716, T);
    let mut out2 = vec![];
    assert!(!t2.start_close_qty(dust, "take-profit", None, 3.0, T, &eng, &mut out2), "非账户全平的 <$10 碎渣不能发单去撞 HL 拒单墙");
    assert!(out2.is_empty());

    // 平掉大 lot 后，仅剩 0.001（等于 HL 账户全部仓位）：reduce-only 全平豁免 $10，允许发出
    t2.port.close_fill(big, Qty::from_f64(1.715), 145.84, 145.83, 0.0, T + 100, "take-profit");
    positions(&mut t2, -0.001, 0.001, T + 200);
    assert!(t2.start_close_qty(dust, "take-profit", None, 3.0, T + 200, &eng, &mut out2), "成为 HL 全部剩余仓位后应允许平掉");
    assert!(!out2.is_empty());
}

#[test]
fn guard_refuses_sub_10_usd_non_full_hl_order_instead_of_looping_rejects() {
    let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 15, enabled: true, qty_step: "0.001".into() };
    let meta = PairMeta { hl_growth: true, hl_sz_decimals: 3, lighter_price_decimals: 2, lighter_size_decimals: 4, lighter_min_base: 0.04, qty_step: 0.001, mapping_ok: true, ..Default::default() };
    let mut eng = Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default());
    for v in [Venue::Hyperliquid, Venue::Lighter] {
        eng.on_event(&Event { ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: v, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
        eng.on_event(&Event {
            ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: v, pair: 0,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(145.38), qty: Qty::from_f64(500.0) }],
                asks: vec![Level { px: Px::from_f64(145.40), qty: Qty::from_f64(500.0) }],
                nonce: Some(1),
            },
        }, &mut vec![]);
    }
    let lane = LaneCfg {
        id: LaneId(0), name: "l".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Lighter, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut t = Trader::new(TradeParams::default(), vec![lane]);
    t.set_live_truth_only();
    t.control(Control::Resume, T, &mut vec![]);
    // 账户有 1.716 股空 HL / 多 Lighter，意图尝试平 0.001 股：Lighter 卖 0.001 成交，HL 拒单后交接给守护
    t.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(1.715), px_a: 145.65, px_b: 145.70, fees_usd: 0.0, ts: T - 60_000, expected_margin_bp: 10.0, mu_bp: 0.0 });
    let dust = t.port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 1, qty: Qty::from_f64(0.001), px_a: 145.75, px_b: 145.69, fees_usd: 0.0, ts: T - 10_000, expected_margin_bp: 10.0, mu_bp: 0.0 });
    let mut out = vec![];
    let spec = IntentSpec { lane: LaneId(0), pair: 0, dir: Dir::Plus, kind: IntentKind::Close { lot: dust, reason: "take-profit".into() }, qty: Qty::from_f64(0.001), first: Venue::Lighter, first_limit: Px::from_f64(145.38), mode: ExecMode::Taker };
    let id = t.exec.start(spec, T, &mut out);
    let cid1 = ClientId { lane: 0, intent: id, leg: 0, attempt: 0 };
    t.on_order_event(&OrderEvent { ts_ms: T + 10, cid: cid1, kind: OrderEventKind::Fill { qty: Qty::from_f64(0.001), px: Px::from_f64(145.40), fee_usd: 0.0 } }, T + 10, &eng, &mut out);
    t.on_order_event(&OrderEvent { ts_ms: T + 10, cid: cid1, kind: OrderEventKind::Done { reason: moi_core::trade::DoneReason::Filled } }, T + 10, &eng, &mut out);
    let cid2 = ClientId { lane: 0, intent: id, leg: 1, attempt: 0 };
    t.on_order_event(&OrderEvent { ts_ms: T + 50, cid: cid2, kind: OrderEventKind::Rejected { reason: "Order must have minimum value of $10".into() } }, T + 50, &eng, &mut out);
    positions(&mut t, -1.716, 1.715, T + 60);
    // 过宽限期：守护发现两所都无法按最小下单额执行这笔 0.001（HL 非全平 <$10，Lighter 回滚买单 <min_base=0.04），
    // 直接冻结品种而非反复向 HL 发必拒单导致拒单风暴和全局自停。
    let mut guard_out = vec![];
    t.run_guard(T + 100, &eng, &mut guard_out);
    t.run_guard(T + 1_200, &eng, &mut guard_out);
    assert_eq!(t.stats.guard_orders, 0, "明知 HL 必拒 <$10 不应再发无效守护单");
    assert!(t.guard.is_frozen(LaneId(0), 0), "应直接冻结等待人工处理");
}

#[test]
fn profit_limit_includes_pro_rata_positive_funding_and_maker_tp_uses_alo() {
    let (_, e) = setup();
    let mut p = Portfolio::new();
    // setup() 为非 growth HL（taker=9bp / maker=3bp）；价差持平时无资金费必被拦截，
    // 累计 +15bp 正向资金费按比例计入后应能通过止盈预算，不再被卡死。
    let id = p.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0,
        qty: Qty::from_f64(2.0), px_a: 850.0, px_b: 850.0, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 15.0, mu_bp: 0.0,
    });
    assert!(execution_policy::profit_limit(&TradeParams::default(), p.lot(id).unwrap(), &e, Venue::Hyperliquid, Qty::from_f64(1.0), 851.0, T).is_none());
    p.lot_mut(id).unwrap().funding_bp = 15.0;
    let l = p.lot(id).unwrap();
    let (taker_px, trace) = execution_policy::profit_limit(&TradeParams::default(), l, &e, Venue::Hyperliquid, Qty::from_f64(1.0), 851.0, T).unwrap();
    assert_eq!(trace["mode"], "taker");
    assert!(taker_px.to_f64() >= 850.0);

    // 宽盘口下 Maker 止盈：挂 HL 买一（不穿卖一）且满足净利下限
    let mut e2 = e;
    e2.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(849.8), qty: Qty::from_f64(50.0) }],
            asks: vec![Level { px: Px::from_f64(850.2), qty: Qty::from_f64(50.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    let (maker_px, mtrace) = execution_policy::profit_limit_maker(&TradeParams::default(), l, &e2, Qty::from_f64(1.0), T).unwrap();
    assert_eq!(mtrace["mode"], "maker");
    assert!(maker_px.to_f64() <= 849.8 + 1e-9 && maker_px.to_f64() < 850.2, "HL Buy ALO 必须严格不穿卖一: {}", maker_px.to_f64());
}

#[test]
fn stop_confirm_filters_brief_wick_and_soft_time_stop_defers_for_positive_carry() {
    use moi_core::CtxUpdate;
    use moi_risk::RiskLimits;
    let (mut t, mut e) = setup();
    t.p.risk.stop_confirm_ms = 2_500;
    t.risk.limits.stop_confirm_ms = 2_500;
    let id = t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 850.0, px_b: 850.0, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 10.0, mu_bp: 0.0,
    });
    positions(&mut t, -1.0, 1.0, T);
    let feed_wick = |e: &mut Engine, ts: i64, nonce: u64| {
        e.on_event(&Event {
            ts_wall_ms: ts, ts_mono_ns: 0, ts_exch_ms: Some(ts), venue: Venue::Hyperliquid, pair: 0,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(852.1), qty: Qty::from_f64(50.0) }],
                asks: vec![Level { px: Px::from_f64(852.2), qty: Qty::from_f64(50.0) }],
                nonce: None,
            },
        }, &mut vec![]);
        e.on_event(&Event {
            ts_wall_ms: ts, ts_mono_ns: 0, ts_exch_ms: Some(ts), venue: Venue::Lighter, pair: 0,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(849.99), qty: Qty::from_f64(50.0) }],
                asks: vec![Level { px: Px::from_f64(850.01), qty: Qty::from_f64(50.0) }],
                nonce: Some(nonce),
            },
        }, &mut vec![]);
    };
    // 1) 瞬间插针亏损 -25bp（刚过 -20bp 止损线，未达 2× 止损线）：前 2s 内不砍仓
    feed_wick(&mut e, T, 2);
    let mut out1 = vec![];
    t.decide_closes(T, &e, &mut out1);
    assert!(out1.is_empty(), "首次触及止损线未满 stop_confirm_ms 不应立刻平仓");
    feed_wick(&mut e, T + 1_500, 3);
    t.decide_closes(T + 1_500, &e, &mut out1);
    assert!(out1.is_empty(), "1.5s < 2.5s 仍在确认窗口内");
    // 持续满 2.5s 后确认止损
    feed_wick(&mut e, T + 2_600, 4);
    t.decide_closes(T + 2_600, &e, &mut out1);
    assert!(out1.iter().any(|c| matches!(c, Command::Place(_))), "持续超过 2.5s 应触发止损");

    // 2) 时间止损软化：持仓满 24h，但净资金费率显著有利（+2bp/h > 0.3bp/h）且未深套时暂缓强平
    let t2 = T + 3_000;
    let mut p2 = Portfolio::new();
    let id2 = p2.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 850.0, px_b: 850.0, fees_usd: 0.0,
        ts: t2 - 25 * 3_600_000, expected_margin_bp: 10.0, mu_bp: 0.0,
    });
    e.on_event(&Event {
        ts_wall_ms: t2, ts_mono_ns: 0, ts_exch_ms: Some(t2), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(850.0), qty: Qty::from_f64(50.0) }],
            asks: vec![Level { px: Px::from_f64(850.05), qty: Qty::from_f64(50.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: t2, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::Ctx(CtxUpdate { funding_bp_h: Some(2.0), ..Default::default() }),
    }, &mut vec![]);
    let info = e.session_info_of(0, t2);
    assert_eq!(decide::decide_close(&TradeParams::default(), &RiskLimits::default(), p2.lot(id2).unwrap(), &e, t2, info), None, "高正 carry 应暂缓时间止损");
    // 超过 2× 最大持有（49h）时硬上限兜底仍平仓
    let id3 = p2.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Plus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 850.0, px_b: 850.0, fees_usd: 0.0,
        ts: t2 - 49 * 3_600_000, expected_margin_bp: 10.0, mu_bp: 0.0,
    });
    assert_eq!(decide::decide_close(&TradeParams::default(), &RiskLimits::default(), p2.lot(id3).unwrap(), &e, t2, info), Some("time-stop"));
    let _ = id;
}

#[test]
fn anti_lock_blocks_opposite_open_and_cross_pair_ranks_by_excess_margin() {
    use moi_core::CtxUpdate;
    use moi_strategy::SessionKind;
    let mut sp = Params::default();
    sp.warmup_samples = 1;
    sp.warmup_rth_secs = 0.0;
    sp.u_usd = 500.0;
    sp.m_min = 2.0;
    let cfgs = ["AAA", "BBB"].into_iter().enumerate().map(|(idx, sym)| {
        let cfg = PairCfg { symbol: sym.into(), hl_coin: format!("io:{sym}"), lighter_market_id: 10 + idx as u32, enabled: true, qty_step: "0.01".into() };
        let meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
        (cfg, meta)
    }).collect();
    let mut e = Engine::new(cfgs, sp, Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    for pair in [0u16, 1u16] {
        for (venue, px) in [(Venue::Hyperliquid, 100.0), (Venue::Lighter, 100.0)] {
            e.on_event(&Event {
                ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: Some(T - 2000), venue, pair,
                payload: Payload::BookSnapshot {
                    bids: vec![Level { px: Px::from_f64(px), qty: Qty::from_f64(1000.0) }],
                    asks: vec![Level { px: Px::from_f64(px + 0.01), qty: Qty::from_f64(1000.0) }],
                    nonce: Some(1),
                },
            }, &mut vec![]);
            e.on_event(&Event {
                ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue, pair,
                payload: Payload::Ctx(CtxUpdate { oracle: Some(100.0), index: Some(100.0), mark: Some(100.0), ..Default::default() }),
            }, &mut vec![]);
        }
    }
    e.on_tick(T - 1000, &mut vec![]); // 预热两个品种，μ ≈ 0

    // 品种 0（AAA）边际 +15bp，品种 1（BBB）边际 +45bp；全局总名义额上限只够开 1 笔（$600）
    for (pair, hl_px) in [(0u16, 100.15), (1u16, 100.45)] {
        e.on_event(&Event {
            ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(hl_px), qty: Qty::from_f64(1000.0) }],
                asks: vec![Level { px: Px::from_f64(hl_px + 0.01), qty: Qty::from_f64(1000.0) }],
                nonce: None,
            },
        }, &mut vec![]);
        e.on_event(&Event {
            ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Lighter, pair,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(99.99), qty: Qty::from_f64(1000.0) }],
                asks: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
                nonce: Some(2),
            },
        }, &mut vec![]);
    }
    let mut tp = TradeParams::default();
    tp.size_grid_max = 1;
    tp.risk.max_total_notional_usd = 600.0;
    let lane = LaneCfg {
        id: LaneId(0), name: "l".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut t = Trader::new(tp, vec![lane]);
    t.control(Control::Resume, T, &mut vec![]);
    for pair in [0u16, 1u16] {
        for v in [Venue::Hyperliquid, Venue::Lighter] {
            t.on_position(&PositionUpdate { ts_ms: T, lane: LaneId(0), venue: v, pair, size: Qty::ZERO });
            t.on_margin(LaneId(0), v, MarginView { equity_usd: 10_000.0, margin_used_usd: 0.0, available_usd: 10_000.0 });
        }
    }
    let mut out = vec![];
    t.decide_opens(T, &e, &mut out);
    let opened: Vec<u16> = out.iter().filter_map(|c| if let Command::Place(r) = c { Some(r.pair) } else { None }).collect();
    assert_eq!(opened, vec![1], "额度只够一笔时应优先把额度分给超额边际更高的品种 1（BBB）而非排在前面的品种 0（AAA）");

    // 防对锁测试：品种 0 持有 Minus 仓位，即使出现 Plus 强信号也不得再开 Plus 对锁仓
    let mut tp2 = TradeParams::default();
    tp2.size_grid_max = 1;
    let lane2 = LaneCfg {
        id: LaneId(0), name: "l".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut t2 = Trader::new(tp2, vec![lane2]);
    t2.control(Control::Resume, T, &mut vec![]);
    t2.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 100.0, px_b: 100.0, fees_usd: 0.0,
        ts: T - 5000, expected_margin_bp: 10.0, mu_bp: 0.0,
    });
    for pair in [0u16, 1u16] {
        for v in [Venue::Hyperliquid, Venue::Lighter] {
            t2.on_position(&PositionUpdate { ts_ms: T, lane: LaneId(0), venue: v, pair, size: Qty::ZERO });
            t2.on_margin(LaneId(0), v, MarginView { equity_usd: 10_000.0, margin_used_usd: 0.0, available_usd: 10_000.0 });
        }
    }
    let mut out2 = vec![];
    t2.decide_opens(T, &e, &mut out2);
    let pairs2: Vec<u16> = out2.iter().filter_map(|c| if let Command::Place(r) = c { Some(r.pair) } else { None }).collect();
    assert_eq!(pairs2, vec![1], "持有 Minus 仓位的品种 0 不得再开 Plus 对锁仓");
}

#[test]
fn decide_closes_does_not_spam_close_budget_blocked_in_reserve_dead_zone() {
    let (mut t, e) = setup();
    // ~3.7bp 表观净利（12.94bp 毛利 - 9bp 吃单费 - 0.23bp 点差 ≈ 3.7bp）：
    // 大于 p_floor_bp (2.5bp)，但小于 p_floor_bp + tp_hedge_reserve_bp (4.5bp)，
    // decide_closes 应静默等待，不反复刷出 close_budget_blocked
    t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.45, px_b: 850.55, fees_usd: 0.0,
        ts: T - 3_600_000, expected_margin_bp: 13.0, mu_bp: 0.0,
    });
    positions(&mut t, 1.0, -1.0, T);
    let mut out = vec![];
    t.decide_closes(T, &e, &mut out);
    assert!(out.is_empty(), "未覆盖执行预留时不应发单");
    let blocked = t.drain_events().into_iter().filter(|ev| matches!(ev, TradeEvent::Execution(v) if v["stage"] == "close_budget_blocked")).count();
    assert_eq!(blocked, 0, "表观 pnl 处于 [p_floor, p_floor+reserve) 区间时不应刷屏 close_budget_blocked");
}

#[test]
fn resting_maker_tp_is_canceled_when_lighter_moves_adversely_below_net_floor() {
    let (mut t, mut e) = setup();
    t.p.exec.maker_tp_ms = 5_000;
    t.exec.params.maker_tp_ms = 5_000;
    // 开仓 Minus（多 HL 849.30 / 空 Lighter 850.70）：在 HL 挂卖一 850.01，Lighter 买一 850.01 时满足 Maker 止盈预算
    t.port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.30, px_b: 850.70, fees_usd: 0.0,
        ts: T - 3_600_000, expected_margin_bp: 16.0, mu_bp: 0.0,
    });
    positions(&mut t, 1.0, -1.0, T);
    let mut out = vec![];
    t.decide_closes(T, &e, &mut out);
    let req = out.iter().find_map(|c| if let Command::Place(r) = c { Some(r.clone()) } else { None }).expect("应挂出 HL Maker 止盈单");
    assert_eq!(req.tif, moi_core::trade::Tif::Alo);
    // 交易所确认挂单进入 Open
    t.on_order_event(&OrderEvent { ts_ms: T + 100, cid: req.cid, kind: OrderEventKind::Acked }, T + 100, &e, &mut vec![]);

    // Lighter 卖盘大幅上移（对 Minus 平仓买入 Lighter 不利），但 HL 盘口不动 → 原固定挂单价已跌破净利底线
    e.on_event(&Event {
        ts_mono_ns: 0, ts_wall_ms: T + 300, ts_exch_ms: Some(T + 300), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(851.40), qty: Qty::from_f64(100.0) }],
            asks: vec![Level { px: Px::from_f64(851.50), qty: Qty::from_f64(100.0) }],
            nonce: Some(2),
        },
    }, &mut vec![]);
    let mut out2 = vec![];
    t.decide_closes(T + 300, &e, &mut out2);
    assert!(out2.iter().any(|c| matches!(c, Command::Cancel { cid } if *cid == req.cid)), "Lighter 朝不利方向移动后必须立刻撤掉陈旧 Maker 止盈单，防止逆向选择亏损平仓");
}

#[test]
fn latency_dominant_pick_first_always_chooses_slower_venue_despite_thinner_fast_book() {
    use moi_strategy::SessionKind;
    let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 1, enabled: true, qty_step: "0.01".into() };
    let meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
    let mut e = Engine::new(vec![(cfg, meta)], Params::default(), Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    // HL 深度很大（1000），Lighter 深度极薄（10，远小于 HL 的 50%）
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.0), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.0), qty: Qty::from_f64(10.0) }],
            asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(10.0) }],
            nonce: Some(1),
        },
    }, &mut vec![]);

    let lane = LaneCfg {
        id: LaneId(0), name: "auto".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Auto, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    // 默认延迟 HL 850ms vs Lighter 50ms（17x 且差 800ms）：即使 Lighter 深度 < 50% HL，仍必须先打 HL
    let tp_dom = TradeParams::default();
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Plus, false, &tp_dom), Venue::Hyperliquid);
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Minus, true, &tp_dom), Venue::Hyperliquid);

    // 延迟接近时（100ms vs 50ms），仍按深度比先打更薄的 Lighter
    let mut tp_close = TradeParams::default();
    tp_close.latency_hl_ms = 100;
    tp_close.latency_lighter_ms = 50;
    assert_eq!(decide::pick_first(&lane, &e, 0, Dir::Plus, false, &tp_close), Venue::Lighter);
}

#[test]
fn max_neg_entry_edge_blocks_deeply_negative_opens_while_allowing_normal_opens() {
    use moi_core::CtxUpdate;
    use moi_strategy::SessionKind;
    let mut sp = Params::default();
    sp.warmup_samples = 1;
    sp.warmup_rth_secs = 0.0;
    sp.u_usd = 500.0;
    sp.m_min = 2.0;
    sp.max_neg_entry_edge_bp = 3.0;
    let cfg = PairCfg { symbol: "SNDK".into(), hl_coin: "io:SNDK".into(), lighter_market_id: 2, enabled: true, qty_step: "0.01".into() };
    let meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
    let mut e = Engine::new(vec![(cfg, meta)], sp, Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    // 先把 μ 预热在 -25bp（HL 99.75 vs Lighter 100.00），模拟历史预言机滞后
    e.on_event(&Event {
        ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: Some(T - 2000), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(99.75), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(99.76), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: Some(T - 2000), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(1000.0) }],
            nonce: Some(1),
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::Ctx(CtxUpdate { oracle: Some(99.75), index: Some(99.75), mark: Some(99.75), ..Default::default() }),
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0,
        payload: Payload::Ctx(CtxUpdate { oracle: Some(100.00), index: Some(100.00), mark: Some(100.00), ..Default::default() }),
    }, &mut vec![]);
    e.on_tick(T - 1000, &mut vec![]);

    // 当前 HL bid=99.94 vs Lighter ask=100.00 → Plus 原始毛价差 e+ ≈ -6.0bp（远差于 -3.0bp），
    // 虽然相对滞后的 μ(-25bp) 边际 M+ ≈ +19bp 远高于阈值，但必须被 max_neg_entry_edge_bp 拦下
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(99.94), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(99.95), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    let tp = TradeParams::default();
    let ev_bad = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    assert!(ev_bad.e_bp < -3.0 && ev_bad.margin_bp > 15.0);
    assert!(!ev_bad.entry_edge_ok && ev_bad.layers_open == 0, "深负原始毛价差应被拦截");
    assert!(decide::best_open(&tp, &e, 0, Dir::Plus, 0, 1.0, 1.0, T, |_| Ok(())).is_none(), "best_open 不应放行深负毛价差开仓");

    // 原始毛价差回到 -1.0bp（在 -3.0bp 容忍内）时正常放行
    e.on_event(&Event {
        ts_wall_ms: T + 100, ts_mono_ns: 0, ts_exch_ms: Some(T + 100), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(99.99), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    let ev_ok = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T + 100).unwrap();
    assert!(ev_ok.entry_edge_ok && ev_ok.layers_open > 0);
    assert!(decide::best_open(&tp, &e, 0, Dir::Plus, 0, 1.0, 1.0, T + 100, |_| Ok(())).is_some(), "正常毛价差应允许开仓");
}

#[test]
fn carry_aware_entry_penalizes_adverse_funding_and_shows_in_edge_diagnostics() {
    use moi_core::CtxUpdate;
    use moi_strategy::SessionKind;
    let mut sp = Params::default();
    sp.warmup_samples = 1;
    sp.warmup_rth_secs = 0.0;
    sp.u_usd = 500.0;
    let cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 1, enabled: true, qty_step: "0.01".into() };
    let meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
    let mut e = Engine::new(vec![(cfg, meta)], sp, Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T - 1000, ts_mono_ns: 0, ts_exch_ms: Some(T - 1000), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.10), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.11), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T - 1000, ts_mono_ns: 0, ts_exch_ms: Some(T - 1000), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(99.99), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
            nonce: Some(1),
        },
    }, &mut vec![]);
    // 不利资金费：Plus = 空 HL / 多 Lighter，HL 负费率 -2.0bp/h 且 Lighter 正费率 +2.0bp/h → 净 carry_rate = -4.0bp/h
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::Ctx(CtxUpdate { oracle: Some(100.0), funding_bp_h: Some(-2.0), ..Default::default() }),
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0,
        payload: Payload::Ctx(CtxUpdate { index: Some(100.0), funding_bp_h: Some(2.0), ..Default::default() }),
    }, &mut vec![]);

    let ev_plus = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    let ev_minus = e.eval_dir(0, Dir::Minus, Qty::from_f64(5.0), T).unwrap();
    // eta_neg(1.25) * h_hold(2.0) * (-4.0) = -10.0bp → 提高 Plus 成本 10bp
    assert!((ev_plus.cost.carry - (-10.0)).abs() < 1e-6, "carry={}", ev_plus.cost.carry);
    // eta_pos(0.5) * h_hold(2.0) * (+4.0) = +4.0bp → 保守折减 Minus 成本 4bp
    assert!((ev_minus.cost.carry - 4.0).abs() < 1e-6, "carry={}", ev_minus.cost.carry);
    assert!(ev_plus.cost.total > ev_minus.cost.total + 10.0);
    // EDGE+ 诊断中应明确展示资金费 carry
    let view = &e.views(T)[0];
    let edge_plus = view.checks.iter().find(|c| c.code == "EDGE+").unwrap();
    assert!(edge_plus.detail.contains("carry="), "detail={}", edge_plus.detail);
}

#[test]
fn min_margin_cost_ratio_filters_low_snr_entries_and_zero_disables() {
    use moi_strategy::SessionKind;
    let mut sp = Params::default();
    sp.warmup_samples = 1;
    sp.warmup_rth_secs = 0.0;
    sp.u_usd = 500.0;
    sp.m_min = 5.0;
    sp.min_margin_cost_ratio = 1.5;
    // 非 growth HIP-3 市场：往返手续费 18.0bp，E0 ≈ 18.0 + 0.2 + 0.15 + 5.0 ≈ 23.35bp；
    // 但 1.5 × (fee + s_exit) ≈ 27.3bp；当边际为 25bp 时，高于 E0 但不满足信噪比 1.5×
    let cfg = PairCfg { symbol: "HIGHFEE".into(), hl_coin: "io:HF".into(), lighter_market_id: 3, enabled: true, qty_step: "0.01".into() };
    let meta = PairMeta { hl_growth: false, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
    let mut e = Engine::new(vec![(cfg, meta)], sp.clone(), Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.25), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.26), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    e.on_event(&Event {
        ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Lighter, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(99.99), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
            nonce: Some(1),
        },
    }, &mut vec![]);

    let tp = TradeParams::default();
    let ev = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    assert!(ev.margin_bp >= ev.thresholds_bp[0], "margin={} thr={}", ev.margin_bp, ev.thresholds_bp[0]);
    assert!(!ev.cost_ratio_ok && ev.layers_open == 0, "信噪比不足 1.5x 时应拦截开仓");
    assert!(decide::best_open(&tp, &e, 0, Dir::Plus, 0, 1.0, 1.0, T, |_| Ok(())).is_none());

    // 设为 0.0 关闭过滤后应放行
    sp.min_margin_cost_ratio = 0.0;
    e.set_params(sp);
    let ev_off = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    assert!(ev_off.cost_ratio_ok && ev_off.layers_open > 0);
    assert!(decide::best_open(&tp, &e, 0, Dir::Plus, 0, 1.0, 1.0, T, |_| Ok(())).is_some());
}

#[test]
fn inventory_skew_lowers_decayed_tp_target_without_breaching_floor() {
    let (_t, mut e) = setup();
    // 让当前价差尚未回归到 μ(0)：HL 849.80 < Lighter 850.00（x ≈ -2.35bp，Minus 方向 rem_dev > 0，走 decayed_target）
    e.on_event(&Event {
        ts_mono_ns: 0, ts_wall_ms: T, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair: 0,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(849.79), qty: Qty::from_f64(100.0) }],
            asks: vec![Level { px: Px::from_f64(849.81), qty: Qty::from_f64(100.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    let info = e.session_info_of(0, T);
    let tp = TradeParams::default(); // p0=8.0, tau=120m, p_floor=2.5, inventory_skew_bp=1.0
    let limits = moi_risk::RiskLimits::default();
    // 刚开 1 分钟的 Minus lot：当前平仓净利约 5.8bp（高于偏斜后的 ~4.93bp，低于未偏斜的 ~7.93bp）
    // close_cost_bp ≈ bp_ln(850.01, 849.79) ≈ +2.59bp；开仓 entry_edge = bp_ln(850.74, 849.26) ≈ +17.41bp
    // 净利 ≈ 17.41 - 2.59 - 9.0 ≈ 5.82bp
    let mut port = moi_portfolio::Portfolio::new();
    let id = port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.26, px_b: 850.74, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 17.4, mu_bp: 0.0,
    });
    let lot = port.lot(id).unwrap();
    // 只有 1 笔同向仓位：目标 ~7.93bp > 5.82bp → 不止盈
    assert_eq!(decide::decide_close_with_inventory(&tp, &limits, lot, &e, T, info, 1), None);
    // 持有 4 笔同向仓位：偏斜 (4-1)*1.0 = 3.0bp → 目标降至 ~4.93bp <= 5.82bp → 加速止盈
    assert_eq!(decide::decide_close_with_inventory(&tp, &limits, lot, &e, T, info, 4), Some("take-profit"));

    // 即使持有 20 笔同向仓位，若净利低于 p_floor_bp (2.5bp) 也绝不能跌破底线止盈
    let id_low = port.open_lot(OpenFill {
        lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0,
        qty: Qty::from_f64(1.0), px_a: 849.45, px_b: 850.55, fees_usd: 0.0,
        ts: T - 60_000, expected_margin_bp: 13.0, mu_bp: 0.0,
    });
    let low_lot = port.lot(id_low).unwrap();
    assert_eq!(decide::decide_close_with_inventory(&tp, &limits, low_lot, &e, T, info, 20), None);
}

#[test]
fn pair_overrides_isolate_sndk_from_nvda_for_m_min_p_floor_and_max_position() {
    use moi_core::CtxUpdate;
    use moi_strategy::{PairOverrides, SessionKind};
    let mut sp = Params::default();
    sp.warmup_samples = 1;
    sp.warmup_rth_secs = 0.0;
    sp.u_usd = 500.0;
    sp.m_min = 5.0;
    let nvda_cfg = PairCfg { symbol: "NVDA".into(), hl_coin: "io:NVDA".into(), lighter_market_id: 1, enabled: true, qty_step: "0.01".into() };
    let nvda_meta = PairMeta { hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous, ..Default::default() };
    let sndk_cfg = PairCfg { symbol: "SNDK".into(), hl_coin: "io:SNDK".into(), lighter_market_id: 2, enabled: true, qty_step: "0.01".into() };
    let sndk_meta = PairMeta {
        hl_growth: true, qty_step: 0.01, lighter_min_base: 0.01, mapping_ok: true, session_kind: SessionKind::Continuous,
        overrides: PairOverrides {
            m_min: Some(12.0),
            p_floor_bp: Some(5.0),
            max_order_usd: Some(300.0),
            max_position_usd: Some(400.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut e = Engine::new(vec![(nvda_cfg, nvda_meta), (sndk_cfg, sndk_meta)], sp, Calendar::nyse_default());
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Hyperliquid, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    e.on_event(&Event { ts_wall_ms: T - 5000, ts_mono_ns: 0, ts_exch_ms: None, venue: Venue::Lighter, pair: 0, payload: Payload::Link(LinkState::Up) }, &mut vec![]);
    // 预热两个品种在 μ ≈ 0
    for pair in [0u16, 1u16] {
        for venue in [Venue::Hyperliquid, Venue::Lighter] {
            e.on_event(&Event {
                ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: Some(T - 2000), venue, pair,
                payload: Payload::BookSnapshot {
                    bids: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
                    asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(1000.0) }],
                    nonce: Some(1),
                },
            }, &mut vec![]);
            e.on_event(&Event {
                ts_wall_ms: T - 2000, ts_mono_ns: 0, ts_exch_ms: None, venue, pair,
                payload: Payload::Ctx(CtxUpdate { oracle: Some(100.0), index: Some(100.0), mark: Some(100.0), ..Default::default() }),
            }, &mut vec![]);
        }
    }
    e.on_tick(T - 1000, &mut vec![]);

    // 1) m_min 覆写：两品种同样给 +10bp 毛价差 → NVDA (m_min=5) 通过，SNDK (m_min=12) 拦截
    for pair in [0u16, 1u16] {
        e.on_event(&Event {
            ts_wall_ms: T, ts_mono_ns: 0, ts_exch_ms: Some(T), venue: Venue::Hyperliquid, pair,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(100.10), qty: Qty::from_f64(1000.0) }],
                asks: vec![Level { px: Px::from_f64(100.11), qty: Qty::from_f64(1000.0) }],
                nonce: None,
            },
        }, &mut vec![]);
    }
    let ev0 = e.eval_dir(0, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    let ev1 = e.eval_dir(1, Dir::Plus, Qty::from_f64(5.0), T).unwrap();
    assert_eq!(ev0.cost.m_min, 5.0);
    assert_eq!(ev1.cost.m_min, 12.0);
    assert!(ev0.layers_open > 0 && ev1.layers_open == 0, "SNDK 的 m_min=12 应拦截 +10bp 信号，NVDA 不受影响");

    // 2) p_floor_bp 覆写：已回归 μ 后，+3.5bp 净利在 NVDA (p_floor=2.5) 止盈，在 SNDK (p_floor=5.0) 不止盈
    for pair in [0u16, 1u16] {
        e.on_event(&Event {
            ts_wall_ms: T + 100, ts_mono_ns: 0, ts_exch_ms: Some(T + 100), venue: Venue::Hyperliquid, pair,
            payload: Payload::BookSnapshot {
                bids: vec![Level { px: Px::from_f64(100.00), qty: Qty::from_f64(1000.0) }],
                asks: vec![Level { px: Px::from_f64(100.01), qty: Qty::from_f64(1000.0) }],
                nonce: None,
            },
        }, &mut vec![]);
    }
    let tp = TradeParams::default();
    let limits = moi_risk::RiskLimits::default();
    let mut port = moi_portfolio::Portfolio::new();
    let l0 = port.open_lot(OpenFill { lane: LaneId(0), pair: 0, dir: Dir::Minus, layer: 0, qty: Qty::from_f64(1.0), px_a: 99.97, px_b: 100.03, fees_usd: 0.0, ts: T - 3_600_000, expected_margin_bp: 6.0, mu_bp: 0.0 });
    let l1 = port.open_lot(OpenFill { lane: LaneId(0), pair: 1, dir: Dir::Minus, layer: 0, qty: Qty::from_f64(1.0), px_a: 99.97, px_b: 100.03, fees_usd: 0.0, ts: T - 3_600_000, expected_margin_bp: 6.0, mu_bp: 0.0 });
    assert_eq!(decide::decide_close(&tp, &limits, port.lot(l0).unwrap(), &e, T + 100, e.session_info_of(0, T + 100)), Some("take-profit"));
    assert_eq!(decide::decide_close(&tp, &limits, port.lot(l1).unwrap(), &e, T + 100, e.session_info_of(1, T + 100)), None);

    // 3) max_position_usd 覆写：SNDK 给 +25bp 强信号但已持仓 $390（上限 $400），在 Trader::decide_opens 中不得再开满额仓
    e.on_event(&Event {
        ts_wall_ms: T + 200, ts_mono_ns: 0, ts_exch_ms: Some(T + 200), venue: Venue::Hyperliquid, pair: 1,
        payload: Payload::BookSnapshot {
            bids: vec![Level { px: Px::from_f64(100.25), qty: Qty::from_f64(1000.0) }],
            asks: vec![Level { px: Px::from_f64(100.26), qty: Qty::from_f64(1000.0) }],
            nonce: None,
        },
    }, &mut vec![]);
    let lane = LaneCfg {
        id: LaneId(0), name: "l".into(), group: 0, tier: LighterTier::Standard, algo: Algo::E1, first_leg: FirstLeg::Hyperliquid, enabled: true,
        hl_account: "0xA".into(), hl_signer: "0xB".into(), lighter_l1: "0xC".into(), lighter_account_index: 1, bucket_hl: 0, bucket_lighter: 1,
    };
    let mut t = Trader::new(TradeParams { size_grid_max: 1, ..TradeParams::default() }, vec![lane]);
    t.control(Control::Resume, T + 200, &mut vec![]);
    t.port.open_lot(OpenFill { lane: LaneId(0), pair: 1, dir: Dir::Plus, layer: 0, qty: Qty::from_f64(3.95), px_a: 100.25, px_b: 100.0, fees_usd: 0.0, ts: T, expected_margin_bp: 20.0, mu_bp: 0.0 });
    for v in [Venue::Hyperliquid, Venue::Lighter] {
        t.on_position(&PositionUpdate { ts_ms: T + 200, lane: LaneId(0), venue: v, pair: 0, size: Qty::ZERO });
        t.on_position(&PositionUpdate { ts_ms: T + 200, lane: LaneId(0), venue: v, pair: 1, size: Qty::ZERO });
        t.on_margin(LaneId(0), v, MarginView { equity_usd: 10_000.0, margin_used_usd: 0.0, available_usd: 10_000.0 });
    }
    let mut out = vec![];
    t.decide_opens(T + 200, &e, &mut out);
    assert!(out.is_empty(), "SNDK 已占 $395（覆写上限 $400，剩余 $5 < min_notional $10），不得继续开仓");
}



