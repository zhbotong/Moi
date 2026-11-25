//! Bot 体检：从引擎视图和风控状态推出“现在哪些匹配对能开仓；不能的话是为什么”。
//!
//! 为什么要有它：Bot 的 `state` 只说进程活着。一个匹配对被风控停用（单笔大亏、边际衰减）、行情过期、休市时，
//! Bot 仍然是“运行中”，界面如果只看这个就会一直显示绿色。这里把原因归成几类，让界面能区分
//! “正常的不交易”（休市、预热）和“该有人看一眼”（被停用、行情坏了）。纯函数，不碰任何交易状态。

use crate::monitor::PairSnapshot;
use serde::Serialize;

/// 一个不能开仓的匹配对和原因
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PairIssue {
    pub market_pair_id: i64,
    pub symbol: String,
    /// `risk_disabled` 被风控停用 · `data` 行情 / 映射不可用 · `closed` 不在可开仓时段 · `warmup` 预热中 · `gate` 暂时不满足开仓条件（偏离过大、低于最小量、熔断带）
    pub code: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BotHealth {
    /// 这个 Bot 里启用的匹配对数（没启用的只看信号，不算）
    pub pairs_total: usize,
    /// 其中现在可以开仓的（所有准入条件都过；有没有价差机会是另一回事）
    pub pairs_ready: usize,
    pub issues: Vec<PairIssue>,
    /// 有可开仓的匹配对、没暂停、没 kill，但一直没有开 / 平仓：从什么时候起算（毫秒）。不满足前提时为 None
    pub idle_since_ms: Option<i64>,
}

fn data_label(code: &str) -> &'static str {
    match code {
        "LINK" => "行情连接断开",
        "FRESH_A" => "Hyperliquid 行情过期",
        "DEPTH_A_FRESH" => "Hyperliquid 整本盘口过期",
        "FRESH_B" => "Lighter 行情过期",
        "BOOK" => "盘口档数不足或还没同步",
        "ORACLE" => "缺预言机价或指数价",
        _ => "匹配映射有问题",
    }
}

fn gate_label(code: &str) -> &'static str {
    match code {
        "SANITY" => "价差偏离估计中枢过大",
        "MIN_SIZE" => "可下数量低于最小下单量",
        _ => "处于熔断带内，暂不开仓",
    }
}

fn classify(p: &PairSnapshot, risk_disabled: &[u16]) -> Option<(&'static str, String)> {
    let v = &p.view;
    if risk_disabled.contains(&v.idx) {
        return Some(("risk_disabled", "被风控停用（单笔大亏、边际衰减或手工停用）：不会再开新仓，已有仓位照常管理".into()));
    }
    let failing = |code: &str| v.checks.iter().find(|c| c.code == code && !c.ok);
    // 先看行情 / 映射：这是真故障，休市不该把它盖住
    for code in ["LINK", "FRESH_A", "DEPTH_A_FRESH", "FRESH_B", "BOOK", "ORACLE", "MAPPING"] {
        if let Some(c) = failing(code) {
            return Some(("data", format!("{}（{}）", data_label(code), c.detail)));
        }
    }
    if let Some(c) = failing("SESSION") {
        return Some(("closed", c.detail.clone()));
    }
    if let Some(c) = failing("WARMUP") {
        return Some(("warmup", c.detail.clone()));
    }
    for code in ["SANITY", "MIN_SIZE", "LULD"] {
        if let Some(c) = failing(code) {
            return Some(("gate", format!("{}（{}）", gate_label(code), c.detail)));
        }
    }
    None
}

/// 跨所对冲 Bot 的体检：只看风控停用和行情 / 映射（对冲按全天候处理，不看时段、预热、价差偏离、熔断带）
pub fn assess_hedge(pairs: &[PairSnapshot], risk_disabled: &[u16]) -> BotHealth {
    let mut h = BotHealth::default();
    for p in pairs.iter().filter(|p| p.view.enabled) {
        h.pairs_total += 1;
        match classify(p, risk_disabled).filter(|(code, _)| matches!(*code, "risk_disabled" | "data")) {
            None => h.pairs_ready += 1,
            Some((code, detail)) => h.issues.push(PairIssue { market_pair_id: p.market_pair_id, symbol: p.view.symbol.clone(), code, detail }),
        }
    }
    h
}

/// 体检（不含 `idle_since_ms`，那个要靠 actor 记的时间，由调用方填）。`risk_disabled` 是引擎本地序号
pub fn assess(pairs: &[PairSnapshot], risk_disabled: &[u16]) -> BotHealth {
    let mut h = BotHealth::default();
    for p in pairs.iter().filter(|p| p.view.enabled) {
        h.pairs_total += 1;
        match classify(p, risk_disabled) {
            None => h.pairs_ready += 1,
            Some((code, detail)) => h.issues.push(PairIssue { market_pair_id: p.market_pair_id, symbol: p.view.symbol.clone(), code, detail }),
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_strategy::view::{Check, DirView, PairMetaView, VenueView};
    use moi_strategy::PairView;

    fn check(code: &'static str, ok: bool) -> Check {
        Check { code, ok, detail: format!("{code}-detail") }
    }

    fn pair(id: i64, idx: u16, enabled: bool, failing: &[&'static str]) -> PairSnapshot {
        let all = ["LINK", "FRESH_A", "DEPTH_A_FRESH", "FRESH_B", "BOOK", "ORACLE", "WARMUP", "SANITY", "SESSION", "MIN_SIZE", "LULD", "MAPPING"];
        PairSnapshot {
            market_pair_id: id,
            view: PairView {
                idx,
                symbol: format!("S{id}"),
                enabled,
                meta: PairMetaView::default(),
                session: "RTH",
                opens_allowed: true,
                close_only_window: false,
                x_mid_bp: None,
                mu_bp: 0.0,
                sigma_x_bp: 0.0,
                sigma_1s_bp: 0.0,
                a_hat_bp: 0.0,
                pi_fast_bp: 0.0,
                pi_slow_bp: 0.0,
                oracle_basis_bp: None,
                premium_diff_bp: None,
                warmed: true,
                samples: 0,
                rth_minutes: 0.0,
                qty: 0.0,
                notional_usd: 0.0,
                a: VenueView::default(),
                b: VenueView::default(),
                plus: DirView::default(),
                minus: DirView::default(),
                phi_close_plus_ewma_bp: None,
                phi_close_minus_ewma_bp: None,
                checks: all.iter().map(|c| check(c, !failing.contains(c))).collect(),
                tradable_plus: false,
                tradable_minus: false,
            },
        }
    }

    #[test]
    fn all_gates_passing_is_ready_even_without_an_edge() {
        let h = assess(&[pair(1, 0, true, &[])], &[]);
        assert_eq!((h.pairs_total, h.pairs_ready), (1, 1));
        assert!(h.issues.is_empty());
    }

    #[test]
    fn risk_disabled_pair_is_reported_even_though_the_engine_still_calls_it_enabled() {
        // 这正是 2026-11-10 线上纸面 Bot 的情形：风控停用了品种，引擎视图里 enabled 仍是 true，所有准入检查也都通过
        let h = assess(&[pair(7, 3, true, &[])], &[3]);
        assert_eq!((h.pairs_total, h.pairs_ready), (1, 0));
        assert_eq!(h.issues.len(), 1);
        assert_eq!((h.issues[0].market_pair_id, h.issues[0].code), (7, "risk_disabled"));
    }

    #[test]
    fn pairs_not_enabled_in_the_bot_are_not_counted() {
        let h = assess(&[pair(1, 0, false, &["SESSION"]), pair(2, 1, true, &[])], &[]);
        assert_eq!((h.pairs_total, h.pairs_ready), (1, 1));
    }

    #[test]
    fn broken_data_beats_closed_session_and_closed_beats_warmup() {
        let h = assess(&[pair(1, 0, true, &["FRESH_A", "SESSION", "WARMUP"]), pair(2, 1, true, &["SESSION", "WARMUP"]), pair(3, 2, true, &["WARMUP"]), pair(4, 3, true, &["LULD"])], &[]);
        let codes: Vec<_> = h.issues.iter().map(|i| i.code).collect();
        assert_eq!(codes, vec!["data", "closed", "warmup", "gate"]);
        assert_eq!(h.pairs_ready, 0);
    }

    #[test]
    fn hedge_bots_ignore_sessions_warmup_and_gates_but_not_broken_data_or_risk() {
        // 对冲按全天候处理：休市、预热、价差偏离、熔断带都不挡它；行情坏了、被风控停用照样要报
        let h = assess_hedge(&[pair(1, 0, true, &["SESSION", "WARMUP", "SANITY", "LULD"]), pair(2, 1, true, &["FRESH_B", "SESSION"]), pair(3, 2, true, &[])], &[2]);
        assert_eq!((h.pairs_total, h.pairs_ready), (3, 1));
        assert_eq!(h.issues.iter().map(|i| (i.market_pair_id, i.code)).collect::<Vec<_>>(), vec![(2, "data"), (3, "risk_disabled")]);
    }
}
