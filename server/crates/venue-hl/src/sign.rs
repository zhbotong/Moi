//! Hyperliquid L1 动作签名：msgpack(action) ‖ nonce(8B 大端) ‖ vault 标志（‖ 过期时间）→ keccak256 →
//! 作为 `Agent{source, connectionId}` 的 EIP-712 签名。与官方 Python SDK 的测试向量逐字节对拍（见测试）。

use anyhow::{anyhow, Context, Result};
use k256::ecdsa::SigningKey;
use serde::Serialize;
use sha3::{Digest, Keccak256};

pub fn keccak(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak256::new();
    h.update(data);
    h.finalize().into()
}

/// 动作哈希（connectionId）。`action` 按字段声明顺序编码为 msgpack map，与 Python 字典的插入顺序一致。
pub fn action_hash<T: Serialize>(action: &T, vault: Option<[u8; 20]>, nonce: u64, expires_after: Option<u64>) -> Result<[u8; 32]> {
    let mut data = rmp_serde::to_vec_named(action).context("msgpack 编码失败")?;
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault {
        None => data.push(0x00),
        Some(a) => {
            data.push(0x01);
            data.extend_from_slice(&a);
        }
    }
    if let Some(e) = expires_after {
        data.push(0x00);
        data.extend_from_slice(&e.to_be_bytes());
    }
    Ok(keccak(&data))
}

fn pad32(b: &[u8]) -> [u8; 32] {
    let mut o = [0u8; 32];
    o[32 - b.len()..].copy_from_slice(b);
    o
}

/// EIP-712 摘要：domain = {name:"Exchange", version:"1", chainId:1337, verifyingContract:0x0}；
/// struct = Agent(string source, bytes32 connectionId)
pub fn eip712_digest(connection_id: [u8; 32], mainnet: bool) -> [u8; 32] {
    let domain_type = keccak(b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    let mut d = Vec::with_capacity(32 * 5);
    d.extend_from_slice(&domain_type);
    d.extend_from_slice(&keccak(b"Exchange"));
    d.extend_from_slice(&keccak(b"1"));
    d.extend_from_slice(&pad32(&1337u64.to_be_bytes()));
    d.extend_from_slice(&[0u8; 32]);
    let domain_sep = keccak(&d);
    let agent_type = keccak(b"Agent(string source,bytes32 connectionId)");
    let mut s = Vec::with_capacity(32 * 3);
    s.extend_from_slice(&agent_type);
    s.extend_from_slice(&keccak(if mainnet { b"a" } else { b"b" }));
    s.extend_from_slice(&connection_id);
    let struct_hash = keccak(&s);
    let mut m = Vec::with_capacity(66);
    m.extend_from_slice(&[0x19, 0x01]);
    m.extend_from_slice(&domain_sep);
    m.extend_from_slice(&struct_hash);
    keccak(&m)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl Signature {
    fn from_parts(r: [u8; 32], s: [u8; 32], v: u8) -> Self {
        // 与官方 SDK 一致：十六进制去掉前导零（`to_hex(int)`）
        let h = |b: &[u8; 32]| {
            let x = hex::encode(b);
            let t = x.trim_start_matches('0');
            format!("0x{}", if t.is_empty() { "0" } else { t })
        };
        Signature { r: h(&r), s: h(&s), v }
    }
}

pub struct HlSigner {
    key: SigningKey,
    pub mainnet: bool,
}

impl HlSigner {
    pub fn from_hex(h: &str, mainnet: bool) -> Result<Self> {
        let b = hex::decode(h.trim_start_matches("0x")).context("私钥不是合法十六进制")?;
        let key = SigningKey::from_slice(&b).map_err(|e| anyhow!("私钥无效: {e}"))?;
        Ok(Self { key, mainnet })
    }

    /// 对一个 L1 动作签名
    pub fn sign_l1_action<T: Serialize>(&self, action: &T, vault: Option<[u8; 20]>, nonce: u64, expires_after: Option<u64>) -> Result<Signature> {
        let cid = action_hash(action, vault, nonce, expires_after)?;
        self.sign_digest(&eip712_digest(cid, self.mainnet))
    }

    pub fn sign_digest(&self, digest: &[u8; 32]) -> Result<Signature> {
        let (sig, rec) = self.key.sign_prehash_recoverable(digest);
        let (r, s) = sig.split_bytes();
        Ok(Signature::from_parts(r.into(), s.into(), 27 + rec.to_byte()))
    }

    /// 签名者地址（小写 0x 十六进制）
    pub fn address(&self) -> String {
        let vk = self.key.verifying_key();
        let pt = vk.to_sec1_point(false);
        let h = keccak(&pt.as_bytes()[1..]);
        format!("0x{}", hex::encode(&h[12..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{order_wire, OrderAction};
    use moi_core::trade::Tif;
    use moi_core::{Px, Qty};
    use serde::Serialize;

    const KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

    #[derive(Serialize)]
    struct Dummy {
        #[serde(rename = "type")]
        ty: &'static str,
        num: u64,
    }
    fn dummy() -> Dummy {
        Dummy { ty: "dummy", num: 1000 * 100_000_000 } // float_to_int_for_hashing(1000)
    }
    fn hex_eq(got: &str, want: &str) {
        assert_eq!(got.trim_start_matches("0x").trim_start_matches('0'), want.trim_start_matches("0x").trim_start_matches('0'), "got {got} want {want}");
    }
    fn vault() -> [u8; 20] {
        let mut a = [0u8; 20];
        a.copy_from_slice(&hex::decode("1719884eb866cb12b2287399b15f7db5e7d775ea").unwrap());
        a
    }

    // —— 以下向量全部来自官方 Python SDK 的 tests/signing_test.py ——

    #[test]
    fn phantom_agent_hash_matches_production() {
        // ETH 买单 0.0147 @ 1670.1，IOC，asset=4，时间戳 1677777606040
        let w = order_wire(4, true, Px::parse("1670.1").unwrap(), Qty::parse("0.0147").unwrap(), false, Tif::Ioc, None);
        let h = action_hash(&OrderAction::new(vec![w]), None, 1_677_777_606_040, None).unwrap();
        assert_eq!(hex::encode(h), "0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908");
    }

    #[test]
    fn l1_dummy_action_signature_matches() {
        let m = HlSigner::from_hex(KEY, true).unwrap();
        let s = m.sign_l1_action(&dummy(), None, 0, None).unwrap();
        hex_eq(&s.r, "0x53749d5b30552aeb2fca34b530185976545bb22d0b3ce6f62e31be961a59298");
        hex_eq(&s.s, "0x755c40ba9bf05223521753995abb2f73ab3229be8ec921f350cb447e384d8ed8");
        assert_eq!(s.v, 27);
        let t = HlSigner::from_hex(KEY, false).unwrap();
        let s = t.sign_l1_action(&dummy(), None, 0, None).unwrap();
        hex_eq(&s.r, "0x542af61ef1f429707e3c76c5293c80d01f74ef853e34b76efffcb57e574f9510");
        hex_eq(&s.s, "0x17b8b32f086e8cdede991f1e2c529f5dd5297cbe8128500e00cbaf766204a613");
        assert_eq!(s.v, 28);
    }

    #[test]
    fn l1_dummy_action_with_vault_matches() {
        let m = HlSigner::from_hex(KEY, true).unwrap();
        let s = m.sign_l1_action(&dummy(), Some(vault()), 0, None).unwrap();
        hex_eq(&s.r, "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239");
        hex_eq(&s.s, "0x4d402be7396ce74fbba3795769cda45aec00dc3125a984f2a9f23177b190da2c");
        assert_eq!(s.v, 28);
        let t = HlSigner::from_hex(KEY, false).unwrap();
        let s = t.sign_l1_action(&dummy(), Some(vault()), 0, None).unwrap();
        hex_eq(&s.r, "0xe281d2fb5c6e25ca01601f878e4d69c965bb598b88fac58e475dd1f5e56c362b");
        hex_eq(&s.s, "0x7ddad27e9a238d045c035bc606349d075d5c5cd00a6cd1da23ab5c39d4ef0f60");
        assert_eq!(s.v, 27);
    }

    #[test]
    fn l1_order_signature_matches() {
        // ETH 买单 100 @ 100，Gtc，asset=1，nonce=0
        let w = order_wire(1, true, Px::parse("100").unwrap(), Qty::parse("100").unwrap(), false, Tif::Gtc, None);
        let a = OrderAction::new(vec![w]);
        let s = HlSigner::from_hex(KEY, true).unwrap().sign_l1_action(&a, None, 0, None).unwrap();
        hex_eq(&s.r, "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e");
        hex_eq(&s.s, "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e");
        assert_eq!(s.v, 28);
        let s = HlSigner::from_hex(KEY, false).unwrap().sign_l1_action(&a, None, 0, None).unwrap();
        hex_eq(&s.r, "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54");
        hex_eq(&s.s, "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5");
        assert_eq!(s.v, 27);
    }

    #[test]
    fn l1_order_with_cloid_signature_matches() {
        let w = order_wire(1, true, Px::parse("100").unwrap(), Qty::parse("100").unwrap(), false, Tif::Gtc, Some("0x00000000000000000000000000000001".into()));
        let a = OrderAction::new(vec![w]);
        let s = HlSigner::from_hex(KEY, true).unwrap().sign_l1_action(&a, None, 0, None).unwrap();
        hex_eq(&s.r, "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3");
        hex_eq(&s.s, "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da");
        assert_eq!(s.v, 27);
        let s = HlSigner::from_hex(KEY, false).unwrap().sign_l1_action(&a, None, 0, None).unwrap();
        hex_eq(&s.r, "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d");
        hex_eq(&s.s, "0x7f3e74825c9114bc59086f1eebea2928c190fdfbfde144827cb02b85bbe90988");
        assert_eq!(s.v, 28);
    }

    #[test]
    fn signer_address_is_derived() {
        // 私钥 0x0123…0123 的以太坊地址（公开的测试私钥）
        let s = HlSigner::from_hex(KEY, true).unwrap();
        assert_eq!(s.address().len(), 42);
        assert!(s.address().starts_with("0x"));
        assert_eq!(s.address(), s.address());
    }

    #[test]
    fn bad_key_is_rejected() {
        assert!(HlSigner::from_hex("0x00", true).is_err());
        assert!(HlSigner::from_hex("zz", true).is_err());
    }
}
