//! 策略参数：参数表（中文名 / 单位 / 范围 / 热更新标记）+ 补丁预览与校验。纯逻辑，没有任何 I/O。
//!
//! Top 里这个模块自带文件持久化和版本号；在 Moi 里持久化和乐观并发都在数据库层做
//! （`strategies.params_json + version`，一次 `UPDATE … WHERE version = ?`），这里只负责
//! “补丁 → 预览（合并、校验、列出变更）”，所以可以放心地在任何线程、任何环境里调用。
//!
//! 两个编辑范围（`Scope`）：
//! - `Template`：策略模板（信号、成本、估计器、准入、平仓、执行、守护）。`trade.risk.*` 不能在这里改。
//! - `Risk`：全局风控限额（`trade.risk.*`），对所有 bot 生效，只能在「全局风控」里改。
//!
//! 参数分“热更新”和“需重启”：热更新参数能直接推给运行中的 bot；需重启的（估计器半衰期、预热门槛、
//! Lighter 档位、盘口最少档数、手续费表）会存进模板，但只在 bot 下次启动时生效——预览会把它们列在 `needs_restart` 里。
//! 手续费表要重启的原因：实盘网关在启动时按它记账（成交手续费），中途改了会让“决策用的费率”和“记账用的费率”对不上。

use crate::{HedgeParams, TradeParams};
use moi_strategy::Params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// 当前生效的全部可调参数
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParamSet {
    pub strategy: Params,
    pub trade: TradeParams,
    /// 跨所对冲的参数（价差套利模板也带着一份默认值，用不到；旧模板没有这一节，读出来是默认值）
    #[serde(default)]
    pub hedge: HedgeParams,
}

impl ParamSet {
    /// 新建策略模板用的起步值：Top 的默认值，只有一处不同——盘口最少档数取设计文档要求的 3
    /// （`Params::default()` 取 1 是为了让 Top 带过来的单档夹具测试照常成立，见 `Params::min_book_levels`）。
    pub fn template() -> Self {
        let mut s = ParamSet { strategy: Params::default(), trade: TradeParams::default(), hedge: HedgeParams::default() };
        s.strategy.min_book_levels = 3;
        s
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub old: Value,
    pub new: Value,
}

/// 参数的编辑范围
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Template,
    Risk,
}

#[derive(Copy, Clone, Debug, Serialize)]
pub struct ParamMeta {
    pub path: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    /// signal 信号与成本 | fees 手续费 | estimator 估计器 | gates 行情与准入 | exit 平仓 | exec 执行 | guard 对冲守护 | risk 风控限额
    /// | hedge_cost 对冲·选标的与资金费 | hedge_slice 对冲·分批 | hedge_liq 对冲·爆仓保护与仓位
    pub group: &'static str,
    pub min: f64,
    pub max: f64,
    /// 能否推给运行中的 bot；false = 下次启动才生效
    pub hot: bool,
    /// 不在界面上单独显示（`trade.layers` 跟着 `strategy.layers` 走）
    pub hidden: bool,
    /// 枚举参数的可选值（数值范围对它无意义）
    pub choices: Option<&'static [&'static str]>,
}

const fn m(path: &'static str, label: &'static str, unit: &'static str, group: &'static str, min: f64, max: f64, hot: bool) -> ParamMeta {
    ParamMeta { path, label, unit, group, min, max, hot, hidden: false, choices: None }
}

const TIERS: &[&str] = &["standard", "plus", "premium"];

/// 全部可调参数。顺序就是界面上的显示顺序；`every_param_leaf_has_meta` 测试保证它与真实参数一一对应。
pub const PARAMS: &[ParamMeta] = &[
    // ── 信号与成本
    ParamMeta { choices: Some(TIERS), ..m("strategy.lighter_tier", "Lighter 账户档位", "", "signal", 0.0, 0.0, false) },
    m("strategy.u_usd", "单层规模", "美元", "signal", 20.0, 5000.0, true),
    m("strategy.layers", "层数 K", "层", "signal", 1.0, 8.0, true),
    m("strategy.m_min", "开仓最低净利", "bp", "signal", 0.0, 50.0, true),
    m("strategy.delta_floor", "层间距下限", "bp", "signal", 0.0, 50.0, true),
    m("strategy.delta_sigma_coef", "层间距 σ 系数", "倍", "signal", 0.0, 5.0, true),
    m("strategy.z_l", "延迟风险系数 z_L", "", "signal", 0.0, 5.0, true),
    m("strategy.tau_s", "决策到第二腿成交的耗时 τ", "秒", "signal", 0.1, 30.0, true),
    m("strategy.p_fail", "对冲失败概率", "概率", "signal", 0.0, 0.2, true),
    m("strategy.l_fail_bp", "对冲失败损失", "bp", "signal", 0.0, 300.0, true),
    m("strategy.a_sel_bp", "挂单逆向选择起步值（仅 E3）", "bp", "signal", 0.0, 50.0, true),
    m("strategy.eta_pos", "资金费折扣（净收入为正）", "", "signal", 0.0, 2.0, true),
    m("strategy.eta_neg", "资金费折扣（净收入为负）", "", "signal", 0.0, 3.0, true),
    m("strategy.h_hold", "预期持有时长", "小时", "signal", 0.0, 48.0, true),
    // ── 手续费（bp，每笔每边；maker 可以为负 = 返佣）。要按自己账户的真实费率填；改了要重启 Bot（实盘网关启动时按它记账）
    m("strategy.fees.hl_growth_maker_bp", "Hyperliquid HIP-3 growth · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.hl_growth_taker_bp", "Hyperliquid HIP-3 growth · taker", "bp", "fees", 0.0, 100.0, false),
    m("strategy.fees.hl_hip3_maker_bp", "Hyperliquid HIP-3 非 growth · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.hl_hip3_taker_bp", "Hyperliquid HIP-3 非 growth · taker", "bp", "fees", 0.0, 100.0, false),
    m("strategy.fees.hl_main_maker_bp", "Hyperliquid 主 dex · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.hl_main_taker_bp", "Hyperliquid 主 dex · taker", "bp", "fees", 0.0, 100.0, false),
    m("strategy.fees.lt_standard_maker_bp", "Lighter Standard · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.lt_standard_taker_bp", "Lighter Standard · taker", "bp", "fees", 0.0, 100.0, false),
    m("strategy.fees.lt_plus_maker_bp", "Lighter Plus · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.lt_plus_taker_bp", "Lighter Plus · taker", "bp", "fees", 0.0, 100.0, false),
    m("strategy.fees.lt_premium_maker_bp", "Lighter Premium · maker", "bp", "fees", -10.0, 100.0, false),
    m("strategy.fees.lt_premium_taker_bp", "Lighter Premium · taker", "bp", "fees", 0.0, 100.0, false),
    // ── 估计器（改了要重建状态，需重启）
    m("strategy.hl_a_s", "偏移 â 的半衰期", "秒", "estimator", 1.0, 600.0, false),
    m("strategy.hl_pi_fast_s", "快基差 π 的半衰期", "秒", "estimator", 600.0, 86_400.0, false),
    m("strategy.hl_pi_slow_s", "慢基差 π 的半衰期", "秒", "estimator", 3600.0, 604_800.0, false),
    m("strategy.hl_off_s", "非交易时段 EWMA 的半衰期", "秒", "estimator", 600.0, 86_400.0, false),
    m("strategy.hl_sigma_s", "σ 的半衰期", "秒", "estimator", 60.0, 86_400.0, false),
    m("strategy.hl_phi_s", "平仓摩擦 φ 的半衰期", "秒", "estimator", 60.0, 86_400.0, false),
    m("strategy.rho", "快慢基差混合系数 ρ", "", "estimator", 0.0, 1.0, false),
    m("strategy.w_close", "收盘价权重", "", "estimator", 0.0, 1.0, false),
    m("strategy.clip_sigma", "异常值截断", "倍 σ", "estimator", 1.0, 10.0, false),
    m("strategy.sigma_floor_bp", "σ 下限", "bp", "estimator", 0.1, 10.0, false),
    m("strategy.warmup_samples", "预热最少样本数", "个", "estimator", 100.0, 20_000.0, false),
    m("strategy.warmup_rth_secs", "预热最少正常时段时长", "秒", "estimator", 60.0, 7200.0, false),
    // ── 行情与准入
    m("strategy.sanity_bp", "合理性上限 |x − μ|", "bp", "gates", 20.0, 1000.0, true),
    m("strategy.stale_a_ms", "Hyperliquid 行情新鲜度上限", "毫秒", "gates", 500.0, 30_000.0, true),
    m("strategy.stale_b_ms", "Lighter 行情新鲜度上限", "毫秒", "gates", 200.0, 30_000.0, true),
    m("strategy.depth_slip_bp", "深度口径（距最优价）", "bp", "gates", 1.0, 100.0, true),
    m("strategy.depth_frac", "深度占比上限", "比例", "gates", 0.05, 0.6, true),
    m("strategy.open_close_window_min", "开盘后 / 收盘前只平不开窗口", "分钟", "gates", 0.0, 30.0, true),
    m("strategy.min_notional_usd", "最小名义额", "美元", "gates", 1.0, 100.0, true),
    m("strategy.luld_edge_frac", "LULD 带边禁开阈值", "比例", "gates", 0.001, 0.1, true),
    m("strategy.min_book_levels", "每边订单簿最少档数", "档", "gates", 1.0, 20.0, false),
    // ── 平仓
    m("trade.first_leg_tol_bp", "第一腿限价容忍损失", "bp", "exit", 0.0, 20.0, true),
    m("trade.close_tol_bp", "平仓限价容忍（普通）", "bp", "exit", 0.0, 50.0, true),
    m("trade.close_tol_urgent_bp", "平仓限价容忍（止损 / 强平）", "bp", "exit", 0.0, 200.0, true),
    m("trade.p0_bp", "止盈起始目标 P0", "bp", "exit", 0.0, 100.0, true),
    m("trade.tau_decay_min", "止盈目标衰减时间 τ", "分钟", "exit", 1.0, 1440.0, true),
    m("trade.p_floor_bp", "止盈目标下限", "bp", "exit", 0.0, 50.0, true),
    m("trade.h_max_rth_hours", "正常时段开的 lot 最长持有", "小时", "exit", 0.5, 72.0, true),
    m("trade.off_hours_exit_after_open_min", "盘外开的 lot 开盘后退出等待", "分钟", "exit", 0.0, 240.0, true),
    m("trade.funding_defer_min_bp_h", "资金费推迟平仓的速率阈值", "bp/小时", "exit", 0.0, 5.0, true),
    m("trade.funding_defer_window_min", "资金费推迟窗口（距整点）", "分钟", "exit", 0.0, 60.0, true),
    // ── 执行
    ParamMeta { hidden: true, ..m("trade.layers", "层数 K（执行侧）", "层", "exec", 1.0, 8.0, true) },
    m("trade.min_intent_gap_ms", "同一品种两次意图的最小间隔", "毫秒", "exec", 200.0, 60_000.0, true),
    m("trade.size_grid_max", "数量网格上限（U 的倍数）", "倍", "exec", 1.0, 8.0, true),
    m("trade.latency_hl_ms", "Hyperliquid 往返耗时（回滚成本估算）", "毫秒", "exec", 50.0, 5000.0, true),
    m("trade.latency_lighter_ms", "Lighter 往返耗时（回滚成本估算）", "毫秒", "exec", 50.0, 5000.0, true),
    m("trade.exec.t1_ms", "等待第一腿成交的超时", "毫秒", "exec", 500.0, 10_000.0, true),
    m("trade.exec.t2_ms", "等待对冲腿的超时", "毫秒", "exec", 300.0, 10_000.0, true),
    m("trade.exec.hedge_slip_floor_bp", "对冲滑点下限", "bp", "exec", 5.0, 100.0, true),
    m("trade.exec.hedge_slip_sigma_mult", "对冲滑点 σ 倍数", "倍", "exec", 0.0, 10.0, true),
    m("trade.exec.cover_max_ms", "在途订单视为“覆盖”的最长时间", "毫秒", "exec", 500.0, 10_000.0, true),
    m("trade.exec.guard_watch_ms", "守护订单无终态多久转未知并对账", "毫秒", "exec", 500.0, 10_000.0, true),
    m("trade.e3_max_away_bp", "E3 挂价距触价的最大偏离", "bp", "exec", 0.0, 50.0, true),
    m("trade.e3_requote_eps_bp", "E3 改价阈值", "bp", "exec", 0.1, 10.0, true),
    m("trade.e3_requote_per_min", "E3 每分钟最多改价次数", "次", "exec", 1.0, 30.0, true),
    m("trade.e3_toxic_delta_bp", "E3 毒性撤单：对冲价不利移动", "bp", "exec", 0.5, 20.0, true),
    m("trade.e3_depth_drop_frac", "E3 毒性撤单：对冲侧深度下降比例", "比例", "exec", 0.1, 0.9, true),
    m("trade.e3_max_rest_ms", "E3 挂单最长挂多久", "毫秒", "exec", 2000.0, 120_000.0, true),
    m("trade.e3_hard_timeout_ms", "E3 挂单硬超时（交给守护）", "毫秒", "exec", 10_000.0, 300_000.0, true),
    m("trade.markout_ms", "markout 窗口", "毫秒", "exec", 500.0, 10_000.0, true),
    m("trade.a_sel_alpha", "A_sel 的 EWMA 系数", "", "exec", 0.01, 0.5, true),
    // ── 对冲守护
    m("trade.mismatch_freeze_ms", "持仓与 lot 不一致多久后冻结", "毫秒", "guard", 2000.0, 120_000.0, true),
    m("trade.t_grace_standard_ms", "守护容忍时间（Standard）", "毫秒", "guard", 100.0, 5000.0, true),
    m("trade.t_grace_premium_ms", "守护容忍时间（Premium）", "毫秒", "guard", 100.0, 5000.0, true),
    m("trade.guard.dust_usd", "零头（不处理的净敞口）", "美元", "guard", 0.0, 20.0, true),
    m("trade.guard.complete_attempts", "补腿最多尝试次数", "次", "guard", 1.0, 8.0, true),
    m("trade.guard.complete_window_ms", "补腿时间窗口", "毫秒", "guard", 500.0, 20_000.0, true),
    m("trade.guard.rollback_attempts", "回滚最多尝试次数", "次", "guard", 1.0, 6.0, true),
    m("trade.guard.rollback_window_ms", "回滚时间窗口", "毫秒", "guard", 500.0, 30_000.0, true),
    m("trade.guard.slip_start_bp", "守护单起始滑点", "bp", "guard", 5.0, 100.0, true),
    m("trade.guard.slip_step_bp", "守护单每次加宽滑点", "bp", "guard", 0.0, 50.0, true),
    m("trade.guard.slip_cap_bp", "守护单滑点上限", "bp", "guard", 20.0, 200.0, true),
    m("trade.guard.min_attempt_gap_ms", "两次守护下单的最小间隔", "毫秒", "guard", 0.0, 5000.0, true),
    // ── 跨所对冲：选标的与资金费（全部热更新）
    m("hedge.cost_cap_bp", "每轮成本上限", "bp", "hedge_cost", 0.0, 200.0, true),
    m("hedge.basis_weight", "进场价差偏离计入预计收益的比例", "比例", "hedge_cost", 0.0, 1.0, true),
    m("hedge.defer_window_min", "资金费推迟 / 提前平仓的窗口（距整点）", "分钟", "hedge_cost", 0.0, 60.0, true),
    m("hedge.defer_max_min", "最多推迟", "分钟", "hedge_cost", 0.0, 180.0, true),
    m("hedge.defer_min_bp_h", "推迟平仓的有利费差下限", "bp/小时", "hedge_cost", 0.0, 10.0, true),
    m("hedge.early_exit_bp_h", "提前平仓的不利费差", "bp/小时", "hedge_cost", 0.0, 20.0, true),
    m("hedge.retry_s", "选不出标的时多久再试", "秒", "hedge_cost", 5.0, 3600.0, true),
    // ── 跨所对冲：分批
    m("hedge.slice_depth_frac", "每片最多吃盘口前 3 档深度的比例", "比例", "hedge_slice", 0.01, 1.0, true),
    m("hedge.slice_tol_bp", "每片限价容忍", "bp", "hedge_slice", 0.0, 50.0, true),
    m("hedge.spread_max_mult", "点差上限（近 10 分钟中位数的倍数）", "倍", "hedge_slice", 1.0, 10.0, true),
    m("hedge.move_max_bp", "近 1 分钟价格振幅上限", "bp", "hedge_slice", 1.0, 500.0, true),
    m("hedge.slice_gap_s", "两片最小间隔", "秒", "hedge_slice", 0.5, 600.0, true),
    m("hedge.slice_jitter_s", "两片间隔的随机抖动", "秒", "hedge_slice", 0.0, 600.0, true),
    m("hedge.build_frac", "建仓最多用持有时间的比例", "比例", "hedge_slice", 0.01, 0.9, true),
    m("hedge.unwind_max_min", "平仓最多用时", "分钟", "hedge_slice", 0.5, 240.0, true),
    m("hedge.basis_drift_max_bp", "建仓时跨所价差最多变差", "bp", "hedge_slice", 0.0, 200.0, true),
    // ── 跨所对冲：爆仓保护与仓位
    m("hedge.open_dist_mult", "开仓时离爆仓至少（阈值的倍数）", "倍", "hedge_liq", 1.0, 10.0, true),
    m("hedge.warn_mult", "预警、停止加仓（阈值的倍数）", "倍", "hedge_liq", 1.0, 10.0, true),
    m("hedge.reduce_step_frac", "每次减仓比例", "比例", "hedge_liq", 0.05, 1.0, true),
    m("hedge.reduce_recheck_s", "减仓后多久复查", "秒", "hedge_liq", 1.0, 120.0, true),
    m("hedge.reduce_max_steps", "连续减仓无改善几次后整轮平仓", "次", "hedge_liq", 1.0, 20.0, true),
    m("hedge.emergency_mult", "整轮平仓（阈值的倍数）", "倍", "hedge_liq", 0.05, 0.99, true),
    m("hedge.usage_frac", "可用余额最多用的比例", "比例", "hedge_liq", 0.05, 1.0, true),
    m("hedge.min_free_usd", "每所最低可用余额（低于就不开新一轮）", "美元", "hedge_liq", 0.0, 1_000_000.0, true),
    // ── 风控限额（全局，只在「全局风控」里改）
    m("trade.risk.max_pair_notional_usd", "单个品种名义额上限", "美元", "risk", 0.0, 50_000.0, true),
    m("trade.risk.max_total_notional_usd", "总名义额上限", "美元", "risk", 0.0, 200_000.0, true),
    m("trade.risk.max_net_delta_usd", "净 Delta 上限", "美元", "risk", 0.0, 5000.0, true),
    m("trade.risk.max_net_delta_frac", "净 Delta 占总名义额上限", "比例", "risk", 0.0, 0.2, true),
    m("trade.risk.max_leg_leverage", "单腿最大杠杆", "倍", "risk", 0.5, 20.0, true),
    m("trade.risk.margin_warn", "保证金使用率：告警线", "比例", "risk", 0.1, 0.9, true),
    m("trade.risk.margin_no_open", "保证金使用率：禁止开仓线", "比例", "risk", 0.1, 0.9, true),
    m("trade.risk.margin_reduce", "保证金使用率：强制减仓线", "比例", "risk", 0.2, 0.95, true),
    m("trade.risk.daily_loss_frac", "单日亏损占权益上限", "比例", "risk", 0.001, 0.05, true),
    m("trade.risk.trade_loss_mult", "单笔亏损超过止损线的倍数即停用该品种", "倍", "risk", 0.5, 10.0, true),
    m("trade.risk.edge_ewma_window", "edge 衰减统计窗口", "笔", "risk", 5.0, 500.0, true),
    m("trade.risk.edge_degrade_below", "edge 实现率低于此值：阈值上调", "比例", "risk", 0.0, 1.5, true),
    m("trade.risk.edge_disable_below", "edge 实现率低于此值：停用品种", "比例", "risk", 0.0, 1.5, true),
    m("trade.risk.edge_degrade_mult", "edge 衰减时的阈值倍数", "倍", "risk", 1.0, 3.0, true),
    m("trade.risk.edge_min_samples", "edge 衰减判断的最少样本", "笔", "risk", 1.0, 200.0, true),
    m("trade.risk.stop_floor_bp", "止损线下限", "bp", "risk", 5.0, 200.0, true),
    m("trade.risk.stop_sigma_mult", "止损线 σ 倍数", "倍", "risk", 1.0, 20.0, true),
    m("trade.risk.stop_cooldown_ms", "止损后该方向的冷却时间", "毫秒", "risk", 0.0, 3_600_000.0, true),
];

pub fn meta_of(path: &str) -> Option<&'static ParamMeta> {
    PARAMS.iter().find(|p| p.path == path)
}

fn is_risk(path: &str) -> bool {
    path.starts_with("trade.risk.")
}

fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&p, x, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), other.clone());
        }
    }
}

fn merge(dst: &mut Value, patch: &Value) {
    match (dst, patch) {
        (Value::Object(d), Value::Object(p)) => {
            for (k, v) in p {
                match d.get_mut(k) {
                    Some(slot) => merge(slot, v),
                    None => {
                        d.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, p) => *slot = p.clone(),
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn as_json(s: &ParamSet) -> Value {
    json!({ "strategy": s.strategy, "trade": s.trade, "hedge": s.hedge })
}

/// 把 `路径 → 值` 还原成嵌套补丁
pub fn nest(items: impl IntoIterator<Item = (String, Value)>) -> Value {
    fn put(node: &mut Value, parts: &[&str], v: Value) {
        let Value::Object(m) = node else { return };
        if parts.len() == 1 {
            m.insert(parts[0].to_string(), v);
        } else {
            let child = m.entry(parts[0].to_string()).or_insert_with(|| Value::Object(Map::new()));
            put(child, &parts[1..], v);
        }
    }
    let mut root = Value::Object(Map::new());
    for (path, v) in items {
        let parts: Vec<&str> = path.split('.').collect();
        put(&mut root, &parts, v);
    }
    root
}

/// 回滚补丁：把一条历史记录改过的参数恢复成旧值
pub fn rollback_patch(changes: &[Change]) -> Value {
    nest(changes.iter().map(|c| (c.path.clone(), c.old.clone())))
}

/// 把 `new` 里**热更新**参数的值带到运行中的参数上；需重启的参数保持运行时的值。
/// 返回（合并后的参数集, 仍在等重启才生效的参数路径）。模板改了估计器半衰期之类的参数时，
/// 正在跑的 bot / 监控不会被悄悄改动，而是报告“待重启”。
pub fn apply_hot(running: &ParamSet, new: &ParamSet) -> (ParamSet, Vec<String>) {
    let (mut r, mut n) = (BTreeMap::new(), BTreeMap::new());
    flatten("", &as_json(running), &mut r);
    flatten("", &as_json(new), &mut n);
    let mut out = r.clone();
    let mut pending = Vec::new();
    for m in PARAMS {
        let (Some(rv), Some(nv)) = (r.get(m.path), n.get(m.path)) else { continue };
        if same(rv, nv) {
            continue;
        }
        if m.hot {
            out.insert(m.path.to_string(), nv.clone());
        } else {
            pending.push(m.path.to_string());
        }
    }
    // 两份都是合法的参数集，只替换了同类型的叶子，所以一定能还原；万一不能（参数表和结构不同步），保持运行中的值
    let merged = serde_json::from_value::<ParamSet>(nest(out)).unwrap_or_else(|_| running.clone());
    (merged, pending)
}

/// 参数表里的一项，附上它的类型信息与当前默认值（给 `/api/strategies/schema` 用）
#[derive(Clone, Debug, Serialize)]
pub struct SchemaField {
    #[serde(flatten)]
    pub meta: ParamMeta,
    /// 整数参数：界面只能填整数，也只会收到整数
    pub int: bool,
    pub default: Value,
}

pub fn schema() -> Vec<SchemaField> {
    let mut flat = BTreeMap::new();
    flatten("", &as_json(&ParamSet::template()), &mut flat);
    PARAMS
        .iter()
        .map(|m| {
            let d = flat.get(m.path).cloned().unwrap_or(Value::Null);
            SchemaField { meta: *m, int: d.is_i64() || d.is_u64(), default: d }
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct Preview {
    pub merged: ParamSet,
    pub changes: Vec<Change>,
    /// 这次变更里需要重启 bot 才生效的参数
    pub needs_restart: Vec<String>,
}

/// 合并补丁并校验。成功返回新的参数集与变更列表（没有变更时列表为空）；失败返回全部错误。
pub fn preview(current: &ParamSet, patch: &Value, scope: Scope) -> Result<Preview, Vec<String>> {
    let cur = as_json(current);
    let mut cur_flat = BTreeMap::new();
    flatten("", &cur, &mut cur_flat);
    let mut pf = BTreeMap::new();
    flatten("", patch, &mut pf);
    let mut errors = Vec::new();
    if pf.is_empty() {
        errors.push("补丁是空的".to_string());
    }
    for k in pf.keys() {
        if !cur_flat.contains_key(k) || meta_of(k).is_none() {
            errors.push(format!("未知参数 `{k}`"));
        } else if scope == Scope::Template && is_risk(k) {
            errors.push(format!("`{k}` 是全局风控限额，请在「全局风控」里修改"));
        } else if scope == Scope::Risk && !is_risk(k) {
            errors.push(format!("`{k}` 不是风控限额，请在「策略管理」里修改"));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    // 层数在策略侧和执行侧各有一份，必须一致：只改了其中一个就替另一个同步，不让人去对齐两个数
    let mut pf = pf;
    for (a, b) in [("strategy.layers", "trade.layers"), ("trade.layers", "strategy.layers")] {
        if pf.contains_key(a) && !pf.contains_key(b) {
            let v = pf[a].clone();
            pf.insert(b.to_string(), v);
        }
    }
    // 整数参数：JSON 里的 4.0 视为 4（界面和脚本都可能发浮点），4.5 是错误。serde 自己不肯把 4.0 当整数。
    for (k, v) in pf.iter_mut() {
        if cur_flat[k].is_i64() || cur_flat[k].is_u64() {
            match v.as_f64() {
                Some(x) if x.fract() == 0.0 && x.is_finite() && x.abs() < 9.0e15 => *v = json!(x as i64),
                Some(x) => errors.push(format!("`{k}` 必须是整数（收到 {x}）")),
                None => {}
            }
        }
    }
    // 枚举参数：在交给 serde 之前先查（serde 的报错是英文原文，也说不清有哪些可选项）
    for (k, v) in pf.iter() {
        if let Some(choices) = meta_of(k).and_then(|m| m.choices) {
            if !v.as_str().map_or(false, |s| choices.contains(&s)) {
                errors.push(format!("`{k}` 只能是 {}", choices.join(" / ")));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let patch = nest(pf.into_iter());

    let mut merged = cur.clone();
    merge(&mut merged, &patch);
    let strategy: Result<Params, _> = serde_json::from_value(merged["strategy"].clone());
    let trade: Result<TradeParams, _> = serde_json::from_value(merged["trade"].clone());
    let hedge: Result<HedgeParams, _> = serde_json::from_value(merged["hedge"].clone());
    let (strategy, trade, hedge) = match (strategy, trade, hedge) {
        (Ok(s), Ok(t), Ok(h)) => (s, t, h),
        (s, t, h) => {
            if let Err(e) = s {
                errors.push(format!("strategy 参数类型不对：{e}"));
            }
            if let Err(e) = t {
                errors.push(format!("trade 参数类型不对：{e}"));
            }
            if let Err(e) = h {
                errors.push(format!("hedge 参数类型不对：{e}"));
            }
            return Err(errors);
        }
    };
    let out = ParamSet { strategy, trade, hedge };
    let mut new_flat = BTreeMap::new();
    flatten("", &as_json(&out), &mut new_flat);
    let mut changes = Vec::new();
    let mut needs_restart = Vec::new();
    for (path, nv) in &new_flat {
        let ov = &cur_flat[path];
        if same(ov, nv) {
            continue;
        }
        // 这一项一定在参数表里（上面已检查），范围按参数表来
        let meta = meta_of(path).expect("补丁里的路径已经检查过");
        match meta.choices {
            Some(choices) => {
                if !nv.as_str().map_or(false, |s| choices.contains(&s)) {
                    errors.push(format!("`{path}` 只能是 {}", choices.join(" / ")));
                }
            }
            None => match nv.as_f64() {
                Some(x) if x.is_finite() && x >= meta.min && x <= meta.max => {}
                Some(x) => errors.push(format!("`{path}`（{}）= {x} 超出允许范围 [{}, {}]", meta.label, meta.min, meta.max)),
                None => errors.push(format!("`{path}` 必须是数字")),
            },
        }
        if !meta.hot {
            needs_restart.push(path.clone());
        }
        changes.push(Change { path: path.clone(), old: ov.clone(), new: nv.clone() });
    }
    // 跨字段约束（按范围各查各的，互不牵连）
    let (s, t) = (&out.strategy, &out.trade);
    if scope == Scope::Template {
        if s.layers != t.layers {
            errors.push(format!("strategy.layers ({}) 与 trade.layers ({}) 必须一致", s.layers, t.layers));
        }
        if t.guard.slip_start_bp > t.guard.slip_cap_bp {
            errors.push("守护单起始滑点不能大于滑点上限".into());
        }
        if t.e3_max_rest_ms > t.e3_hard_timeout_ms {
            errors.push("E3 挂单最长时间不能大于硬超时".into());
        }
        // 费率表：交易所没有 maker 比 taker 还贵的费率档，几乎一定是两个数填反了（返佣即负的 maker 是正常的）
        let inverted = s.fees.inverted();
        if !inverted.is_empty() {
            errors.push(format!("手续费 maker 不能高于 taker（可能填反了）：{}", inverted.join("、")));
        }
        if let Err(e) = out.hedge.validate() {
            errors.push(e);
        }
    } else {
        let r = &t.risk;
        if !(r.margin_warn < r.margin_no_open && r.margin_no_open < r.margin_reduce) {
            errors.push("保证金线必须满足：告警线 < 禁止开仓线 < 强制减仓线".into());
        }
        if r.edge_disable_below > r.edge_degrade_below {
            errors.push("edge 停用线不能高于 edge 阈值上调线".into());
        }
        if r.max_pair_notional_usd > r.max_total_notional_usd {
            errors.push("单个品种名义额上限不能大于总名义额上限".into());
        }
    }
    if errors.is_empty() {
        Ok(Preview { merged: out, changes, needs_restart })
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set() -> ParamSet {
        ParamSet::template()
    }

    fn leaves() -> BTreeMap<String, Value> {
        let mut flat = BTreeMap::new();
        flatten("", &as_json(&set()), &mut flat);
        flat
    }

    #[test]
    fn every_param_leaf_has_meta_and_every_meta_has_a_leaf_with_a_default_inside_its_bounds() {
        let flat = leaves();
        // 参数表没有重复项
        let mut seen = std::collections::HashSet::new();
        for m in PARAMS {
            assert!(seen.insert(m.path), "参数表里 {} 重复", m.path);
        }
        // 每个真实参数都有说明（新增参数忘了写参数表，这里会立刻红）
        for path in flat.keys() {
            assert!(meta_of(path).is_some(), "参数 {path} 没有登记到参数表（中文名 / 单位 / 范围）");
        }
        // 参数表里每一项都对应一个真实参数，默认值在自己的范围里
        for m in PARAMS {
            let v = flat.get(m.path).unwrap_or_else(|| panic!("参数表里的 {} 在参数里不存在", m.path));
            match m.choices {
                Some(c) => assert!(c.contains(&v.as_str().unwrap()), "{} 默认值不在可选项里", m.path),
                None => {
                    let x = v.as_f64().unwrap_or_else(|| panic!("{} 不是数字", m.path));
                    assert!(x >= m.min && x <= m.max, "{} 默认值 {x} 不在 [{}, {}] 内", m.path, m.min, m.max);
                }
            }
        }
        assert_eq!(PARAMS.len(), flat.len());
    }

    #[test]
    fn schema_marks_integer_params_from_their_defaults() {
        let s = schema();
        let f = |p: &str| s.iter().find(|x| x.meta.path == p).unwrap();
        assert!(f("strategy.layers").int && f("strategy.stale_a_ms").int && f("trade.guard.complete_attempts").int && f("trade.risk.edge_min_samples").int);
        assert!(!f("strategy.u_usd").int && !f("trade.p0_bp").int);
        assert_eq!(f("strategy.min_book_levels").default, json!(3), "模板里盘口最少档数是 3");
        assert_eq!(Params::default().min_book_levels, 1, "Params::default 保持 1，让 Top 的单档夹具测试成立");
        assert!(f("trade.layers").meta.hidden && !f("strategy.layers").meta.hidden);
    }

    #[test]
    fn preview_lists_changes_and_rejects_bad_patches() {
        let cur = set();
        let ok = preview(&cur, &json!({"strategy": {"u_usd": 300.0}, "trade": {"p0_bp": 10.0, "guard": {"dust_usd": 3.0}}}), Scope::Template).unwrap();
        let paths: Vec<_> = ok.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["strategy.u_usd", "trade.guard.dust_usd", "trade.p0_bp"]);
        assert_eq!(ok.merged.strategy.u_usd, 300.0);
        assert!(ok.needs_restart.is_empty());
        // 同值不算变更
        assert!(preview(&cur, &json!({"strategy": {"u_usd": 500.0}}), Scope::Template).unwrap().changes.is_empty());
        // 未知路径、越界、类型不对
        let e = preview(&cur, &json!({"strategy": {"nope": 1}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("未知参数"));
        let e = preview(&cur, &json!({"strategy": {"u_usd": 99999.0}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("超出允许范围") && e[0].contains("单层规模"), "{e:?}");
        let e = preview(&cur, &json!({"strategy": {"u_usd": "many"}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("类型不对"), "{e:?}");
        assert!(preview(&cur, &json!({}), Scope::Template).is_err());
        // 枚举参数
        assert!(preview(&cur, &json!({"strategy": {"lighter_tier": "plus"}}), Scope::Template).is_ok());
        let e = preview(&cur, &json!({"strategy": {"lighter_tier": "gold"}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("standard / plus / premium"), "{e:?}");
        // 跨字段：守护单滑点
        let e = preview(&cur, &json!({"trade": {"guard": {"slip_start_bp": 90.0}}}), Scope::Template).unwrap_err();
        assert!(e.iter().any(|m| m.contains("起始滑点")), "{e:?}");
    }

    #[test]
    fn fee_table_is_configurable_through_the_template_and_needs_a_restart() {
        let cur = set();
        // 默认值就是过去硬编码的费率
        assert_eq!((cur.strategy.fees.hl_main_maker_bp, cur.strategy.fees.hl_main_taker_bp), (1.5, 4.5));
        // 改主 dex 的费率：能存，列为需重启，并且真的被引擎用上
        let p = preview(&cur, &json!({"strategy": {"fees": {"hl_main_taker_bp": 3.5, "hl_main_maker_bp": 0.5}}}), Scope::Template).unwrap();
        assert_eq!(p.needs_restart, ["strategy.fees.hl_main_maker_bp", "strategy.fees.hl_main_taker_bp"]);
        let f = p.merged.strategy.fees.hl(false, true);
        assert_eq!((f.maker_bp, f.taker_bp), (0.5, 3.5));
        // 返佣（负的 maker）可以；范围外的不行；maker 高于 taker 的不行
        assert!(preview(&cur, &json!({"strategy": {"fees": {"hl_growth_maker_bp": -0.2}}}), Scope::Template).is_ok());
        let e = preview(&cur, &json!({"strategy": {"fees": {"hl_growth_maker_bp": -50.0}}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("超出允许范围") && e[0].contains("growth"), "{e:?}");
        let e = preview(&cur, &json!({"strategy": {"fees": {"hl_growth_taker_bp": -1.0}}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("超出允许范围"), "{e:?}");
        let e = preview(&cur, &json!({"strategy": {"fees": {"lt_plus_maker_bp": 2.0}}}), Scope::Template).unwrap_err();
        assert!(e.iter().any(|m| m.contains("maker 不能高于 taker") && m.contains("Lighter Plus")), "{e:?}");
        // 正在运行的 bot 不会被悄悄改费率：待重启
        let (running, pending) = apply_hot(&cur, &p.merged);
        assert_eq!(running.strategy.fees, cur.strategy.fees);
        assert_eq!(pending, ["strategy.fees.hl_main_maker_bp", "strategy.fees.hl_main_taker_bp"]);
    }

    #[test]
    fn templates_saved_before_the_fee_table_existed_load_with_the_old_fees() {
        // 旧模板 / 旧回测快照里没有 `fees`：必须照样能读，并且费率和以前硬编码的一样（回测可复现）
        let mut j = serde_json::to_value(set()).unwrap();
        j["strategy"].as_object_mut().unwrap().remove("fees").expect("新参数集里有 fees");
        let old: ParamSet = serde_json::from_value(j).unwrap();
        assert_eq!(old.strategy.fees, moi_strategy::params::FeeTable::default());
        // 只存了部分字段也行
        let mut j = serde_json::to_value(set()).unwrap();
        j["strategy"]["fees"] = json!({"hl_main_taker_bp": 3.0});
        let part: ParamSet = serde_json::from_value(j).unwrap();
        assert_eq!((part.strategy.fees.hl_main_taker_bp, part.strategy.fees.hl_main_maker_bp), (3.0, 1.5));
    }

    #[test]
    fn non_hot_params_are_accepted_but_flagged_as_needing_a_restart() {
        let p = preview(&set(), &json!({"strategy": {"hl_a_s": 30.0, "u_usd": 400.0, "min_book_levels": 5}}), Scope::Template).unwrap();
        assert_eq!(p.needs_restart, ["strategy.hl_a_s", "strategy.min_book_levels"]);
        assert_eq!(p.changes.len(), 3);
        // 范围照样检查
        let e = preview(&set(), &json!({"strategy": {"hl_a_s": 5000.0}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("超出允许范围"), "{e:?}");
    }

    #[test]
    fn integer_params_accept_whole_floats_and_reject_fractions() {
        let cur = set();
        // 界面 / 脚本发 4.0、3.0 都行（serde 自己不肯把浮点当整数）
        let p = preview(&cur, &json!({"strategy": {"stale_a_ms": 4000.0, "warmup_samples": 2000.0}, "trade": {"guard": {"complete_attempts": 5.0}}}), Scope::Template).unwrap();
        assert_eq!((p.merged.strategy.stale_a_ms, p.merged.strategy.warmup_samples, p.merged.trade.guard.complete_attempts), (4000, 2000, 5));
        let e = preview(&cur, &json!({"strategy": {"stale_a_ms": 4000.5}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("必须是整数"), "{e:?}");
        // 浮点参数不受影响
        assert!(preview(&cur, &json!({"strategy": {"m_min": 4}}), Scope::Template).is_ok());
    }

    #[test]
    fn layers_are_kept_in_sync_between_strategy_and_trade() {
        let cur = set();
        // 只改一边，另一边自动跟上
        let p = preview(&cur, &json!({"strategy": {"layers": 3}}), Scope::Template).unwrap();
        assert_eq!((p.merged.strategy.layers, p.merged.trade.layers), (3, 3));
        assert_eq!(p.changes.len(), 2);
        let p = preview(&cur, &json!({"trade": {"layers": 2}}), Scope::Template).unwrap();
        assert_eq!((p.merged.strategy.layers, p.merged.trade.layers), (2, 2));
        // 两边明确给了不同的值：拒绝
        let e = preview(&cur, &json!({"strategy": {"layers": 3}, "trade": {"layers": 2}}), Scope::Template).unwrap_err();
        assert!(e.iter().any(|m| m.contains("必须一致")), "{e:?}");
    }

    #[test]
    fn scopes_keep_template_and_risk_edits_apart() {
        let cur = set();
        let e = preview(&cur, &json!({"trade": {"risk": {"max_pair_notional_usd": 100.0}}}), Scope::Template).unwrap_err();
        assert!(e[0].contains("全局风控"), "{e:?}");
        let e = preview(&cur, &json!({"strategy": {"u_usd": 300.0}}), Scope::Risk).unwrap_err();
        assert!(e[0].contains("策略管理"), "{e:?}");
        // 风控范围：只改限额，限额自己的跨字段约束
        let p = preview(&cur, &json!({"trade": {"risk": {"max_pair_notional_usd": 1000.0, "max_net_delta_usd": 200.0}}}), Scope::Risk).unwrap();
        assert_eq!(p.merged.trade.risk.max_pair_notional_usd, 1000.0);
        let e = preview(&cur, &json!({"trade": {"risk": {"margin_warn": 0.8}}}), Scope::Risk).unwrap_err();
        assert!(e.iter().any(|m| m.contains("保证金线")), "{e:?}");
        let e = preview(&cur, &json!({"trade": {"risk": {"max_pair_notional_usd": 30000.0}}}), Scope::Risk).unwrap_err();
        assert!(e.iter().any(|m| m.contains("总名义额")), "{e:?}");
        let e = preview(&cur, &json!({"trade": {"risk": {"edge_disable_below": 0.9}}}), Scope::Risk).unwrap_err();
        assert!(e.iter().any(|m| m.contains("停用线")), "{e:?}");
    }

    #[test]
    fn rollback_patch_restores_the_old_values() {
        let cur = set();
        let p = preview(&cur, &json!({"strategy": {"u_usd": 300.0}, "trade": {"p0_bp": 12.0}}), Scope::Template).unwrap();
        let back = preview(&p.merged, &rollback_patch(&p.changes), Scope::Template).unwrap();
        assert_eq!((back.merged.strategy.u_usd, back.merged.trade.p0_bp), (500.0, 8.0));
        assert_eq!(back.changes.len(), 2);
    }

    #[test]
    fn apply_hot_takes_hot_params_and_keeps_restart_params_pending() {
        let running = set();
        let mut new = set();
        new.strategy.u_usd = 800.0; // 热
        new.strategy.m_min = 4.0; // 热
        new.strategy.hl_a_s = 45.0; // 需重启
        new.strategy.min_book_levels = 5; // 需重启
        new.trade.p0_bp = 11.0; // 热
        let (merged, pending) = apply_hot(&running, &new);
        assert_eq!((merged.strategy.u_usd, merged.strategy.m_min, merged.trade.p0_bp), (800.0, 4.0, 11.0));
        assert_eq!((merged.strategy.hl_a_s, merged.strategy.min_book_levels), (running.strategy.hl_a_s, 3), "需重启的参数保持运行中的值");
        assert_eq!(pending, ["strategy.hl_a_s", "strategy.min_book_levels"]);
        // 没有差异：原样返回，没有待重启项
        let (same_set, none) = apply_hot(&running, &running);
        assert!(none.is_empty());
        assert_eq!(same_set.strategy.u_usd, running.strategy.u_usd);
    }
}
