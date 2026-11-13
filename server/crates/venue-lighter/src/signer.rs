//! Lighter 签名抽象（D8）：`LighterSigner` trait + 两个实现。
//!
//! - `FfiSigner`：用 `libloading` 加载官方 `lighter-go` 的共享库（Apache-2.0，按其 justfile 自行构建）。
//!   与官方行为完全一致；代价是进程里多一个 Go 运行时（建议设置 `GOMAXPROCS=1`）。
//! - `MockSigner`：确定性的假签名，给测试与模拟用，**绝不能用于真实交易**。
//!
//! 纯 Rust 的 `NativeSigner`（Poseidon2 + ECgFp5 Schnorr）尚未实现：必须与官方逐字节一致才有意义，
//! 需要官方实现生成的向量来对拍，见设计文档 3.4。

use anyhow::{anyhow, bail, Context, Result};
use std::ffi::{c_char, c_int, c_longlong, CStr, CString};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyRef {
    pub api_key_index: u8,
    pub account_index: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateOrder {
    pub market_index: i64,
    pub client_order_index: i64,
    /// 数量 × 10^size_decimals
    pub base_amount: i64,
    /// 价格 × 10^price_decimals
    pub price: u32,
    pub is_ask: bool,
    /// 0 限价 / 1 市价
    pub order_type: u8,
    /// 0 IOC / 1 GTT / 2 post-only
    pub time_in_force: u8,
    pub reduce_only: bool,
    pub trigger_price: u32,
    /// 毫秒时间戳；IOC 用 0
    pub order_expiry: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SignedTx {
    pub tx_type: u8,
    /// 已签名的交易体（JSON 文本）
    pub tx_info: String,
    pub tx_hash: String,
}

/// 交易类型编号（与官方 `signer_client.py` 一致）
pub const TX_CREATE_ORDER: u8 = 14;
pub const TX_CANCEL_ORDER: u8 = 15;
pub const TX_UPDATE_LEVERAGE: u8 = 20;

pub trait LighterSigner: Send + Sync {
    /// 注册一个 API key（私钥只在这里进入签名器）
    fn register_key(&mut self, url: &str, chain_id: u32, key: KeyRef, private_key: &str) -> Result<()>;
    fn sign_create_order(&mut self, key: KeyRef, o: &CreateOrder, nonce: i64) -> Result<SignedTx>;
    fn sign_cancel_order(&mut self, key: KeyRef, market_index: i64, order_index: i64, nonce: i64) -> Result<SignedTx>;
    fn sign_update_leverage(&mut self, key: KeyRef, market_index: i64, fraction: i32, margin_mode: i32, nonce: i64) -> Result<SignedTx>;
    /// 鉴权令牌（WS 私有频道与 REST 的 `Authorization`），`deadline_unix` 为秒级过期时间
    fn auth_token(&mut self, key: KeyRef, deadline_unix: i64) -> Result<String>;
}

// ---------------------------------------------------------------- 假签名（测试用）

#[derive(Default)]
pub struct MockSigner {
    keys: std::collections::HashSet<(u8, i64)>,
}

impl MockSigner {
    pub fn new() -> Self {
        Self::default()
    }
    fn check(&self, key: KeyRef) -> Result<()> {
        if self.keys.contains(&(key.api_key_index, key.account_index)) {
            Ok(())
        } else {
            bail!("key {}:{} 未注册", key.account_index, key.api_key_index)
        }
    }
}

impl LighterSigner for MockSigner {
    fn register_key(&mut self, _url: &str, _chain_id: u32, key: KeyRef, private_key: &str) -> Result<()> {
        if private_key.is_empty() {
            bail!("空私钥");
        }
        self.keys.insert((key.api_key_index, key.account_index));
        Ok(())
    }
    fn sign_create_order(&mut self, key: KeyRef, o: &CreateOrder, nonce: i64) -> Result<SignedTx> {
        self.check(key)?;
        let info = serde_json::json!({
            "AccountIndex": key.account_index, "ApiKeyIndex": key.api_key_index, "MarketIndex": o.market_index,
            "ClientOrderIndex": o.client_order_index, "BaseAmount": o.base_amount, "Price": o.price,
            "IsAsk": o.is_ask as u8, "Type": o.order_type, "TimeInForce": o.time_in_force,
            "ReduceOnly": o.reduce_only as u8, "TriggerPrice": o.trigger_price, "OrderExpiry": o.order_expiry,
            "Nonce": nonce, "Sig": "MOCK-NOT-A-REAL-SIGNATURE"
        });
        Ok(SignedTx { tx_type: TX_CREATE_ORDER, tx_info: info.to_string(), tx_hash: format!("mock-{}-{}", key.api_key_index, nonce) })
    }
    fn sign_cancel_order(&mut self, key: KeyRef, market_index: i64, order_index: i64, nonce: i64) -> Result<SignedTx> {
        self.check(key)?;
        let info = serde_json::json!({"MarketIndex": market_index, "Index": order_index, "Nonce": nonce, "Sig": "MOCK-NOT-A-REAL-SIGNATURE"});
        Ok(SignedTx { tx_type: TX_CANCEL_ORDER, tx_info: info.to_string(), tx_hash: format!("mock-c-{}-{}", key.api_key_index, nonce) })
    }
    fn sign_update_leverage(&mut self, key: KeyRef, market_index: i64, fraction: i32, margin_mode: i32, nonce: i64) -> Result<SignedTx> {
        self.check(key)?;
        let info = serde_json::json!({"MarketIndex": market_index, "Fraction": fraction, "MarginMode": margin_mode, "Nonce": nonce, "Sig": "MOCK-NOT-A-REAL-SIGNATURE"});
        Ok(SignedTx { tx_type: TX_UPDATE_LEVERAGE, tx_info: info.to_string(), tx_hash: format!("mock-l-{}-{nonce}", key.api_key_index) })
    }
    fn auth_token(&mut self, key: KeyRef, deadline_unix: i64) -> Result<String> {
        self.check(key)?;
        Ok(format!("{deadline_unix}:{}:{}:mock", key.account_index, key.api_key_index))
    }
}

// ---------------------------------------------------------------- FFI：官方 lighter-go 共享库

#[repr(C)]
struct SignedTxResponse {
    tx_type: u8,
    tx_info: *mut c_char,
    tx_hash: *mut c_char,
    message_to_sign: *mut c_char,
    err: *mut c_char,
}
#[repr(C)]
struct StrOrErr {
    str_: *mut c_char,
    err: *mut c_char,
}

type FnCreateClient = unsafe extern "C" fn(*const c_char, *const c_char, c_int, c_int, c_longlong) -> *mut c_char;
type FnSignCreateOrder = unsafe extern "C" fn(
    c_longlong, c_longlong, c_longlong, c_int, c_int, c_int, c_int, c_int, c_int, c_longlong, // market, coi, base, price, is_ask, type, tif, reduce_only, trigger, expiry
    c_longlong, c_int, c_int, u8, u8, u8, c_longlong, c_int, c_longlong,                     // integrator*3, self-trade*2, skip_nonce, nonce, api_key_index, account_index
) -> SignedTxResponse;
type FnSignCancelOrder = unsafe extern "C" fn(c_longlong, c_longlong, u8, c_longlong, c_int, c_longlong) -> SignedTxResponse;
type FnSignUpdateLeverage = unsafe extern "C" fn(c_longlong, c_int, c_int, u8, c_longlong, c_int, c_longlong) -> SignedTxResponse;
type FnCreateAuthToken = unsafe extern "C" fn(c_longlong, c_int, c_longlong) -> StrOrErr;
#[repr(C)]
struct ApiKeyResponse {
    private_key: *mut c_char,
    public_key: *mut c_char,
    err: *mut c_char,
}
type FnGenerateApiKey = unsafe extern "C" fn() -> ApiKeyResponse;
type FnFree = unsafe extern "C" fn(*mut std::ffi::c_void);

pub struct FfiSigner {
    _lib: libloading::Library,
    create_client: FnCreateClient,
    sign_create_order: FnSignCreateOrder,
    sign_cancel_order: FnSignCancelOrder,
    sign_update_leverage: FnSignUpdateLeverage,
    create_auth_token: FnCreateAuthToken,
    generate_api_key: FnGenerateApiKey,
    free: FnFree,
}

impl FfiSigner {
    /// 加载共享库（路径通常是 `lighter-signer-linux.so`）。调用前请设置环境变量 `GOMAXPROCS=1`。
    ///
    /// # Safety
    /// 加载并执行外部二进制：调用者须确认文件来自可信构建（建议核对其 SHA-256 与源码提交）。
    pub unsafe fn load(path: &str) -> Result<Self> {
        let lib = libloading::Library::new(path).with_context(|| format!("加载签名库 {path} 失败"))?;
        let create_client = *lib.get::<FnCreateClient>(b"CreateClient\0").context("缺少符号 CreateClient")?;
        let sign_create_order = *lib.get::<FnSignCreateOrder>(b"SignCreateOrder\0").context("缺少符号 SignCreateOrder")?;
        let sign_cancel_order = *lib.get::<FnSignCancelOrder>(b"SignCancelOrder\0").context("缺少符号 SignCancelOrder")?;
        let sign_update_leverage = *lib.get::<FnSignUpdateLeverage>(b"SignUpdateLeverage\0").context("缺少符号 SignUpdateLeverage")?;
        let create_auth_token = *lib.get::<FnCreateAuthToken>(b"CreateAuthToken\0").context("缺少符号 CreateAuthToken")?;
        let generate_api_key = *lib.get::<FnGenerateApiKey>(b"GenerateAPIKey\0").context("缺少符号 GenerateAPIKey")?;
        let free = *lib.get::<FnFree>(b"Free\0").context("缺少符号 Free")?;
        Ok(Self { _lib: lib, create_client, sign_create_order, sign_cancel_order, sign_update_leverage, create_auth_token, generate_api_key, free })
    }

    /// 生成一对新的 API 密钥（私钥, 公钥），十六进制。公钥需要用 L1 签名的 `ChangePubKey` 注册到账户上才能下单。
    pub fn generate_api_key(&self) -> Result<(String, String)> {
        unsafe {
            let r = (self.generate_api_key)();
            let (err, sk, pk) = (self.take_str(r.err), self.take_str(r.private_key), self.take_str(r.public_key));
            if let Some(e) = err {
                bail!("GenerateAPIKey 失败: {e}");
            }
            Ok((sk.ok_or_else(|| anyhow!("空私钥"))?, pk.ok_or_else(|| anyhow!("空公钥"))?))
        }
    }

    unsafe fn take_str(&self, p: *mut c_char) -> Option<String> {
        if p.is_null() {
            return None;
        }
        let s = CStr::from_ptr(p).to_string_lossy().into_owned();
        (self.free)(p as *mut std::ffi::c_void);
        Some(s)
    }

    unsafe fn convert(&self, r: SignedTxResponse) -> Result<SignedTx> {
        let err = self.take_str(r.err);
        let info = self.take_str(r.tx_info);
        let hash = self.take_str(r.tx_hash);
        let _ = self.take_str(r.message_to_sign);
        if let Some(e) = err {
            bail!("签名失败: {e}");
        }
        Ok(SignedTx { tx_type: r.tx_type, tx_info: info.ok_or_else(|| anyhow!("签名结果缺少 tx_info"))?, tx_hash: hash.unwrap_or_default() })
    }
}

impl LighterSigner for FfiSigner {
    fn register_key(&mut self, url: &str, chain_id: u32, key: KeyRef, private_key: &str) -> Result<()> {
        let (u, k) = (CString::new(url)?, CString::new(private_key)?);
        unsafe {
            let e = (self.create_client)(u.as_ptr(), k.as_ptr(), chain_id as c_int, key.api_key_index as c_int, key.account_index);
            if let Some(msg) = self.take_str(e) {
                bail!("CreateClient 失败: {msg}");
            }
        }
        Ok(())
    }

    fn sign_create_order(&mut self, key: KeyRef, o: &CreateOrder, nonce: i64) -> Result<SignedTx> {
        unsafe {
            let r = (self.sign_create_order)(
                o.market_index, o.client_order_index, o.base_amount, o.price as c_int, o.is_ask as c_int, o.order_type as c_int,
                o.time_in_force as c_int, o.reduce_only as c_int, o.trigger_price as c_int, o.order_expiry,
                0, 0, 0, 0, 0, 0, nonce, key.api_key_index as c_int, key.account_index,
            );
            self.convert(r)
        }
    }

    fn sign_cancel_order(&mut self, key: KeyRef, market_index: i64, order_index: i64, nonce: i64) -> Result<SignedTx> {
        unsafe {
            let r = (self.sign_cancel_order)(market_index, order_index, 0, nonce, key.api_key_index as c_int, key.account_index);
            self.convert(r)
        }
    }
    fn sign_update_leverage(&mut self, key: KeyRef, market_index: i64, fraction: i32, margin_mode: i32, nonce: i64) -> Result<SignedTx> {
        unsafe { self.convert((self.sign_update_leverage)(market_index, fraction, margin_mode, 0, nonce, key.api_key_index as c_int, key.account_index)) }
    }

    fn auth_token(&mut self, key: KeyRef, deadline_unix: i64) -> Result<String> {
        unsafe {
            let r = (self.create_auth_token)(deadline_unix, key.api_key_index as c_int, key.account_index);
            let err = self.take_str(r.err);
            let s = self.take_str(r.str_);
            if let Some(e) = err {
                bail!("CreateAuthToken 失败: {e}");
            }
            s.ok_or_else(|| anyhow!("空的鉴权令牌"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> KeyRef {
        KeyRef { api_key_index: 5, account_index: 42 }
    }
    fn order() -> CreateOrder {
        CreateOrder { market_index: 15, client_order_index: 123, base_amount: 26_660, price: 18_752, is_ask: false, order_type: 0, time_in_force: 0, reduce_only: false, trigger_price: 0, order_expiry: 0 }
    }

    #[test]
    fn mock_requires_registration_and_is_deterministic() {
        let mut s = MockSigner::new();
        assert!(s.sign_create_order(key(), &order(), 1).is_err());
        s.register_key("u", 466324, key(), "priv").unwrap();
        let a = s.sign_create_order(key(), &order(), 7).unwrap();
        let b = s.sign_create_order(key(), &order(), 7).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.tx_type, TX_CREATE_ORDER);
        let v: serde_json::Value = serde_json::from_str(&a.tx_info).unwrap();
        assert_eq!(v["ClientOrderIndex"], 123);
        assert_eq!(v["Nonce"], 7);
        let lev = s.sign_update_leverage(key(), 15, 2_000, 0, 8).unwrap();
        assert_eq!(lev.tx_type, TX_UPDATE_LEVERAGE);
        let l: serde_json::Value = serde_json::from_str(&lev.tx_info).unwrap();
        assert_eq!((l["MarketIndex"].as_i64(), l["Fraction"].as_i64(), l["MarginMode"].as_i64()), (Some(15), Some(2_000), Some(0)));
        assert!(s.register_key("u", 1, key(), "").is_err());
        assert!(s.auth_token(key(), 99).unwrap().starts_with("99:42:5:"));
    }

    /// 与官方 lighter-go 共享库做一次签名往返。需要先自己构建共享库并设置环境变量，默认不跑：
    /// `LIGHTER_SIGNER_LIB=/path/to/lighter-signer-linux.so cargo test -p moi-venue-lighter -- --ignored --nocapture`
    #[test]
    #[ignore = "需要 LIGHTER_SIGNER_LIB 指向官方 lighter-go 构建的共享库"]
    fn ffi_roundtrip_with_the_official_library() {
        let path = std::env::var("LIGHTER_SIGNER_LIB").expect("请设置 LIGHTER_SIGNER_LIB");
        std::env::set_var("GOMAXPROCS", "1");
        let mut s = unsafe { FfiSigner::load(&path) }.expect("加载官方签名库");
        let (sk, pk) = s.generate_api_key().expect("生成 API 密钥");
        assert!(!sk.is_empty() && !pk.is_empty() && sk != pk);
        let key = KeyRef { api_key_index: 4, account_index: 7 };
        // 未注册的 key 签名必须失败，而不是产出垃圾
        assert!(s.sign_create_order(key, &order(), 1).is_err());
        s.register_key("http://127.0.0.1:1", 466324, key, &sk).expect("注册 key");
        let a = s.sign_create_order(key, &order(), 100).expect("签名下单");
        assert_eq!(a.tx_type, TX_CREATE_ORDER);
        let v: serde_json::Value = serde_json::from_str(&a.tx_info).expect("tx_info 是 JSON");
        eprintln!("create_order tx_info = {}", a.tx_info);
        let text = a.tx_info.clone();
        // 交易体里能找到我们给的参数（字段名以官方为准，这里只按数值与类型检查）
        for needle in ["26660", "18752", "123"] {
            assert!(text.contains(needle), "tx_info 里应包含 {needle}: {text}");
        }
        assert!(v.is_object() && !a.tx_hash.is_empty());
        // 同一笔交易换 nonce，哈希必须不同
        let b = s.sign_create_order(key, &order(), 101).unwrap();
        assert_ne!(a.tx_hash, b.tx_hash);
        let c = s.sign_cancel_order(key, 15, 777, 102).expect("签名撤单");
        assert_eq!(c.tx_type, TX_CANCEL_ORDER);
        eprintln!("cancel tx_info = {}", c.tx_info);
        let tok = s.auth_token(key, 4_102_444_800).expect("鉴权令牌");
        eprintln!("auth token = {}…", &tok[..tok.len().min(24)]);
        assert!(tok.starts_with("4102444800:7:4:"), "令牌格式：{{到期秒}}:{{账户}}:{{key 下标}}:{{随机}}，实际 {tok}");
        // 非法私钥注册失败
        assert!(s.register_key("http://127.0.0.1:1", 466324, KeyRef { api_key_index: 9, account_index: 7 }, "not-hex").is_err());
        // 签名耗时（设计 3.4：超过 300µs 就要放到专用签名线程）
        let t0 = std::time::Instant::now();
        let n = 500;
        for i in 0..n {
            s.sign_create_order(key, &order(), 1_000 + i).unwrap();
        }
        let us = t0.elapsed().as_micros() as f64 / n as f64;
        eprintln!("官方签名库：下单签名平均 {us:.0}µs / 笔（共 {n} 笔）");
        assert!(us < 5_000.0, "签名太慢：{us}µs");
    }

    #[test]
    fn loading_a_missing_library_is_a_clean_error() {
        let r = unsafe { FfiSigner::load("/nonexistent/lighter-signer.so") };
        assert!(r.is_err());
        assert!(format!("{:#}", r.err().unwrap()).contains("加载签名库"));
    }
}
