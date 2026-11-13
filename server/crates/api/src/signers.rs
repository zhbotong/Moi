//! Lighter 签名器的来源。
//!
//! 官方签名库是 Go 编译的共享库，**加载后不能安全卸载**（Go 运行时有自己的线程），
//! 所以整个进程只加载一次，并且故意泄漏（`Box::leak`）来保证永远不会被 `dlclose`。

use moi_venue_lighter::signer::{CreateOrder, FfiSigner, KeyRef, LighterSigner, MockSigner, SignedTx};
use parking_lot::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignerStatus {
    /// 没配置 `lighter_signer_lib`：只能做只读校验
    NotConfigured,
    /// 配置了但加载失败（文件不存在、符号缺失…）
    Missing(String),
    Loaded,
}

pub type SharedSigner = &'static Mutex<dyn LighterSigner>;

pub trait SignerFactory: Send + Sync {
    fn status(&self) -> SignerStatus;
    fn shared(&self) -> Option<SharedSigner>;
    /// 是不是假签名器。**实盘一律拒绝假签名器**：它签出来的东西交易所不会认，而且会让人误以为实盘“能跑”
    fn is_mock(&self) -> bool {
        false
    }
}

/// 把进程里唯一的共享签名器（Go 运行时只能加载一次）借给一条 lane 用：每次调用都先加锁。
/// 注册的 key 按 `(api_key_index, account_index)` 区分，所以不同账户的 key 不会互相覆盖。
pub struct SharedLighterSigner(pub SharedSigner);

impl LighterSigner for SharedLighterSigner {
    fn register_key(&mut self, url: &str, chain_id: u32, key: KeyRef, private_key: &str) -> anyhow::Result<()> {
        self.0.lock().register_key(url, chain_id, key, private_key)
    }
    fn sign_create_order(&mut self, key: KeyRef, o: &CreateOrder, nonce: i64) -> anyhow::Result<SignedTx> {
        self.0.lock().sign_create_order(key, o, nonce)
    }
    fn sign_cancel_order(&mut self, key: KeyRef, market_index: i64, order_index: i64, nonce: i64) -> anyhow::Result<SignedTx> {
        self.0.lock().sign_cancel_order(key, market_index, order_index, nonce)
    }
    fn sign_update_leverage(&mut self, key: KeyRef, market_index: i64, fraction: i32, margin_mode: i32, nonce: i64) -> anyhow::Result<SignedTx> {
        self.0.lock().sign_update_leverage(key, market_index, fraction, margin_mode, nonce)
    }
    fn auth_token(&mut self, key: KeyRef, deadline_unix: i64) -> anyhow::Result<String> {
        self.0.lock().auth_token(key, deadline_unix)
    }
}

pub struct NoSigner;
impl SignerFactory for NoSigner {
    fn status(&self) -> SignerStatus {
        SignerStatus::NotConfigured
    }
    fn shared(&self) -> Option<SharedSigner> {
        None
    }
}

/// 官方 lighter-go 共享库（`libloading`）
pub struct FfiSignerFactory {
    state: Result<SharedSigner, String>,
}

impl FfiSignerFactory {
    /// 加载一次。调用前应当已设置 `GOMAXPROCS=1`（`moid` 在启动时做）。
    pub fn load(path: &str) -> Self {
        // SAFETY: 加载并执行外部二进制。路径来自管理员写的配置文件，建议核对 SHA-256 与源码提交。
        let state = unsafe { FfiSigner::load(path) }
            .map(|s| -> SharedSigner { Box::leak(Box::new(Mutex::new(s))) })
            .map_err(|e| format!("{e:#}"));
        Self { state }
    }
}

impl SignerFactory for FfiSignerFactory {
    fn status(&self) -> SignerStatus {
        match &self.state {
            Ok(_) => SignerStatus::Loaded,
            Err(e) => SignerStatus::Missing(e.clone()),
        }
    }
    fn shared(&self) -> Option<SharedSigner> {
        self.state.as_ref().ok().copied()
    }
}

/// 测试用：确定性的假签名器。**绝不能用于真实交易。**
pub struct MockSignerFactory(SharedSigner);

impl MockSignerFactory {
    pub fn new() -> Self {
        Self(Box::leak(Box::new(Mutex::new(MockSigner::new()))))
    }
}

impl Default for MockSignerFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl SignerFactory for MockSignerFactory {
    fn is_mock(&self) -> bool {
        true
    }
    fn status(&self) -> SignerStatus {
        SignerStatus::Loaded
    }
    fn shared(&self) -> Option<SharedSigner> {
        Some(self.0)
    }
}
