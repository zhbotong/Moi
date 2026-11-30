//! `SpreadArbCore`（将存量 `Engine + Trader` 封装为 `BotCore`）与默认策略注册表。

use crate::hotparams::{self, ParamSet};
use crate::{Control, Trader};
use moi_core::trade::{Command, LaneId, MarginView, OrderEvent, PositionUpdate};
use moi_core::{Event, TargetKind, Venue};
use moi_risk::GlobalRiskLimits;
use moi_strategy::Engine;
use moi_strategy_api::{
    BotCore, BotCoreSnapshot, CoreControl, ParamFieldDesc, ParamGroupDesc, RequiredCapabilities, StrategyDescriptor, StrategyRegistry,
};
use serde_json::{json, Value};

/// 将存量价差套利 `Engine + Trader` 包装为通用 `BotCore`，100% 保持既有行为。
pub struct SpreadArbCore {
    pub eng: Engine,
    pub trader: Trader,
}

impl SpreadArbCore {
    pub fn new(eng: Engine, trader: Trader) -> Self {
        Self { eng, trader }
    }
}

impl BotCore for SpreadArbCore {
    fn kind(&self) -> &'static str {
        "spread_arb"
    }

    fn on_event(&mut self, ev: &Event, _out: &mut Vec<Command>) {
        let mut eout = Vec::new();
        self.eng.on_event(ev, &mut eout);
    }

    fn on_order_event(&mut self, ev: &OrderEvent, now_ms: i64, out: &mut Vec<Command>) {
        self.trader.on_order_event(ev, now_ms, &self.eng, out);
    }

    fn on_position_update(&mut self, upd: &PositionUpdate) {
        self.trader.on_position(upd);
    }

    fn on_margin_update(&mut self, lane: LaneId, venue: Venue, margin: MarginView) {
        self.trader.on_margin(lane, venue, margin);
    }

    fn on_timer(&mut self, token: u64, now_ms: i64, out: &mut Vec<Command>) {
        self.trader.on_timer(token, now_ms, &self.eng, out);
    }

    fn on_tick(&mut self, now_ms: i64, day_key: i64, out: &mut Vec<Command>) {
        let mut eout = Vec::new();
        self.eng.on_tick(now_ms, &mut eout);
        self.trader.on_tick(now_ms, day_key, &self.eng, out);
    }

    fn on_control(&mut self, ctl: CoreControl, now_ms: i64, out: &mut Vec<Command>) {
        let mapped = match ctl {
            CoreControl::Pause => Control::Pause,
            CoreControl::Resume => Control::Resume,
            CoreControl::Kill(lv) => Control::Kill(lv),
            CoreControl::ClearKill => Control::ClearKill,
            CoreControl::Flatten => Control::Flatten,
            CoreControl::DisableTarget(t) => Control::DisablePair(t),
            CoreControl::EnableTarget(t) => Control::EnablePair(t),
            CoreControl::Unfreeze { lane, target } => Control::Unfreeze { lane, pair: target },
            CoreControl::SetLaneEnabled { lane, enabled } => Control::SetLaneEnabled { lane, enabled },
            CoreControl::InjectSignal(_) => return,
        };
        self.trader.control(mapped, now_ms, out);
    }

    fn set_global_risk(&mut self, limits: GlobalRiskLimits, external_notional_usd: f64) {
        self.trader.risk.limits = limits.clone();
        self.trader.p.risk = limits;
        self.trader.set_external_notional(external_notional_usd);
    }

    fn apply_hot_params(&mut self, params_json: &Value) -> Result<Vec<String>, String> {
        let target: ParamSet = serde_json::from_value(params_json.clone()).map_err(|e| format!("参数解析失败：{e}"))?;
        let running = ParamSet { strategy: self.eng.params().clone(), trade: self.trader.params().clone() };
        let (mut merged, pending) = hotparams::apply_hot(&running, &target);
        merged.trade.risk = self.trader.risk.limits.clone();
        merged.trade.sizing = self.trader.p.sizing.clone();
        self.eng.set_params(merged.strategy);
        self.trader.set_params(merged.trade);
        Ok(pending)
    }

    fn stop_flat(&self, now_ms: i64) -> bool {
        self.trader.stop_flat(&self.eng, now_ms)
    }

    fn snapshot(&self, now_ms: i64) -> BotCoreSnapshot {
        let s = self.trader.snapshot(&self.eng, now_ms);
        BotCoreSnapshot {
            strategy_kind: "spread_arb".into(),
            notional_usd: self.trader.open_notional_usd(),
            realized_today_usd: s.realized_today_usd,
            realized_total_usd: s.realized_total_usd,
            unrealized_usd: s.unrealized_usd,
            paused: s.paused,
            kill: s.kill.clone(),
            open_positions: s.lots.len(),
            detail: serde_json::to_value(&s).unwrap_or(Value::Null),
        }
    }

    fn persist_state(&self) -> Option<Value> {
        let lots = self.trader.port.lots_snapshot();
        Some(json!({ "lots": lots }))
    }

    fn restore_state(&mut self, state: Value) -> Result<(), String> {
        let lots: Vec<moi_portfolio::Lot> = if let Some(arr) = state.get("lots") {
            serde_json::from_value(arr.clone()).map_err(|e| format!("恢复 lot 失败：{e}"))?
        } else {
            serde_json::from_value(state).map_err(|e| format!("恢复 lot 失败：{e}"))?
        };
        self.trader.port.restore_lots(lots);
        Ok(())
    }

    fn drain_events(&mut self) -> Vec<Value> {
        self.trader
            .drain_events()
            .into_iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .collect()
    }
}

/// 构造系统默认的策略类型注册表（含 `spread_arb`、`directional`、`funding_arb`、`market_making`）。
pub fn default_strategy_registry() -> StrategyRegistry {
    let mut reg = StrategyRegistry::new();

    // 1. 跨所价差套利（存量核心）
    let spread_fields: Vec<ParamFieldDesc> = hotparams::schema()
        .into_iter()
        .filter(|f| f.meta.group != "risk")
        .map(|f| ParamFieldDesc {
            path: f.meta.path.into(),
            label: f.meta.label.into(),
            unit: f.meta.unit.into(),
            group: f.meta.group.into(),
            min: f.meta.min,
            max: f.meta.max,
            hot: f.meta.hot,
            hidden: f.meta.hidden,
            choices: f.meta.choices.map(|c| c.iter().map(|s| (*s).to_string()).collect()),
            int: f.int,
            default: f.default,
        })
        .collect();
    reg.register(StrategyDescriptor {
        kind: "spread_arb".into(),
        name: "跨所价差套利".into(),
        description: "同一标的在两个永续交易所之间的均值回归价差套利（双腿 Delta 中性、E1 顺序吃单 + 对冲守护）".into(),
        target_kind: TargetKind::MarketPair,
        leg_count: 2,
        risk_profile: "delta_neutral".into(),
        required_capabilities: RequiredCapabilities { requires_cancel: false, requires_post_only: false, requires_reduce_only: true },
        implemented: true,
        default_params: serde_json::to_value(ParamSet::template()).unwrap_or(Value::Null),
        param_groups: vec![
            ParamGroupDesc { id: "signal".into(), label: "信号与成本".into(), hint: "价差开仓阈值、层数与成本模型".into() },
            ParamGroupDesc { id: "estimator".into(), label: "估计器".into(), hint: "μ/σ 估计器半衰期与预热参数".into() },
            ParamGroupDesc { id: "gates".into(), label: "行情与准入".into(), hint: "盘口新鲜度、最少档数与时段准入".into() },
            ParamGroupDesc { id: "exit".into(), label: "平仓与止损".into(), hint: "衰减止盈、单 lot 止损、防插针与边际衰减".into() },
            ParamGroupDesc { id: "exec".into(), label: "执行".into(), hint: "超时与对冲保护滑点".into() },
            ParamGroupDesc { id: "guard".into(), label: "对冲守护".into(), hint: "净敞口补腿与回滚参数".into() },
            ParamGroupDesc { id: "policy".into(), label: "策略风控".into(), hint: "Delta 中性约束：单品种名义额、净 Delta、单腿杠杆".into() },
        ],
        param_fields: spread_fields,
    });

    // 2. 单所方向性（均值回归 / 趋势，Phase 5 试点）
    reg.register(StrategyDescriptor {
        kind: "directional".into(),
        name: "单所方向性（均值回归 / 趋势）".into(),
        description: "在单个交易所市场运行的单腿方向性策略（EWMA 偏离均值回归或动量突破，含止盈、止损与追踪止损）".into(),
        target_kind: TargetKind::SingleMarket,
        leg_count: 1,
        risk_profile: "directional".into(),
        required_capabilities: RequiredCapabilities { requires_cancel: false, requires_post_only: false, requires_reduce_only: true },
        implemented: true,
        default_params: json!({
            "signal": {
                "mode": "mean_reversion",
                "ewma_half_life_s": 120.0,
                "entry_z": 2.0,
                "min_edge_bp": 8.0,
                "warmup_samples": 30,
                "order_usd": 300.0
            },
            "exit": {
                "take_profit_bp": 15.0,
                "stop_loss_bp": 25.0,
                "trailing_stop_bp": 10.0,
                "max_hold_min": 60.0,
                "cooldown_ms": 60000
            },
            "policy": {
                "max_market_notional_usd": 5000.0,
                "max_gross_exposure_usd": 20000.0,
                "max_leverage": 3.0,
                "max_drawdown_frac": 0.05
            }
        }),
        param_groups: vec![
            ParamGroupDesc { id: "signal".into(), label: "方向信号".into(), hint: "均值回归或趋势突破信号参数".into() },
            ParamGroupDesc { id: "exit".into(), label: "止盈与止损".into(), hint: "固定止盈、止损、追踪止损与最长持仓".into() },
            ParamGroupDesc { id: "policy".into(), label: "策略风控".into(), hint: "单市场上限、总敞口、杠杆与回撤约束".into() },
        ],
        param_fields: vec![
            ParamFieldDesc { path: "signal.mode".into(), label: "信号模式".into(), unit: "".into(), group: "signal".into(), min: 0.0, max: 0.0, hot: true, hidden: false, choices: Some(vec!["mean_reversion".into(), "momentum".into()]), int: false, default: json!("mean_reversion") },
            ParamFieldDesc { path: "signal.ewma_half_life_s".into(), label: "均线半衰期".into(), unit: "秒".into(), group: "signal".into(), min: 5.0, max: 86400.0, hot: false, hidden: false, choices: None, int: false, default: json!(120.0) },
            ParamFieldDesc { path: "signal.entry_z".into(), label: "入场 Z-Score 阈值".into(), unit: "σ".into(), group: "signal".into(), min: 0.5, max: 10.0, hot: true, hidden: false, choices: None, int: false, default: json!(2.0) },
            ParamFieldDesc { path: "signal.min_edge_bp".into(), label: "最小偏离幅度".into(), unit: "bp".into(), group: "signal".into(), min: 1.0, max: 500.0, hot: true, hidden: false, choices: None, int: false, default: json!(8.0) },
            ParamFieldDesc { path: "signal.warmup_samples".into(), label: "预热样本数".into(), unit: "笔".into(), group: "signal".into(), min: 5.0, max: 5000.0, hot: false, hidden: false, choices: None, int: true, default: json!(30) },
            ParamFieldDesc { path: "signal.order_usd".into(), label: "单笔下单名义额".into(), unit: "美元".into(), group: "signal".into(), min: 10.0, max: 100000.0, hot: true, hidden: false, choices: None, int: false, default: json!(300.0) },
            ParamFieldDesc { path: "exit.take_profit_bp".into(), label: "止盈目标".into(), unit: "bp".into(), group: "exit".into(), min: 2.0, max: 2000.0, hot: true, hidden: false, choices: None, int: false, default: json!(15.0) },
            ParamFieldDesc { path: "exit.stop_loss_bp".into(), label: "止损线".into(), unit: "bp".into(), group: "exit".into(), min: 2.0, max: 2000.0, hot: true, hidden: false, choices: None, int: false, default: json!(25.0) },
            ParamFieldDesc { path: "exit.trailing_stop_bp".into(), label: "追踪止损回撤（0=关闭）".into(), unit: "bp".into(), group: "exit".into(), min: 0.0, max: 1000.0, hot: true, hidden: false, choices: None, int: false, default: json!(10.0) },
            ParamFieldDesc { path: "exit.max_hold_min".into(), label: "最长持仓时间".into(), unit: "分钟".into(), group: "exit".into(), min: 1.0, max: 43200.0, hot: true, hidden: false, choices: None, int: false, default: json!(60.0) },
            ParamFieldDesc { path: "exit.cooldown_ms".into(), label: "止损冷却时间".into(), unit: "毫秒".into(), group: "exit".into(), min: 0.0, max: 3600000.0, hot: true, hidden: false, choices: None, int: true, default: json!(60000) },
            ParamFieldDesc { path: "policy.max_market_notional_usd".into(), label: "单市场最大名义额".into(), unit: "美元".into(), group: "policy".into(), min: 10.0, max: 1000000.0, hot: true, hidden: false, choices: None, int: false, default: json!(5000.0) },
            ParamFieldDesc { path: "policy.max_gross_exposure_usd".into(), label: "策略总敞口上限".into(), unit: "美元".into(), group: "policy".into(), min: 10.0, max: 5000000.0, hot: true, hidden: false, choices: None, int: false, default: json!(20000.0) },
            ParamFieldDesc { path: "policy.max_leverage".into(), label: "策略最大杠杆".into(), unit: "倍".into(), group: "policy".into(), min: 0.5, max: 20.0, hot: true, hidden: false, choices: None, int: false, default: json!(3.0) },
            ParamFieldDesc { path: "policy.max_drawdown_frac".into(), label: "最大回撤比例".into(), unit: "比例".into(), group: "policy".into(), min: 0.005, max: 0.5, hot: true, hidden: false, choices: None, int: false, default: json!(0.05) },
        ],
    });

    // 3. Agent 信号驱动（慢周期 Agent 研判 + 确定性 Rust 热路径执行）
    reg.register(StrategyDescriptor {
        kind: "agent_signal".into(),
        name: "Agent 信号驱动".into(),
        description: "由慢周期 Agent（Copilot / MCP / 外部模型）异步注入方向性信号（含置信度与 TTL），热路径由确定性 Rust 引擎执行下单与硬止盈/止损/风控".into(),
        target_kind: TargetKind::SingleMarket,
        leg_count: 1,
        risk_profile: "directional".into(),
        required_capabilities: RequiredCapabilities { requires_cancel: false, requires_post_only: false, requires_reduce_only: true },
        implemented: true,
        default_params: json!({
            "signal": {
                "min_confidence": 0.65,
                "default_ttl_ms": 900000,
                "on_expiry_action": "hold",
                "order_usd": 300.0,
                "allow_flip": true
            },
            "exit": {
                "take_profit_bp": 15.0,
                "stop_loss_bp": 25.0,
                "trailing_stop_bp": 10.0,
                "max_hold_min": 60.0,
                "cooldown_ms": 60000
            },
            "policy": {
                "max_market_notional_usd": 5000.0,
                "max_gross_exposure_usd": 20000.0,
                "max_leverage": 3.0,
                "max_drawdown_frac": 0.05
            }
        }),
        param_groups: vec![
            ParamGroupDesc { id: "signal".into(), label: "Agent 信号约束".into(), hint: "最低置信度、有效期 TTL 与到期回退策略".into() },
            ParamGroupDesc { id: "exit".into(), label: "止盈与止损".into(), hint: "确定性热路径止盈、止损、追踪止损与最长持仓".into() },
            ParamGroupDesc { id: "policy".into(), label: "策略风控".into(), hint: "单市场上限、总敞口、杠杆与回撤约束".into() },
        ],
        param_fields: vec![
            ParamFieldDesc { path: "signal.min_confidence".into(), label: "最低置信度门槛".into(), unit: "".into(), group: "signal".into(), min: 0.1, max: 1.0, hot: true, hidden: false, choices: None, int: false, default: json!(0.65) },
            ParamFieldDesc { path: "signal.default_ttl_ms".into(), label: "信号默认有效期".into(), unit: "毫秒".into(), group: "signal".into(), min: 5000.0, max: 86400000.0, hot: true, hidden: false, choices: None, int: true, default: json!(900000) },
            ParamFieldDesc { path: "signal.on_expiry_action".into(), label: "信号到期行为".into(), unit: "".into(), group: "signal".into(), min: 0.0, max: 0.0, hot: true, hidden: false, choices: Some(vec!["hold".into(), "flatten".into()]), int: false, default: json!("hold") },
            ParamFieldDesc { path: "signal.order_usd".into(), label: "单笔基础名义额".into(), unit: "美元".into(), group: "signal".into(), min: 10.0, max: 100000.0, hot: true, hidden: false, choices: None, int: false, default: json!(300.0) },
            ParamFieldDesc { path: "exit.take_profit_bp".into(), label: "止盈目标".into(), unit: "bp".into(), group: "exit".into(), min: 2.0, max: 2000.0, hot: true, hidden: false, choices: None, int: false, default: json!(15.0) },
            ParamFieldDesc { path: "exit.stop_loss_bp".into(), label: "止损线".into(), unit: "bp".into(), group: "exit".into(), min: 2.0, max: 2000.0, hot: true, hidden: false, choices: None, int: false, default: json!(25.0) },
            ParamFieldDesc { path: "exit.trailing_stop_bp".into(), label: "追踪止损回撤（0=关闭）".into(), unit: "bp".into(), group: "exit".into(), min: 0.0, max: 1000.0, hot: true, hidden: false, choices: None, int: false, default: json!(10.0) },
            ParamFieldDesc { path: "exit.max_hold_min".into(), label: "最长持仓时间".into(), unit: "分钟".into(), group: "exit".into(), min: 1.0, max: 43200.0, hot: true, hidden: false, choices: None, int: false, default: json!(60.0) },
            ParamFieldDesc { path: "exit.cooldown_ms".into(), label: "止损冷却时间".into(), unit: "毫秒".into(), group: "exit".into(), min: 0.0, max: 3600000.0, hot: true, hidden: false, choices: None, int: true, default: json!(60000) },
            ParamFieldDesc { path: "policy.max_market_notional_usd".into(), label: "单市场最大名义额".into(), unit: "美元".into(), group: "policy".into(), min: 10.0, max: 1000000.0, hot: true, hidden: false, choices: None, int: false, default: json!(5000.0) },
            ParamFieldDesc { path: "policy.max_gross_exposure_usd".into(), label: "策略总敞口上限".into(), unit: "美元".into(), group: "policy".into(), min: 10.0, max: 5000000.0, hot: true, hidden: false, choices: None, int: false, default: json!(20000.0) },
            ParamFieldDesc { path: "policy.max_leverage".into(), label: "策略最大杠杆".into(), unit: "倍".into(), group: "policy".into(), min: 0.5, max: 20.0, hot: true, hidden: false, choices: None, int: false, default: json!(3.0) },
            ParamFieldDesc { path: "policy.max_drawdown_frac".into(), label: "最大回撤比例".into(), unit: "比例".into(), group: "policy".into(), min: 0.005, max: 0.5, hot: true, hidden: false, choices: None, int: false, default: json!(0.05) },
        ],
    });

    // 4. 资金费率套利（架构预留，下一步接入）
    reg.register(StrategyDescriptor {
        kind: "funding_arb".into(),
        name: "跨所资金费率套利".into(),
        description: "利用两所永续合约资金费率差建仓持有赚取正 carry，控制基差风险（Delta 中性）".into(),
        target_kind: TargetKind::MarketPair,
        leg_count: 2,
        risk_profile: "delta_neutral".into(),
        required_capabilities: RequiredCapabilities { requires_cancel: false, requires_post_only: false, requires_reduce_only: true },
        implemented: false,
        default_params: json!({}),
        param_groups: vec![],
        param_fields: vec![],
    });

    // 4. 盘口做市（架构预留，需要交易所支持撤单 + Post-Only）
    reg.register(StrategyDescriptor {
        kind: "market_making".into(),
        name: "盘口做市（Maker）".into(),
        description: "双边 Post-Only 多档挂单赚取点差与返佣，结合库存偏斜与逆向选择保护".into(),
        target_kind: TargetKind::SingleMarket,
        leg_count: 1,
        risk_profile: "market_making".into(),
        required_capabilities: RequiredCapabilities { requires_cancel: true, requires_post_only: true, requires_reduce_only: true },
        implemented: false,
        default_params: json!({}),
        param_groups: vec![],
        param_fields: vec![],
    });

    reg
}
