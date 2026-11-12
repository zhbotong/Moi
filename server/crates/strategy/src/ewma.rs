//! 按“有效采样时间”计半衰期的 EWMA：休市与断线的空档不计入时间，所以重启恢复状态不会让慢均值突然失忆。

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ewma {
    /// 半衰期（秒，有效采样时间）
    pub half_life_s: f64,
    pub v: f64,
    pub init: bool,
}

impl Ewma {
    pub fn new(half_life_s: f64) -> Self {
        Self { half_life_s, v: 0.0, init: false }
    }
    pub fn seeded(half_life_s: f64, v: f64) -> Self {
        Self { half_life_s, v, init: true }
    }
    /// `dt_s`：距上一次有效采样的时间（调用方负责截断过长的空档）。
    pub fn update(&mut self, x: f64, dt_s: f64) {
        if !self.init {
            self.v = x;
            self.init = true;
            return;
        }
        let a = 1.0 - 0.5f64.powf(dt_s.max(0.0) / self.half_life_s);
        self.v += a * (x - self.v);
    }
    /// 取值，未初始化时返回 `default`
    pub fn get_or(&self, default: f64) -> f64 {
        if self.init {
            self.v
        } else {
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn half_life_semantics() {
        let mut e = Ewma::new(10.0);
        e.update(0.0, 1.0);
        e.update(8.0, 10.0); // 一个半衰期：走一半
        assert!((e.v - 4.0).abs() < 1e-9);
    }
    #[test]
    fn first_sample_initialises() {
        let mut e = Ewma::new(5.0);
        e.update(3.5, 100.0);
        assert_eq!(e.v, 3.5);
    }
}
