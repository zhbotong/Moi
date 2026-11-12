//! moi-accounts：令牌桶（带优先级保留）、nonce 计数器、账户密钥保险库（vault）。

pub mod lane;
pub mod secret;
pub mod vault;

pub use lane::*;
/// Lighter 账户等级（决定每分钟请求额度）。类型定义在 `moi-core`，这里重新导出，
/// 让策略 crate 不必为了一个枚举去依赖 argon2 / chacha20。
pub use moi_core::LighterTier;

use moi_core::trade::Class;

// ---------------------------------------------------------------- 令牌桶

/// 限频令牌桶。`cap` 取官方额度的 80%；对冲/守护可用到底，平仓与撤单为守护保留，开仓与改价最先被丢弃。
#[derive(Clone, Debug)]
pub struct Bucket {
    pub cap: f64,
    tokens: f64,
    rate_per_ms: f64,
    pub reserve_guard: f64,
    pub reserve_close: f64,
    last_ms: i64,
}

impl Bucket {
    /// `official_per_min`：官方每分钟额度；`frac`：安全系数（默认 0.8）
    pub fn new(official_per_min: f64, frac: f64, reserve_guard: f64, reserve_close: f64) -> Self {
        let cap = official_per_min * frac;
        Self { cap, tokens: cap, rate_per_ms: cap / 60_000.0, reserve_guard, reserve_close, last_ms: 0 }
    }
    /// Lighter Standard：60 次/分钟，容量 48，保留守护 8、平仓与撤单 4（2.7.4）
    pub fn lighter_standard() -> Self {
        Self::new(60.0, 0.8, 8.0, 4.0)
    }
    pub fn for_tier(t: LighterTier) -> Self {
        match t {
            LighterTier::Standard => Self::lighter_standard(),
            // Plus 8000 次/分钟、Premium 4000–24000 次/分钟：按下限的 80%，保留量按比例放大
            LighterTier::Plus => Self::new(8000.0, 0.8, 400.0, 200.0),
            LighterTier::Premium => Self::new(4000.0, 0.8, 200.0, 100.0),
        }
    }
    /// Hyperliquid 地址级额度：初始 10,000 次，之后每成交 1 USDC 加 1 次；由 `userRateLimit` 校准
    pub fn hyperliquid_address() -> Self {
        let mut b = Self::new(1200.0, 1.0, 100.0, 50.0);
        b.cap = 10_000.0;
        b.tokens = 10_000.0;
        b
    }
    fn refill(&mut self, now_ms: i64) {
        if self.last_ms == 0 {
            self.last_ms = now_ms;
            return;
        }
        let dt = (now_ms - self.last_ms).max(0) as f64;
        self.tokens = (self.tokens + dt * self.rate_per_ms).min(self.cap);
        self.last_ms = now_ms;
    }
    fn floor(&self, class: Class) -> f64 {
        match class {
            Class::Guard => 0.0,
            Class::Close | Class::Cancel => self.reserve_guard,
            Class::Open | Class::Requote => self.reserve_guard + self.reserve_close,
        }
    }
    pub fn try_take(&mut self, class: Class, n: f64, now_ms: i64) -> bool {
        self.refill(now_ms);
        if self.tokens - n >= self.floor(class) {
            self.tokens -= n;
            true
        } else {
            false
        }
    }
    /// 不扣减，只查看该优先级当前是否放得下 n 个请求
    pub fn can_take(&mut self, class: Class, n: f64, now_ms: i64) -> bool {
        self.refill(now_ms);
        self.tokens - n >= self.floor(class)
    }
    /// 退回令牌（预留后未实际发送）
    pub fn give_back(&mut self, n: f64) {
        self.tokens = (self.tokens + n).min(self.cap);
    }
    pub fn level(&self) -> f64 {
        self.tokens
    }
    pub fn fill_ratio(&self) -> f64 {
        if self.cap <= 0.0 { 0.0 } else { self.tokens / self.cap }
    }
    /// 用交易所返回的真实剩余额度校准
    pub fn set_level(&mut self, tokens: f64) {
        self.tokens = tokens.min(self.cap.max(tokens));
        if tokens > self.cap {
            self.cap = tokens;
        }
    }
}

// ---------------------------------------------------------------- nonce

/// Lighter：每个 `(account_index, api_key_index)` 一个本地递增计数器，启动与失步时用 `nextNonce` 校准。
#[derive(Clone, Debug)]
pub struct LighterNonce {
    next: i64,
}
impl LighterNonce {
    pub fn new(from_exchange: i64) -> Self {
        Self { next: from_exchange }
    }
    pub fn take(&mut self) -> i64 {
        let n = self.next;
        self.next += 1;
        n
    }
    /// 批量交易的 nonce 连续（n + i），返回起点
    pub fn take_n(&mut self, count: i64) -> i64 {
        let n = self.next;
        self.next += count;
        n
    }
    pub fn resync(&mut self, from_exchange: i64) {
        self.next = from_exchange;
    }
    pub fn peek(&self) -> i64 {
        self.next
    }
}

/// Hyperliquid：`nonce = max(now_ms, last + 1)`，每个签名者串行生成。
#[derive(Clone, Debug, Default)]
pub struct HlNonce {
    last: i64,
}
impl HlNonce {
    pub fn next(&mut self, now_ms: i64) -> i64 {
        self.last = now_ms.max(self.last + 1);
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_bucket_priorities() {
        let mut b = Bucket::lighter_standard();
        assert!((b.cap - 48.0).abs() < 1e-9);
        let t = 1_000_000;
        // 开仓只能用到 48 − 12 = 36 之前
        let mut opens = 0;
        while b.try_take(Class::Open, 1.0, t) {
            opens += 1;
        }
        assert_eq!(opens, 36);
        // 平仓/撤单可再用 4 个（保留给守护的 8 个不动）
        let mut closes = 0;
        while b.try_take(Class::Close, 1.0, t) {
            closes += 1;
        }
        assert_eq!(closes, 4);
        // 守护可以用到底
        let mut guards = 0;
        while b.try_take(Class::Guard, 1.0, t) {
            guards += 1;
        }
        assert_eq!(guards, 8);
        assert!(!b.try_take(Class::Guard, 1.0, t));
        // 一分钟后回满（48/分钟）
        assert!(b.try_take(Class::Guard, 1.0, t + 60_000));
        assert!(b.level() > 46.0);
    }

    #[test]
    fn give_back_and_calibrate() {
        let mut b = Bucket::lighter_standard();
        assert!(b.try_take(Class::Open, 2.0, 5));
        b.give_back(2.0);
        assert!((b.level() - 48.0).abs() < 1e-9);
        b.set_level(10.0);
        assert!((b.level() - 10.0).abs() < 1e-9);
    }

    #[test]
    fn nonces() {
        let mut n = LighterNonce::new(100);
        assert_eq!(n.take(), 100);
        assert_eq!(n.take_n(3), 101);
        assert_eq!(n.take(), 104);
        n.resync(50);
        assert_eq!(n.take(), 50);
        let mut h = HlNonce::default();
        assert_eq!(h.next(1000), 1000);
        assert_eq!(h.next(1000), 1001); // 同一毫秒内严格递增
        assert_eq!(h.next(900), 1002); // 时钟回拨也不倒退
        assert_eq!(h.next(2000), 2000);
    }
}
