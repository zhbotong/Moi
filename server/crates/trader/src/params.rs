use moi_execution::{ExecParams, GuardParams};
use moi_risk::RiskLimits;
use moi_strategy::Engine;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TradeParams {
    /// 第一腿限价允许的边际损失（bp）
    pub first_leg_tol_bp: f64,
    /// 平仓：第一腿限价允许比当前成本更差的 bp（普通 / 止损与强平）
    pub close_tol_bp: f64,
    pub close_tol_urgent_bp: f64,
    /// 层数 K
    pub layers: usize,
    /// 平仓目标利润：`max(P_floor, P0·exp(−age/τ))`
    pub p0_bp: f64,
    pub tau_decay_min: f64,
    pub p_floor_bp: f64,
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
    /// E3 挂单：挂价距 Hyperliquid 触价最多多少 bp（太远几乎不会成交，还白占限频）
    pub e3_max_away_bp: f64,
    /// 目标价偏离挂价超过 max(1 tick, 这个值) 才改价
    pub e3_requote_eps_bp: f64,
    /// 单个意图每分钟最多改价次数
    pub e3_requote_per_min: usize,
    /// 毒性撤单：对冲价往不利方向移动超过这个 bp 立即撤单（不受改价限速）
    pub e3_toxic_delta_bp: f64,
    /// 毒性撤单：对冲侧深度比挂单时下降超过这个比例立即撤单
    pub e3_depth_drop_frac: f64,
    pub e3_max_rest_ms: i64,
    /// 挂单意图的硬超时：到点仍无法收尾就交给守护
    pub e3_hard_timeout_ms: i64,
    /// markout 窗口与 `A_sel` 的 EWMA 系数
    pub markout_ms: i64,
    pub a_sel_alpha: f64,
    pub exec: ExecParams,
    pub guard: GuardParams,
    pub risk: RiskLimits,
}

impl Default for TradeParams {
    fn default() -> Self {
        Self {
            first_leg_tol_bp: 1.0,
            close_tol_bp: 3.0,
            close_tol_urgent_bp: 40.0,
            layers: 4,
            p0_bp: 8.0,
            tau_decay_min: 60.0,
            p_floor_bp: 1.0,
            h_max_rth_hours: 24.0,
            off_hours_exit_after_open_min: 30,
            funding_defer_min_bp_h: 0.3,
            funding_defer_window_min: 20,
            min_intent_gap_ms: 1500,
            size_grid_max: 4,
            mismatch_freeze_ms: 10_000,
            t_grace_standard_ms: 800,
            t_grace_premium_ms: 400,
            latency_hl_ms: 900,
            latency_lighter_ms: 400,
            e3_max_away_bp: 8.0,
            e3_requote_eps_bp: 1.0,
            e3_requote_per_min: 6,
            e3_toxic_delta_bp: 2.0,
            e3_depth_drop_frac: 0.5,
            e3_max_rest_ms: 20_000,
            e3_hard_timeout_ms: 60_000,
            markout_ms: 2_000,
            a_sel_alpha: 0.1,
            exec: ExecParams::default(),
            guard: GuardParams::default(),
            risk: RiskLimits::default(),
        }
    }
}

impl TradeParams {
    pub fn layers_max(&self, _eng: &Engine) -> usize {
        self.layers
    }
}
