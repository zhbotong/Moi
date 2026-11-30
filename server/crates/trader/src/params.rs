use moi_execution::{ExecParams, GuardParams};
use moi_risk::{DeltaNeutralLimits, GlobalRiskLimits};
use moi_strategy::Engine;
use serde::{Deserialize, Serialize};

/// L3 价差套利专属的止损与边际衰减参数（归属策略模板，支持按模板独立配置与热更新）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpreadExitParams {
    /// 止损：`S_stop = max(stop_floor_bp, stop_sigma_mult·σ_x)`
    pub stop_floor_bp: f64,
    pub stop_sigma_mult: f64,
    pub stop_cooldown_ms: i64,
    /// 止损防插针确认时长（毫秒）：亏损须持续达到止损线超过该时长才执行（单次 ≥ 2× 止损线时立即止损；0 = 立即）
    pub stop_confirm_ms: i64,
    /// 单笔亏损超过 `trade_loss_mult × S_stop` 即停用该品种
    pub trade_loss_mult: f64,
    pub edge_ewma_window: f64,
    pub edge_degrade_below: f64,
    pub edge_disable_below: f64,
    pub edge_degrade_mult: f64,
    pub edge_min_samples: u32,
}

impl Default for SpreadExitParams {
    fn default() -> Self {
        Self {
            stop_floor_bp: 20.0,
            stop_sigma_mult: 4.0,
            stop_cooldown_ms: 15 * 60_000,
            stop_confirm_ms: 2_500,
            trade_loss_mult: 2.0,
            edge_ewma_window: 50.0,
            edge_degrade_below: 0.5,
            edge_disable_below: 0.2,
            edge_degrade_mult: 1.5,
            edge_min_samples: 10,
        }
    }
}

impl SpreadExitParams {
    pub fn s_stop(&self, sigma_x: f64) -> f64 {
        self.stop_floor_bp.max(self.stop_sigma_mult * sigma_x)
    }
}

/// Bot 自己的仓位配置；金额均为每个交易所一侧的美元名义额。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotSizing {
    pub leverage: u32,
    pub max_order_usd: f64,
    pub max_position_usd: f64,
}

impl Default for BotSizing {
    fn default() -> Self {
        Self { leverage: 3, max_order_usd: 500.0, max_position_usd: 2000.0 }
    }
}

impl BotSizing {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=20).contains(&self.leverage) { return Err("杠杆倍数：1–20 的整数".into()); }
        if !self.max_order_usd.is_finite() || !(10.0..=10_000_000.0).contains(&self.max_order_usd) {
            return Err("单笔下单最大金额：10–10,000,000 美元".into());
        }
        if !self.max_position_usd.is_finite() || !(self.max_order_usd..=10_000_000.0).contains(&self.max_position_usd) {
            return Err("单边总仓位须不小于单笔下单最大金额，且不超过 10,000,000 美元".into());
        }
        Ok(())
    }

    pub fn apply(&self, p: &mut crate::hotparams::ParamSet) {
        p.strategy.u_usd = self.max_order_usd;
        p.trade.size_grid_max = 1;
        p.trade.sizing = Some(self.clone());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TradeParams {
    /// 由 Bot 注入，不能写进模板或被模板热更新覆盖。
    #[serde(skip)]
    pub sizing: Option<BotSizing>,
    /// 第一腿限价允许的边际损失（bp）
    pub first_leg_tol_bp: f64,
    /// 平仓：第一腿限价允许比当前成本更差的 bp（普通 / 止损与强平）
    pub close_tol_bp: f64,
    pub close_tol_urgent_bp: f64,
    /// 止盈预算为第二腿预留的常态滑点（bp）；与极端保护限价 `exec.hedge_slip_floor_bp` 分离
    pub tp_hedge_reserve_bp: f64,
    /// 层数 K
    pub layers: usize,
    /// 平仓目标利润：`max(P_floor, P0·exp(−age/τ))`
    pub p0_bp: f64,
    pub tau_decay_min: f64,
    pub p_floor_bp: f64,
    /// 同方向多笔持仓时的止盈加速偏斜（每多持有 1 笔 lot，将衰减止盈目标降低的 bp；仍不低于 `p_floor_bp`；0=关闭）
    pub inventory_skew_bp: f64,
    /// RTH 开的 lot 最长持有（小时）；非交易时段开的 lot 持有到开盘后 N 分钟
    pub h_max_rth_hours: f64,
    pub off_hours_exit_after_open_min: i64,
    /// 资金费感知：有利速率阈值（bp/h）、推迟窗口（距整点分钟数）。
    /// （Top 里还有一个 `max_defer_min` “最长推迟”，但代码从未读过它，所以迁移时去掉了——实际上限就是推迟窗口。）
    pub funding_defer_min_bp_h: f64,
    pub funding_defer_window_min: i64,
    /// 同一 (lane, 品种) 两次意图之间的最小间隔
    pub min_intent_gap_ms: i64,
    /// 候选数量网格：U 的倍数上限
    pub size_grid_max: usize,
    /// 守护容忍时间：Standard / Premium
    /// 持仓与 lot 不一致持续多久后冻结
    pub mismatch_freeze_ms: i64,
    pub t_grace_standard_ms: i64,
    pub t_grace_premium_ms: i64,
    /// 一次往返的大致耗时，回滚成本估算用
    pub latency_hl_ms: i64,
    pub latency_lighter_ms: i64,
    pub exec: ExecParams,
    pub guard: GuardParams,
    /// L2 策略类风控画像（Delta 中性 / 双腿套利专属，归属策略模板）
    pub delta_neutral: DeltaNeutralLimits,
    /// L3 价差套利止损与边际衰减参数（归属策略模板）
    pub stop_edge: SpreadExitParams,
    /// L1 全局硬风控限额（由运行时从全局风控同步注入，模板内不可改）
    pub risk: GlobalRiskLimits,
}

impl Default for TradeParams {
    fn default() -> Self {
        Self {
            sizing: None,
            first_leg_tol_bp: 2.5,
            close_tol_bp: 3.0,
            close_tol_urgent_bp: 40.0,
            tp_hedge_reserve_bp: 2.0,
            layers: 4,
            p0_bp: 8.0,
            tau_decay_min: 120.0,
            p_floor_bp: 2.5,
            inventory_skew_bp: 1.0,
            h_max_rth_hours: 24.0,
            off_hours_exit_after_open_min: 30,
            funding_defer_min_bp_h: 0.3,
            funding_defer_window_min: 20,
            min_intent_gap_ms: 1500,
            size_grid_max: 4,
            mismatch_freeze_ms: 10_000,
            t_grace_standard_ms: 800,
            t_grace_premium_ms: 400,
            latency_hl_ms: 850,
            latency_lighter_ms: 50,
            exec: ExecParams::default(),
            guard: GuardParams::default(),
            delta_neutral: DeltaNeutralLimits::default(),
            stop_edge: SpreadExitParams::default(),
            risk: GlobalRiskLimits::default(),
        }
    }
}

impl TradeParams {
    pub fn layers_max(&self, _eng: &Engine) -> usize {
        self.layers
    }
}
