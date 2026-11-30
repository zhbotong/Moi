//! moi-strategy-api：多策略插件抽象——`StrategyDescriptor`、`StrategyRegistry` 与纯逻辑 `BotCore` trait。
//!
//! 任何策略（`spread_arb`、`directional`、`funding_arb`、`market_making`）只需实现 `BotCore`
//! 并在 `StrategyRegistry` 注册描述符，即可被运行时、API、前端和回测引擎统一驱动。

use moi_core::trade::{Command, LaneId, MarginView, OrderEvent, PositionUpdate};
use moi_core::{Event, TargetKind, Venue};
use moi_risk::GlobalRiskLimits;
use moi_venue_api::VenueCapabilities;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// 策略对交易所能力的硬性要求（在创建 Bot 与实盘预检时与 `VenueCapabilities` 比对）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredCapabilities {
    pub requires_cancel: bool,
    pub requires_post_only: bool,
    pub requires_reduce_only: bool,
}

impl RequiredCapabilities {
    pub fn check_venue(&self, venue_name: &str, caps: &VenueCapabilities) -> Result<(), String> {
        if self.requires_cancel && !caps.supports_cancel {
            return Err(format!("交易所「{venue_name}」不支持撤单，无法运行该策略"));
        }
        if self.requires_reduce_only && !caps.supports_reduce_only {
            return Err(format!("交易所「{venue_name}」不支持 reduce-only，无法运行该策略"));
        }
        if self.requires_post_only && !caps.order_types.iter().any(|t| t.eq_ignore_ascii_case("post_only") || t.eq_ignore_ascii_case("alo")) {
            return Err(format!("交易所「{venue_name}」不支持 Post-Only 挂单，无法运行该策略"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamGroupDesc {
    pub id: String,
    pub label: String,
    pub hint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamFieldDesc {
    pub path: String,
    pub label: String,
    pub unit: String,
    pub group: String,
    pub min: f64,
    pub max: f64,
    pub hot: bool,
    pub hidden: bool,
    pub choices: Option<Vec<String>>,
    pub int: bool,
    pub default: Value,
}

/// 策略类型描述符（供 `GET /api/strategy-kinds` 输出，前端据此动态渲染模板/Bot 表单与参数编辑器）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrategyDescriptor {
    pub kind: String,
    pub name: String,
    pub description: String,
    pub target_kind: TargetKind,
    pub leg_count: u8,
    pub risk_profile: String,
    pub required_capabilities: RequiredCapabilities,
    /// 当前是否已有完整可执行实现（false 表示架构已预留、待接入）
    pub implemented: bool,
    pub default_params: Value,
    pub param_groups: Vec<ParamGroupDesc>,
    pub param_fields: Vec<ParamFieldDesc>,
}

/// 策略无关的通用控制命令。
#[derive(Clone, Debug)]
pub enum CoreControl {
    Pause,
    Resume,
    Kill(u8),
    ClearKill,
    Flatten,
    DisableTarget(u16),
    EnableTarget(u16),
    Unfreeze { lane: LaneId, target: u16 },
    SetLaneEnabled { lane: LaneId, enabled: bool },
    /// 慢周期外部 / Agent 信号注入（纯数据，带有效期，由策略核心结合实时盘口与风控决定是否执行）
    InjectSignal(Value),
}

/// 策略无关的通用 Bot 核心快照（公共指标 + 策略专属 `detail`）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BotCoreSnapshot {
    pub strategy_kind: String,
    pub notional_usd: f64,
    pub realized_today_usd: f64,
    pub realized_total_usd: f64,
    pub unrealized_usd: f64,
    pub paused: bool,
    pub kill: String,
    pub open_positions: usize,
    pub detail: Value,
}

/// 纯逻辑策略执行核心 trait（无 I/O、无系统时钟，实盘 / 纸面 / 回测共用同一份实现）。
pub trait BotCore: Send {
    fn kind(&self) -> &'static str;
    fn on_event(&mut self, ev: &Event, out: &mut Vec<Command>);
    fn on_order_event(&mut self, ev: &OrderEvent, now_ms: i64, out: &mut Vec<Command>);
    fn on_position_update(&mut self, upd: &PositionUpdate);
    fn on_margin_update(&mut self, lane: LaneId, venue: Venue, margin: MarginView);
    fn on_timer(&mut self, token: u64, now_ms: i64, out: &mut Vec<Command>);
    fn on_tick(&mut self, now_ms: i64, day_key: i64, out: &mut Vec<Command>);
    fn on_control(&mut self, ctl: CoreControl, now_ms: i64, out: &mut Vec<Command>);
    fn set_global_risk(&mut self, limits: GlobalRiskLimits, external_notional_usd: f64);
    fn apply_hot_params(&mut self, params_json: &Value) -> Result<Vec<String>, String>;
    fn stop_flat(&self, now_ms: i64) -> bool;
    fn snapshot(&self, now_ms: i64) -> BotCoreSnapshot;
    fn persist_state(&self) -> Option<Value>;
    fn restore_state(&mut self, state: Value) -> Result<(), String>;
    fn drain_events(&mut self) -> Vec<Value>;
}

/// 策略类型注册表（与 `moi_venue_api::VenueRegistry` 对等）。
#[derive(Clone, Debug, Default)]
pub struct StrategyRegistry {
    items: BTreeMap<String, StrategyDescriptor>,
}

impl StrategyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, desc: StrategyDescriptor) {
        self.items.insert(desc.kind.clone(), desc);
    }

    pub fn get(&self, kind: &str) -> Option<&StrategyDescriptor> {
        self.items.get(kind)
    }

    pub fn list(&self) -> Vec<StrategyDescriptor> {
        self.items.values().cloned().collect()
    }

    pub fn check_venue_compatibility(&self, kind: &str, venue_name: &str, caps: &VenueCapabilities) -> Result<(), String> {
        let Some(desc) = self.items.get(kind) else {
            return Err(format!("未知策略类型：{kind}"));
        };
        desc.required_capabilities.check_venue(venue_name, caps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_venue_api::BookMode;

    fn sample_caps(supports_cancel: bool, post_only: bool) -> VenueCapabilities {
        VenueCapabilities {
            book_mode: BookMode::FullSnapshot,
            order_types: if post_only { vec!["ioc".into(), "post_only".into()] } else { vec!["ioc".into()] },
            supports_cancel,
            supports_reduce_only: true,
            supports_batch: false,
            margin_modes: vec!["cross".into()],
            supports_set_leverage: true,
            requires_monotonic_intent_seq: false,
            default_latency_ms: 100,
            default_stale_ms: 3000,
            min_notional_usd: 10.0,
            fee_tiers: vec![],
            available_label: "可用".into(),
            security_note: "".into(),
        }
    }

    #[test]
    fn capability_check_blocks_market_making_without_cancel_or_post_only() {
        let mut reg = StrategyRegistry::new();
        reg.register(StrategyDescriptor {
            kind: "market_making".into(),
            name: "盘口做市".into(),
            description: "".into(),
            target_kind: TargetKind::SingleMarket,
            leg_count: 1,
            risk_profile: "market_making".into(),
            required_capabilities: RequiredCapabilities { requires_cancel: true, requires_post_only: true, requires_reduce_only: true },
            implemented: false,
            default_params: Value::Null,
            param_groups: vec![],
            param_fields: vec![],
        });
        assert!(reg.check_venue_compatibility("market_making", "Lighter", &sample_caps(false, true)).is_err());
        assert!(reg.check_venue_compatibility("market_making", "TestDex", &sample_caps(true, false)).is_err());
        assert!(reg.check_venue_compatibility("market_making", "Hyperliquid", &sample_caps(true, true)).is_ok());
    }
}
