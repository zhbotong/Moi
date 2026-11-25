//! Read-only incident replay. Usage: execution_replay INPUT.json HL_DIR LT_DIR
//! Both revisions must use the same recordings, input, seed and cold estimator state.
use anyhow::{Context, Result};
use moi_accounts::{Algo, FirstLeg, LaneCfg};
use moi_core::{trade::LaneId, PairCfg, Venue};
use moi_sim::{load_frames, Replayer, Runner, SimConfig, SimExchange};
use moi_strategy::{Calendar, Engine, PairMeta};
use moi_trader::{hotparams::ParamSet, BotSizing, Control, TradeEvent, Trader};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

#[derive(Default)]
struct Metrics {
    starts: BTreeMap<u64, String>,
    attempts: BTreeMap<String, u64>,
    no_fill: BTreeMap<String, u64>,
    cash: f64,
    fills: u64,
    negative_tp: u64,
    closed: Vec<Value>,
    exposure_ms: i64,
    current_exposure_ms: i64,
    longest_exposure_ms: i64,
    max_delta_usd: f64,
    outcomes: BTreeMap<String, u64>,
}

impl Metrics {
    fn tick(&mut self, r: &mut Runner, now: i64) {
        r.tick(now);
        for e in r.log.drain(..) {
            match e {
                TradeEvent::IntentStarted { intent, kind, .. } => {
                    let kind = if kind.starts_with("open#") { "open".into() } else { kind };
                    *self.attempts.entry(kind.clone()).or_default() += 1;
                    self.starts.insert(intent, kind);
                }
                TradeEvent::IntentAborted { intent, reason } if reason == "第一腿未成交" => {
                    *self.no_fill.entry(self.starts.get(&intent).cloned().unwrap_or_default()).or_default() += 1;
                }
                TradeEvent::Fill { side, qty, px, fee_usd, .. } => {
                    self.fills += 1;
                    self.cash += if side == "buy" { -qty * px } else { qty * px };
                    self.cash -= fee_usd;
                }
                TradeEvent::LotClosed { closed } => {
                    self.negative_tp += (closed.reason == "take-profit" && closed.net_usd < 0.0) as u64;
                    self.closed.push(serde_json::to_value(closed).unwrap());
                }
                TradeEvent::Execution(v) if v["stage"] == "response" => {
                    *self.outcomes.entry(v["outcome"].as_str().unwrap_or("unknown").into()).or_default() += 1;
                }
                _ => {}
            }
        }
        r.outs.clear();
        let delta: f64 = (0..r.engine.pair_count())
            .map(|p| {
                let a = r.sim.position(LaneId(0), Venue::Hyperliquid, p as u16).to_f64();
                let b = r.sim.position(LaneId(0), Venue::Lighter, p as u16).to_f64();
                (a + b).abs() * r.engine.mid(p, Venue::Hyperliquid).unwrap_or(0.0)
            })
            .sum();
        self.max_delta_usd = self.max_delta_usd.max(delta);
        if delta > 0.01 {
            self.exposure_ms += 200;
            self.current_exposure_ms += 200;
            self.longest_exposure_ms = self.longest_exposure_ms.max(self.current_exposure_ms);
        } else {
            self.current_exposure_ms = 0;
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(args.len() == 4, "usage: execution_replay INPUT.json HL_DIR LT_DIR");
    let input: Value = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let mut params: ParamSet = serde_json::from_value(input["params"].clone())?;
    let sizing: BotSizing = serde_json::from_value(input["sizing"].clone())?;
    sizing.apply(&mut params);
    params.trade.risk = serde_json::from_value(input["risk"].clone())?;
    let mut pairs = vec![];
    let mut configs: Vec<PairCfg> = vec![];
    for p in input["pairs"].as_array().context("pairs")? {
        let cfg: PairCfg = serde_json::from_value(p["cfg"].clone())?;
        configs.push(cfg.clone());
        pairs.push((
            cfg,
            PairMeta {
                hl_growth: p["hl_growth"].as_bool().context("hl_growth")?,
                hl_sz_decimals: p["hl_sz_decimals"].as_u64().context("hl_sz_decimals")? as u32,
                hl_max_leverage: p["hl_max_leverage"].as_f64().context("hl_max_leverage")? as u32,
                lighter_size_decimals: p["lighter_size_decimals"].as_u64().context("lighter_size_decimals")? as u32,
                lighter_price_decimals: p["lighter_price_decimals"].as_u64().context("lighter_price_decimals")? as u32,
                lighter_min_base: p["lighter_min_base"].as_f64().context("lighter_min_base")?,
                lighter_max_leverage: p["lighter_max_leverage"].as_f64().context("lighter_max_leverage")?,
                qty_step: p["qty_step"].as_f64().context("qty_step")?,
                mapping_ok: true,
                ..Default::default()
            },
        ));
    }
    let lane = LaneCfg {
        id: LaneId(0),
        name: "replay".into(),
        group: 0,
        tier: params.strategy.lighter_tier,
        algo: Algo::E1,
        first_leg: FirstLeg::Hyperliquid,
        enabled: true,
        hl_account: String::new(),
        hl_signer: String::new(),
        lighter_l1: String::new(),
        lighter_account_index: 0,
        bucket_hl: 0,
        bucket_lighter: 1,
    };
    let p = &input["paper"];
    let sim = SimExchange::new(
        SimConfig {
            seed: p["seed"].as_u64().context("seed")?,
            hl_latency_ms: p["hl_latency_ms"].as_i64().context("hl_latency_ms")?,
            lighter_latency_ms: p["lighter_latency_ms"].as_i64().context("lighter_latency_ms")?,
            jitter_ms: p["jitter_ms"].as_i64().context("jitter_ms")?,
            depth_haircut: p["depth_haircut"].as_f64().context("depth_haircut")?,
            init_equity_usd: p["init_equity_usd"].as_f64().context("init_equity_usd")?,
            leverage: sizing.leverage as f64,
            ..Default::default()
        },
        vec![LaneId(0)],
    );
    let mut runner = Runner::new(
        Engine::new(pairs, params.strategy, Calendar::nyse_default()),
        Trader::new(params.trade, vec![lane]),
        sim,
    );
    runner.collect_engine_outputs();
    let mut frames = load_frames(Path::new(&args[2]), None, None)?;
    frames.extend(load_frames(Path::new(&args[3]), None, None)?);
    frames.sort_by_key(|f| f.ts_ms);
    let start = frames.first().context("empty recording")?.ts_ms;
    let end = frames.last().unwrap().ts_ms;
    runner.control(Control::Resume, start);
    let mut replay = Replayer::new(&configs);
    let mut next = (start / 200 + 1) * 200;
    let mut m = Metrics::default();
    for f in &frames {
        while next <= f.ts_ms {
            m.tick(&mut runner, next);
            next += 200;
        }
        for e in replay.ingest(f) {
            runner.market(&e);
        }
        runner.outs.clear();
    }
    for _ in 0..50 {
        m.tick(&mut runner, next);
        next += 200;
    }
    let snap = runner.trader.snapshot(&runner.engine, next);
    let positions: Vec<_> = (0..configs.len())
        .map(|i| {
            json!({"symbol":configs[i].symbol,
        "hl":runner.sim.position(LaneId(0),Venue::Hyperliquid,i as u16).to_f64(),
        "lt":runner.sim.position(LaneId(0),Venue::Lighter,i as u16).to_f64()})
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"start_ms":start,"end_ms":end,"frames":frames.len(),
        "assumptions":"Cold estimator; 200ms ticks; same seed and zero configured fees; no private order streams. Exposure is sampled simulated inventory, not real execution.",
        "attempts":m.attempts,"zero_fill":m.no_fill,"fills":m.fills,"stats":runner.trader.stats,
        "realized_usd":snap.realized_total_usd,"unrealized_usd":snap.unrealized_usd,"fill_cashflow_usd":m.cash,
        "negative_take_profit_lots":m.negative_tp,"open_lots":runner.trader.port.lot_count(),"positions":positions,
        "exposure_ms":m.exposure_ms,"longest_exposure_ms":m.longest_exposure_ms,"max_delta_usd":m.max_delta_usd,
        "arrival_outcomes":m.outcomes,"closed":m.closed}))?
    );
    Ok(())
}
