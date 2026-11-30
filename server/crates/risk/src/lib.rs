//! moi-risk：三层风控体系中的 L1 全局硬风控（策略无关）与 L2 策略类风控画像。
//!
//! - **L1 `GlobalRisk` / `GlobalRiskLimits`**：跨策略、跨 Bot 无条件生效的硬底线
//!   （Kill L1–L4、总名义额上限、单日亏损熔断、账户保证金使用率线、标的停用）；
//! - **L2 策略类风控画像**：按策略类型组合启用的专属约束
//!   （`DeltaNeutralLimits`、`DirectionalLimits`、`MarketMakingLimits`）；
//! - **L3 策略自管理与退出**（如价差套利的 `S_stop`、边际衰减）不再属于全局风控，归属各自策略模板。

use moi_core::trade::{AlertLevel, LaneId, MarginView};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kill {
    None = 0,
    /// L1：暂停开仓
    L1 = 1,
    /// L2：reduce-only
    L2 = 2,
    /// L3：平掉全部仓位（IOC）
    L3 = 3,
    /// L4：全撤并停机（不再下单）
    L4 = 4,
}

impl Kill {
    pub fn from_level(n: u8) -> Kill {
        match n {
            1 => Kill::L1,
            2 => Kill::L2,
            3 => Kill::L3,
            n if n >= 4 => Kill::L4,
            _ => Kill::None,
        }
    }
}

/// L1 全局硬风控限额（策略无关，所有 Bot 统一遵守）。
///
/// 使用 `#[serde(default)]` 且不设 `deny_unknown_fields`，兼容旧库 `risk_settings.limits_json`
/// 中曾经混入的价差套利字段（那些字段在 v15 迁移中已迁入策略模板）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalRiskLimits {
    pub max_total_notional_usd: f64,
    pub margin_warn: f64,
    pub margin_no_open: f64,
    pub margin_reduce: f64,
    pub daily_loss_frac: f64,
}

impl Default for GlobalRiskLimits {
    fn default() -> Self {
        Self {
            max_total_notional_usd: 20_000.0,
            margin_warn: 0.5,
            margin_no_open: 0.6,
            margin_reduce: 0.75,
            daily_loss_frac: 0.01,
        }
    }
}

/// 兼容别名：`RiskLimits` 即 `GlobalRiskLimits`。
pub type RiskLimits = GlobalRiskLimits;
/// 兼容别名：`GlobalRisk` 即 `Risk`。
pub type GlobalRisk = Risk;

// ---------------------------------------------------------------- L2 策略类风控画像

/// L2 Delta 中性 / 跨所双腿套利风控画像（`spread_arb`、`funding_arb`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeltaNeutralLimits {
    pub max_pair_notional_usd: f64,
    pub max_net_delta_usd: f64,
    pub max_net_delta_frac: f64,
    pub max_leg_leverage: f64,
}

impl Default for DeltaNeutralLimits {
    fn default() -> Self {
        Self {
            max_pair_notional_usd: 5_000.0,
            max_net_delta_usd: 300.0,
            max_net_delta_frac: 0.02,
            max_leg_leverage: 3.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeltaNeutralCtx {
    pub add_notional_usd: f64,
    pub pair_notional_usd: f64,
    pub total_notional_usd: f64,
    pub net_delta_after_usd: f64,
    pub lane_notional_after_usd: f64,
    pub equity_a_usd: f64,
    pub equity_b_usd: f64,
}

impl DeltaNeutralLimits {
    /// 全局净 delta 限额：`max_net_delta_usd` 或总名义额 `max_net_delta_frac` 取较小者（至少 $50）。
    pub fn net_delta_limit(&self, total_notional_usd: f64) -> f64 {
        self.max_net_delta_usd.min((self.max_net_delta_frac * total_notional_usd).max(50.0))
    }

    pub fn check(&self, c: &DeltaNeutralCtx) -> Result<(), Reject> {
        if c.pair_notional_usd + c.add_notional_usd > self.max_pair_notional_usd {
            return Err(Reject::PairNotional {
                now: c.pair_notional_usd,
                add: c.add_notional_usd,
                limit: self.max_pair_notional_usd,
            });
        }
        let nd = self.net_delta_limit(c.total_notional_usd + c.add_notional_usd);
        if c.net_delta_after_usd.abs() > nd {
            return Err(Reject::NetDelta { after: c.net_delta_after_usd, limit: nd });
        }
        let eq = c.equity_a_usd.min(c.equity_b_usd);
        let lev = if eq > 0.0 { c.lane_notional_after_usd / eq } else { f64::INFINITY };
        if lev > self.max_leg_leverage {
            return Err(Reject::Leverage { after: lev, limit: self.max_leg_leverage });
        }
        Ok(())
    }
}

/// L2 单所方向性 / 趋势 / 均值回归风控画像（`directional`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectionalLimits {
    pub max_market_notional_usd: f64,
    pub max_gross_exposure_usd: f64,
    pub max_leverage: f64,
    pub max_drawdown_frac: f64,
}

impl Default for DirectionalLimits {
    fn default() -> Self {
        Self {
            max_market_notional_usd: 5_000.0,
            max_gross_exposure_usd: 20_000.0,
            max_leverage: 3.0,
            max_drawdown_frac: 0.05,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DirectionalCtx {
    pub add_notional_usd: f64,
    pub market_notional_usd: f64,
    pub gross_exposure_usd: f64,
    pub equity_usd: f64,
}

impl DirectionalLimits {
    pub fn check(&self, c: &DirectionalCtx) -> Result<(), Reject> {
        if c.market_notional_usd + c.add_notional_usd > self.max_market_notional_usd {
            return Err(Reject::PairNotional {
                now: c.market_notional_usd,
                add: c.add_notional_usd,
                limit: self.max_market_notional_usd,
            });
        }
        if c.gross_exposure_usd + c.add_notional_usd > self.max_gross_exposure_usd {
            return Err(Reject::TotalNotional {
                now: c.gross_exposure_usd,
                add: c.add_notional_usd,
                limit: self.max_gross_exposure_usd,
            });
        }
        let lev = if c.equity_usd > 0.0 {
            (c.gross_exposure_usd + c.add_notional_usd) / c.equity_usd
        } else {
            f64::INFINITY
        };
        if lev > self.max_leverage {
            return Err(Reject::Leverage { after: lev, limit: self.max_leverage });
        }
        Ok(())
    }
}

/// L2 做市 / 盘口挂单风控画像（`market_making`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MarketMakingLimits {
    pub max_inventory_usd: f64,
    pub max_open_orders_per_market: u32,
    pub max_cancel_replace_per_min: u32,
}

impl Default for MarketMakingLimits {
    fn default() -> Self {
        Self {
            max_inventory_usd: 2_000.0,
            max_open_orders_per_market: 10,
            max_cancel_replace_per_min: 120,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MarketMakingCtx {
    pub inventory_after_usd: f64,
    pub open_orders_after: u32,
}

impl MarketMakingLimits {
    pub fn check(&self, c: &MarketMakingCtx) -> Result<(), Reject> {
        if c.inventory_after_usd.abs() > self.max_inventory_usd {
            return Err(Reject::Inventory {
                after: c.inventory_after_usd,
                limit: self.max_inventory_usd,
            });
        }
        if c.open_orders_after > self.max_open_orders_per_market {
            return Err(Reject::OpenOrders {
                now: c.open_orders_after,
                limit: self.max_open_orders_per_market,
            });
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 拒单原因与检查上下文

#[derive(Debug, Clone, PartialEq)]
pub enum Reject {
    Paused,
    Kill(Kill),
    PairDisabled,
    PairNotional { now: f64, add: f64, limit: f64 },
    TotalNotional { now: f64, add: f64, limit: f64 },
    NetDelta { after: f64, limit: f64 },
    Leverage { after: f64, limit: f64 },
    Margin { util_after: f64, limit: f64 },
    Inventory { after: f64, limit: f64 },
    OpenOrders { now: u32, limit: u32 },
    ReduceOnly,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reject::Paused => write!(f, "已暂停（启动门或手动暂停）"),
            Reject::Kill(k) => write!(f, "kill {k:?}"),
            Reject::PairDisabled => write!(f, "品种已被停用"),
            Reject::PairNotional { now, add, limit } => write!(f, "单品种名义额 ${now:.0}+${add:.0} 超过 ${limit:.0}"),
            Reject::TotalNotional { now, add, limit } => write!(f, "全局名义额 ${now:.0}+${add:.0} 超过 ${limit:.0}"),
            Reject::NetDelta { after, limit } => write!(f, "净 delta ${after:.0} 超过 ±${limit:.0}"),
            Reject::Leverage { after, limit } => write!(f, "杠杆 {after:.2}x 超过 {limit:.1}x"),
            Reject::Margin { util_after, limit } => write!(f, "开仓后保证金使用率 {:.0}% 超过 {:.0}%", util_after * 100.0, limit * 100.0),
            Reject::Inventory { after, limit } => write!(f, "做市库存 ${after:.0} 超过 ±${limit:.0}"),
            Reject::OpenOrders { now, limit } => write!(f, "单市场挂单数 {now} 超过上限 {limit}"),
            Reject::ReduceOnly => write!(f, "reduce-only"),
        }
    }
}

/// L1 全局开仓前检查的策略无关输入（支持单腿、双腿及多腿）。
#[derive(Clone, Debug)]
pub struct OrderCheckCtx<'a> {
    pub target: u16,
    pub add_notional_usd: f64,
    /// 本 Bot 当前未平名义额（不含 `external_notional_usd`）
    pub total_notional_usd: f64,
    /// 本次开仓涉及的全部交易所账户保证金视图（单腿传 1 个，双腿传 2 个）
    pub margins: &'a [MarginView],
    /// 本次开仓估算新增保证金占用的有效杠杆（必须 > 0）
    pub margin_leverage: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RiskEvent {
    Alert(AlertLevel, String),
    /// 风控自己升高了 kill 级别
    KillRaised(Kill, String),
    PairDisabled(u16, String),
}

// ---------------------------------------------------------------- L1 全局风控状态机

pub struct Risk {
    pub limits: GlobalRiskLimits,
    /// 人工 kill（全局风控页 / 启动时从库里恢复）。可以升也可以降
    manual_kill: Kill,
    /// 自动 kill（单日亏损熔断、保证金使用率）。只会被自动检查抬高，不受人工调低影响；`clear_kill` 一并清掉
    auto_kill: Kill,
    paused: bool,
    disabled: HashSet<u16>,
    day_key: i64,
    pub realized_today_usd: f64,
    warned_margin: HashSet<LaneId>,
    /// 其它同类 Bot 当前未平的名义额（美元）。总名义额上限是全局的：本 Bot 未平名义额加上它才是“全局当前未平名义额”。
    external_notional_usd: f64,
}

impl Risk {
    /// 启动即暂停（启动门）：必须人工确认对账结果后才 `resume`
    pub fn new(limits: GlobalRiskLimits) -> Self {
        Self {
            limits,
            manual_kill: Kill::None,
            auto_kill: Kill::None,
            paused: true,
            disabled: HashSet::new(),
            day_key: 0,
            realized_today_usd: 0.0,
            warned_margin: HashSet::new(),
            external_notional_usd: 0.0,
        }
    }

    /// 当前统计的是哪一天（美东日期序号）；0 = 还没 tick 过
    pub fn day_key(&self) -> i64 {
        self.day_key
    }

    /// 进程重启后恢复“今天已经实现了多少”：之后同一天的 `tick` 不会把它清零，单日亏损熔断照常按全天累计算。
    pub fn restore_day(&mut self, day_key: i64, realized_today_usd: f64) {
        self.day_key = day_key;
        self.realized_today_usd = if realized_today_usd.is_finite() { realized_today_usd } else { 0.0 };
    }

    pub fn set_external_notional(&mut self, usd: f64) {
        self.external_notional_usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
    }

    pub fn external_notional(&self) -> f64 {
        self.external_notional_usd
    }

    /// 当前生效的 kill 等级：人工和自动里较高的那个
    pub fn kill(&self) -> Kill {
        self.manual_kill.max(self.auto_kill)
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) -> Result<(), String> {
        if self.kill() >= Kill::L1 {
            return Err(format!("kill 级别为 {:?}，先解除 kill", self.kill()));
        }
        self.paused = false;
        Ok(())
    }

    /// 设定人工 kill 等级（精确设定：调低就是调低）。自动 kill 不受影响，生效等级取两者较高的
    pub fn set_kill(&mut self, k: Kill) {
        self.manual_kill = k;
    }

    pub fn clear_kill(&mut self) {
        self.manual_kill = Kill::None;
        self.auto_kill = Kill::None;
    }

    /// 是否允许新开仓（reduce-only 以上或暂停都不行）
    pub fn allows_open(&self) -> bool {
        !self.paused && self.kill() == Kill::None
    }

    pub fn reduce_only(&self) -> bool {
        self.kill() >= Kill::L2
    }

    pub fn must_flatten(&self) -> bool {
        self.kill() >= Kill::L3
    }

    pub fn must_halt(&self) -> bool {
        self.kill() >= Kill::L4
    }

    pub fn disable_pair(&mut self, pair: u16) {
        self.disabled.insert(pair);
    }

    pub fn enable_pair(&mut self, pair: u16) {
        self.disabled.remove(&pair);
    }

    pub fn pair_disabled(&self, pair: u16) -> bool {
        self.disabled.contains(&pair)
    }

    /// 当前被停用的标的（手工 / 策略自停），升序。
    pub fn disabled_pairs(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self.disabled.iter().copied().collect();
        v.sort_unstable();
        v
    }

    /// 策略平仓结算后上报已实现盈亏（美元），计入当日累计亏损熔断。
    pub fn on_realized_pnl(&mut self, net_usd: f64) {
        if net_usd.is_finite() {
            self.realized_today_usd += net_usd;
        }
    }

    /// L1 全局开仓前检查：暂停、Kill、标的停用、全局总名义额、开仓后保证金使用率。
    pub fn can_open(&self, c: &OrderCheckCtx<'_>) -> Result<(), Reject> {
        if self.paused {
            return Err(Reject::Paused);
        }
        if self.kill() != Kill::None {
            return Err(Reject::Kill(self.kill()));
        }
        if self.disabled.contains(&c.target) {
            return Err(Reject::PairDisabled);
        }
        self.size_ok(c)
    }

    /// L1 数值限额检查（总名义额、开仓后保证金使用率），不看暂停、kill、停用。
    pub fn size_ok(&self, c: &OrderCheckCtx<'_>) -> Result<(), Reject> {
        let l = &self.limits;
        let total_now = c.total_notional_usd + self.external_notional_usd;
        if total_now + c.add_notional_usd > l.max_total_notional_usd {
            return Err(Reject::TotalNotional {
                now: total_now,
                add: c.add_notional_usd,
                limit: l.max_total_notional_usd,
            });
        }
        let eff_lev = if c.margin_leverage.is_finite() && c.margin_leverage > 0.0 {
            c.margin_leverage
        } else {
            1.0
        };
        let add_margin = c.add_notional_usd / eff_lev;
        for m in c.margins {
            let util = if m.equity_usd > 0.0 {
                (m.margin_used_usd + add_margin) / m.equity_usd
            } else {
                1.0
            };
            if util > l.margin_no_open {
                return Err(Reject::Margin {
                    util_after: util,
                    limit: l.margin_no_open,
                });
            }
        }
        Ok(())
    }

    /// 策略无关的周期检查：日切换、单日亏损熔断、保证金使用率（支持任意数量交易所账户）。
    pub fn tick_margins(
        &mut self,
        day_key: i64,
        total_equity_usd: f64,
        unrealized_usd: f64,
        margins: &[(LaneId, &[MarginView])],
    ) -> Vec<RiskEvent> {
        let mut ev = Vec::new();
        if day_key != self.day_key {
            self.day_key = day_key;
            self.realized_today_usd = 0.0;
        }
        let pnl_today = self.realized_today_usd + unrealized_usd;
        if total_equity_usd > 0.0 && pnl_today < -self.limits.daily_loss_frac * total_equity_usd && self.kill() < Kill::L2 {
            self.auto_kill = Kill::L2;
            ev.push(RiskEvent::KillRaised(
                Kill::L2,
                format!(
                    "单日亏损 ${:.2} 超过权益的 {:.1}%（${:.2}）",
                    pnl_today,
                    self.limits.daily_loss_frac * 100.0,
                    self.limits.daily_loss_frac * total_equity_usd
                ),
            ));
            ev.push(RiskEvent::Alert(AlertLevel::P0, "单日亏损熔断：转 reduce-only".into()));
        }
        for (lane, views) in margins {
            let util = views.iter().map(MarginView::utilization).fold(0.0_f64, f64::max);
            if util >= self.limits.margin_reduce && self.kill() < Kill::L2 {
                self.auto_kill = Kill::L2;
                ev.push(RiskEvent::KillRaised(
                    Kill::L2,
                    format!("lane {} 保证金使用率 {:.0}% ≥ {:.0}%，主动降仓", lane.0, util * 100.0, self.limits.margin_reduce * 100.0),
                ));
                ev.push(RiskEvent::Alert(AlertLevel::P0, format!("lane {} 保证金使用率 {:.0}%", lane.0, util * 100.0)));
            } else if util >= self.limits.margin_warn {
                if self.warned_margin.insert(*lane) {
                    ev.push(RiskEvent::Alert(
                        AlertLevel::P1,
                        format!("lane {} 保证金使用率 {:.0}% ≥ {:.0}%", lane.0, util * 100.0, self.limits.margin_warn * 100.0),
                    ));
                }
            } else {
                self.warned_margin.remove(lane);
            }
        }
        ev
    }

    /// 双腿便捷入口：把 `(lane, margin_a, margin_b)` 转发给 `tick_margins`。
    pub fn tick(
        &mut self,
        day_key: i64,
        total_equity_usd: f64,
        unrealized_usd: f64,
        margins: &[(LaneId, MarginView, MarginView)],
    ) -> Vec<RiskEvent> {
        let slices: Vec<(LaneId, [MarginView; 2])> = margins.iter().map(|(l, a, b)| (*l, [a.clone(), b.clone()])).collect();
        let refs: Vec<(LaneId, &[MarginView])> = slices.iter().map(|(l, arr)| (*l, arr.as_slice())).collect();
        self.tick_margins(day_key, total_equity_usd, unrealized_usd, &refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mv(eq: f64, used: f64) -> MarginView {
        MarginView { equity_usd: eq, margin_used_usd: used, available_usd: eq - used }
    }

    fn running() -> Risk {
        let mut r = Risk::new(GlobalRiskLimits::default());
        r.resume().unwrap();
        r
    }

    #[test]
    fn startup_gate_and_kill_levels() {
        let m = [mv(5000.0, 0.0), mv(5000.0, 0.0)];
        let c = OrderCheckCtx { target: 0, add_notional_usd: 500.0, total_notional_usd: 0.0, margins: &m, margin_leverage: 3.0 };
        let mut r = Risk::new(GlobalRiskLimits::default());
        assert_eq!(r.can_open(&c), Err(Reject::Paused));
        r.resume().unwrap();
        assert!(r.can_open(&c).is_ok());
        r.set_kill(Kill::L1);
        assert_eq!(r.can_open(&c), Err(Reject::Kill(Kill::L1)));
        assert!(r.resume().is_err());
        assert!(!r.reduce_only() && !r.must_flatten());
        r.set_kill(Kill::L2);
        assert!(r.reduce_only() && !r.must_flatten());
        r.set_kill(Kill::L3);
        assert!(r.must_flatten() && !r.must_halt());
        r.set_kill(Kill::L4);
        assert!(r.must_halt());
        r.clear_kill();
        assert!(r.can_open(&c).is_ok());
    }

    #[test]
    fn lowering_the_manual_kill_lowers_it_but_never_lifts_an_automatic_one() {
        let mut r = running();
        r.set_kill(Kill::L4);
        r.set_kill(Kill::L1);
        assert_eq!(r.kill(), Kill::L1, "调低就是调低");
        assert!(!r.must_halt() && !r.must_flatten() && !r.reduce_only());
        r.clear_kill();
        r.resume().unwrap();
        let ev = r.tick(1, 1000.0, -50.0, &[]);
        assert!(ev.iter().any(|e| matches!(e, RiskEvent::KillRaised(Kill::L2, _))));
        assert_eq!(r.kill(), Kill::L2);
        r.set_kill(Kill::None);
        assert_eq!(r.kill(), Kill::L2, "自动熔断不受人工调低影响");
        r.clear_kill();
        assert_eq!(r.kill(), Kill::None);
    }

    #[test]
    fn global_risk_works_for_single_leg_directional_without_net_delta_rejection() {
        let r = running();
        // 单腿单所保证金视图，且全局风控不再检查 net_delta
        let single_margin = [mv(2000.0, 100.0)];
        let c = OrderCheckCtx {
            target: 0,
            add_notional_usd: 1500.0,
            total_notional_usd: 0.0,
            margins: &single_margin,
            margin_leverage: 3.0,
        };
        assert!(r.can_open(&c).is_ok());

        // 超过全局总名义额上限时仍被拒绝
        let over = OrderCheckCtx { total_notional_usd: 19_000.0, ..c };
        assert!(matches!(r.can_open(&over), Err(Reject::TotalNotional { .. })));

        // 超过保证金禁止开仓线时被拒绝
        let tight = [mv(1000.0, 500.0)];
        let over_m = OrderCheckCtx { margins: &tight, ..c };
        assert!(matches!(r.can_open(&over_m), Err(Reject::Margin { .. })));
    }

    #[test]
    fn delta_neutral_policy_enforces_pair_notional_delta_and_leg_leverage() {
        let dn = DeltaNeutralLimits::default();
        let ok = DeltaNeutralCtx {
            add_notional_usd: 500.0,
            pair_notional_usd: 0.0,
            total_notional_usd: 0.0,
            net_delta_after_usd: 40.0,
            lane_notional_after_usd: 500.0,
            equity_a_usd: 5000.0,
            equity_b_usd: 5000.0,
        };
        assert!(dn.check(&ok).is_ok());
        assert!(matches!(dn.check(&DeltaNeutralCtx { pair_notional_usd: 4600.0, ..ok.clone() }), Err(Reject::PairNotional { .. })));
        assert!(matches!(dn.check(&DeltaNeutralCtx { net_delta_after_usd: 100.0, ..ok.clone() }), Err(Reject::NetDelta { .. })));
        assert!(matches!(dn.check(&DeltaNeutralCtx { equity_b_usd: 100.0, ..ok }), Err(Reject::Leverage { .. })));
    }

    #[test]
    fn directional_and_market_making_policies_enforce_their_own_limits() {
        let dir = DirectionalLimits::default();
        let ok_dir = DirectionalCtx { add_notional_usd: 1000.0, market_notional_usd: 0.0, gross_exposure_usd: 0.0, equity_usd: 2000.0 };
        assert!(dir.check(&ok_dir).is_ok());
        assert!(matches!(dir.check(&DirectionalCtx { market_notional_usd: 4500.0, ..ok_dir.clone() }), Err(Reject::PairNotional { .. })));
        assert!(matches!(dir.check(&DirectionalCtx { equity_usd: 200.0, ..ok_dir }), Err(Reject::Leverage { .. })));

        let mm = MarketMakingLimits::default();
        assert!(mm.check(&MarketMakingCtx { inventory_after_usd: -1500.0, open_orders_after: 6 }).is_ok());
        assert!(matches!(mm.check(&MarketMakingCtx { inventory_after_usd: 2500.0, open_orders_after: 2 }), Err(Reject::Inventory { .. })));
        assert!(matches!(mm.check(&MarketMakingCtx { inventory_after_usd: 0.0, open_orders_after: 12 }), Err(Reject::OpenOrders { .. })));
    }

    #[test]
    fn legacy_risk_limits_json_deserializes_cleanly_into_global_limits() {
        let legacy = r#"{
            "max_pair_notional_usd": 4000.0,
            "max_total_notional_usd": 15000.0,
            "max_net_delta_usd": 200.0,
            "margin_warn": 0.45,
            "margin_no_open": 0.55,
            "margin_reduce": 0.70,
            "daily_loss_frac": 0.02,
            "stop_floor_bp": 25.0,
            "edge_ewma_window": 40.0
        }"#;
        let g: GlobalRiskLimits = serde_json::from_str(legacy).unwrap();
        assert_eq!(g.max_total_notional_usd, 15_000.0);
        assert_eq!(g.margin_warn, 0.45);
        assert_eq!(g.margin_no_open, 0.55);
        assert_eq!(g.margin_reduce, 0.70);
        assert_eq!(g.daily_loss_frac, 0.02);
    }
}
