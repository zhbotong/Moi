//! Hyperliquid 交易与账户查询客户端。
//! 下单走 `POST /exchange`（L1 动作签名）；查询走 `POST /info`。响应解析是纯函数，便于离线测试。

use crate::sign::HlSigner;
use crate::wire::*;
use anyhow::{anyhow, bail, Context, Result};
use moi_accounts::HlNonce;
use moi_core::trade::{ClientId, DoneReason, OrderEvent, OrderEventKind, OrderReq};
use moi_core::{Px, Qty};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 一次下单的结果（已从 HL 响应解析）
#[derive(Debug, Clone, PartialEq)]
pub enum PlaceOutcome {
    Filled { total_sz: Qty, avg_px: Px, oid: u64 },
    Resting { oid: u64 },
    /// IOC 没有对手盘：不是故障，订单立即结束且零成交
    NoFill { msg: String },
    Rejected { msg: String },
}

/// 解析 `/exchange` 对 `order` 动作的响应（取第一条状态）。`Err` 表示整个响应无法理解或请求级失败。
pub fn parse_order_response(v: &Value) -> Result<PlaceOutcome> {
    match v.get("status").and_then(|s| s.as_str()) {
        Some("ok") => {}
        Some("err") => bail!("{}", v.get("response").map(|r| r.to_string()).unwrap_or_default()),
        _ => bail!("无法识别的响应: {v}"),
    }
    let st = v
        .pointer("/response/data/statuses/0")
        .ok_or_else(|| anyhow!("响应里没有 statuses: {v}"))?;
    if let Some(f) = st.get("filled") {
        let total_sz = Qty::parse(f.get("totalSz").and_then(|x| x.as_str()).unwrap_or("0")).unwrap_or(Qty::ZERO);
        let avg_px = Px::parse(f.get("avgPx").and_then(|x| x.as_str()).unwrap_or("0")).unwrap_or(Px::ZERO);
        let oid = f.get("oid").and_then(|x| x.as_u64()).unwrap_or(0);
        return Ok(PlaceOutcome::Filled { total_sz, avg_px, oid });
    }
    if let Some(r) = st.get("resting") {
        return Ok(PlaceOutcome::Resting { oid: r.get("oid").and_then(|x| x.as_u64()).unwrap_or(0) });
    }
    if let Some(e) = st.get("error").and_then(|e| e.as_str()) {
        // IOC 没吃到任何对手盘：订单立即结束，不算拒单
        if e.contains("could not immediately match") {
            return Ok(PlaceOutcome::NoFill { msg: e.to_string() });
        }
        return Ok(PlaceOutcome::Rejected { msg: e.to_string() });
    }
    bail!("无法识别的订单状态: {st}")
}

/// 把下单结果翻译成订单事件。Filled 的费用仅为估算；实盘网关不会使用这条估算成交，
/// 而是等待 userFills 的逐笔价格与实际手续费。
pub fn outcome_to_events(cid: ClientId, req_qty: Qty, outcome: &PlaceOutcome, ts_ms: i64, taker_fee_bp: f64) -> Vec<OrderEvent> {
    let ev = |kind| OrderEvent { ts_ms, cid, kind };
    match outcome {
        PlaceOutcome::Filled { total_sz, avg_px, .. } => {
            let notional = total_sz.to_f64() * avg_px.to_f64();
            let done = if total_sz.0 >= req_qty.0 { DoneReason::Filled } else { DoneReason::Expired };
            vec![
                ev(OrderEventKind::Acked),
                ev(OrderEventKind::Fill { qty: *total_sz, px: *avg_px, fee_usd: notional * taker_fee_bp / 1e4 }),
                ev(OrderEventKind::Done { reason: done }),
            ]
        }
        PlaceOutcome::Resting { .. } => vec![ev(OrderEventKind::Acked)],
        PlaceOutcome::NoFill { .. } => vec![ev(OrderEventKind::Acked), ev(OrderEventKind::Done { reason: DoneReason::Expired })],
        PlaceOutcome::Rejected { msg } => vec![ev(OrderEventKind::Rejected { reason: msg.clone() })],
    }
}

/// 一个持仓（`clearinghouseState.assetPositions[].position`）。除币名与数量外都是可选的，缺字段不报错。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HlPosition {
    pub coin: String,
    /// 带符号数量（多头为正）
    pub size: Qty,
    pub liq_px: Option<f64>,
    pub entry_px: Option<f64>,
    pub position_value: Option<f64>,
    pub unrealized_pnl: Option<f64>,
    pub margin_used: Option<f64>,
    pub leverage: Option<f64>,
}

/// 账户模式（`userAbstraction`）。它决定**钱记在哪本账上**：
/// 标准账户的 perp 余额记在各 dex 自己的 clearinghouse 里；统一账户把现货 USDC 直接当所有 perp 的保证金，
/// perp 侧的 `accountValue` 只剩“已锁在持仓上的那部分”（没有持仓时就是 0）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountMode {
    /// `default` / `disabled`
    Standard,
    /// `unifiedAccount`
    Unified,
    /// 其他取值（`portfolioMargin`、`dexAbstraction`…）或形状认不出来：**没有适配**，数字按标准账户读，可能偏低
    Other(String),
}

impl AccountMode {
    /// 给人看的名字（账户页、检测结果用）
    pub fn label(&self) -> String {
        match self {
            AccountMode::Standard => "标准账户".into(),
            AccountMode::Unified => "统一账户".into(),
            AccountMode::Other(s) => format!("`{s}` 模式"),
        }
    }
}

/// 解析 `userAbstraction`：响应是一个裸字符串。认不出来的形状归入 [`AccountMode::Other`]，而不是猜成标准账户。
pub fn parse_user_abstraction(v: &Value) -> AccountMode {
    match v.as_str() {
        Some("default") | Some("disabled") => AccountMode::Standard,
        Some("unifiedAccount") => AccountMode::Unified,
        Some(s) => AccountMode::Other(s.to_string()),
        None => AccountMode::Other("?".into()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountSnapshot {
    pub equity_usd: f64,
    pub margin_used_usd: f64,
    /// 可提 / 可用余额。标准账户取 `withdrawable`（字段缺失时为 None）；统一账户取现货 USDC 的 `tokenToAvailableAfterMaintenance`
    pub withdrawable_usd: Option<f64>,
    pub positions: Vec<HlPosition>,
    pub time_ms: Option<i64>,
    /// 这份快照是按哪种账户模式折算的（[`parse_clearinghouse`] 单独解析时恒为 `Standard`，`HlInfo::account` 会改成真实模式）
    pub mode: AccountMode,
}

/// 现货里的 USDC（token 0）。统一账户的保证金就从这里出。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpotCollateral {
    /// 总额，**已含**永续持仓的浮动盈亏（实测：盈亏每变一点，`total` 同步变一点）
    pub total: f64,
    /// 被占用的部分（持仓保证金 + 挂单占用）
    pub hold: f64,
    /// `tokenToAvailableAfterMaintenance` 里 token 0 的值；缺失时用 `total − hold`
    pub available: f64,
}

/// 解析 `spotClearinghouseState` 里的 USDC。没有 `balances` 数组返回 None；有数组但没有 USDC 记为全 0（账户里只有别的币）。
pub fn parse_spot_collateral(v: &Value) -> Option<SpotCollateral> {
    let bal = v.get("balances")?.as_array()?;
    let usdc = bal.iter().find(|b| b.get("token").and_then(|t| t.as_u64()) == Some(0));
    let total = usdc.and_then(|b| opt_f64(b.get("total"))).unwrap_or(0.0);
    let hold = usdc.and_then(|b| opt_f64(b.get("hold"))).unwrap_or(0.0);
    let available = v
        .get("tokenToAvailableAfterMaintenance")
        .and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|e| e.get(0).and_then(|t| t.as_u64()) == Some(0)))
        .and_then(|e| opt_f64(e.get(1)))
        .unwrap_or((total - hold).max(0.0));
    Some(SpotCollateral { total, hold, available })
}

/// 把统一账户的现货抵押品折算进快照：权益 = USDC 总额，占用 = USDC 被占用部分，可用 = 维持保证金之后的可用额。
/// 持仓与时间戳保持 perp 侧的原值。占用取两边较大者：perp 侧的 `totalMarginUsed` 只统计这一个 dex，现货的 `hold` 则是整个账户的。
pub fn apply_unified(snap: &mut AccountSnapshot, sp: &SpotCollateral) {
    snap.equity_usd = sp.total;
    snap.margin_used_usd = sp.hold.max(snap.margin_used_usd);
    snap.withdrawable_usd = Some(sp.available);
    snap.mode = AccountMode::Unified;
}

fn f64_of(v: Option<&Value>) -> f64 {
    opt_f64(v).unwrap_or(0.0)
}

/// HL 的数值大多是字符串，偶尔是数字；两种都接受
fn opt_f64(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// 解析 `clearinghouseState`（REST 或 WS 推送里的同名对象）。WS 的包装层字段不同，所以先在 value 里找到含 `assetPositions` 的那一层。
pub fn parse_clearinghouse(v: &Value) -> Option<AccountSnapshot> {
    fn find<'a>(v: &'a Value) -> Option<&'a Value> {
        if v.get("assetPositions").is_some() {
            return Some(v);
        }
        match v {
            Value::Object(m) => m.values().find_map(find),
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let c = find(v)?;
    let ms = c.get("marginSummary");
    let positions = c
        .get("assetPositions")?
        .as_array()?
        .iter()
        .filter_map(|p| {
            let p = p.get("position")?;
            Some(HlPosition {
                coin: p.get("coin")?.as_str()?.to_string(),
                size: Qty::parse(p.get("szi")?.as_str()?)?,
                liq_px: opt_f64(p.get("liquidationPx")),
                entry_px: opt_f64(p.get("entryPx")),
                position_value: opt_f64(p.get("positionValue")),
                unrealized_pnl: opt_f64(p.get("unrealizedPnl")),
                margin_used: opt_f64(p.get("marginUsed")),
                leverage: opt_f64(p.pointer("/leverage/value")),
            })
        })
        .collect();
    Some(AccountSnapshot {
        equity_usd: f64_of(ms.and_then(|m| m.get("accountValue"))),
        margin_used_usd: f64_of(ms.and_then(|m| m.get("totalMarginUsed"))),
        withdrawable_usd: opt_f64(c.get("withdrawable")),
        positions,
        time_ms: c.get("time").and_then(|t| t.as_i64()),
        mode: AccountMode::Standard,
    })
}

/// 账户上已授权的 agent（`extraAgents`）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HlAgent {
    /// 小写的 0x 地址
    pub address: String,
    pub name: Option<String>,
    pub valid_until_ms: Option<i64>,
}

/// 解析 `extraAgents`：数组，每项至少有 `address`。形状不对返回 None（调用方应当降级为"跳过"而不是判失败）。
pub fn parse_extra_agents(v: &Value) -> Option<Vec<HlAgent>> {
    let a = v.as_array()?;
    Some(
        a.iter()
            .filter_map(|x| {
                Some(HlAgent {
                    address: x.get("address")?.as_str()?.to_lowercase(),
                    name: x.get("name").and_then(|n| n.as_str()).map(String::from),
                    valid_until_ms: x.get("validUntil").and_then(|t| t.as_i64()),
                })
            })
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum OrderStatus {
    Unknown,
    Open,
    Filled,
    Canceled,
    Other(String),
}

pub fn parse_order_status(v: &Value) -> OrderStatus {
    match v.get("status").and_then(|s| s.as_str()) {
        Some("unknownOid") => OrderStatus::Unknown,
        Some("order") => match v.pointer("/order/status").and_then(|s| s.as_str()) {
            Some("open") => OrderStatus::Open,
            Some("filled") => OrderStatus::Filled,
            Some(s) if s.to_lowercase().contains("cancel") || s.to_lowercase().contains("reject") => OrderStatus::Canceled,
            Some(s) => OrderStatus::Other(s.to_string()),
            None => OrderStatus::Other("order".into()),
        },
        Some(s) => OrderStatus::Other(s.to_string()),
        None => OrderStatus::Other("?".into()),
    }
}

/// 只读查询客户端：只需要账户地址，**不需要任何密钥**（`/info` 是公开接口）。
/// 地址必须是主账户 / 子账户地址，用 agent 地址查询会返回空（HL3）。
#[derive(Clone)]
pub struct HlInfo {
    http: reqwest::Client,
    base: String,
    pub user: String,
    /// 账户模式缓存（克隆之间共享）。模式几乎不变，而持仓轮询每 1.5 秒一次，不值得每次都多问一遍
    mode: Arc<Mutex<Option<(Instant, AccountMode)>>>,
}

/// 账户模式缓存多久重新问一次。用户在 Hyperliquid 上切换模式后，最迟这么久 Moi 的读数就会跟上
const MODE_TTL: Duration = Duration::from_secs(300);

impl HlInfo {
    pub fn new(http: reqwest::Client, base: &str, user: &str) -> Self {
        Self { http, base: base.trim_end_matches('/').to_string(), user: user.to_string(), mode: Arc::new(Mutex::new(None)) }
    }

    async fn post(&self, body: Value) -> Result<Value> {
        Ok(self.http.post(format!("{}/info", self.base)).json(&body).send().await?.error_for_status()?.json().await?)
    }

    /// 只读 perp 侧的 `clearinghouseState`（指定 dex 的那本账）。**不看账户模式**：统一账户的钱在现货里，这里会读到 0。
    /// 要拿真实余额用 [`HlInfo::account`]。
    pub async fn clearinghouse(&self, dex: &str) -> Result<AccountSnapshot> {
        let v = self.post(json!({"type":"clearinghouseState","user":self.user,"dex":dex})).await?;
        parse_clearinghouse(&v).ok_or_else(|| anyhow!("无法解析 clearinghouseState: {v}"))
    }

    /// 账户模式，带缓存。刷新失败时沿用过期的旧值（模式很少变）；一次都没取到过则报错。
    pub async fn account_mode(&self) -> Result<AccountMode> {
        let cached = self.mode.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((at, m)) = &cached {
            if at.elapsed() < MODE_TTL {
                return Ok(m.clone());
            }
        }
        match self.post(json!({"type":"userAbstraction","user":self.user})).await {
            Ok(v) => {
                let m = parse_user_abstraction(&v);
                *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), m.clone()));
                Ok(m)
            }
            Err(e) => match cached {
                Some((_, m)) => {
                    tracing::warn!("userAbstraction 刷新失败，沿用旧值 {m:?}: {e:#}");
                    Ok(m)
                }
                None => Err(e.context("查询账户模式（userAbstraction）失败")),
            },
        }
    }

    /// 账户快照：持仓来自指定 dex 的 `clearinghouseState`，权益 / 占用 / 可用额按账户模式折算。
    /// 统一账户另外读一次 `spotClearinghouseState`，用现货 USDC 作权益（perp 侧在统一账户里读不到余额）。
    pub async fn account(&self, dex: &str) -> Result<AccountSnapshot> {
        let mode = self.account_mode().await?;
        if mode != AccountMode::Unified {
            let mut snap = self.clearinghouse(dex).await?;
            snap.mode = mode;
            return Ok(snap);
        }
        let (mut snap, sp) = futures_util::future::try_join(self.clearinghouse(dex), async {
            let v = self.post(json!({"type":"spotClearinghouseState","user":self.user})).await?;
            parse_spot_collateral(&v).ok_or_else(|| anyhow!("无法解析 spotClearinghouseState: {v}"))
        })
        .await?;
        apply_unified(&mut snap, &sp);
        Ok(snap)
    }

    /// 最近的成交（用于对账：按 cloid 找回丢失的成交回报）
    pub async fn user_fills(&self) -> Result<Vec<HlFill>> {
        let v = self.post(json!({"type":"userFills","user":self.user})).await?;
        Ok(parse_user_fills(&v))
    }

    pub async fn order_status(&self, cloid_hex: &str) -> Result<OrderStatus> {
        let v = self.post(json!({"type":"orderStatus","user":self.user,"oid":cloid_hex})).await?;
        Ok(parse_order_status(&v))
    }

    /// `(已用请求数, 额度上限)`：可用来校准令牌桶
    pub async fn rate_limit(&self) -> Result<(u64, u64)> {
        let v = self.post(json!({"type":"userRateLimit","user":self.user})).await?;
        Ok((v["nRequestsUsed"].as_u64().unwrap_or(0), v["nRequestsCap"].as_u64().unwrap_or(0)))
    }

    /// 当前挂单：(币名, cloid)；没有 cloid 的（不是本程序下的单）cloid 为 None
    pub async fn open_orders(&self, dex: &str) -> Result<Vec<(String, Option<String>)>> {
        let v = self.post(json!({"type":"openOrders","user":self.user,"dex":dex})).await?;
        // 不是数组（比如 HTTP 200 带一个 {"error": …}）必须报错：当成“没有挂单”会让全撤静默地什么都不做
        let a = v.as_array().ok_or_else(|| anyhow::anyhow!("openOrders 的响应不是数组：{}", v.to_string().chars().take(200).collect::<String>()))?;
        Ok(a.iter().filter_map(|o| Some((o.get("coin")?.as_str()?.to_string(), o.get("cloid").and_then(|c| c.as_str()).map(|s| s.to_lowercase())))).collect())
    }

    /// 账户上已授权的 agent 列表，用来确认某个 agent 钱包仍被授权。
    /// 响应形状不符预期时返回 `Ok(None)`（调用方当作"无法确认"，而不是失败）。
    pub async fn extra_agents(&self) -> Result<Option<Vec<HlAgent>>> {
        let v = self.post(json!({"type":"extraAgents","user":self.user})).await?;
        Ok(parse_extra_agents(&v))
    }
}

pub struct HlExchange {
    info: HlInfo,
    signer: HlSigner,
    /// 子账户 / vault 地址（用 `vaultAddress` 字段交易）；主账户为 None
    vault: Option<[u8; 20]>,
    nonce: HlNonce,
}

/// 只读查询方法（`clearinghouse` / `user_fills` / `rate_limit` …）和 `user` 字段直接从 `HlInfo` 继承
impl std::ops::Deref for HlExchange {
    type Target = HlInfo;
    fn deref(&self) -> &HlInfo {
        &self.info
    }
}

#[derive(Serialize)]
struct ExchangeBody<'a, T: Serialize> {
    action: &'a T,
    nonce: u64,
    signature: &'a crate::sign::Signature,
    #[serde(rename = "vaultAddress", skip_serializing_if = "Option::is_none")]
    vault_address: Option<String>,
}

impl HlExchange {
    pub fn new(http: reqwest::Client, base: &str, signer: HlSigner, vault: Option<[u8; 20]>, user: &str) -> Self {
        Self { info: HlInfo::new(http, base, user), signer, vault, nonce: HlNonce::default() }
    }

    /// 签名一个 L1 动作，得到可直接 POST 的请求体（同步、很快）。调用方持锁签名、放锁后再发送，
    /// 这样慢的网络请求不会阻塞其他订单的签名。
    pub fn prepare_action<T: Serialize>(&mut self, action: &T, now_ms: i64) -> Result<String> {
        let nonce = self.nonce.next(now_ms) as u64;
        let sig = self.signer.sign_l1_action(action, self.vault, nonce, None)?;
        let body = ExchangeBody { action, nonce, signature: &sig, vault_address: self.vault.map(|a| format!("0x{}", hex::encode(a))) };
        Ok(serde_json::to_string(&body)?)
    }

    pub fn exchange_url(&self) -> String {
        format!("{}/exchange", self.info.base)
    }
    pub fn http(&self) -> reqwest::Client {
        self.info.http.clone()
    }
    pub fn info(&self) -> HlInfo {
        self.info.clone()
    }

    /// 签名并发送一个 L1 动作，返回原始 JSON 响应
    pub async fn post_action<T: Serialize>(&mut self, action: &T, now_ms: i64) -> Result<Value> {
        let body = self.prepare_action(action, now_ms)?;
        post_prepared(&self.info.http, &self.exchange_url(), body).await
    }

    /// 下单请求体：返回 `(请求体, cloid 十六进制)`，cloid 要记下来，对账时用它查订单
    pub fn prepare_place(&mut self, req: &OrderReq, asset: u32, now_ms: i64) -> Result<(String, String)> {
        let cloid = req.cid.hl_hex(rand5(now_ms, req.cid));
        let w = order_wire(asset, req.side == moi_core::trade::Side::Buy, req.limit_px, req.qty, req.reduce_only, req.tif, Some(cloid.clone()));
        Ok((self.prepare_action(&OrderAction::new(vec![w]), now_ms)?, cloid))
    }

    /// 下单（单笔）。`asset` 是 `100000 + dex下标×10000 + meta序号`。
    pub async fn place(&mut self, req: &OrderReq, asset: u32, now_ms: i64) -> Result<PlaceOutcome> {
        let (body, _) = self.prepare_place(req, asset, now_ms)?;
        let v = post_prepared(&self.info.http, &self.exchange_url(), body).await?;
        parse_order_response(&v)
    }

    pub fn prepare_cancel(&mut self, asset: u32, cloid_hex: &str, now_ms: i64) -> Result<String> {
        self.prepare_action(&CancelByCloidAction::new(vec![CancelByCloidItem { asset, cloid: cloid_hex.to_string() }]), now_ms)
    }

    pub async fn cancel_by_cloid(&mut self, asset: u32, cloid_hex: &str, now_ms: i64) -> Result<Value> {
        self.post_action(&CancelByCloidAction::new(vec![CancelByCloidItem { asset, cloid: cloid_hex.to_string() }]), now_ms).await
    }

    pub fn prepare_update_leverage(&mut self, asset: u32, leverage: u32, is_cross: bool, now_ms: i64) -> Result<String> {
        let action = if is_cross { UpdateLeverageAction::cross(asset, leverage) } else { UpdateLeverageAction::isolated(asset, leverage) };
        self.prepare_action(&action, now_ms)
    }

    /// 设置这个标的的全仓或逐仓杠杆；HIP-3 是否允许全仓由调用方先按市场元数据检查。
    pub async fn update_leverage(&mut self, asset: u32, leverage: u32, is_cross: bool, now_ms: i64) -> Result<Value> {
        let action = if is_cross { UpdateLeverageAction::cross(asset, leverage) } else { UpdateLeverageAction::isolated(asset, leverage) };
        self.post_action(&action, now_ms).await
    }

    /// 死人开关：`time_ms` 须晚于当前时间至少 5 秒
    pub async fn schedule_cancel(&mut self, time_ms: Option<u64>, now_ms: i64) -> Result<Value> {
        let a = match time_ms {
            Some(t) => ScheduleCancelAction::at(t),
            None => ScheduleCancelAction::clear(),
        };
        self.post_action(&a, now_ms).await
    }

    pub fn signer_address(&self) -> String {
        self.signer.address()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CancelOutcome {
    Success,
    /// “订单从未挂出、已被撤销或已成交”：结果不明，要对账才知道到底是撤掉了还是成交了
    AlreadyGone(String),
    Error(String),
}

pub fn parse_cancel_response(v: &Value) -> CancelOutcome {
    if v.get("status").and_then(|s| s.as_str()) != Some("ok") {
        return CancelOutcome::Error(v.to_string());
    }
    match v.pointer("/response/data/statuses/0") {
        Some(Value::String(s)) if s == "success" => CancelOutcome::Success,
        Some(st) => {
            let msg = st.get("error").and_then(|e| e.as_str()).unwrap_or("").to_string();
            if msg.contains("never placed") || msg.contains("already canceled") || msg.contains("filled") {
                CancelOutcome::AlreadyGone(msg)
            } else {
                CancelOutcome::Error(if msg.is_empty() { st.to_string() } else { msg })
            }
        }
        None => CancelOutcome::Error(v.to_string()),
    }
}

/// WS `userFills` 推送：`(是否快照, 成交列表)`。快照是历史成交，不应当作新成交处理。
pub fn parse_ws_user_fills(v: &Value) -> (bool, Vec<HlFill>) {
    let d = v.get("data").unwrap_or(v);
    let snap = d.get("isSnapshot").and_then(|x| x.as_bool()).unwrap_or(false);
    (snap, d.get("fills").map(parse_user_fills).unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq)]
pub struct HlOrderUpdate {
    pub cloid: Option<String>,
    pub oid: u64,
    /// open / filled / canceled / rejected / marginCanceled …
    pub status: String,
    pub ts_ms: i64,
}

/// WS `orderUpdates` 推送：订单状态变化
pub fn parse_ws_order_updates(v: &Value) -> Vec<HlOrderUpdate> {
    let d = v.get("data").unwrap_or(v);
    d.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|u| {
                    let o = u.get("order")?;
                    Some(HlOrderUpdate {
                        cloid: o.get("cloid").and_then(|c| c.as_str()).map(|s| s.to_lowercase()),
                        oid: o.get("oid").and_then(|x| x.as_u64()).unwrap_or(0),
                        status: u.get("status")?.as_str()?.to_string(),
                        ts_ms: u.get("statusTimestamp").and_then(|x| x.as_i64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 发送已签名的请求体（带超时）
pub async fn post_prepared(http: &reqwest::Client, url: &str, body: String) -> Result<Value> {
    let r = http
        .post(url)
        .header("content-type", "application/json")
        .timeout(std::time::Duration::from_secs(8))
        .body(body)
        .send()
        .await
        .context("发送 /exchange 失败")?;
    let status = r.status();
    if !status.is_success() {
        // 非 2xx（网关错误、限流等）：订单是否到达不明，按传输错误处理，交给超时与对账
        bail!("/exchange 返回 HTTP {status}");
    }
    r.json().await.with_context(|| format!("/exchange 响应不是 JSON（HTTP {status}）"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct HlFill {
    pub coin: String,
    pub px: Px,
    pub sz: Qty,
    pub fee_usd: f64,
    pub tid: u64,
    pub time_ms: i64,
    pub cloid: Option<String>,
    pub oid: u64,
}

/// 解析 `userFills`；没有 cloid 的成交（不是本程序下的单）也保留，由调用方按 cloid 过滤。
pub fn parse_user_fills(v: &Value) -> Vec<HlFill> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    Some(HlFill {
                        coin: f.get("coin")?.as_str()?.to_string(),
                        px: Px::parse(f.get("px")?.as_str()?)?,
                        sz: Qty::parse(f.get("sz")?.as_str()?)?,
                        fee_usd: f.get("fee").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0),
                        tid: f.get("tid").and_then(|x| x.as_u64()).unwrap_or(0),
                        time_ms: f.get("time").and_then(|x| x.as_i64()).unwrap_or(0),
                        cloid: f.get("cloid").and_then(|x| x.as_str()).map(|s| s.to_lowercase()),
                        oid: f.get("oid").and_then(|x| x.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// cloid 末尾 5 字节的随机部分：由时间与订单身份派生，保证同一订单重试时不重复。
fn rand5(now_ms: i64, cid: ClientId) -> [u8; 5] {
    let x = mix64(now_ms as u64 ^ cid.intent.rotate_left(17) ^ ((cid.attempt as u64) << 40));
    [x as u8, (x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8, (x >> 32) as u8]
}
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cid() -> ClientId {
        ClientId { lane: 1, intent: 7, leg: 0, attempt: 0 }
    }

    #[test]
    fn parse_filled_resting_nofill_rejected() {
        let filled = json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"2.666","avgPx":"187.52","oid":77738308}}]}}});
        assert_eq!(parse_order_response(&filled).unwrap(), PlaceOutcome::Filled { total_sz: Qty::parse("2.666").unwrap(), avg_px: Px::parse("187.52").unwrap(), oid: 77738308 });
        let resting = json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":123}}]}}});
        assert_eq!(parse_order_response(&resting).unwrap(), PlaceOutcome::Resting { oid: 123 });
        let nofill = json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order could not immediately match against any resting orders. asset=200014"}]}}});
        assert!(matches!(parse_order_response(&nofill).unwrap(), PlaceOutcome::NoFill { .. }));
        let rej = json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Insufficient margin to place order. asset=200014"}]}}});
        assert!(matches!(parse_order_response(&rej).unwrap(), PlaceOutcome::Rejected { .. }));
        // 请求级失败
        let err = json!({"status":"err","response":"User or API Wallet 0x... does not exist."});
        assert!(parse_order_response(&err).is_err());
        assert!(parse_order_response(&json!({"foo":1})).is_err());
    }

    #[test]
    fn outcomes_become_ordered_events() {
        let o = PlaceOutcome::Filled { total_sz: Qty::parse("2").unwrap(), avg_px: Px::parse("100").unwrap(), oid: 1 };
        let evs = outcome_to_events(cid(), Qty::parse("2").unwrap(), &o, 10, 0.9);
        assert!(matches!(evs[0].kind, OrderEventKind::Acked));
        match &evs[1].kind {
            OrderEventKind::Fill { qty, px, fee_usd } => {
                assert_eq!(*qty, Qty::parse("2").unwrap());
                assert_eq!(*px, Px::parse("100").unwrap());
                assert!((fee_usd - 0.018).abs() < 1e-9); // 200 × 0.9bp
            }
            x => panic!("{x:?}"),
        }
        assert!(matches!(evs[2].kind, OrderEventKind::Done { reason: DoneReason::Filled }));
        // 部分成交 → Expired
        let evs = outcome_to_events(cid(), Qty::parse("3").unwrap(), &o, 10, 0.9);
        assert!(matches!(evs[2].kind, OrderEventKind::Done { reason: DoneReason::Expired }));
        // 无对手盘：零成交、Expired，不是拒单
        let evs = outcome_to_events(cid(), Qty::parse("3").unwrap(), &PlaceOutcome::NoFill { msg: "x".into() }, 10, 0.9);
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[1].kind, OrderEventKind::Done { reason: DoneReason::Expired }));
        let evs = outcome_to_events(cid(), Qty::parse("3").unwrap(), &PlaceOutcome::Rejected { msg: "m".into() }, 10, 0.9);
        assert!(matches!(&evs[0].kind, OrderEventKind::Rejected { reason } if reason == "m"));
    }

    #[test]
    fn clearinghouse_rest_and_ws_shapes() {
        // 实测的 REST 形状（公开地址）
        let rest = json!({"marginSummary":{"accountValue":"148556.07","totalNtlPos":"0.0","totalRawUsd":"148556.07","totalMarginUsed":"0.0"},"assetPositions":[],"time":1794029129448i64});
        let s = parse_clearinghouse(&rest).unwrap();
        assert!((s.equity_usd - 148556.07).abs() < 1e-6);
        assert!(s.positions.is_empty());
        assert_eq!(s.time_ms, Some(1794029129448));
        // WS 推送带包装层；持仓里有强平价
        let ws = json!({"dex":"io","user":"0xabc","clearinghouseState":{"marginSummary":{"accountValue":"5000","totalMarginUsed":"700.5"},"assetPositions":[
            {"type":"oneWay","position":{"coin":"io:NVDA","szi":"-2.666","entryPx":"187.5","liquidationPx":"240.1","marginUsed":"166.6"}},
            {"type":"oneWay","position":{"coin":"io:AAPL","szi":"1.5"}}],"time":5}});
        let s = parse_clearinghouse(&ws).unwrap();
        assert_eq!(s.margin_used_usd, 700.5);
        assert_eq!(s.positions.len(), 2);
        let p0 = &s.positions[0];
        assert_eq!((p0.coin.as_str(), p0.size, p0.liq_px, p0.entry_px, p0.margin_used), ("io:NVDA", Qty::parse("-2.666").unwrap(), Some(240.1), Some(187.5), Some(166.6)));
        assert_eq!(s.positions[1].liq_px, None);
        assert_eq!(s.positions[1].entry_px, None);
        assert_eq!(s.withdrawable_usd, None);
        assert!(parse_clearinghouse(&json!({"x":1})).is_none());
    }

    #[test]
    fn clearinghouse_rich_fields_are_optional() {
        let v = json!({"marginSummary":{"accountValue":"1000.5","totalMarginUsed":"100"},"withdrawable":"850.25","assetPositions":[
            {"type":"oneWay","position":{"coin":"BTC","szi":"0.5","entryPx":"60000.0","positionValue":"30100","unrealizedPnl":"-12.5","liquidationPx":null,"marginUsed":"100","leverage":{"type":"isolated","value":3}}}],"time":9});
        let s = parse_clearinghouse(&v).unwrap();
        assert_eq!(s.withdrawable_usd, Some(850.25));
        let p = &s.positions[0];
        assert_eq!((p.entry_px, p.position_value, p.unrealized_pnl, p.liq_px, p.leverage), (Some(60000.0), Some(30100.0), Some(-12.5), None, Some(3.0)));
    }

    #[test]
    fn user_abstraction_modes() {
        assert_eq!(parse_user_abstraction(&json!("default")), AccountMode::Standard);
        assert_eq!(parse_user_abstraction(&json!("disabled")), AccountMode::Standard);
        assert_eq!(parse_user_abstraction(&json!("unifiedAccount")), AccountMode::Unified);
        // 没适配的模式 / 认不出的形状不能被当成标准账户悄悄读成 0
        assert_eq!(parse_user_abstraction(&json!("portfolioMargin")), AccountMode::Other("portfolioMargin".into()));
        assert_eq!(parse_user_abstraction(&json!({})), AccountMode::Other("?".into()));
        assert_eq!(parse_user_abstraction(&json!(null)), AccountMode::Other("?".into()));
    }

    /// 形状取自 2026-11 对真实接口的实测：统一账户，只有现货 USDC，没有任何 perp 持仓
    #[test]
    fn unified_account_without_positions_reads_spot_usdc() {
        let ch = json!({"marginSummary":{"accountValue":"0.0","totalNtlPos":"0.0","totalRawUsd":"0.0","totalMarginUsed":"0.0"},"crossMarginSummary":{"accountValue":"0.0"},"crossMaintenanceMarginUsed":"0.0","withdrawable":"0.0","assetPositions":[],"time":1794306629038i64});
        let spot = json!({"balances":[{"coin":"USDC","token":0,"total":"1211.13269395","hold":"0.0","entryNtl":"0.0"},{"coin":"HYPE","token":150,"total":"0.00589046","hold":"0.0","entryNtl":"0.24751975"}],"tokenToAvailableAfterMaintenance":[[0,"1211.13269395"]]});
        let mut s = parse_clearinghouse(&ch).unwrap();
        assert_eq!((s.equity_usd, s.withdrawable_usd, s.mode.clone()), (0.0, Some(0.0), AccountMode::Standard), "改之前 perp 侧就是这样读成 0 的");
        apply_unified(&mut s, &parse_spot_collateral(&spot).unwrap());
        assert_eq!((s.equity_usd, s.margin_used_usd, s.withdrawable_usd, s.mode), (1211.13269395, 0.0, Some(1211.13269395), AccountMode::Unified));
        assert_eq!(s.time_ms, Some(1794306629038));
    }

    /// 统一账户 + `io` 上有一笔逐仓持仓：perp 侧 accountValue 只剩锁在持仓上的保证金（= 现货 hold），总额在现货里
    #[test]
    fn unified_account_with_isolated_position_keeps_positions_and_takes_totals_from_spot() {
        let ch = json!({"marginSummary":{"accountValue":"64.106678","totalNtlPos":"321.93252","totalRawUsd":"-257.825842","totalMarginUsed":"64.106678"},"withdrawable":"0.0","assetPositions":[
            {"type":"oneWay","position":{"coin":"io:SNDK","szi":"0.3627","positionValue":"321.93252","unrealizedPnl":"-0.182817","marginUsed":"64.106678","leverage":{"type":"isolated","value":5,"rawUsd":"-257.825842"}}}],"time":7});
        let spot = json!({"balances":[{"coin":"USDC","token":0,"total":"247.02586001","hold":"64.106678","entryNtl":"0.0"}],"tokenToAvailableAfterMaintenance":[[0,"182.91918201"],[268,"0.01"]]});
        let mut s = parse_clearinghouse(&ch).unwrap();
        apply_unified(&mut s, &parse_spot_collateral(&spot).unwrap());
        assert_eq!((s.equity_usd, s.margin_used_usd, s.withdrawable_usd), (247.02586001, 64.106678, Some(182.91918201)));
        assert_eq!(s.positions.len(), 1);
        assert_eq!(s.positions[0].coin, "io:SNDK");
        assert_eq!(s.positions[0].unrealized_pnl, Some(-0.182817));
    }

    #[test]
    fn spot_collateral_edge_cases() {
        // 账户里只有别的币：USDC 记 0，不是解析失败
        let c = parse_spot_collateral(&json!({"balances":[{"coin":"HYPE","token":150,"total":"3","hold":"0"}]})).unwrap();
        assert_eq!((c.total, c.hold, c.available), (0.0, 0.0, 0.0));
        // 没有 tokenToAvailableAfterMaintenance：用 total − hold；hold 比 total 大时不出负数
        let c = parse_spot_collateral(&json!({"balances":[{"coin":"USDC","token":0,"total":"100","hold":"30"}]})).unwrap();
        assert_eq!(c.available, 70.0);
        let c = parse_spot_collateral(&json!({"balances":[{"coin":"USDC","token":0,"total":"10","hold":"30"}]})).unwrap();
        assert_eq!(c.available, 0.0);
        // 数字也接受
        let c = parse_spot_collateral(&json!({"balances":[{"token":0,"total":5.5,"hold":1}],"tokenToAvailableAfterMaintenance":[[0,4.0]]})).unwrap();
        assert_eq!((c.total, c.hold, c.available), (5.5, 1.0, 4.0));
        // 形状不对 → None（调用方报错，而不是当成 0）
        assert!(parse_spot_collateral(&json!({})).is_none());
        assert!(parse_spot_collateral(&json!({"balances":"x"})).is_none());
        // 占用取两边较大者
        let mut s = parse_clearinghouse(&json!({"marginSummary":{"accountValue":"90","totalMarginUsed":"90"},"assetPositions":[]})).unwrap();
        apply_unified(&mut s, &SpotCollateral { total: 200.0, hold: 50.0, available: 110.0 });
        assert_eq!(s.margin_used_usd, 90.0);
    }

    #[test]
    fn extra_agents_shapes() {
        let v = json!([{"address":"0xAbC0000000000000000000000000000000000001","name":"bot","validUntil":1794029129448i64},{"address":"0x2","name":null},{"nope":1}]);
        let a = parse_extra_agents(&v).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].address, "0xabc0000000000000000000000000000000000001");
        assert_eq!((a[0].name.as_deref(), a[0].valid_until_ms), (Some("bot"), Some(1794029129448)));
        assert_eq!(a[1].valid_until_ms, None);
        assert_eq!(parse_extra_agents(&json!([])).unwrap().len(), 0);
        // 形状不对：无法确认，而不是"没有授权"
        assert!(parse_extra_agents(&json!({"error":"x"})).is_none());
    }

    #[test]
    fn user_fills_parsing() {
        let v = json!([
            {"coin":"io:NVDA","px":"187.52","sz":"1.5","side":"A","time":1794029000000i64,"fee":"0.0253","tid":991,"oid":5,"cloid":"0x01000100000000070000a1b2c3d4e5f6"},
            {"coin":"io:AAPL","px":"342.1","sz":"1","fee":"0.03","tid":992,"oid":6},
            {"bad":1}
        ]);
        let f = parse_user_fills(&v);
        assert_eq!(f.len(), 2);
        assert_eq!((f[0].tid, f[0].oid), (991, 5));
        assert_eq!(f[0].sz, Qty::parse("1.5").unwrap());
        assert!((f[0].fee_usd - 0.0253).abs() < 1e-12);
        assert_eq!(f[1].cloid, None);
    }

    #[test]
    fn prepare_place_signs_and_carries_cloid() {
        let signer = HlSigner::from_hex("0x0123456789012345678901234567890123456789012345678901234567890123", true).unwrap();
        let mut ex = HlExchange::new(reqwest::Client::new(), "http://127.0.0.1:1/", signer, None, "0xuser");
        let req = OrderReq {
            cid: ClientId { lane: 1, intent: 9, leg: 0, attempt: 0 }, venue: moi_core::Venue::Hyperliquid, pair: 0, side: moi_core::trade::Side::Sell,
            qty: Qty::parse("2.666").unwrap(), limit_px: Px::parse("187.5").unwrap(), tif: moi_core::trade::Tif::Ioc, reduce_only: false,
            class: moi_core::trade::Class::Open, expire_ms: None,
        };
        let (body, cloid) = ex.prepare_place(&req, 200014, 1_000).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["action"]["type"], "order");
        assert_eq!(v["action"]["orders"][0]["a"], 200014);
        assert_eq!(v["action"]["orders"][0]["b"], false);
        assert_eq!(v["action"]["orders"][0]["c"], cloid.as_str());
        assert_eq!(v["nonce"], 1_000);
        assert!(v["signature"]["r"].as_str().unwrap().starts_with("0x") && (27..=28).contains(&v["signature"]["v"].as_u64().unwrap()));
        // cloid 能还原回订单身份
        let raw = u128::from_str_radix(cloid.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(ClientId::from_hl(raw), Some(req.cid));
        // nonce 严格递增
        let (b2, _) = ex.prepare_place(&req, 200014, 1_000).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&b2).unwrap()["nonce"], 1_001);
    }

    #[test]
    fn cancel_and_ws_message_parsing() {
        assert_eq!(parse_cancel_response(&json!({"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}})), CancelOutcome::Success);
        assert!(matches!(parse_cancel_response(&json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=1"}]}}})), CancelOutcome::AlreadyGone(_)));
        assert!(matches!(parse_cancel_response(&json!({"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Too many cancels"}]}}})), CancelOutcome::Error(_)));
        assert!(matches!(parse_cancel_response(&json!({"status":"err","response":"x"})), CancelOutcome::Error(_)));
        let snap = json!({"channel":"userFills","data":{"isSnapshot":true,"user":"0xabc","fills":[{"coin":"io:NVDA","px":"187.5","sz":"1","fee":"0.01","tid":1,"oid":2}]}});
        let (is_snap, f) = parse_ws_user_fills(&snap);
        assert!(is_snap && f.len() == 1);
        let live = json!({"channel":"userFills","data":{"user":"0xabc","fills":[{"coin":"io:NVDA","px":"187.5","sz":"1","fee":"0.01","tid":3,"oid":4,"cloid":"0xABCDEF"}]}});
        let (is_snap, f) = parse_ws_user_fills(&live);
        assert!(!is_snap && f[0].cloid.as_deref() == Some("0xabcdef"));
        let ou = json!({"channel":"orderUpdates","data":[{"order":{"coin":"io:NVDA","oid":9,"cloid":"0x01"},"status":"canceled","statusTimestamp":1794029000000i64},{"bad":1}]});
        let u = parse_ws_order_updates(&ou);
        assert_eq!(u, vec![HlOrderUpdate { cloid: Some("0x01".into()), oid: 9, status: "canceled".into(), ts_ms: 1794029000000 }]);
    }

    #[test]
    fn order_status_shapes() {
        assert_eq!(parse_order_status(&json!({"status":"unknownOid"})), OrderStatus::Unknown);
        assert_eq!(parse_order_status(&json!({"status":"order","order":{"status":"open"}})), OrderStatus::Open);
        assert_eq!(parse_order_status(&json!({"status":"order","order":{"status":"filled"}})), OrderStatus::Filled);
        assert_eq!(parse_order_status(&json!({"status":"order","order":{"status":"marginCanceled"}})), OrderStatus::Canceled);
    }

    #[test]
    fn rand5_differs_per_attempt() {
        let a = rand5(1000, ClientId { lane: 0, intent: 5, leg: 0, attempt: 0 });
        let b = rand5(1000, ClientId { lane: 0, intent: 5, leg: 0, attempt: 1 });
        assert_ne!(a, b);
    }
}
