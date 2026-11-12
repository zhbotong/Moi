//! 支持的交易所、网络预设与字段校验。
//!
//! 预设的端点来自 Top 的设计文档附录 A；Lighter 默认的是 Robinhood Chain 实例
//! （主网 chain_id 466324，测试网 300）。其他实例用 `custom` 网络自己填 REST 地址与 chain_id。

use serde_json::{json, Value};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Exchange {
    Hyperliquid,
    Lighter,
}

impl Exchange {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hyperliquid" => Some(Self::Hyperliquid),
            "lighter" => Some(Self::Lighter),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hyperliquid => "hyperliquid",
            Self::Lighter => "lighter",
        }
    }
}

pub struct Network {
    pub id: &'static str,
    pub label: &'static str,
    pub rest: Option<&'static str>,
    pub chain_id: Option<u32>,
}

const HL_NETWORKS: &[Network] = &[
    Network { id: "mainnet", label: "主网", rest: Some("https://api.hyperliquid.xyz"), chain_id: None },
    Network { id: "testnet", label: "测试网", rest: Some("https://api.hyperliquid-testnet.xyz"), chain_id: None },
    Network { id: "custom", label: "自定义", rest: None, chain_id: None },
];

const LT_NETWORKS: &[Network] = &[
    Network { id: "robinhood", label: "Robinhood Chain 主网", rest: Some("https://api.rh.lighter.xyz"), chain_id: Some(466324) },
    Network { id: "robinhood-testnet", label: "Robinhood Chain 测试网", rest: Some("https://api.rh-testnet.lighter.xyz"), chain_id: Some(300) },
    Network { id: "custom", label: "自定义", rest: None, chain_id: None },
];

pub fn networks(e: Exchange) -> &'static [Network] {
    match e {
        Exchange::Hyperliquid => HL_NETWORKS,
        Exchange::Lighter => LT_NETWORKS,
    }
}

pub fn find_network(e: Exchange, id: &str) -> Option<&'static Network> {
    networks(e).iter().find(|n| n.id == id)
}

/// 前端用的预设清单
pub fn presets_json() -> Value {
    let nets = |e: Exchange| -> Vec<Value> {
        networks(e).iter().map(|n| json!({ "id": n.id, "label": n.label, "rest": n.rest, "chain_id": n.chain_id })).collect()
    };
    json!([
        { "id": "hyperliquid", "name": "Hyperliquid", "networks": nets(Exchange::Hyperliquid) },
        { "id": "lighter", "name": "Lighter", "networks": nets(Exchange::Lighter) },
    ])
}

/// 算出实际使用的 REST 基地址：预设网络用预设值；`custom` 必须带 `rest_url`；预设网络下也允许用 `rest_url` 覆盖。
pub fn resolve_rest(e: Exchange, network: &str, rest_url: Option<&str>) -> Result<String, String> {
    let net = find_network(e, network).ok_or_else(|| format!("未知网络「{network}」"))?;
    let url = match (rest_url, net.rest) {
        (Some(u), _) => u,
        (None, Some(u)) => u,
        (None, None) => return Err("自定义网络必须填写 REST 地址".into()),
    };
    check_url(url)?;
    Ok(url.trim_end_matches('/').to_string())
}

/// Lighter 的签名 chain_id：显式值优先，其次网络预设
pub fn resolve_chain_id(network: &str, explicit: Option<u32>) -> Result<u32, String> {
    explicit
        .or_else(|| find_network(Exchange::Lighter, network).and_then(|n| n.chain_id))
        .ok_or_else(|| "自定义网络必须填写 chain_id".to_string())
}

fn check_url(u: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(u).map_err(|_| "REST 地址不是合法的 URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("REST 地址必须是 http:// 或 https:// 开头".into());
    }
    if u.len() > 200 {
        return Err("REST 地址过长".into());
    }
    Ok(())
}

// ---------------------------------------------------------------- 字段校验 / 规范化

/// `0x` + 40 位十六进制 → 小写
pub fn normalize_address(s: &str) -> Option<String> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))?;
    (hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("0x{}", hex.to_lowercase()))
}

/// 去掉空白与可选的 `0x` 前缀，必须是偶数长度的十六进制，长度 32..=160 字符 → 小写、不带 `0x`
pub fn normalize_hex_key(s: &str) -> Option<String> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    (hex.len() >= 32 && hex.len() <= 160 && hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hex.to_lowercase())
}

/// 品种分组名（HIP-3 dex）：1..=32 个字母数字 / `_` / `-`
pub fn valid_dex(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_and_chain_resolution() {
        assert_eq!(resolve_rest(Exchange::Hyperliquid, "mainnet", None).unwrap(), "https://api.hyperliquid.xyz");
        assert_eq!(resolve_rest(Exchange::Hyperliquid, "custom", Some("http://127.0.0.1:9/")).unwrap(), "http://127.0.0.1:9");
        assert!(resolve_rest(Exchange::Hyperliquid, "custom", None).is_err());
        assert!(resolve_rest(Exchange::Hyperliquid, "nope", None).is_err());
        assert!(resolve_rest(Exchange::Hyperliquid, "custom", Some("ftp://x")).is_err());
        assert!(resolve_rest(Exchange::Hyperliquid, "custom", Some("not a url")).is_err());
        assert_eq!(resolve_chain_id("robinhood", None).unwrap(), 466324);
        assert_eq!(resolve_chain_id("robinhood-testnet", None).unwrap(), 300);
        assert_eq!(resolve_chain_id("custom", Some(7)).unwrap(), 7);
        assert!(resolve_chain_id("custom", None).is_err());
    }

    #[test]
    fn field_normalisation() {
        assert_eq!(normalize_address(" 0xABCDEFabcdefABCDEFabcdefABCDEFabcdefABCD ").unwrap(), "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd");
        assert!(normalize_address("0x123").is_none());
        assert!(normalize_address("abcdefabcdefabcdefabcdefabcdefabcdefabcd").is_none());
        assert_eq!(normalize_hex_key(&format!("0x{}", "AB".repeat(32))).unwrap(), "ab".repeat(32));
        assert!(normalize_hex_key("zz").is_none());
        assert!(normalize_hex_key(&"a".repeat(31)).is_none());
        assert!(valid_dex("io") && valid_dex("my-dex_1") && !valid_dex("") && !valid_dex("a b"));
    }

    #[test]
    fn presets_list_both_exchanges() {
        let p = presets_json();
        assert_eq!(p.as_array().unwrap().len(), 2);
        assert_eq!(p[1]["networks"][0]["chain_id"], 466324);
    }
}
