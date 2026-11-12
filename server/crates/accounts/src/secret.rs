//! “进入实盘”口令的哈希（配置文件 `live_start_secret_hash`）。
//!
//! 这个口令是登录之后挡住“直接调 API 启动实盘”的最后一道：登录会话被偷、或登录口令泄露之后，调用方什么接口都能调；
//! 配了口令之后，武装实盘必须带上它，而哈希在配置文件里、口令本身只在操作员脑子里。
//!
//! 格式：`argon2id$m=<KiB>,t=<n>,p=<n>$<盐 hex>$<哈希 hex>`（和保险库同一套 argon2id，参数写在串里，校验时按串里的来）。

use argon2::{Algorithm, Argon2, Params, Version};

const M_KIB: u32 = 64 * 1024;
const T: u32 = 3;
const P: u32 = 1;

fn derive(secret: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Option<[u8; 32]> {
    let params = Params::new(m, t, p, Some(32)).ok()?;
    let mut out = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into(secret.as_bytes(), salt, &mut out).ok()?;
    Some(out)
}

pub fn hash_secret(secret: &str) -> anyhow::Result<String> {
    hash_secret_with(secret, M_KIB, T, P)
}

/// 测试用小参数
pub fn hash_secret_with(secret: &str, m: u32, t: u32, p: u32) -> anyhow::Result<String> {
    if secret.chars().count() < 8 {
        anyhow::bail!("口令至少 8 个字符");
    }
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).map_err(|e| anyhow::anyhow!("取随机数失败：{e}"))?;
    let h = derive(secret, &salt, m, t, p).ok_or_else(|| anyhow::anyhow!("argon2 参数不合法"))?;
    Ok(format!("argon2id$m={m},t={t},p={p}${}${}", hex::encode(salt), hex::encode(h)))
}

/// 校验口令。哈希串格式不对一律返回 false（不 panic、不泄漏原因）。比较是常数时间的。
pub fn verify_secret(encoded: &str, secret: &str) -> bool {
    let parts: Vec<&str> = encoded.split('$').collect();
    let [alg, params, salt, hash] = parts[..] else { return false };
    if alg != "argon2id" {
        return false;
    }
    let kv: Vec<(&str, u32)> = params.split(',').filter_map(|p| p.split_once('=')).filter_map(|(k, v)| Some((k, v.parse().ok()?))).collect();
    let get = |k: &str| kv.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
    let (Some(m), Some(t), Some(p)) = (get("m"), get("t"), get("p")) else { return false };
    // 防御：配置文件里被改成天文数字参数会把进程内存吃光
    if m > 1024 * 1024 || t > 20 || p > 8 {
        return false;
    }
    let (Ok(salt), Ok(want)) = (hex::decode(salt), hex::decode(hash)) else { return false };
    let Some(got) = derive(secret, &salt, m, t, p) else { return false };
    want.len() == got.len() && want.iter().zip(got.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_roundtrip_and_reject_garbage() {
        let h = hash_secret_with("correct horse battery", 64, 1, 1).unwrap();
        assert!(h.starts_with("argon2id$m=64,t=1,p=1$"));
        assert!(verify_secret(&h, "correct horse battery"));
        assert!(!verify_secret(&h, "correct horse batterY"));
        assert!(!verify_secret(&h, ""));
        // 同一个口令每次的盐不同
        assert_ne!(h, hash_secret_with("correct horse battery", 64, 1, 1).unwrap());
        // 格式不对、算法不对、参数离谱：都是 false，不 panic
        for bad in ["", "x", "argon2id$m=64,t=1,p=1$zz$zz", "argon2i$m=64,t=1,p=1$00$00", "argon2id$m=99999999,t=1,p=1$00$00", "argon2id$m=64,t=1$00$00", &format!("{h}$extra")] {
            assert!(!verify_secret(bad, "correct horse battery"), "{bad}");
        }
        assert!(hash_secret_with("short", 64, 1, 1).is_err());
    }
}
