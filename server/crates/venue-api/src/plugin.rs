//! 多交易所插件抽象：`VenuePlugin`、能力描述（`VenueDescriptor`）、目录/账户/行情/执行适配器。

use crate::FeedCtl;
use moi_core::trade::Command;
use moi_core::{FeedCmd, VenueId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::any::Any;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------- 描述符与能力模型

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueKind {
    PerpDex,
    Cex,
    Dex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookMode {
    FullSnapshot,
    SnapshotPlusBbo,
    IncrementalNonce,
    IncrementalSeq,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPreset {
    pub id: String,
    pub label: String,
    pub rest: Option<String>,
    pub chain_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeeTierDescriptor {
    pub id: String,
    pub label: String,
    pub default_taker_bp: f64,
    pub default_maker_bp: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VenueCapabilities {
    pub book_mode: BookMode,
    pub order_types: Vec<String>,
    pub supports_cancel: bool,
    pub supports_reduce_only: bool,
    pub supports_batch: bool,
    pub margin_modes: Vec<String>,
    pub supports_set_leverage: bool,
    pub requires_monotonic_intent_seq: bool,
    pub default_latency_ms: i64,
    pub default_stale_ms: i64,
    pub min_notional_usd: f64,
    pub fee_tiers: Vec<FeeTierDescriptor>,
    pub available_label: String,
    pub security_note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamFieldKind {
    Address,
    String,
    Integer,
    Number,
    Scope,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamField {
    pub key: String,
    pub label: String,
    pub kind: ParamFieldKind,
    pub required: bool,
    pub placeholder: String,
    pub help: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadonlyParamField {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretField {
    pub slot: String,
    pub label: String,
    pub required: bool,
    pub placeholder: String,
}

/// 交易所密钥结构描述：支持单密钥（HL agent）、编号密钥组（Lighter api:<idx>）、通用 Key/Secret/Passphrase（未来 Perp DEX / CEX）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretSchema {
    Single {
        slot: String,
        label: String,
        placeholder: String,
        help: String,
    },
    IndexedKeys {
        slot_prefix: String,
        label: String,
        index_min: u32,
        index_max: u32,
        placeholder: String,
        help: String,
    },
    KeyPair {
        slots: Vec<SecretField>,
        help: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSchema {
    pub params: Vec<ParamField>,
    pub readonly_params: Vec<ReadonlyParamField>,
    pub secrets: SecretSchema,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSchema {
    pub has_scope: bool,
    pub scope_key: Option<String>,
    pub scope_label: Option<String>,
    pub scope_placeholder: Option<String>,
    pub scopes_endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignerStatusInfo {
    pub required: bool,
    /// `builtin` | `loaded` | `not_configured` | `missing`
    pub state: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VenueDescriptor {
    pub id: String,
    pub name: String,
    pub short_name: String,
    pub kind: VenueKind,
    pub default_network: String,
    pub networks: Vec<NetworkPreset>,
    pub capabilities: VenueCapabilities,
    pub account_schema: AccountSchema,
    pub source_schema: SourceSchema,
    pub signer: SignerStatusInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeInfo {
    pub id: String,
    pub label: String,
    pub index: u32,
}

// ---------------------------------------------------------------- 目录 / 账户通用模型

/// 交易所适配器抓取出的统一市场记录（映射入 `moi-store::NewMarket`）。
#[derive(Clone, Debug, PartialEq)]
pub struct VenueMarket {
    pub ext_id: String,
    pub symbol: String,
    pub status: String,
    pub size_decimals: u32,
    pub price_decimals: Option<u32>,
    pub min_base: Option<f64>,
    pub min_quote: Option<f64>,
    pub max_leverage: Option<f64>,
    pub mark_px: Option<f64>,
    pub index_px: Option<f64>,
    pub funding_bp_h: Option<f64>,
    pub open_interest: Option<f64>,
    pub day_ntl_vlm: Option<f64>,
    pub extra_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub code: &'static str,
    pub message: String,
}

impl ValidationError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

pub struct ValidatedSecret {
    pub slot: String,
    pub hint: String,
    pub plaintext: Zeroizing<String>,
}

pub struct ValidatedAccount {
    pub params_json: String,
    pub secrets: Vec<ValidatedSecret>,
}

pub struct ValidatedPatch {
    pub params_json: Option<String>,
    pub secrets: Vec<ValidatedSecret>,
}

#[derive(Clone, Debug)]
pub struct AccountContext {
    pub exchange: String,
    pub network: String,
    pub rest_url: String,
    pub params_json: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

impl CheckItem {
    pub fn new(name: impl Into<String>, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status, detail: detail.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionOverview {
    pub symbol: String,
    pub size: f64,
    pub entry_px: Option<f64>,
    pub liq_px: Option<f64>,
    pub position_value: Option<f64>,
    pub unrealized_pnl: Option<f64>,
    pub leverage: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountOverview {
    pub exchange: String,
    pub fetched_at: i64,
    pub account_mode: Option<String>,
    pub equity_usd: Option<f64>,
    pub margin_used_usd: Option<f64>,
    pub available_usd: Option<f64>,
    pub positions: Vec<PositionOverview>,
    pub rate_limit: Option<Value>,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------- 网络解析辅助

pub fn check_http_url(u: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(u).map_err(|_| "REST 地址不是合法的 URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("REST 地址必须是 http:// 或 https:// 开头".into());
    }
    if u.len() > 200 {
        return Err("REST 地址过长".into());
    }
    Ok(())
}

pub fn resolve_network_rest(networks: &[NetworkPreset], network: &str, rest_url: Option<&str>) -> Result<String, String> {
    let net = networks.iter().find(|n| n.id == network).ok_or_else(|| format!("未知网络「{network}」"))?;
    let url = match (rest_url, net.rest.as_deref()) {
        (Some(u), _) => u,
        (None, Some(u)) => u,
        (None, None) => return Err("自定义网络必须填写 REST 地址".into()),
    };
    check_http_url(url)?;
    Ok(url.trim_end_matches('/').to_string())
}

pub fn host_of_url(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.to_string())
}

/// `0x` + 40 位十六进制 → 小写
pub fn normalize_eth_address(s: &str) -> Option<String> {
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

/// 作用域 / dex 名校验：1..=32 个字母数字 / `_` / `-`
pub fn valid_scope_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// ---------------------------------------------------------------- 适配器 Trait

pub trait CatalogAdapter: Send + Sync {
    fn fetch_markets<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, scope: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<VenueMarket>>>;
    fn fetch_mid<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, ext_id: &'a str, symbol: &'a str) -> BoxFuture<'a, anyhow::Result<f64>>;
    fn list_scopes<'a>(&'a self, _http: &'a reqwest::Client, _rest_url: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<ScopeInfo>>> {
        Box::pin(async { Ok(vec![]) })
    }
    fn validate_scope(&self, scope: &str) -> Result<(), String> {
        if scope.is_empty() {
            Ok(())
        } else {
            Err("该交易所不支持 scope/dex".into())
        }
    }
    fn source_label(&self, network: &str, rest_url: &str, scope: &str) -> String;
}

pub trait AccountAdapter: Send + Sync {
    fn validate_create(&self, network: &str, params: &Value, secrets: &BTreeMap<String, String>) -> Result<ValidatedAccount, ValidationError>;
    fn validate_patch(
        &self,
        network: &str,
        existing_params_json: &str,
        params: Option<&Value>,
        secrets: &BTreeMap<String, String>,
        remove_keys: &[String],
    ) -> Result<ValidatedPatch, ValidationError>;
    fn valid_secret_slot(&self, slot: &str) -> bool;
    fn derive_scope(&self, params_json: &str) -> Result<String, String>;
    fn verify_account<'a>(&'a self, http: &'a reqwest::Client, ctx: &'a AccountContext, secrets: &'a [(String, Zeroizing<String>)]) -> BoxFuture<'a, Vec<CheckItem>>;
    fn fetch_overview<'a>(&'a self, http: &'a reqwest::Client, ctx: &'a AccountContext) -> BoxFuture<'a, AccountOverview>;
}

pub trait FeedAdapter: Send + Sync {
    fn ws_url_from_rest(&self, rest_url: &str) -> String;
    fn spawn_feed(&self, ws_url: String, markets: Vec<(String, u16)>, ctl: FeedCtl, cmd_rx: mpsc::UnboundedReceiver<FeedCmd>) -> tokio::task::JoinHandle<()>;
}

/// 单交易所实盘执行网关（Phase 5 将由 `moi-live` 组合为双腿通用网关）。
pub trait VenueGateway: Send + Sync {
    fn venue_id(&self) -> VenueId;
    fn submit(&self, cmd: &Command, now_ms: i64);
}

pub trait ExecutionAdapter: Send + Sync {
    fn supports_live(&self) -> bool {
        true
    }
}

pub trait VenuePlugin: CatalogAdapter + AccountAdapter + FeedAdapter + ExecutionAdapter + Send + Sync {
    fn id(&self) -> VenueId;
    fn descriptor(&self) -> VenueDescriptor;
    fn signer_status(&self) -> SignerStatusInfo {
        SignerStatusInfo { required: false, state: "builtin".into(), detail: None }
    }
    fn as_any(&self) -> &dyn Any;
}
