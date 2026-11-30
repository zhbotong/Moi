//! Hyperliquid `VenuePlugin` 实现：元数据、目录抓取、账户校验/验证/概览、行情订阅。

use crate::exchange::{AccountMode, HlInfo};
use crate::sign::HlSigner;
use crate::{fetch_markets, fetch_mid, fetch_perp_dexs, run_feed, ws_url_from_rest, HlFeedCfg, HlMarketInfo};
use moi_accounts::vault::fingerprint;
use moi_core::{FeedCmd, VenueId};
use moi_venue_api::{
    host_of_url, normalize_eth_address, normalize_hex_key, valid_scope_name, AccountAdapter, AccountContext, AccountOverview, AccountSchema, BookMode,
    BoxFuture, CatalogAdapter, CheckItem, CheckStatus, ExecutionAdapter, FeeTierDescriptor, FeedAdapter, FeedCtl, NetworkPreset, ParamField,
    ParamFieldKind, PositionOverview, ReadonlyParamField, ScopeInfo, SecretSchema, SourceSchema, ValidatedAccount, ValidatedPatch, ValidatedSecret,
    ValidationError, VenueCapabilities, VenueDescriptor, VenueKind, VenueMarket, VenuePlugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::any::Any;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub const MIN_NOTIONAL_USD: f64 = 10.0;
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HlAccountParams {
    pub address: String,
    pub dex: Option<String>,
    pub vault_address: Option<String>,
    #[serde(default)]
    pub agent_address: Option<String>,
    /// 吃单手续费（bp，每笔每边；留空按默认：主 dex 4.5 / HIP-3 非 growth 9.0）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee_bp: Option<f64>,
    /// HIP-3 growth 市场吃单手续费（bp；留空默认 0.9）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_taker_fee_bp: Option<f64>,
    /// 挂单手续费（bp，负数=返佣；留空按默认）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_fee_bp: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HlAccountParamsIn {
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

fn check_fee_bp(name: &str, v: Option<f64>) -> Result<Option<f64>, ValidationError> {
    if let Some(x) = v {
        if !x.is_finite() || !(-50.0..=100.0).contains(&x) {
            return Err(ValidationError::new("invalid_fee", format!("{name} 必须在 -50 到 100 bp 之间")));
        }
    }
    Ok(v)
}

fn opt_trim(s: Option<String>) -> Option<String> {
    s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty())
}

fn parse_hl_params(v: &Value) -> Result<HlAccountParams, ValidationError> {
    let p: HlAccountParamsIn = serde_json::from_value(v.clone())
        .map_err(|_| ValidationError::new("invalid_params", "Hyperliquid 参数不正确（需要 address，可选 dex / vault_address / 手续费）"))?;
    let address = normalize_eth_address(&p.address).ok_or_else(|| ValidationError::new("invalid_address", "账户地址必须是 0x 开头的 40 位十六进制"))?;
    let dex = match opt_trim(p.dex) {
        Some(d) if valid_scope_name(&d) => Some(d),
        Some(_) => return Err(ValidationError::new("invalid_dex", "dex 只能包含字母、数字、下划线和连字符")),
        None => None,
    };
    let vault_address = match opt_trim(p.vault_address) {
        Some(a) => Some(normalize_eth_address(&a).ok_or_else(|| ValidationError::new("invalid_address", "vault 地址必须是 0x 开头的 40 位十六进制"))?),
        None => None,
    };
    let taker_fee_bp = check_fee_bp("吃单手续费", p.taker_fee_bp)?;
    let growth_taker_fee_bp = check_fee_bp("HIP-3 growth 吃单手续费", p.growth_taker_fee_bp)?;
    let maker_fee_bp = check_fee_bp("挂单手续费", p.maker_fee_bp)?;
    Ok(HlAccountParams { address, dex, vault_address, agent_address: None, taker_fee_bp, growth_taker_fee_bp, maker_fee_bp })
}

fn validate_agent_secret(raw: &str, account_address: &str) -> Result<(ValidatedSecret, String), ValidationError> {
    let key = normalize_hex_key(raw)
        .filter(|k| k.len() == 64)
        .ok_or_else(|| ValidationError::new("invalid_agent_key", "agent 私钥必须是 64 位十六进制（可带 0x）"))?;
    let key = Zeroizing::new(key);
    let signer = HlSigner::from_hex(&key, true).map_err(|_| ValidationError::new("invalid_agent_key", "不是有效的 secp256k1 私钥"))?;
    let agent = signer.address();
    if agent == account_address {
        return Err(ValidationError::new(
            "main_wallet_key",
            "这把私钥对应的就是账户地址本身，是主钱包私钥。这里只能填 agent 私钥（能交易、不能提币）",
        ));
    }
    let hint = fingerprint(&key);
    Ok((ValidatedSecret { slot: "agent".into(), hint, plaintext: key }, agent))
}

async fn step<T>(fut: impl std::future::Future<Output = anyhow::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(STEP_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err(format!("超时（{} 秒无响应）", STEP_TIMEOUT.as_secs())),
    }
}

fn usd(x: f64) -> String {
    format!("${x:.2}")
}

fn map_market(m: &HlMarketInfo, dex: &str) -> VenueMarket {
    VenueMarket {
        ext_id: m.coin.clone(),
        symbol: m.coin.clone(),
        status: if m.is_delisted { "delisted".into() } else { "active".into() },
        size_decimals: m.sz_decimals,
        price_decimals: None,
        min_base: None,
        min_quote: Some(MIN_NOTIONAL_USD),
        max_leverage: (m.max_leverage > 0).then_some(m.max_leverage as f64),
        mark_px: m.mark_px,
        index_px: m.oracle_px,
        funding_bp_h: m.funding_bp_h,
        open_interest: m.open_interest,
        day_ntl_vlm: m.day_ntl_vlm,
        extra_json: json!({
            "asset_id": m.asset_id,
            "meta_index": m.meta_index,
            "dex": dex,
            "margin_mode": m.margin_mode,
            "only_isolated": m.only_isolated,
            "growth_mode": m.growth_mode,
            "mid_px": m.mid_px,
        })
        .to_string(),
    }
}

pub fn hl_networks() -> Vec<NetworkPreset> {
    vec![
        NetworkPreset { id: "mainnet".into(), label: "主网".into(), rest: Some("https://api.hyperliquid.xyz".into()), chain_id: None },
        NetworkPreset { id: "testnet".into(), label: "测试网".into(), rest: Some("https://api.hyperliquid-testnet.xyz".into()), chain_id: None },
        NetworkPreset { id: "custom".into(), label: "自定义".into(), rest: None, chain_id: None },
    ]
}

#[derive(Default)]
pub struct HyperliquidPlugin;

impl HyperliquidPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl CatalogAdapter for HyperliquidPlugin {
    fn fetch_markets<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, scope: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<VenueMarket>>> {
        Box::pin(async move {
            let set = fetch_markets(http, rest_url, scope).await?;
            Ok(set.markets.iter().map(|m| map_market(m, scope)).collect())
        })
    }

    fn fetch_mid<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, _ext_id: &'a str, symbol: &'a str) -> BoxFuture<'a, anyhow::Result<f64>> {
        Box::pin(async move { fetch_mid(http, rest_url, symbol).await })
    }

    fn list_scopes<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<ScopeInfo>>> {
        Box::pin(async move {
            let dexes = fetch_perp_dexs(http, rest_url).await?;
            let mut out = vec![ScopeInfo { id: String::new(), label: "主 dex".into(), index: 0 }];
            out.extend(dexes.into_iter().map(|d| ScopeInfo {
                label: if d.full_name.is_empty() || d.full_name == d.name { d.name.clone() } else { format!("{} ({})", d.name, d.full_name) },
                id: d.name,
                index: d.index,
            }));
            Ok(out)
        })
    }

    fn validate_scope(&self, scope: &str) -> Result<(), String> {
        if scope.is_empty() || valid_scope_name(scope) {
            Ok(())
        } else {
            Err("dex 只能包含字母、数字、下划线和连字符".into())
        }
    }

    fn source_label(&self, network: &str, rest_url: &str, scope: &str) -> String {
        let nets = hl_networks();
        let net = nets.iter().find(|n| n.id == network).map(|n| n.label.as_str()).unwrap_or(network);
        let net = if network == "custom" { format!("{net}（{}）", host_of_url(rest_url)) } else { net.to_string() };
        format!("Hyperliquid {net} · {}", if scope.is_empty() { "主 dex" } else { scope })
    }
}

impl AccountAdapter for HyperliquidPlugin {
    fn validate_create(&self, _network: &str, params: &Value, secrets: &BTreeMap<String, String>) -> Result<ValidatedAccount, ValidationError> {
        for slot in secrets.keys() {
            if slot != "agent" {
                return Err(ValidationError::new("invalid_secrets", "Hyperliquid 只接受 agent 私钥（agent_key / slots.agent）"));
            }
        }
        let mut p = parse_hl_params(params)?;
        let mut out_secrets = Vec::new();
        if let Some(k) = secrets.get("agent") {
            let (sec, agent) = validate_agent_secret(k, &p.address)?;
            p.agent_address = Some(agent);
            out_secrets.push(sec);
        }
        Ok(ValidatedAccount { params_json: serde_json::to_string(&p).unwrap(), secrets: out_secrets })
    }

    fn validate_patch(
        &self,
        _network: &str,
        existing_params_json: &str,
        params: Option<&Value>,
        secrets: &BTreeMap<String, String>,
        remove_keys: &[String],
    ) -> Result<ValidatedPatch, ValidationError> {
        for slot in secrets.keys() {
            if slot != "agent" {
                return Err(ValidationError::new("invalid_secrets", "Hyperliquid 只接受 agent 私钥（agent_key / slots.agent）"));
            }
        }
        let old: HlAccountParams = serde_json::from_str(existing_params_json).map_err(|_| ValidationError::new("corrupt_params", "账户参数已损坏"))?;
        let mut p = match params {
            Some(v) => HlAccountParams { agent_address: old.agent_address.clone(), ..parse_hl_params(v)? },
            None => old.clone(),
        };
        let mut out_secrets = Vec::new();
        if let Some(k) = secrets.get("agent") {
            let (sec, agent) = validate_agent_secret(k, &p.address)?;
            p.agent_address = Some(agent);
            out_secrets.push(sec);
        } else if p.agent_address.as_deref() == Some(p.address.as_str()) {
            return Err(ValidationError::new("main_wallet_key", "新的账户地址与已保存的 agent 地址相同。请同时更换 agent 私钥"));
        }
        if remove_keys.iter().any(|s| s == "agent") {
            if !out_secrets.is_empty() {
                return Err(ValidationError::new("invalid_slot", "不能同时替换和删除同一把密钥"));
            }
            p.agent_address = None;
        }
        Ok(ValidatedPatch { params_json: (p != old).then(|| serde_json::to_string(&p).unwrap()), secrets: out_secrets })
    }

    fn valid_secret_slot(&self, slot: &str) -> bool {
        slot == "agent"
    }

    fn derive_scope(&self, params_json: &str) -> Result<String, String> {
        let p: HlAccountParams = serde_json::from_str(params_json).map_err(|e| e.to_string())?;
        Ok(p.dex.unwrap_or_default())
    }

    fn verify_account<'a>(&'a self, http: &'a reqwest::Client, ctx: &'a AccountContext, secrets: &'a [(String, Zeroizing<String>)]) -> BoxFuture<'a, Vec<CheckItem>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let Ok(p) = serde_json::from_str::<HlAccountParams>(&ctx.params_json) else {
                return vec![CheckItem::new("账户参数", CheckStatus::Fail, "数据库里的参数无法解析")];
            };
            let mut agent: Option<String> = None;
            match secrets.iter().find(|(s, _)| s == "agent") {
                None => out.push(CheckItem::new("agent 私钥", CheckStatus::Warn, "没有保存 agent 私钥：可以查看账户，但不能交易")),
                Some((_, key)) => match HlSigner::from_hex(key, true) {
                    Err(_) => out.push(CheckItem::new("agent 私钥", CheckStatus::Fail, "保存的私钥无法解析（可能已损坏）")),
                    Ok(s) => {
                        let a = s.address();
                        if a == p.address {
                            out.push(CheckItem::new("agent 私钥", CheckStatus::Fail, "这把私钥就是账户地址本身（主钱包私钥）。请删掉它，只保留 agent 私钥"));
                        } else {
                            out.push(CheckItem::new("agent 私钥", CheckStatus::Ok, format!("格式正确，agent 地址 {a}")));
                            agent = Some(a);
                        }
                    }
                },
            }

            let info = HlInfo::new(http.clone(), &ctx.rest_url, &p.address);
            let dex = p.dex.as_deref().unwrap_or("");
            match step(info.account(dex)).await {
                Ok(s) if matches!(s.mode, AccountMode::Other(_)) => out.push(CheckItem::new(
                    "账户状态",
                    CheckStatus::Warn,
                    format!(
                        "账户是{}，Moi 还没有适配：下面的权益只是 perp 侧的读数，可能偏低甚至为 0（权益 {} · 保证金占用 {} · {} 个持仓）。目前只支持标准账户和统一账户",
                        s.mode.label(),
                        usd(s.equity_usd),
                        usd(s.margin_used_usd),
                        s.positions.len()
                    ),
                )),
                Ok(s) if s.equity_usd == 0.0 && s.positions.is_empty() => out.push(CheckItem::new(
                    "账户状态",
                    CheckStatus::Warn,
                    if s.mode == AccountMode::Unified {
                        "能查询，是统一账户，但现货 USDC 为 0 且没有持仓。请确认地址是主 / 子账户地址（不是 agent 地址），钱在这个地址的现货里".to_string()
                    } else {
                        "能查询，但权益为 0 且没有持仓。请确认地址是主 / 子账户地址（不是 agent 地址），以及 dex 填对了；钱如果在主账户或现货里，需要先转进这个 dex".to_string()
                    },
                )),
                Ok(s) => out.push(CheckItem::new(
                    "账户状态",
                    CheckStatus::Ok,
                    format!("{} · 权益 {} · 保证金占用 {} · {} 个持仓", s.mode.label(), usd(s.equity_usd), usd(s.margin_used_usd), s.positions.len()),
                )),
                Err(e) => out.push(CheckItem::new("账户状态", CheckStatus::Fail, e)),
            }

            match step(info.rate_limit()).await {
                Ok((used, cap)) => out.push(CheckItem::new("请求额度", CheckStatus::Ok, format!("已用 {used} / {cap}"))),
                Err(e) => out.push(CheckItem::new("请求额度", CheckStatus::Warn, e)),
            }

            match (&agent, &p.vault_address) {
                (None, _) => out.push(CheckItem::new("agent 授权", CheckStatus::Skip, "没有可检查的 agent")),
                (Some(_), Some(_)) => out.push(CheckItem::new("agent 授权", CheckStatus::Skip, "使用子账户 / vault 交易时，agent 是在主账户名下授权的，无法用这个地址确认")),
                (Some(a), None) => match step(info.extra_agents()).await {
                    Ok(Some(list)) => match list.iter().find(|x| &x.address == a) {
                        None => out.push(CheckItem::new("agent 授权", CheckStatus::Fail, "该 agent 不在这个账户的已授权列表里（可能已过期或被撤销，需要主账户重新 approveAgent）")),
                        Some(x) if x.valid_until_ms.is_some_and(|t| t < moi_core::now_wall_ms()) => {
                            out.push(CheckItem::new("agent 授权", CheckStatus::Fail, "授权已过期，需要主账户重新 approveAgent"))
                        }
                        Some(_) => out.push(CheckItem::new("agent 授权", CheckStatus::Ok, "该 agent 在已授权列表里")),
                    },
                    Ok(None) => out.push(CheckItem::new("agent 授权", CheckStatus::Skip, "接口返回的格式无法识别，无法确认（未经真实交易所验证）")),
                    Err(e) => out.push(CheckItem::new("agent 授权", CheckStatus::Skip, format!("查询失败，无法确认：{e}"))),
                },
            }
            out
        })
    }

    fn fetch_overview<'a>(&'a self, http: &'a reqwest::Client, ctx: &'a AccountContext) -> BoxFuture<'a, AccountOverview> {
        Box::pin(async move {
            let mut o = AccountOverview {
                exchange: ctx.exchange.clone(),
                fetched_at: moi_core::now_wall_ms(),
                account_mode: None,
                equity_usd: None,
                margin_used_usd: None,
                available_usd: None,
                positions: vec![],
                rate_limit: None,
                errors: vec![],
            };
            let Ok(p) = serde_json::from_str::<HlAccountParams>(&ctx.params_json) else {
                o.errors.push("账户参数已损坏".into());
                return o;
            };
            let info = HlInfo::new(http.clone(), &ctx.rest_url, &p.address);
            match step(info.account(p.dex.as_deref().unwrap_or(""))).await {
                Ok(s) => {
                    o.account_mode = Some(s.mode.label());
                    if let AccountMode::Other(_) = &s.mode {
                        o.errors.push(format!("账户是{}，Moi 还没有适配，下面的权益可能偏低甚至为 0", s.mode.label()));
                    }
                    o.equity_usd = Some(s.equity_usd);
                    o.margin_used_usd = Some(s.margin_used_usd);
                    o.available_usd = s.withdrawable_usd;
                    o.positions = s
                        .positions
                        .into_iter()
                        .map(|x| PositionOverview {
                            symbol: x.coin,
                            size: x.size.to_f64(),
                            entry_px: x.entry_px,
                            liq_px: x.liq_px,
                            position_value: x.position_value,
                            unrealized_pnl: x.unrealized_pnl,
                            leverage: x.leverage,
                        })
                        .collect();
                }
                Err(e) => o.errors.push(format!("账户状态：{e}")),
            }
            match step(info.rate_limit()).await {
                Ok((used, cap)) => o.rate_limit = Some(json!({ "used": used, "cap": cap })),
                Err(e) => o.errors.push(format!("请求额度：{e}")),
            }
            o
        })
    }
}

impl FeedAdapter for HyperliquidPlugin {
    fn ws_url_from_rest(&self, rest_url: &str) -> String {
        ws_url_from_rest(rest_url)
    }

    fn spawn_feed(&self, ws_url: String, markets: Vec<(String, u16)>, ctl: FeedCtl, _cmd_rx: mpsc::UnboundedReceiver<FeedCmd>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(run_feed(HlFeedCfg { ws_url, coins: markets }, ctl))
    }
}

impl ExecutionAdapter for HyperliquidPlugin {}

impl VenuePlugin for HyperliquidPlugin {
    fn id(&self) -> VenueId {
        VenueId::new(VenueId::HYPERLIQUID)
    }

    fn descriptor(&self) -> VenueDescriptor {
        VenueDescriptor {
            id: VenueId::HYPERLIQUID.into(),
            name: "Hyperliquid".into(),
            short_name: "HL".into(),
            kind: VenueKind::PerpDex,
            default_network: "mainnet".into(),
            networks: hl_networks(),
            capabilities: VenueCapabilities {
                book_mode: BookMode::SnapshotPlusBbo,
                order_types: vec!["ioc".into(), "alo".into(), "gtc".into()],
                supports_cancel: true,
                supports_reduce_only: true,
                supports_batch: false,
                margin_modes: vec!["cross".into(), "isolated".into()],
                supports_set_leverage: true,
                requires_monotonic_intent_seq: false,
                default_latency_ms: 900,
                default_stale_ms: 3000,
                min_notional_usd: MIN_NOTIONAL_USD,
                fee_tiers: vec![
                    FeeTierDescriptor { id: "hip3_growth".into(), label: "HIP-3 growth".into(), default_taker_bp: 0.9, default_maker_bp: 0.3 },
                    FeeTierDescriptor { id: "hip3".into(), label: "HIP-3 非 growth".into(), default_taker_bp: 9.0, default_maker_bp: 3.0 },
                    FeeTierDescriptor { id: "main".into(), label: "主 dex".into(), default_taker_bp: 4.5, default_maker_bp: 1.5 },
                ],
                available_label: "可提余额".into(),
                security_note: "只保存 agent 私钥（能交易、不能提币），不要填主钱包私钥".into(),
            },
            account_schema: AccountSchema {
                params: vec![
                    ParamField {
                        key: "address".into(),
                        label: "账户地址".into(),
                        kind: ParamFieldKind::Address,
                        required: true,
                        placeholder: "0x...".into(),
                        help: "主账户或子账户地址（不是 agent 地址）".into(),
                    },
                    ParamField {
                        key: "dex".into(),
                        label: "HIP-3 Dex".into(),
                        kind: ParamFieldKind::Scope,
                        required: false,
                        placeholder: "留空为主 dex，如 io".into(),
                        help: "HIP-3 builder dex 名称".into(),
                    },
                    ParamField {
                        key: "vault_address".into(),
                        label: "子账户 / Vault 地址".into(),
                        kind: ParamFieldKind::Address,
                        required: false,
                        placeholder: "0x...".into(),
                        help: "可选，使用子账户或 vault 交易时填写".into(),
                    },
                    ParamField {
                        key: "taker_fee_bp".into(),
                        label: "吃单手续费（bp）".into(),
                        kind: ParamFieldKind::Number,
                        required: false,
                        placeholder: "留空默认：主 dex 4.5 / HIP-3 9.0".into(),
                        help: "按该账户实际费率填写（每笔每边，单位 bp）；用于开平仓成本模型与手续费记账".into(),
                    },
                    ParamField {
                        key: "growth_taker_fee_bp".into(),
                        label: "HIP-3 growth 吃单手续费（bp）".into(),
                        kind: ParamFieldKind::Number,
                        required: false,
                        placeholder: "留空默认 0.9".into(),
                        help: "该账户在 HIP-3 growth 市场上的吃单费率（单位 bp）".into(),
                    },
                    ParamField {
                        key: "maker_fee_bp".into(),
                        label: "挂单手续费（bp）".into(),
                        kind: ParamFieldKind::Number,
                        required: false,
                        placeholder: "留空默认：主 dex 1.5 / HIP-3 3.0".into(),
                        help: "Maker 费率（负数表示返佣，单位 bp）".into(),
                    },
                ],
                readonly_params: vec![ReadonlyParamField { key: "agent_address".into(), label: "Agent 地址".into() }],
                secrets: SecretSchema::Single {
                    slot: "agent".into(),
                    label: "Agent 私钥".into(),
                    placeholder: "0x...（64 位十六进制）".into(),
                    help: "由主钱包 approveAgent 授权的 API 钱包私钥".into(),
                },
            },
            source_schema: SourceSchema {
                has_scope: true,
                scope_key: Some("dex".into()),
                scope_label: Some("Dex".into()),
                scope_placeholder: Some("主 dex（留空）".into()),
                scopes_endpoint: Some("/api/venues/hyperliquid/scopes".into()),
            },
            signer: self.signer_status(),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
