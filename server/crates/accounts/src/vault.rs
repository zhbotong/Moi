//! 密钥保险库（vault）：口令 →（argon2id）→ 主密钥，常驻内存、可清零；
//! 每条机密用 XChaCha20-Poly1305 单独加密，AAD 绑定它所属的账户与槽位，密文不能被挪到别处。
//!
//! 只存交易所的 **agent 私钥 / API 私钥**（都不能提币）；L1 主钱包私钥永远不要放进来。
//! 明文只存在于内存里，用 `zeroize` 清理；`Debug` 一律脱敏。

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

pub const MIN_PASSPHRASE_LEN: usize = 12;
const VERSION: u32 = 1;
const VERIFIER_AAD: &[u8] = b"moi:vault:verifier:v1";
const VERIFIER_PLAINTEXT: &[u8] = b"moi-vault-ok";

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("口令至少 {MIN_PASSPHRASE_LEN} 个字符")]
    PassphraseTooShort,
    /// 口令错误与数据被篡改在 AEAD 层面无法区分，所以合并成同一种错误
    #[error("口令错误或密钥库已损坏")]
    BadPassphraseOrCorrupt,
    #[error("不支持的密钥库版本")]
    UnsupportedVersion,
    #[error("密钥库头部损坏: {0}")]
    BadHeader(String),
    #[error("密钥派生失败: {0}")]
    Kdf(String),
    #[error("系统随机数不可用: {0}")]
    Random(String),
    #[error("加密失败")]
    Encrypt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl Default for KdfParams {
    /// 64 MiB、3 轮、单线程（同 Top 的密钥库）
    fn default() -> Self {
        Self { m_kib: 64 * 1024, t: 3, p: 1 }
    }
}

/// 一段密文：24 字节随机数 + 密文（含认证标签）
#[derive(Clone, PartialEq, Eq)]
pub struct Sealed {
    pub nonce: [u8; 24],
    pub ct: Vec<u8>,
}

impl std::fmt::Debug for Sealed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealed").field("ct_len", &self.ct.len()).finish()
    }
}

/// 存在数据库里的保险库头部：KDF 参数、盐，以及一段用主密钥加密的固定明文（用来判断口令对不对）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultHeader {
    pub version: u32,
    pub kdf: String,
    #[serde(flatten)]
    pub params: KdfParams,
    pub salt: String,
    pub verifier_nonce: String,
    pub verifier_ct: String,
}

/// 主密钥。离开作用域或被 `lock` 时清零。
pub struct MasterKey(Zeroizing<[u8; 32]>);

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

fn random<const N: usize>() -> Result<[u8; N], VaultError> {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).map_err(|e| VaultError::Random(e.to_string()))?;
    Ok(b)
}

fn derive(passphrase: &str, salt: &[u8], p: KdfParams) -> Result<MasterKey, VaultError> {
    // 头部来自本地数据库，但仍限制一下上限，避免被改坏后吃光内存
    if p.m_kib > 1024 * 1024 || p.t == 0 || p.t > 64 || p.p == 0 || p.p > 16 {
        return Err(VaultError::BadHeader("KDF 参数超出范围".into()));
    }
    let params = Params::new(p.m_kib, p.t, p.p, Some(32)).map_err(|e| VaultError::Kdf(e.to_string()))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| VaultError::Kdf(e.to_string()))?;
    Ok(MasterKey(key))
}

impl MasterKey {
    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(self.0.as_ref().into())
    }

    /// 加密一条机密。`aad` 必须在解密时原样给出（例如 `moi:v1:{account_id}:{slot}`）。
    pub fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<Sealed, VaultError> {
        let nonce = random::<24>()?;
        let ct = self.cipher().encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad }).map_err(|_| VaultError::Encrypt)?;
        Ok(Sealed { nonce, ct })
    }

    /// 解密。AAD 不符、密文被改、主密钥不对都返回同一种错误。
    pub fn open(&self, aad: &[u8], sealed: &Sealed) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        self.cipher()
            .decrypt(XNonce::from_slice(&sealed.nonce), Payload { msg: &sealed.ct, aad })
            .map(Zeroizing::new)
            .map_err(|_| VaultError::BadPassphraseOrCorrupt)
    }

    /// 解密成 UTF-8 文本（私钥都是十六进制文本）
    pub fn open_string(&self, aad: &[u8], sealed: &Sealed) -> Result<Zeroizing<String>, VaultError> {
        let mut raw = self.open(aad, sealed)?;
        let s = String::from_utf8(std::mem::take(&mut *raw)).map_err(|e| {
            let mut b = e.into_bytes();
            b.zeroize();
            VaultError::BadPassphraseOrCorrupt
        })?;
        Ok(Zeroizing::new(s))
    }
}

fn check_passphrase(passphrase: &str) -> Result<(), VaultError> {
    if passphrase.chars().count() < MIN_PASSPHRASE_LEN {
        return Err(VaultError::PassphraseTooShort);
    }
    Ok(())
}

impl VaultHeader {
    /// 首次初始化：生成盐、派生主密钥、写入校验块。
    pub fn create(passphrase: &str) -> Result<(Self, MasterKey), VaultError> {
        Self::create_with(passphrase, KdfParams::default())
    }

    pub fn create_with(passphrase: &str, params: KdfParams) -> Result<(Self, MasterKey), VaultError> {
        check_passphrase(passphrase)?;
        let salt = random::<16>()?;
        let key = derive(passphrase, &salt, params)?;
        let v = key.seal(VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let header = Self {
            version: VERSION,
            kdf: "argon2id".into(),
            params,
            salt: hex::encode(salt),
            verifier_nonce: hex::encode(v.nonce),
            verifier_ct: hex::encode(v.ct),
        };
        Ok((header, key))
    }

    /// 用口令解锁。口令错误返回 `BadPassphraseOrCorrupt`。
    pub fn unlock(&self, passphrase: &str) -> Result<MasterKey, VaultError> {
        if self.version != VERSION || self.kdf != "argon2id" {
            return Err(VaultError::UnsupportedVersion);
        }
        let bad = |what: &str| VaultError::BadHeader(what.into());
        let salt = hex::decode(&self.salt).map_err(|_| bad("salt"))?;
        let nonce: [u8; 24] = hex::decode(&self.verifier_nonce).map_err(|_| bad("verifier_nonce"))?.try_into().map_err(|_| bad("verifier_nonce"))?;
        let ct = hex::decode(&self.verifier_ct).map_err(|_| bad("verifier_ct"))?;
        let key = derive(passphrase, &salt, self.params)?;
        let pt = key.open(VERIFIER_AAD, &Sealed { nonce, ct })?;
        if pt.as_slice() != VERIFIER_PLAINTEXT {
            return Err(VaultError::BadPassphraseOrCorrupt);
        }
        Ok(key)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("header 可序列化")
    }

    pub fn from_json(s: &str) -> Result<Self, VaultError> {
        serde_json::from_str(s).map_err(|e| VaultError::BadHeader(e.to_string()))
    }
}

/// 机密的指纹：`keccak256("moi:fp:v1:" + 机密)` 的前 4 字节（8 位十六进制）。
/// 只用来让人分辨"是不是同一把密钥"，信息量太小，无法还原密钥。
pub fn fingerprint(secret: &str) -> String {
    use sha3::{Digest, Keccak256};
    let mut h = Keccak256::new();
    h.update(b"moi:fp:v1:");
    h.update(secret.as_bytes());
    hex::encode(&h.finalize()[..4])
}

/// 机密槽位的 AAD：把密文绑定到具体账户与槽位。
pub fn secret_aad(account_id: i64, slot: &str) -> Vec<u8> {
    format!("moi:v1:{account_id}:{slot}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试里用小参数，避免每个用例都跑 64 MiB 的 argon2
    const FAST: KdfParams = KdfParams { m_kib: 64, t: 1, p: 1 };
    const PASS: &str = "a very long passphrase";

    #[test]
    fn roundtrip_wrong_passphrase_and_tamper() {
        let (h, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        let aad = secret_aad(7, "agent");
        let sealed = key.seal(&aad, b"0xabc123").unwrap();
        // 同一口令重新解锁得到同一把主密钥
        let key2 = h.unlock(PASS).unwrap();
        assert_eq!(&*key2.open_string(&aad, &sealed).unwrap(), "0xabc123");
        // 错口令
        assert!(matches!(h.unlock("a very long passphrasX"), Err(VaultError::BadPassphraseOrCorrupt)));
        // 篡改密文
        let mut bad = sealed.clone();
        *bad.ct.last_mut().unwrap() ^= 1;
        assert!(key.open(&aad, &bad).is_err());
        // 篡改校验块
        let mut h2 = h.clone();
        let mut ct = hex::decode(&h2.verifier_ct).unwrap();
        ct[0] ^= 1;
        h2.verifier_ct = hex::encode(ct);
        assert!(h2.unlock(PASS).is_err());
    }

    #[test]
    fn aad_binds_ciphertext_to_account_and_slot() {
        let (_, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        let sealed = key.seal(&secret_aad(1, "agent"), b"secret").unwrap();
        assert!(key.open(&secret_aad(1, "agent"), &sealed).is_ok());
        assert!(key.open(&secret_aad(2, "agent"), &sealed).is_err(), "密文不能挪到别的账户");
        assert!(key.open(&secret_aad(1, "api:4"), &sealed).is_err(), "密文不能挪到别的槽位");
    }

    #[test]
    fn short_passphrase_rejected_and_ciphertext_is_opaque() {
        assert!(matches!(VaultHeader::create_with("short", FAST), Err(VaultError::PassphraseTooShort)));
        let (h, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        let s1 = key.seal(b"x", b"deadbeefdeadbeef").unwrap();
        let s2 = key.seal(b"x", b"deadbeefdeadbeef").unwrap();
        assert_ne!(s1.nonce, s2.nonce, "每次加密随机数不同");
        assert_ne!(s1.ct, s2.ct);
        assert!(!hex::encode(&s1.ct).contains("deadbeef"));
        // 两次初始化的盐不同
        let (h2, _) = VaultHeader::create_with(PASS, FAST).unwrap();
        assert_ne!(h.salt, h2.salt);
    }

    #[test]
    fn header_json_roundtrip_and_param_limits() {
        let (h, _) = VaultHeader::create_with(PASS, FAST).unwrap();
        let back = VaultHeader::from_json(&h.to_json()).unwrap();
        assert_eq!(back, h);
        assert!(back.unlock(PASS).is_ok());
        let mut evil = h.clone();
        evil.params.m_kib = u32::MAX;
        assert!(matches!(evil.unlock(PASS), Err(VaultError::BadHeader(_))));
        let mut v2 = h;
        v2.version = 99;
        assert!(matches!(v2.unlock(PASS), Err(VaultError::UnsupportedVersion)));
    }

    #[test]
    fn fingerprint_is_short_stable_and_distinct() {
        assert_eq!(fingerprint("abc"), fingerprint("abc"));
        assert_ne!(fingerprint("abc"), fingerprint("abd"));
        assert_eq!(fingerprint("abc").len(), 8);
    }

    #[test]
    fn debug_never_prints_secrets() {
        let (h, key) = VaultHeader::create_with(PASS, FAST).unwrap();
        let sealed = key.seal(b"x", b"abc123secret").unwrap();
        let d = format!("{key:?} {sealed:?}");
        assert!(d.contains("redacted") && !d.contains("abc123secret"));
        let _ = h;
    }
}
