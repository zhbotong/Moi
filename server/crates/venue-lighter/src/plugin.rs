//! Lighter `VenuePlugin` 实现：元数据、目录抓取、账户校验/验证/概览、行情订阅与 FFI 签名器集成。

use crate::signer::KeyRef;
use crate::signer_factory::{NoSigner, SignerFactory, SignerStatus};
use crate::trade::LighterRest;
use crate::{fetch_mid, fetch_perp_details, run_feed, ws_url_from_rest, LtFeedCfg, LtMarketDetail};
use moi_accounts::vault::fingerprint;
use moi_core::{FeedCmd, VenueId};
use moi_venue_api::{
    host_of_url, normalize_eth_address, normalize_hex_key, AccountAdapter, AccountContext, AccountOverview, AccountSchema, BookMode, BoxFuture,
    CatalogAdapter, CheckItem, CheckStatus, ExecutionAdapter, FeeTierDescriptor, FeedAdapter, FeedCtl, NetworkPreset, ParamField, ParamFieldKind,
    PositionOverview, SecretSchema, SignerStatusInfo, SourceSchema, ValidatedAccount, ValidatedPatch, ValidatedSecret, ValidationError,
    VenueCapabilities, VenueDescriptor, VenueKind, VenueMarket, VenuePlugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LtAccountParams {
    pub account_index: i64,
    pub l1_address: Option<String>,
    pub chain_id: Option<u32>,
    /// 吃单手续费（bp，每笔每边；留空按默认档位）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_fee_bp: Option<f64>,
    /// 挂单手续费（bp，负数=返佣；留空按默认档位）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_fee_bp: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LtAccountParamsIn {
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

pub fn lighter_networks() -> Vec<NetworkPreset> {
    vec![
        NetworkPreset { id: "robinhood".into(), label: "Robinhood Chain 主网".into(), rest: Some("https://api.rh.lighter.xyz".into()), chain_id: Some(466324) },
        NetworkPreset {
            id: "robinhood-testnet".into(),
            label: "Robinhood Chain 测试网".into(),
            rest: Some("https://api.rh-testnet.lighter.xyz".into()),
            chain_id: Some(300),
        },
        NetworkPreset { id: "custom".into(), label: "自定义".into(), rest: None, chain_id: None },
    ]
}

pub fn resolve_chain_id(network: &str, explicit: Option<u32>) -> Result<u32, String> {
    explicit
        .or_else(|| lighter_networks().into_iter().find(|n| n.id == network).and_then(|n| n.chain_id))
        .ok_or_else(|| "自定义网络必须填写 chain_id".to_string())
}

fn opt_trim(s: Option<String>) -> Option<String> {
    s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty())
}

fn check_fee_bp(name: &str, v: Option<f64>) -> Result<Option<f64>, ValidationError> {
    if let Some(x) = v {
        if !x.is_finite() || !(-50.0..=100.0).contains(&x) {
            return Err(ValidationError::new("invalid_fee", format!("{name} 必须在 -50 到 100 bp 之间")));
        }
    }
    Ok(v)
}

fn parse_lt_params(v: &Value) -> Result<LtAccountParams, ValidationError> {
    let p: LtAccountParamsIn = serde_json::from_value(v.clone())
        .map_err(|_| ValidationError::new("invalid_params", "Lighter 参数不正确（需要 account_index，可选 l1_address / chain_id / 手续费）"))?;
    if p.account_index < 0 {
        return Err(ValidationError::new("invalid_account_index", "account_index 不能为负"));
    }
    let l1_address = match opt_trim(p.l1_address) {
        Some(a) => Some(normalize_eth_address(&a).ok_or_else(|| ValidationError::new("invalid_address", "L1 地址必须是 0x 开头的 40 位十六进制"))?),
        None => None,
    };
    let taker_fee_bp = check_fee_bp("吃单手续费", p.taker_fee_bp)?;
    let maker_fee_bp = check_fee_bp("挂单手续费", p.maker_fee_bp)?;
    Ok(LtAccountParams { account_index: p.account_index, l1_address, chain_id: p.chain_id, taker_fee_bp, maker_fee_bp })
}

fn validate_lt_secrets(secrets: &BTreeMap<String, String>) -> Result<Vec<ValidatedSecret>, ValidationError> {
    let mut out = Vec::new();
    for (slot, raw) in secrets {
        let idx_str = slot
            .strip_prefix("api:")
            .ok_or_else(|| ValidationError::new("invalid_secrets", "Lighter 只接受 api:<下标> 格式的 API 私钥"))?;
        let n: u8 = idx_str
            .parse()
            .ok()
            .filter(|n| *n <= 254)
            .ok_or_else(|| ValidationError::new("invalid_key_index", "API key 下标必须是 0–254 的整数"))?;
        let key = normalize_hex_key(raw).ok_or_else(|| ValidationError::new("invalid_api_key", "API 私钥必须是十六进制（32–160 个字符，可带 0x）"))?;
        let key = Zeroizing::new(key);
        let hint = fingerprint(&key);
        out.push(ValidatedSecret { slot: format!("api:{n}"), hint, plaintext: key });
    }
    Ok(out)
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

fn map_market(m: &LtMarketDetail) -> VenueMarket {
    let status = if m.is_frozen && m.status == "active" { "frozen".to_string() } else { m.status.clone() };
    VenueMarket {
        ext_id: m.market_id.to_string(),
        symbol: m.symbol.clone(),
        status,
        size_decimals: m.size_decimals,
        price_decimals: Some(m.price_decimals),
        min_base: Some(m.min_base_amount).filter(|v| *v > 0.0),
        min_quote: Some(m.min_quote_amount).filter(|v| *v > 0.0),
        max_leverage: m.max_leverage,
        mark_px: m.mark_px,
        index_px: m.index_px,
        funding_bp_h: None,
        open_interest: m.open_interest,
        day_ntl_vlm: m.daily_quote_volume,
        extra_json: json!({
            "market_id": m.market_id,
            "taker_fee": m.taker_fee,
            "maker_fee": m.maker_fee,
            "last_trade_px": m.last_trade_px,
            "maintenance_margin": m.maintenance_margin,
        })
        .to_string(),
    }
}

pub struct LighterPlugin {
    signers: Arc<dyn SignerFactory>,
}

impl LighterPlugin {
    pub fn new(signers: Arc<dyn SignerFactory>) -> Self {
        Self { signers }
    }

    pub fn without_signer() -> Self {
        Self { signers: Arc::new(NoSigner) }
    }

    pub fn signers(&self) -> &Arc<dyn SignerFactory> {
        &self.signers
    }
}

impl CatalogAdapter for LighterPlugin {
    fn fetch_markets<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, _scope: &'a str) -> BoxFuture<'a, anyhow::Result<Vec<VenueMarket>>> {
        Box::pin(async move { Ok(fetch_perp_details(http, rest_url).await?.iter().map(map_market).collect()) })
    }

    fn fetch_mid<'a>(&'a self, http: &'a reqwest::Client, rest_url: &'a str, ext_id: &'a str, _symbol: &'a str) -> BoxFuture<'a, anyhow::Result<f64>> {
        Box::pin(async move {
            let id: u32 = ext_id.parse().map_err(|_| anyhow::anyhow!("Lighter market_id 不是数字: {ext_id}"))?;
            fetch_mid(http, rest_url, id).await
        })
    }

    fn validate_scope(&self, scope: &str) -> Result<(), String> {
        if scope.is_empty() {
            Ok(())
        } else {
            Err("Lighter 没有 dex".into())
        }
    }

    fn source_label(&self, network: &str, rest_url: &str, _scope: &str) -> String {
        let nets = lighter_networks();
        let net = nets.iter().find(|n| n.id == network).map(|n| n.label.as_str()).unwrap_or(network);
        let net = if network == "custom" { format!("{net}（{}）", host_of_url(rest_url)) } else { net.to_string() };
        format!("Lighter · {net}")
    }
}

impl AccountAdapter for LighterPlugin {
    fn validate_create(&self, network: &str, params: &Value, secrets: &BTreeMap<String, String>) -> Result<ValidatedAccount, ValidationError> {
        let p = parse_lt_params(params)?;
        resolve_chain_id(network, p.chain_id).map_err(|m| ValidationError::new("invalid_params", m))?;
        let out_secrets = validate_lt_secrets(secrets)?;
        Ok(ValidatedAccount { params_json: serde_json::to_string(&p).unwrap(), secrets: out_secrets })
    }

    fn validate_patch(
        &self,
        network: &str,
        existing_params_json: &str,
        params: Option<&Value>,
        secrets: &BTreeMap<String, String>,
        remove_keys: &[String],
    ) -> Result<ValidatedPatch, ValidationError> {
        let old: LtAccountParams = serde_json::from_str(existing_params_json).map_err(|_| ValidationError::new("corrupt_params", "账户参数已损坏"))?;
        let p = match params {
            Some(v) => parse_lt_params(v)?,
            None => old.clone(),
        };
        resolve_chain_id(network, p.chain_id).map_err(|m| ValidationError::new("invalid_params", m))?;
        let out_secrets = validate_lt_secrets(secrets)?;
        if out_secrets.iter().any(|s| remove_keys.contains(&s.slot)) {
            return Err(ValidationError::new("invalid_slot", "不能同时替换和删除同一把密钥"));
        }
        Ok(ValidatedPatch { params_json: (p != old).then(|| serde_json::to_string(&p).unwrap()), secrets: out_secrets })
    }

    fn valid_secret_slot(&self, slot: &str) -> bool {
        slot.strip_prefix("api:").and_then(|s| s.parse::<u8>().ok()).is_some_and(|n| n <= 254)
    }

    fn derive_scope(&self, _params_json: &str) -> Result<String, String> {
        Ok(String::new())
    }

    fn verify_account<'a>(&'a self, http: &'a reqwest::Client, ctx: &'a AccountContext, secrets: &'a [(String, Zeroizing<String>)]) -> BoxFuture<'a, Vec<CheckItem>> {
        Box::pin(async move {
            let mut out = Vec::new();
            let Ok(p) = serde_json::from_str::<LtAccountParams>(&ctx.params_json) else {
                return vec![CheckItem::new("账户参数", CheckStatus::Fail, "数据库里的参数无法解析")];
            };
            let chain_id = resolve_chain_id(&ctx.network, p.chain_id);

            let signer = self.signers.shared();
            match self.signers.status() {
                SignerStatus::NotConfigured => out.push(CheckItem::new("签名库", CheckStatus::Skip, "没有配置 lighter_signer_lib：只做只读校验，不检查私钥能否签名")),
                SignerStatus::Missing(e) => out.push(CheckItem::new("签名库", CheckStatus::Warn, format!("配置了签名库但加载失败：{e}"))),
                SignerStatus::Loaded => out.push(CheckItem::new("签名库", CheckStatus::Ok, "官方签名库已加载")),
            }

            let client = LighterRest::new(http.clone(), &ctx.rest_url);
            match step(client.account(p.account_index)).await {
                Err(e) => out.push(CheckItem::new("账户状态", CheckStatus::Fail, e)),
                Ok(s) => {
                    let summary = format!("权益 {} · 保证金占用 {} · {} 个持仓", usd(s.margin.equity_usd), usd(s.margin.margin_used_usd), s.positions.len());
                    match (&p.l1_address, &s.l1_address) {
                        (Some(want), Some(got)) if want != got => {
                            out.push(CheckItem::new("账户状态", CheckStatus::Fail, format!("账户存在，但它绑定的 L1 地址（{got}）和填写的不一致")))
                        }
                        _ => out.push(CheckItem::new("账户状态", CheckStatus::Ok, summary)),
                    }
                }
            }

            let mut keys: Vec<(u8, &Zeroizing<String>)> = secrets.iter().filter_map(|(slot, k)| Some((slot.strip_prefix("api:")?.parse().ok()?, k))).collect();
            keys.sort_by_key(|k| k.0);
            if keys.is_empty() {
                out.push(CheckItem::new("API key", CheckStatus::Warn, "没有保存 API 私钥：可以查看账户，但不能交易"));
            }
            for (idx, key) in keys {
                let kref = KeyRef { api_key_index: idx, account_index: p.account_index };
                match step(client.next_nonce(kref)).await {
                    Ok(n) => out.push(CheckItem::new(format!("API key #{idx} · nextNonce"), CheckStatus::Ok, format!("下一个 nonce = {n}"))),
                    Err(e) => out.push(CheckItem::new(
                        format!("API key #{idx} · nextNonce"),
                        CheckStatus::Fail,
                        format!("{e}（可能这把 key 还没有在交易所注册；该接口对未注册 key 的行为未经真实交易所验证）"),
                    )),
                }
                if let (Some(signer), Ok(chain_id)) = (signer, chain_id.clone()) {
                    let (rest, key) = (ctx.rest_url.clone(), key.clone());
                    let job = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        let mut s = signer.lock();
                        s.register_key(&rest, chain_id, kref, &key)?;
                        s.auth_token(kref, moi_core::now_wall_ms() / 1000 + 300)?;
                        Ok(())
                    });
                    let name = format!("API key #{idx} · 本地签名");
                    match step(async { job.await.map_err(|e| anyhow::anyhow!("签名任务异常: {e}"))? }).await {
                        Ok(()) => out.push(CheckItem::new(name, CheckStatus::Ok, "私钥格式正确，签名库可以生成鉴权令牌（只证明本地可用，不证明已在交易所注册）")),
                        Err(e) => out.push(CheckItem::new(name, CheckStatus::Fail, e)),
                    }
                } else if signer.is_some() {
                    out.push(CheckItem::new(format!("API key #{idx} · 本地签名"), CheckStatus::Skip, "自定义网络没有填 chain_id，无法签名"));
                }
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
            let Ok(p) = serde_json::from_str::<LtAccountParams>(&ctx.params_json) else {
                o.errors.push("账户参数已损坏".into());
                return o;
            };
            match step(LighterRest::new(http.clone(), &ctx.rest_url).account(p.account_index)).await {
                Ok(s) => {
                    o.equity_usd = Some(s.margin.equity_usd);
                    o.margin_used_usd = Some(s.margin.margin_used_usd);
                    o.available_usd = Some(s.margin.available_usd);
                    o.positions = s
                        .positions
                        .into_iter()
                        .map(|x| PositionOverview {
                            symbol: x.symbol.unwrap_or_else(|| format!("market #{}", x.market_id)),
                            size: x.size.to_f64(),
                            entry_px: x.entry_px,
                            liq_px: x.liq_px,
                            position_value: x.position_value,
                            unrealized_pnl: x.unrealized_pnl,
                            leverage: None,
                        })
                        .collect();
                }
                Err(e) => o.errors.push(format!("账户状态：{e}")),
            }
            o
        })
    }
}

impl FeedAdapter for LighterPlugin {
    fn ws_url_from_rest(&self, rest_url: &str) -> String {
        ws_url_from_rest(rest_url)
    }

    fn spawn_feed(&self, ws_url: String, markets: Vec<(String, u16)>, ctl: FeedCtl, cmd_rx: mpsc::UnboundedReceiver<FeedCmd>) -> tokio::task::JoinHandle<()> {
        let parsed: Vec<(u32, u16)> = markets.into_iter().filter_map(|(e, s)| Some((e.parse().ok()?, s))).collect();
        tokio::spawn(run_feed(LtFeedCfg { ws_url, markets: parsed }, ctl, cmd_rx))
    }
}

impl ExecutionAdapter for LighterPlugin {}

impl VenuePlugin for LighterPlugin {
    fn id(&self) -> VenueId {
        VenueId::new(VenueId::LIGHTER)
    }

    fn signer_status(&self) -> SignerStatusInfo {
        let (state, detail) = match self.signers.status() {
            SignerStatus::NotConfigured => ("not_configured", None),
            SignerStatus::Loaded => ("loaded", None),
            SignerStatus::Missing(e) => ("missing", Some(e)),
        };
        SignerStatusInfo { required: true, state: state.into(), detail }
    }

    fn descriptor(&self) -> VenueDescriptor {
        VenueDescriptor {
            id: VenueId::LIGHTER.into(),
            name: "Lighter".into(),
            short_name: "LT".into(),
            kind: VenueKind::PerpDex,
            default_network: "robinhood".into(),
            networks: lighter_networks(),
            capabilities: VenueCapabilities {
                book_mode: BookMode::IncrementalNonce,
                order_types: vec!["ioc".into()],
                supports_cancel: false,
                supports_reduce_only: true,
                supports_batch: true,
                margin_modes: vec!["cross".into()],
                supports_set_leverage: false,
                requires_monotonic_intent_seq: true,
                default_latency_ms: 400,
                default_stale_ms: 2000,
                min_notional_usd: 0.0,
                fee_tiers: vec![
                    FeeTierDescriptor { id: "standard".into(), label: "Standard".into(), default_taker_bp: 0.0, default_maker_bp: 0.0 },
                    FeeTierDescriptor { id: "plus".into(), label: "Plus".into(), default_taker_bp: 1.5, default_maker_bp: 1.5 },
                    FeeTierDescriptor { id: "premium".into(), label: "Premium".into(), default_taker_bp: 3.5, default_maker_bp: 1.2 },
                ],
                available_label: "可用余额".into(),
                security_note: "只保存 API 私钥（0–254），不要填 L1 主钱包私钥".into(),
            },
            account_schema: AccountSchema {
                params: vec![
                    ParamField {
                        key: "account_index".into(),
                        label: "Account Index".into(),
                        kind: ParamFieldKind::Integer,
                        required: true,
                        placeholder: "例如 12345".into(),
                        help: "Lighter 账户编号（非负整数）".into(),
                    },
                    ParamField {
                        key: "l1_address".into(),
                        label: "L1 地址".into(),
                        kind: ParamFieldKind::Address,
                        required: false,
                        placeholder: "0x...".into(),
                        help: "可选，校验时核对绑定关系".into(),
                    },
                    ParamField {
                        key: "chain_id".into(),
                        label: "Chain ID".into(),
                        kind: ParamFieldKind::Integer,
                        required: false,
                        placeholder: "自定义网络必填".into(),
                        help: "预设网络可留空，自定义网络必填".into(),
                    },
                    ParamField {
                        key: "taker_fee_bp".into(),
                        label: "吃单手续费（bp）".into(),
                        kind: ParamFieldKind::Number,
                        required: false,
                        placeholder: "留空默认：Standard 0 / Plus 1.5 / Premium 3.5".into(),
                        help: "按该账户实际费率填写（每笔每边，单位 bp）；用于开平仓成本模型与手续费记账".into(),
                    },
                    ParamField {
                        key: "maker_fee_bp".into(),
                        label: "挂单手续费（bp）".into(),
                        kind: ParamFieldKind::Number,
                        required: false,
                        placeholder: "留空默认 0".into(),
                        help: "Maker 费率（负数表示返佣，单位 bp）".into(),
                    },
                ],
                readonly_params: vec![],
                secrets: SecretSchema::IndexedKeys {
                    slot_prefix: "api:".into(),
                    label: "API 私钥".into(),
                    index_min: 0,
                    index_max: 254,
                    placeholder: "十六进制私钥（32–160 位）".into(),
                    help: "可配置多把不同编号的 API key（实盘需要开仓与守护两把）".into(),
                },
            },
            source_schema: SourceSchema {
                has_scope: false,
                scope_key: None,
                scope_label: None,
                scope_placeholder: None,
                scopes_endpoint: None,
            },
            signer: self.signer_status(),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
