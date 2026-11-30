//! 请求 / 响应的数据结构，以及把请求变成可入库数据的校验。
//!
//! 约定：
//! - 机密只出现在请求里的 `secrets`（以及 PATCH 的 `remove_keys`），**任何响应都不含机密**，只有 `hint` 指纹。
//! - 校验失败的报错不回显用户输入的值。

use crate::error::{ApiError, ApiResult};
use crate::exchanges::{self, Exchange};
use moi_accounts::vault::fingerprint;
use moi_store::{AccountRow, KeyMeta};
use moi_venue_hl::sign::HlSigner;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use zeroize::{Zeroize, Zeroizing};

pub const MAX_LABEL: usize = 64;
pub const MAX_NOTES: usize = 500;

// ---------------------------------------------------------------- 存进库里的非机密参数

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HlParams {
    /// 主 / 子账户地址（查询用，不是 agent 地址）
    pub address: String,
    /// HIP-3 builder dex（Entropy 是 `io`）；空表示主 perp dex
    pub dex: Option<String>,
    /// 用子账户 / vault 交易时的地址
    pub vault_address: Option<String>,
    /// 由 agent 私钥推导出来的地址（用户不填）
    #[serde(default)]
    pub agent_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee_bp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_taker_fee_bp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_fee_bp: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LtParams {
    pub account_index: i64,
    pub l1_address: Option<String>,
    /// 签名用的 chain_id；空则取网络预设
    pub chain_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee_bp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_fee_bp: Option<f64>,
}

// ---------------------------------------------------------------- 请求

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HlParamsIn {
    address: String,
    #[serde(default)]
    dex: Option<String>,
    #[serde(default)]
    vault_address: Option<String>,
    #[serde(default)]
    taker_fee_bp: Option<f64>,
    #[serde(default)]
    growth_taker_fee_bp: Option<f64>,
    #[serde(default)]
    maker_fee_bp: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LtParamsIn {
    account_index: i64,
    #[serde(default)]
    l1_address: Option<String>,
    #[serde(default)]
    chain_id: Option<u32>,
    #[serde(default)]
    taker_fee_bp: Option<f64>,
    #[serde(default)]
    maker_fee_bp: Option<f64>,
}

/// 请求里的机密。释放时清零。同时支持通用 `slots` 映射与旧版 `agent_key` / `api_keys`。
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SecretsIn {
    /// 通用槽位映射：如 `{"agent": "0x..."}`、`{"api:4": "..."}`、`{"api_key": "...", "api_secret": "..."}`
    #[serde(default)]
    pub slots: BTreeMap<String, String>,
    /// Hyperliquid agent 私钥（兼容旧前端）
    #[serde(default)]
    pub agent_key: Option<String>,
    /// Lighter：API key 下标（字符串）→ 私钥（兼容旧前端）
    #[serde(default)]
    pub api_keys: BTreeMap<String, String>,
}

impl SecretsIn {
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty() && self.agent_key.is_none() && self.api_keys.is_empty()
    }

    /// 合并通用 `slots` 与旧字段为统一的 `slot -> plaintext` 映射。
    pub fn to_slot_map(&self) -> BTreeMap<String, String> {
        let mut out = self.slots.clone();
        if let Some(k) = &self.agent_key {
            out.entry("agent".into()).or_insert_with(|| k.clone());
        }
        for (idx, v) in &self.api_keys {
            out.entry(format!("api:{idx}")).or_insert_with(|| v.clone());
        }
        out
    }
}

impl Drop for SecretsIn {
    fn drop(&mut self) {
        for v in self.slots.values_mut() {
            v.zeroize();
        }
        if let Some(k) = self.agent_key.as_mut() {
            k.zeroize();
        }
        for v in self.api_keys.values_mut() {
            v.zeroize();
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReq {
    pub exchange: String,
    pub label: String,
    pub network: String,
    #[serde(default)]
    pub rest_url: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub notes: String,
    pub params: Value,
    #[serde(default)]
    pub secrets: SecretsIn,
}

fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(d)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReq {
    pub label: Option<String>,
    pub network: Option<String>,
    /// 缺省 = 不改；`null` = 清空覆盖地址
    #[serde(default, deserialize_with = "double_option")]
    pub rest_url: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub notes: Option<String>,
    /// 整体替换该账户的参数（字段含义同创建）
    pub params: Option<Value>,
    #[serde(default)]
    pub secrets: SecretsIn,
    /// 要删除的密钥槽位：`agent` / `api:<下标>`
    #[serde(default)]
    pub remove_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassphraseReq {
    pub passphrase: String,
}

impl Drop for PassphraseReq {
    fn drop(&mut self) {
        self.passphrase.zeroize();
    }
}

// ---------------------------------------------------------------- 校验

/// 一把待入库的密钥（规范化后的明文用 `Zeroizing` 包着）
pub struct OwnedSecret {
    pub slot: String,
    pub hint: String,
    pub plaintext: Zeroizing<String>,
}

fn invalid(code: &'static str, msg: &str) -> ApiError {
    ApiError::bad_request(code, msg.to_string())
}

pub fn parse_exchange(s: &str) -> ApiResult<Exchange> {
    Exchange::parse(s).ok_or_else(|| invalid("invalid_exchange", "exchange 只能是 hyperliquid 或 lighter"))
}

pub fn check_label(label: &str) -> ApiResult<String> {
    let l = label.trim();
    if l.is_empty() || l.chars().count() > MAX_LABEL || l.chars().any(|c| c.is_control()) {
        return Err(invalid("invalid_label", &format!("名称不能为空，且不超过 {MAX_LABEL} 个字符")));
    }
    Ok(l.to_string())
}

pub fn check_notes(notes: &str) -> ApiResult<String> {
    if notes.chars().count() > MAX_NOTES {
        return Err(invalid("invalid_notes", &format!("备注不超过 {MAX_NOTES} 个字符")));
    }
    Ok(notes.to_string())
}

/// 网络 + REST 覆盖地址是否自洽
pub fn check_network(e: Exchange, network: &str, rest_url: Option<&str>) -> ApiResult<()> {
    if exchanges::find_network(e, network).is_none() {
        return Err(invalid("invalid_network", "未知网络"));
    }
    exchanges::resolve_rest(e, network, rest_url).map(|_| ()).map_err(|m| invalid("invalid_rest_url", &m))
}

fn opt_trim(s: Option<String>) -> Option<String> {
    s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty())
}

fn check_fee_bp(name: &str, v: Option<f64>) -> ApiResult<Option<f64>> {
    if let Some(x) = v {
        if !x.is_finite() || !(-50.0..=100.0).contains(&x) {
            return Err(invalid("invalid_fee", &format!("{name} 必须在 -50 到 100 bp 之间")));
        }
    }
    Ok(v)
}

pub fn parse_hl_params(v: &Value) -> ApiResult<HlParams> {
    let p: HlParamsIn = serde_json::from_value(v.clone()).map_err(|_| invalid("invalid_params", "Hyperliquid 参数不正确（需要 address，可选 dex / vault_address / 手续费）"))?;
    let address = exchanges::normalize_address(&p.address).ok_or_else(|| invalid("invalid_address", "账户地址必须是 0x 开头的 40 位十六进制"))?;
    let dex = match opt_trim(p.dex) {
        Some(d) if exchanges::valid_dex(&d) => Some(d),
        Some(_) => return Err(invalid("invalid_dex", "dex 只能包含字母、数字、下划线和连字符")),
        None => None,
    };
    let vault_address = match opt_trim(p.vault_address) {
        Some(a) => Some(exchanges::normalize_address(&a).ok_or_else(|| invalid("invalid_address", "vault 地址必须是 0x 开头的 40 位十六进制"))?),
        None => None,
    };
    let taker_fee_bp = check_fee_bp("吃单手续费", p.taker_fee_bp)?;
    let growth_taker_fee_bp = check_fee_bp("HIP-3 growth 吃单手续费", p.growth_taker_fee_bp)?;
    let maker_fee_bp = check_fee_bp("挂单手续费", p.maker_fee_bp)?;
    Ok(HlParams { address, dex, vault_address, agent_address: None, taker_fee_bp, growth_taker_fee_bp, maker_fee_bp })
}

pub fn parse_lt_params(v: &Value) -> ApiResult<LtParams> {
    let p: LtParamsIn = serde_json::from_value(v.clone()).map_err(|_| invalid("invalid_params", "Lighter 参数不正确（需要 account_index，可选 l1_address / chain_id / 手续费）"))?;
    if p.account_index < 0 {
        return Err(invalid("invalid_account_index", "account_index 不能为负"));
    }
    let l1_address = match opt_trim(p.l1_address) {
        Some(a) => Some(exchanges::normalize_address(&a).ok_or_else(|| invalid("invalid_address", "L1 地址必须是 0x 开头的 40 位十六进制"))?),
        None => None,
    };
    let taker_fee_bp = check_fee_bp("吃单手续费", p.taker_fee_bp)?;
    let maker_fee_bp = check_fee_bp("挂单手续费", p.maker_fee_bp)?;
    Ok(LtParams { account_index: p.account_index, l1_address, chain_id: p.chain_id, taker_fee_bp, maker_fee_bp })
}

/// 校验并规范化 Hyperliquid agent 私钥。返回 `(待入库密钥, 推导出的 agent 地址)`。
/// 推导出的地址如果就是账户地址，说明填的是主钱包私钥——拒绝。
pub fn hl_agent_secret(raw: &str, account_address: &str) -> ApiResult<(OwnedSecret, String)> {
    let key = exchanges::normalize_hex_key(raw).filter(|k| k.len() == 64).ok_or_else(|| invalid("invalid_agent_key", "agent 私钥必须是 64 位十六进制（可带 0x）"))?;
    let key = Zeroizing::new(key);
    let signer = HlSigner::from_hex(&key, true).map_err(|_| invalid("invalid_agent_key", "不是有效的 secp256k1 私钥"))?;
    let agent = signer.address();
    if agent == account_address {
        return Err(invalid("main_wallet_key", "这把私钥对应的就是账户地址本身，是主钱包私钥。这里只能填 agent 私钥（能交易、不能提币）"));
    }
    let hint = fingerprint(&key);
    Ok((OwnedSecret { slot: "agent".into(), hint, plaintext: key }, agent))
}

/// 校验 Lighter API key 下标与私钥
pub fn lt_secrets(api_keys: &BTreeMap<String, String>) -> ApiResult<Vec<OwnedSecret>> {
    let mut out = Vec::new();
    for (idx, raw) in api_keys {
        let n: u8 = idx.parse().ok().filter(|n| *n <= 254).ok_or_else(|| invalid("invalid_key_index", "API key 下标必须是 0–254 的整数"))?;
        let key = exchanges::normalize_hex_key(raw).ok_or_else(|| invalid("invalid_api_key", "API 私钥必须是十六进制（32–160 个字符，可带 0x）"))?;
        let key = Zeroizing::new(key);
        let hint = fingerprint(&key);
        out.push(OwnedSecret { slot: format!("api:{n}"), hint, plaintext: key });
    }
    Ok(out)
}

pub fn valid_slot(slot: &str) -> bool {
    slot == "agent" || slot.strip_prefix("api:").is_some_and(|n| n.parse::<u8>().is_ok_and(|n| n <= 254))
}

// ---------------------------------------------------------------- 响应

#[derive(Serialize)]
pub struct LastCheckView {
    pub at: i64,
    pub ok: bool,
    pub checks: Value,
}

#[derive(Serialize)]
pub struct AccountView {
    pub id: i64,
    pub exchange: String,
    pub label: String,
    pub network: String,
    pub rest_url: Option<String>,
    /// 实际使用的 REST 地址
    pub resolved_rest: Option<String>,
    /// Lighter：实际使用的 chain_id
    pub resolved_chain_id: Option<u32>,
    pub enabled: bool,
    pub notes: String,
    pub params: Value,
    pub keys: Vec<KeyMeta>,
    pub last_check: Option<LastCheckView>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub fn view_with(registry: &moi_venue_api::VenueRegistry, row: &AccountRow) -> AccountView {
    let params: Value = serde_json::from_str(&row.params_json).unwrap_or(Value::Null);
    let resolved_rest = registry.resolve_rest(&row.exchange, &row.network, row.rest_url.as_deref()).ok();
    let resolved_chain_id = registry.get(&row.exchange).and_then(|p| {
        let explicit = params.get("chain_id").and_then(|c| c.as_u64()).map(|c| c as u32);
        explicit.or_else(|| p.descriptor().networks.into_iter().find(|n| n.id == row.network).and_then(|n| n.chain_id))
    });
    AccountView {
        id: row.id,
        exchange: row.exchange.clone(),
        label: row.label.clone(),
        network: row.network.clone(),
        rest_url: row.rest_url.clone(),
        resolved_rest,
        resolved_chain_id,
        enabled: row.enabled,
        notes: row.notes.clone(),
        params,
        keys: row.keys.clone(),
        last_check: row.last_check.as_ref().map(|c| LastCheckView { at: c.at, ok: c.ok, checks: serde_json::from_str(&c.json).unwrap_or(Value::Null) }),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

pub fn view(row: &AccountRow) -> AccountView {
    let reg = crate::default_registry(std::sync::Arc::new(crate::NoSigner));
    view_with(&reg, row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MAIN: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

    fn addr_of(key: &str) -> String {
        HlSigner::from_hex(key, true).unwrap().address()
    }

    #[test]
    fn hl_params_are_normalised_and_validated() {
        let p = parse_hl_params(&json!({"address":"0xABCDEFabcdefABCDEFabcdefABCDEFabcdefABCD","dex":" io ","vault_address":""})).unwrap();
        assert_eq!((p.address.as_str(), p.dex.as_deref(), p.vault_address.clone()), ("0xabcdefabcdefabcdefabcdefabcdefabcdefabcd", Some("io"), None));
        assert!(parse_hl_params(&json!({"address":"0x1"})).is_err());
        assert!(parse_hl_params(&json!({"address":"0xabcdefabcdefabcdefabcdefabcdefabcdefabcd","dex":"a b"})).is_err());
        assert!(parse_hl_params(&json!({"address":"0xabcdefabcdefabcdefabcdefabcdefabcdefabcd","extra":1})).is_err(), "未知字段被拒绝");
    }

    #[test]
    fn agent_key_equal_to_account_address_is_rejected_as_main_wallet_key() {
        let main_addr = addr_of(MAIN);
        let e = hl_agent_secret(MAIN, &main_addr).err().unwrap();
        assert_eq!(e.code, "main_wallet_key");
        // 另一个地址下，同一把私钥是合法的 agent
        let other = "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd";
        let (s, agent) = hl_agent_secret(MAIN, other).unwrap();
        assert_eq!((s.slot.as_str(), agent), ("agent", main_addr));
        assert_eq!(s.hint.len(), 8);
        assert_eq!(hl_agent_secret("not hex", other).err().unwrap().code, "invalid_agent_key");
        assert_eq!(hl_agent_secret(&"00".repeat(32), other).err().unwrap().code, "invalid_agent_key", "全零不是有效私钥");
    }

    #[test]
    fn lighter_keys_and_slots() {
        let mut m = BTreeMap::new();
        m.insert("4".to_string(), format!("0x{}", "AB".repeat(40)));
        m.insert("5".to_string(), "cd".repeat(40));
        let s = lt_secrets(&m).unwrap();
        assert_eq!(s.iter().map(|x| x.slot.as_str()).collect::<Vec<_>>(), vec!["api:4", "api:5"]);
        assert_eq!(s[0].plaintext.as_str(), "ab".repeat(40));
        m.insert("255".into(), "ab".repeat(40));
        assert_eq!(lt_secrets(&m).err().unwrap().code, "invalid_key_index");
        assert!(valid_slot("agent") && valid_slot("api:254") && !valid_slot("api:255") && !valid_slot("x"));
    }

    #[test]
    fn patch_distinguishes_absent_and_null_rest_url() {
        let a: PatchReq = serde_json::from_value(json!({"label":"x"})).unwrap();
        assert_eq!(a.rest_url, None);
        let b: PatchReq = serde_json::from_value(json!({"rest_url":null})).unwrap();
        assert_eq!(b.rest_url, Some(None));
        let c: PatchReq = serde_json::from_value(json!({"rest_url":"http://x"})).unwrap();
        assert_eq!(c.rest_url, Some(Some("http://x".into())));
    }

    #[test]
    fn label_and_notes_limits() {
        assert_eq!(check_label("  主账户 ").unwrap(), "主账户");
        assert!(check_label("   ").is_err());
        assert!(check_label(&"a".repeat(65)).is_err());
        assert!(check_label("a\nb").is_err());
        assert!(check_notes(&"a".repeat(501)).is_err());
    }
}
