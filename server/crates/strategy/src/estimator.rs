//! 公允基差 μ 与波动的在线估计（2.2；伪代码 C.2）。
//!
//! 恒等式：`x = a + (pA − pB)`，`a = ln(OA/IB)`（预言机基差），`pA = ln(midA/OA)`，`pB = ln(midB/IB)`。
//! 交易时段：`μ = â + π_slow + ρ·(π_fast − π_slow)`；非交易时段：`μ = w·μ_close + (1−w)·EWMA(x)`。
//! 所有半衰期按**有效采样时间**计（休市、断线不计）。

use crate::ewma::Ewma;
use crate::params::Params;
use moi_core::bp_ln;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Estimator {
    pub a_hat: Ewma,
    pub pi_fast: Ewma,
    pub pi_slow: Ewma,
    /// (x − μ)² 的 EWMA，1 分钟采样
    pub var_x: Ewma,
    /// 两边 1 秒收益率平方（bp²）的 EWMA
    pub var_ret_a: Ewma,
    pub var_ret_b: Ewma,
    /// 平仓摩擦 φ_close 的 EWMA（ŝ_exit 的初版统计，M1 产出）
    pub phi_close_plus: Ewma,
    pub phi_close_minus: Ewma,
    pub mu: f64,
    pub mu_close: Option<f64>,
    pub off_ewma: Ewma,
    /// 纯中间价价差 `x = ln(mid_a / mid_b)` 的 EWMA，用于防止预言机结构性偏离把 `μ` 拖离真实可执行价差
    #[serde(default = "default_mid_ewma")]
    pub mid_ewma: Ewma,
    pub in_off: bool,
    /// 当前非交易时段累计有效采样秒数（用于衰减收盘价锚定权重 w_close）
    #[serde(default)]
    pub off_secs: f64,
    pub samples: u64,
    pub rth_secs: f64,
    /// 最近一次正常交易时段内观测到的 Hyperliquid 预言机价（≈收盘预言机价）：非交易时段 LULD 带的基准。随估计器一起落库
    #[serde(default)]
    pub close_ref: Option<f64>,
    #[serde(default)]
    last_ms: Option<i64>,
    #[serde(default)]
    last_sigma_ms: Option<i64>,
    #[serde(default)]
    prev_mids: Option<(f64, f64, i64)>,
}

/// 一次采样的输入（均来自同一时刻的本地簿与上下文）
#[derive(Copy, Clone, Debug)]
pub struct Sample {
    pub now_ms: i64,
    pub mid_a: f64,
    pub mid_b: f64,
    pub oracle_a: f64,
    pub index_b: f64,
    pub rth: bool,
    pub phi_close_plus: Option<f64>,
    pub phi_close_minus: Option<f64>,
}

const MAX_DT_S: f64 = 10.0;

fn default_mid_ewma() -> Ewma {
    Ewma::new(1800.0)
}

impl Estimator {
    pub fn new(p: &Params) -> Self {
        Self {
            a_hat: Ewma::new(p.hl_a_s),
            pi_fast: Ewma::new(p.hl_pi_fast_s),
            pi_slow: Ewma::new(p.hl_pi_slow_s),
            var_x: Ewma::seeded(p.hl_sigma_s, 25.0),
            var_ret_a: Ewma::new(600.0),
            var_ret_b: Ewma::new(600.0),
            phi_close_plus: Ewma::new(p.hl_phi_s),
            phi_close_minus: Ewma::new(p.hl_phi_s),
            mu: 0.0,
            mu_close: None,
            off_ewma: Ewma::new(p.hl_off_s),
            mid_ewma: Ewma::new(p.hl_pi_fast_s),
            in_off: false,
            off_secs: 0.0,
            samples: 0,
            rth_secs: 0.0,
            close_ref: None,
            last_ms: None,
            last_sigma_ms: None,
            prev_mids: None,
        }
    }

    pub fn sigma_x(&self, p: &Params) -> f64 {
        self.var_x.v.max(0.0).sqrt().max(p.sigma_floor_bp)
    }
    /// 两边 1 秒收益率标准差的较大者（bp）
    pub fn sigma_1s(&self) -> f64 {
        self.var_ret_a.get_or(0.0).max(self.var_ret_b.get_or(0.0)).max(0.0).sqrt()
    }
    pub fn warmed(&self, p: &Params) -> bool {
        self.samples >= p.warmup_samples && self.rth_secs >= p.warmup_rth_secs
    }
    pub fn a_hat_v(&self) -> f64 {
        self.a_hat.get_or(0.0)
    }

    pub fn sample(&mut self, s: Sample, p: &Params) {
        let dt = match self.last_ms {
            Some(l) => ((s.now_ms - l) as f64 / 1000.0).clamp(0.0, MAX_DT_S),
            None => 1.0,
        };
        self.last_ms = Some(s.now_ms);
        let x = bp_ln(s.mid_a, s.mid_b);

        // 1 秒收益率波动（任何时段都更新）
        if let Some((pa, pb, t0)) = self.prev_mids {
            let gap = (s.now_ms - t0) as f64 / 1000.0;
            if (0.5..=3.0).contains(&gap) {
                let (ra, rb) = (bp_ln(s.mid_a, pa) / gap.sqrt(), bp_ln(s.mid_b, pb) / gap.sqrt());
                self.var_ret_a.update(ra * ra, gap);
                self.var_ret_b.update(rb * rb, gap);
            }
        }
        self.prev_mids = Some((s.mid_a, s.mid_b, s.now_ms));

        if let Some(v) = s.phi_close_plus {
            self.phi_close_plus.update(v, dt);
        }
        if let Some(v) = s.phi_close_minus {
            self.phi_close_minus.update(v, dt);
        }

        let sig = self.sigma_x(p);
        // 持续追踪纯中间价价差 EWMA（带与盘外一致的插针截断），用于护栏预言机结构性偏移
        let cx_mid = if self.mid_ewma.init {
            x.clamp(self.mid_ewma.v - p.clip_sigma * sig, self.mid_ewma.v + p.clip_sigma * sig)
        } else {
            x
        };
        self.mid_ewma.update(cx_mid, dt);
        if s.rth {
            self.in_off = false;
            self.off_secs = 0.0;
            let a = bp_ln(s.oracle_a, s.index_b);
            let pi = bp_ln(s.mid_a, s.oracle_a) - bp_ln(s.mid_b, s.index_b);
            let clip = |v: f64, c: &Ewma| if c.init { v.clamp(c.v - p.clip_sigma * sig, c.v + p.clip_sigma * sig) } else { v };
            let (ca, cf, cs) = (clip(a, &self.a_hat), clip(pi, &self.pi_fast), clip(pi, &self.pi_slow));
            self.a_hat.update(ca, dt);
            self.pi_fast.update(cf, dt);
            self.pi_slow.update(cs, dt);
            self.mu = self.a_hat.v + self.pi_slow.v + p.rho * (self.pi_fast.v - self.pi_slow.v);
            self.samples += 1;
            self.rth_secs += dt;
        } else {
            if !self.in_off {
                self.in_off = true;
                self.off_secs = 0.0;
                self.mu_close = if self.samples > 0 { Some(self.mu) } else { None };
                self.off_ewma = Ewma::new(p.hl_off_s);
                if let Some(c) = self.mu_close {
                    self.off_ewma = Ewma::seeded(p.hl_off_s, c);
                }
            }
            let cx = if self.off_ewma.init { x.clamp(self.off_ewma.v - p.clip_sigma * sig, self.off_ewma.v + p.clip_sigma * sig) } else { x };
            self.off_ewma.update(cx, dt);
            self.off_secs += dt;
            // 收盘锚定权重按盘外半衰期指数衰减，避免盘后/周末发生结构性偏移时 μ 永久卡在一半
            let w = p.w_close * 0.5_f64.powf(self.off_secs / p.hl_off_s.max(1.0));
            self.mu = match self.mu_close {
                Some(c) => w * c + (1.0 - w) * self.off_ewma.v,
                None => self.off_ewma.v,
            };
        }

        // 预言机 vs 纯中间价偏离护栏：当 |μ − mid_ewma| 超过上限时，将 μ 夹紧在 mid_ewma ± oracle_div_max_bp 内
        if p.oracle_div_max_bp > 0.0 && self.mid_ewma.init {
            let diff = self.mu - self.mid_ewma.v;
            if diff.abs() > p.oracle_div_max_bp {
                self.mu = self.mid_ewma.v + diff.clamp(-p.oracle_div_max_bp, p.oracle_div_max_bp);
            }
        }

        // σ_x：每分钟取一次截断后的 (x − μ)²，避免单次极端插针把 σ_x 与止损线瞬间拉爆
        let due = self.last_sigma_ms.map_or(true, |t| s.now_ms - t >= 60_000);
        if due {
            let cap = p.clip_sigma * sig;
            let dc = (x - self.mu).clamp(-cap, cap);
            self.var_x.update(dc * dc, 60.0);
            self.last_sigma_ms = Some(s.now_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(now_ms: i64, mid_a: f64, mid_b: f64, oracle_a: f64, index_b: f64, rth: bool) -> Sample {
        Sample { now_ms, mid_a, mid_b, oracle_a, index_b, rth, phi_close_plus: None, phi_close_minus: None }
    }

    #[test]
    fn mu_tracks_structural_offset() {
        // A 的中间价恒比 B 高 10bp，且预言机基差为 0：μ 应收敛到约 10bp（premium 差的慢均值）
        let p = Params::default();
        let mut e = Estimator::new(&p);
        let mid_b = 100.0;
        let mid_a = mid_b * (10.0f64 / 1e4).exp();
        for i in 0..3600 {
            e.sample(s(i * 1000, mid_a, mid_b, mid_b, mid_b, true), &p);
        }
        assert!((e.mu - 10.0).abs() < 0.05, "mu={}", e.mu);
        assert!(!e.warmed(&p) || e.samples >= 1000);
        assert!(e.warmed(&p));
    }

    #[test]
    fn spike_is_clipped() {
        let p = Params::default();
        let mut e = Estimator::new(&p);
        for i in 0..600 {
            e.sample(s(i * 1000, 100.0, 100.0, 100.0, 100.0, true), &p);
        }
        let before = e.mu;
        // 一个 +500bp 的插针
        e.sample(s(600_000, 105.0, 100.0, 105.0, 100.0, true), &p);
        assert!((e.mu - before).abs() < 4.0 * e.sigma_x(&p) * 1.0 + 1.0, "mu jumped to {}", e.mu);
    }

    #[test]
    fn off_hours_blends_close_and_ewma_and_decays_anchor() {
        let p = Params::default();
        let mut e = Estimator::new(&p);
        for i in 0..2000 {
            e.sample(s(i * 1000, 100.0, 100.0, 100.0, 100.0, true), &p);
        }
        assert!(e.mu.abs() < 1e-6);
        // 进入盘后：x 稳定在 +15bp；前期受收盘权重牵引，经过多个半衰期后锚定衰减，μ 最终收敛接近新结构均值 +15bp
        let mid_a = 100.0 * (15.0f64 / 1e4).exp();
        for i in 0..3600 {
            e.sample(s(3_000_000 + i * 1000, mid_a, 100.0, 100.0, 100.0, false), &p);
        }
        assert!(e.mu > 0.5 && e.mu < 10.0, "盘后初期仍平滑过渡: mu={}", e.mu);
        for i in 3600..(4 * 3600 * 6) {
            e.sample(s(3_000_000 + i * 1000, mid_a, 100.0, 100.0, 100.0, false), &p);
        }
        assert!(e.mu > 14.0 && e.mu <= 15.1, "长时间盘后偏移应充分跟踪，不再卡在一半: mu={}", e.mu);
        assert!(e.mu_close.unwrap().abs() < 1e-6);
    }

    #[test]
    fn var_x_clips_single_flash_spike() {
        let p = Params::default();
        let mut e = Estimator::new(&p);
        for i in 0..3600 {
            e.sample(s(i * 1000, 100.0, 100.0, 100.0, 100.0, true), &p);
        }
        let before = e.sigma_x(&p);
        // 单次 +500bp 极端插针不应把 σ_x 瞬间拉爆
        e.sample(s(3_660_000, 105.0, 100.0, 100.0, 100.0, true), &p);
        let after = e.sigma_x(&p);
        assert!(after < before * 2.5, "before={before}, after={after}");
    }

    #[test]
    fn sigma_floor_and_state_roundtrip() {
        let p = Params::default();
        let mut e = Estimator::new(&p);
        for i in 0..400 {
            e.sample(s(i * 1000, 100.0, 100.0, 100.0, 100.0, true), &p);
        }
        assert!(e.sigma_x(&p) >= p.sigma_floor_bp);
        let j = serde_json::to_string(&e).unwrap();
        let back: Estimator = serde_json::from_str(&j).unwrap();
        assert_eq!(back.samples, e.samples);
        assert!((back.mu - e.mu).abs() < 1e-12);
    }

    #[test]
    fn oracle_div_guard_clamps_mu_toward_mid_ewma_and_legacy_state_loads() {
        let mut p = Params::default();
        p.oracle_div_max_bp = 15.0;
        let mut e = Estimator::new(&p);
        // 先稳定在 0bp（mid_a == mid_b == 100），但预言机基差突然跳偏 +30bp
        let oracle_shifted = 100.0 * (30.0f64 / 1e4).exp();
        for i in 0..300 {
            e.sample(s(i * 1000, 100.0, 100.0, 100.0, 100.0, true), &p);
        }
        // 持续出现预言机 +30bp 偏移，而真实盘口 mid 仍保持 100 vs 100（x = 0bp）
        for i in 300..600 {
            e.sample(s(i * 1000, 100.0, 100.0, oracle_shifted, 100.0, true), &p);
        }
        assert!(e.mid_ewma.init && e.mid_ewma.v.abs() < 0.5, "mid_ewma={}", e.mid_ewma.v);
        assert!(
            (e.mu - e.mid_ewma.v).abs() <= p.oracle_div_max_bp + 1e-6,
            "预言机偏移时 μ 应被夹紧在 mid_ewma ± {}bp 内，实际 mu={} mid_ewma={}",
            p.oracle_div_max_bp,
            e.mu,
            e.mid_ewma.v
        );

        // 兼容旧状态 JSON（无 mid_ewma 字段）反序列化
        let mut val = serde_json::to_value(&e).unwrap();
        val.as_object_mut().unwrap().remove("mid_ewma");
        let legacy: Estimator = serde_json::from_value(val).unwrap();
        assert!(!legacy.mid_ewma.init);
    }
}
