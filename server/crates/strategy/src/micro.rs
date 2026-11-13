//! 短周期行情统计：给跨所对冲的分批下单用。
//!
//! 价差套利的估计器（μ、σ_x）管的是**两所之间的价差**；分批建仓要看的是另外三样：
//! 每所自己的点差（现在比平时宽多少）、价格本身最近动得有多快（两腿成交之间那几百毫秒的风险）、
//! 资金费的近期平均（当前费率只是预测值，几个小时内就可能翻）。价格每秒采样，资金费每小时采样。

use serde::Serialize;
use std::collections::VecDeque;

/// 点差统计保留多久
pub const KEEP_MS: i64 = 15 * 60_000;
/// 资金费平均的半衰期
pub const FUNDING_HALF_LIFE_MS: f64 = 4.0 * 3_600_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicroSample {
    pub ts_ms: i64,
    pub mid_a: f64,
    pub mid_b: f64,
    pub spread_a_bp: f64,
    pub spread_b_bp: f64,
}

#[derive(Clone, Debug, Default)]
pub struct MicroStats {
    samples: VecDeque<MicroSample>,
    fund_a: Option<f64>,
    fund_b: Option<f64>,
    last_fund_ms: Option<i64>,
}

/// 给界面看的一份摘要
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct MicroView {
    pub spread_a_bp: Option<f64>,
    pub spread_b_bp: Option<f64>,
    pub spread_a_median_bp: Option<f64>,
    pub spread_b_median_bp: Option<f64>,
    pub move_1m_bp: Option<f64>,
    pub funding_avg_a_bp_h: Option<f64>,
    pub funding_avg_b_bp_h: Option<f64>,
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

fn ewma(prev: Option<f64>, x: f64, dt_ms: f64) -> f64 {
    match prev {
        None => x,
        Some(p) => {
            let a = 1.0 - (-dt_ms * std::f64::consts::LN_2 / FUNDING_HALF_LIFE_MS).exp();
            p + a * (x - p)
        }
    }
}

impl MicroStats {
    pub fn push(&mut self, s: MicroSample) {
        while self.samples.front().is_some_and(|f| s.ts_ms - f.ts_ms > KEEP_MS) {
            self.samples.pop_front();
        }
        self.samples.push_back(s);
    }

    /// 资金费（bp/h）采样：缺失的一边保持原值
    pub fn push_funding(&mut self, ts_ms: i64, a: Option<f64>, b: Option<f64>) {
        if self.last_fund_ms.is_some_and(|last| ts_ms.div_euclid(3_600_000) == last.div_euclid(3_600_000)) { return; }
        let dt = self.last_fund_ms.map_or(0.0, |last| (ts_ms - last).max(0) as f64);
        if let Some(x) = a {
            self.fund_a = Some(ewma(self.fund_a, x, dt));
        }
        if let Some(x) = b {
            self.fund_b = Some(ewma(self.fund_b, x, dt));
        }
        self.last_fund_ms = Some(ts_ms);
    }

    fn window(&self, now_ms: i64, window_ms: i64) -> impl Iterator<Item = &MicroSample> {
        self.samples.iter().filter(move |s| now_ms - s.ts_ms <= window_ms && s.ts_ms <= now_ms)
    }

    /// 最近 `window_ms` 内某一所点差的中位数（bp）。`a` = Hyperliquid
    pub fn spread_median_bp(&self, a: bool, now_ms: i64, window_ms: i64) -> Option<f64> {
        median(self.window(now_ms, window_ms).map(|s| if a { s.spread_a_bp } else { s.spread_b_bp }).collect())
    }

    /// 最近 `window_ms` 内价格的最大振幅（两所里较大的那个）：(最高 − 最低) ÷ 均值，bp。样本不足两个返回 None
    pub fn move_bp(&self, now_ms: i64, window_ms: i64) -> Option<f64> {
        let w: Vec<&MicroSample> = self.window(now_ms, window_ms).collect();
        if w.len() < 2 {
            return None;
        }
        let amp = |f: &dyn Fn(&MicroSample) -> f64| {
            let (lo, hi) = w.iter().fold((f64::MAX, f64::MIN), |(lo, hi), s| (lo.min(f(s)), hi.max(f(s))));
            let mean = w.iter().map(|s| f(s)).sum::<f64>() / w.len() as f64;
            if mean > 0.0 { (hi - lo) / mean * 1e4 } else { 0.0 }
        };
        Some(amp(&|s| s.mid_a).max(amp(&|s| s.mid_b)))
    }

    pub fn funding_avg(&self) -> (Option<f64>, Option<f64>) {
        (self.fund_a, self.fund_b)
    }

    pub fn samples(&self) -> usize {
        self.samples.len()
    }

    pub fn last(&self) -> Option<&MicroSample> {
        self.samples.back()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(ts: i64, a: f64, b: f64, sa: f64, sb: f64) -> MicroSample {
        MicroSample { ts_ms: ts, mid_a: a, mid_b: b, spread_a_bp: sa, spread_b_bp: sb }
    }

    #[test]
    fn spread_median_and_move_use_only_the_window() {
        let mut m = MicroStats::default();
        // 很早以前一个超宽点差、一次大波动：窗口外，不算
        m.push(s(0, 100.0, 100.0, 50.0, 50.0));
        for t in 1..=60 {
            m.push(s(600_000 + t * 1000, 100.0 + (t % 2) as f64 * 0.01, 100.0, 2.0 + (t % 3) as f64, 1.0));
        }
        let now = 660_000;
        assert_eq!(m.spread_median_bp(true, now, 60_000), Some(3.0), "2,3,4 循环的中位数");
        assert_eq!(m.spread_median_bp(false, now, 60_000), Some(1.0));
        let mv = m.move_bp(now, 60_000).unwrap();
        assert!((mv - 1.0).abs() < 0.01, "0.01 / 100 = 1bp，实际 {mv}");
        assert!(m.move_bp(now, 500).is_none(), "窗口里不到两个样本");
        // 超过保留时长的样本被丢掉
        m.push(s(now + KEEP_MS, 1.0, 1.0, 1.0, 1.0));
        assert!(m.samples() < 62);
    }

    #[test]
    fn funding_average_moves_slowly_toward_new_rates() {
        let mut m = MicroStats::default();
        m.push_funding(1_000, Some(1.0), None);
        assert_eq!(m.funding_avg(), (Some(1.0), None), "第一个样本直接取值，缺失的一边保持 None");
        m.push_funding(10_000, Some(-100.0), None);
        assert_eq!(m.funding_avg(), (Some(1.0), None), "同一小时费率变化不重复采样");
        // 费率突然翻成 −1，过一个半衰期大约走到一半
        let mut t = 1_000;
        for _ in 0..(4 * 3600) {
            t += 1000;
            m.push_funding(t, Some(-1.0), Some(0.5));
        }
        let (a, b) = m.funding_avg();
        assert!((a.unwrap() - 0.0).abs() < 0.01, "一个半衰期后 1 → 0，实际 {a:?}");
        assert!((b.unwrap() - 0.5).abs() < 1e-9);
    }
}
