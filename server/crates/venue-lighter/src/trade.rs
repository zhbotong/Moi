//! Lighter 交易与账户：下单转换、sendTx、nonce 管理、私有流解析、成交追踪。
//! 解析与转换都是纯函数，离线可测；网络部分集中在 `LighterGateway`。

use crate::signer::{CreateOrder, KeyRef, LighterSigner, SignedTx};
use anyhow::{anyhow, Context, Result};
use moi_accounts::LighterNonce;
use moi_core::trade::{ClientId, Class, DoneReason, MarginView, OrderEvent, OrderEventKind, OrderReq, Side, Tif};
use moi_core::{Px, Qty, SCALE};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// 一个市场的下单精度
#[derive(Clone, Copy, Debug)]
pub struct MarketSpec {
    pub market_index: i64,
    pub size_decimals: u32,
    pub price_decimals: u32,
}

fn pow10(d: u32) -> i64 {
    10i64.pow(d)
}

/// 本地订单 → Lighter 的 `CreateOrder`（整数价格与数量）。价格已按 `PriceRule::Lt` 取整，这里再保险地朝保守方向取整；
/// 数量向下取整到 `10^-size_decimals`。IOC 的 `order_expiry` 为 0。
pub fn to_create_order(req: &OrderReq, m: MarketSpec) -> Result<CreateOrder> {
    let step = SCALE / pow10(m.price_decimals);
    let raw = req.limit_px.0;
    let ticks = match req.side {
        Side::Buy => raw / step,
        Side::Sell => (raw + step - 1) / step,
    };
    if ticks <= 0 || ticks > u32::MAX as i64 {
        return Err(anyhow!("价格 {} 超出 Lighter 的整数范围", req.limit_px));
    }
    let qstep = SCALE / pow10(m.size_decimals);
    let base = req.qty.0 / qstep;
    if base <= 0 {
        return Err(anyhow!("数量 {} 小于 Lighter 的最小精度", req.qty));
    }
    let tif = match req.tif {
        Tif::Ioc => 0,
        Tif::Gtc => 1,
        Tif::Alo => 2,
    };
    Ok(CreateOrder {
        market_index: m.market_index,
        client_order_index: req.cid.to_lt() as i64,
        base_amount: base,
        price: ticks as u32,
        is_ask: req.side == Side::Sell,
        order_type: 0,
        time_in_force: tif,
        reduce_only: req.reduce_only,
        trigger_price: 0,
        order_expiry: req.expire_ms.unwrap_or(0),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct SendTxResult {
    pub code: i64,
    pub message: String,
    pub tx_hash: String,
    pub volume_quota_remaining: Option<i64>,
    pub remaining_send_tx: Option<i64>,
}
impl SendTxResult {
    pub fn ok(&self) -> bool {
        self.code == 200
    }
}

pub fn parse_send_tx(v: &Value) -> SendTxResult {
    SendTxResult {
        code: v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1),
        message: v.get("message").and_then(|c| c.as_str()).unwrap_or("").to_string(),
        tx_hash: v.get("tx_hash").and_then(|c| c.as_str()).unwrap_or("").to_string(),
        volume_quota_remaining: v.get("volume_quota_remaining").and_then(|c| c.as_i64()),
        remaining_send_tx: v.get("remaining_send_tx").and_then(|c| c.as_i64()),
    }
}

/// 数值字段可能是数字也可能是字符串
fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
fn qty_of(v: Option<&Value>) -> Option<Qty> {
    match v? {
        Value::String(s) => Qty::parse(s),
        Value::Number(n) => Some(Qty::from_f64(n.as_f64()?)),
        _ => None,
    }
}

/// REST `account` 里的一个持仓。除市场编号与数量外都是可选的（字段名按官方文档，缺失不报错）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LtPosition {
    pub market_id: u32,
    pub symbol: Option<String>,
    /// 带符号数量（多头为正）
    pub size: Qty,
    pub liq_px: Option<f64>,
    pub entry_px: Option<f64>,
    pub position_value: Option<f64>,
    pub unrealized_pnl: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountSnapshot {
    pub margin: MarginView,
    pub positions: Vec<LtPosition>,
    /// 账户绑定的 L1 地址（小写），用来和用户填的地址交叉核对
    pub l1_address: Option<String>,
    pub account_index: Option<i64>,
}

/// 解析 `(market_id, 带符号数量, 强平价)`，REST 与 WS 共用
fn parse_position(p: &Value) -> Option<(u32, Qty, Option<f64>)> {
    let m = p.get("market_id").and_then(|x| x.as_u64())? as u32;
    let sign = p.get("sign").and_then(|x| x.as_i64()).unwrap_or(1);
    let q = qty_of(p.get("position"))?;
    let liq = num(p.get("liquidation_price")).filter(|x| *x > 0.0);
    Some((m, Qty(q.0 * sign.signum()), liq))
}

fn parse_lt_position(p: &Value) -> Option<LtPosition> {
    let (market_id, size, liq_px) = parse_position(p)?;
    Some(LtPosition {
        market_id,
        symbol: p.get("symbol").and_then(|x| x.as_str()).map(String::from),
        size,
        liq_px,
        entry_px: num(p.get("avg_entry_price")).filter(|x| *x > 0.0),
        position_value: num(p.get("position_value")),
        unrealized_pnl: num(p.get("unrealized_pnl")),
    })
}

/// 解析 REST `account` 的返回（`accounts[0]`）：权益、保证金占用与持仓。
pub fn parse_account(v: &Value) -> Option<AccountSnapshot> {
    let a = v.get("accounts").and_then(|x| x.get(0)).or(Some(v))?;
    let equity = num(a.get("total_asset_value")).or_else(|| num(a.get("collateral")))?;
    let used = num(a.get("cross_initial_margin_requirement")).unwrap_or(0.0);
    let avail = num(a.get("available_balance")).unwrap_or((equity - used).max(0.0));
    let positions = a.get("positions").and_then(|p| p.as_array()).map(|ps| ps.iter().filter_map(parse_lt_position).collect()).unwrap_or_default();
    Some(AccountSnapshot {
        margin: MarginView { equity_usd: equity, margin_used_usd: used, available_usd: avail },
        positions,
        l1_address: a.get("l1_address").and_then(|x| x.as_str()).map(|s| s.to_lowercase()),
        account_index: a.get("index").or_else(|| a.get("account_index")).and_then(|x| x.as_i64()),
    })
}

/// 解析 WS `account_all_positions` 的 `positions` 映射
pub fn parse_ws_positions(v: &Value) -> Vec<(u32, Qty, Option<f64>)> {
    v.get("positions")
        .and_then(|p| p.as_object())
        .map(|m| m.values().filter_map(parse_position).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub struct LtOrderUpdate {
    pub client_order_index: i64,
    pub order_index: i64,
    pub market: u32,
    pub status: String,
    pub initial_base: Option<Qty>,
    pub filled_base: Option<Qty>,
    pub remaining_base: Option<Qty>,
    /// 累计成交额（报价币）
    pub filled_quote: Option<f64>,
    pub price: Option<f64>,
}

/// 解析 WS `account_all_orders` 的 `orders` 映射（`{market: [Order]}`）。字段名按官方数据结构，数值兼容字符串与数字。
pub fn parse_ws_orders(v: &Value) -> Vec<LtOrderUpdate> {
    let mut out = Vec::new();
    let Some(m) = v.get("orders").and_then(|o| o.as_object()) else { return out };
    for (mk, arr) in m {
        let market: u32 = mk.parse().unwrap_or(0);
        for o in arr.as_array().into_iter().flatten() {
            let coi = o.get("client_order_index").and_then(|x| x.as_i64()).unwrap_or(-1);
            out.push(LtOrderUpdate {
                client_order_index: coi,
                order_index: o.get("order_index").and_then(|x| x.as_i64()).unwrap_or(-1),
                market: o.get("market_index").and_then(|x| x.as_u64()).map(|x| x as u32).unwrap_or(market),
                status: o.get("status").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                initial_base: qty_of(o.get("initial_base_amount")),
                filled_base: qty_of(o.get("filled_base_amount")),
                remaining_base: qty_of(o.get("remaining_base_amount")),
                filled_quote: num(o.get("filled_quote_amount")),
                price: num(o.get("price")),
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, Default)]
struct SeenOrder {
    filled: i64,
    quote: f64,
    done: bool,
    last_ts_ms: i64,
}

const FILL_TRACKER_PRUNE_AT: usize = 1024;
const FILL_TRACKER_DONE_TTL_MS: i64 = 3_600_000;
const FILL_TRACKER_DONE_MAX: usize = 2048;

/// 把订单更新流翻译成本地订单事件：成交增量 + 终态。同一订单的重复更新不会重复产生成交（幂等）。
#[derive(Default)]
pub struct FillTracker {
    /// client_order_index → 已确认的累计成交、终态及最近更新时间
    seen: HashMap<i64, SeenOrder>,
}

impl FillTracker {
    pub fn len(&self) -> usize {
        self.seen.len()
    }
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// 清理已终结且超过保留窗口的历史订单记录，防止常驻进程无限增长。
    pub fn prune(&mut self, now_ms: i64) {
        self.seen.retain(|_, st| !st.done || now_ms.saturating_sub(st.last_ts_ms) < FILL_TRACKER_DONE_TTL_MS);
        let done_count = self.seen.values().filter(|st| st.done).count();
        if done_count > FILL_TRACKER_DONE_MAX {
            let mut done_entries: Vec<(i64, i64)> = self.seen.iter().filter(|(_, st)| st.done).map(|(k, st)| (*k, st.last_ts_ms)).collect();
            done_entries.sort_by_key(|(_, ts)| *ts);
            let drop_n = done_count - FILL_TRACKER_DONE_MAX;
            for (k, _) in done_entries.into_iter().take(drop_n) {
                self.seen.remove(&k);
            }
        }
    }

    pub fn on_update(&mut self, u: &LtOrderUpdate, ts_ms: i64, taker_fee_bp: f64) -> Vec<OrderEvent> {
        if u.client_order_index < 0 {
            return vec![];
        }
        let cid = ClientId::from_lt(u.client_order_index as u64);
        let ev = |kind| OrderEvent { ts_ms, cid, kind };
        let mut out = Vec::new();
        let st = self.seen.entry(u.client_order_index).or_default();
        st.last_ts_ms = ts_ms;
        // 成交增量
        let filled = u.filled_base.map(|q| q.0).or_else(|| match (u.initial_base, u.remaining_base) {
            (Some(i), Some(r)) => Some(i.0 - r.0),
            _ => None,
        });
        if let Some(f) = filled {
            if f > st.filled {
                let dq = Qty(f - st.filled);
                let quote = u.filled_quote;
                let px = match quote {
                    Some(q) if q > st.quote => (q - st.quote) / dq.to_f64(),
                    _ => u.price.unwrap_or(0.0),
                };
                if px > 0.0 {
                    out.push(ev(OrderEventKind::Fill { qty: dq, px: Px::from_f64(px), fee_usd: dq.to_f64() * px * taker_fee_bp / 1e4 }));
                    st.filled = f;
                    if let Some(q) = quote {
                        st.quote = q;
                    }
                }
            }
        }
        // 终态
        if !st.done {
            let s = u.status.as_str();
            let done = if s == "filled" {
                Some(DoneReason::Filled)
            } else if s.starts_with("canceled") || s == "expired" || s.starts_with("cancelled") {
                Some(if s.contains("expired") { DoneReason::Expired } else { DoneReason::Canceled })
            } else {
                None
            };
            if let Some(d) = done {
                // IOC 的“取消”（没成交完被撤）在本系统里等价于 Expired
                let d = if matches!(d, DoneReason::Canceled) { DoneReason::Expired } else { d };
                st.done = true;
                out.push(ev(OrderEventKind::Done { reason: d }));
            } else if matches!(s, "open" | "in-progress" | "pending") && st.filled == 0 {
                out.push(ev(OrderEventKind::Acked));
            }
        }
        if self.seen.len() > FILL_TRACKER_PRUNE_AT {
            self.prune(ts_ms);
        }
        out
    }
}

/// 开仓/改价用 `key_open`；守护、平仓、撤单用 `key_guard`（独立的 nonce 流，守护不会被开仓流阻塞，3.2）。
pub fn key_for(class: Class, open: KeyRef, guard: KeyRef) -> KeyRef {
    match class {
        Class::Open | Class::Requote => open,
        Class::Guard | Class::Close | Class::Cancel => guard,
    }
}

/// 只读 REST 客户端：账户快照与 `nextNonce` 都不需要签名，所以**不需要签名库也不需要密钥**。
#[derive(Clone)]
pub struct LighterRest {
    http: reqwest::Client,
    base: String,
}

impl LighterRest {
    pub fn new(http: reqwest::Client, base: &str) -> Self {
        Self { http, base: base.trim_end_matches('/').to_string() }
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        Ok(self.http.get(format!("{}{path}", self.base)).query(query).send().await?.error_for_status()?.json().await?)
    }

    pub async fn next_nonce(&self, key: KeyRef) -> Result<i64> {
        let v = self.get_json("/api/v1/nextNonce", &[("account_index", key.account_index.to_string()), ("api_key_index", key.api_key_index.to_string())]).await?;
        v.get("nonce").and_then(|n| n.as_i64()).ok_or_else(|| anyhow!("nextNonce 响应缺少 nonce: {v}"))
    }

    pub async fn account(&self, account_index: i64) -> Result<AccountSnapshot> {
        let v = self.get_json("/api/v1/account", &[("by", "index".to_string()), ("value", account_index.to_string())]).await?;
        parse_account(&v).ok_or_else(|| anyhow!("无法解析 account: {v}"))
    }

    pub async fn send_tx(&self, tx: &SignedTx) -> Result<SendTxResult> {
        let r = self
            .http
            .post(format!("{}/api/v1/sendTx", self.base))
            .form(&[("tx_type", tx.tx_type.to_string()), ("tx_info", tx.tx_info.clone())])
            .send()
            .await
            .context("sendTx 请求失败")?;
        let v: Value = r.json().await.context("sendTx 响应不是 JSON")?;
        Ok(parse_send_tx(&v))
    }
}

pub struct LighterGateway {
    rest: LighterRest,
    signer: Box<dyn LighterSigner>,
    nonces: HashMap<KeyRef, LighterNonce>,
    needs_resync: HashMap<KeyRef, bool>,
    pub key_open: KeyRef,
    pub key_guard: KeyRef,
}

impl LighterGateway {
    pub fn new(http: reqwest::Client, base: &str, signer: Box<dyn LighterSigner>, key_open: KeyRef, key_guard: KeyRef) -> Self {
        Self { rest: LighterRest::new(http, base), signer, nonces: HashMap::new(), needs_resync: HashMap::new(), key_open, key_guard }
    }

    pub fn rest(&self) -> LighterRest {
        self.rest.clone()
    }

    pub fn mark_needs_resync(&mut self, key: KeyRef) {
        self.needs_resync.insert(key, true);
    }

    /// 启动时：每个 key 校准一次 nonce（`nextNonce` 权重较高，只在启动与失步时调用）
    pub async fn init_nonces(&mut self) -> Result<()> {
        for k in [self.key_open, self.key_guard] {
            let n = self.next_nonce(k).await?;
            self.nonces.insert(k, LighterNonce::new(n));
        }
        Ok(())
    }

    pub async fn send_tx(&self, tx: &SignedTx) -> Result<SendTxResult> {
        self.rest.send_tx(tx).await
    }

    /// 分配 nonce 并签名下单请求（不执行 sendTx HTTP），便于调用方释放网关锁后再做网络发送。
    pub async fn prepare_place(&mut self, req: &OrderReq, m: MarketSpec) -> Result<(KeyRef, SignedTx)> {
        let key = key_for(req.class, self.key_open, self.key_guard);
        if self.needs_resync.remove(&key).unwrap_or(false) || !self.nonces.contains_key(&key) {
            let n = self.next_nonce(key).await?;
            self.nonces.insert(key, LighterNonce::new(n));
        }
        let order = to_create_order(req, m)?;
        let nonce = self.nonces.get_mut(&key).unwrap().take();
        let tx = match self.signer.sign_create_order(key, &order, nonce) {
            Ok(tx) => tx,
            Err(e) => {
                self.needs_resync.insert(key, true);
                return Err(e);
            }
        };
        Ok((key, tx))
    }

    /// 签名并发送一笔订单。返回 sendTx 的结果；成交与终态由私有订单流给出。
    pub async fn place(&mut self, req: &OrderReq, m: MarketSpec) -> Result<SendTxResult> {
        self.place_observed(req, m, || {}).await
    }

    /// 回调发生在 nonce 同步、签名完成后，HTTP sendTx 之前。
    pub async fn place_observed(&mut self, req: &OrderReq, m: MarketSpec, on_send: impl FnOnce() + Send) -> Result<SendTxResult> {
        let (key, tx) = self.prepare_place(req, m).await?;
        on_send();
        let res = self.send_tx(&tx).await?;
        if !res.ok() && res.message.to_lowercase().contains("nonce") {
            // nonce 错误：暂停该 key 的发送，下次先重新同步
            self.needs_resync.insert(key, true);
        }
        Ok(res)
    }

    /// 分配 nonce 并签名设置杠杆请求（不执行 sendTx HTTP）。
    pub async fn prepare_update_leverage(&mut self, market_index: i64, leverage: u32) -> Result<(KeyRef, SignedTx)> {
        if leverage == 0 || leverage > 100 { return Err(anyhow!("无效杠杆 {leverage}")); }
        let key = self.key_open;
        if self.needs_resync.remove(&key).unwrap_or(false) || !self.nonces.contains_key(&key) {
            let n = self.next_nonce(key).await?;
            self.nonces.insert(key, LighterNonce::new(n));
        }
        let nonce = self.nonces.get_mut(&key).unwrap().take();
        let fraction = (10_000 / leverage) as i32;
        let tx = match self.signer.sign_update_leverage(key, market_index, fraction, 0, nonce) {
            Ok(tx) => tx,
            Err(e) => { self.needs_resync.insert(key, true); return Err(e); }
        };
        Ok((key, tx))
    }

    /// 全仓杠杆按品种、按轮设置。`sendTx` 接受后才能开始开仓。
    pub async fn update_leverage(&mut self, market_index: i64, leverage: u32) -> Result<SendTxResult> {
        let (key, tx) = self.prepare_update_leverage(market_index, leverage).await?;
        let res = match self.send_tx(&tx).await {
            Ok(res) => res,
            Err(e) => { self.needs_resync.insert(key, true); return Err(e); }
        };
        if !res.ok() && res.message.to_lowercase().contains("nonce") { self.needs_resync.insert(key, true); }
        Ok(res)
    }

    pub fn auth_token(&mut self, key: KeyRef, deadline_unix: i64) -> Result<String> {
        self.signer.auth_token(key, deadline_unix)
    }
}

/// 只读方法（`account` / `next_nonce`）直接从 `LighterRest` 继承
impl std::ops::Deref for LighterGateway {
    type Target = LighterRest;
    fn deref(&self) -> &LighterRest {
        &self.rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signer::MockSigner;
    use moi_core::Venue;
    use serde_json::json;

    fn req(side: Side, px: &str, qty: &str, tif: Tif, class: Class, reduce: bool) -> OrderReq {
        OrderReq {
            cid: ClientId { lane: 2, intent: 99, leg: 1, attempt: 3 }, venue: Venue::Lighter, pair: 0, side, qty: Qty::parse(qty).unwrap(),
            limit_px: Px::parse(px).unwrap(), tif, reduce_only: reduce, class, expire_ms: None,
        }
    }
    const NVDA: MarketSpec = MarketSpec { market_index: 15, size_decimals: 4, price_decimals: 2 };

    #[test]
    fn create_order_integer_conversion_and_conservative_rounding() {
        let o = to_create_order(&req(Side::Buy, "187.52", "2.6660", Tif::Ioc, Class::Guard, false), NVDA).unwrap();
        assert_eq!((o.base_amount, o.price, o.is_ask, o.time_in_force, o.order_expiry), (26_660, 18_752, false, 0, 0));
        assert_eq!(o.client_order_index as u64, ClientId { lane: 2, intent: 99, leg: 1, attempt: 3 }.to_lt());
        // 买价向下、卖价向上，数量向下
        let o = to_create_order(&req(Side::Buy, "187.529", "2.66609", Tif::Ioc, Class::Open, false), NVDA).unwrap();
        assert_eq!((o.price, o.base_amount), (18_752, 26_660));
        let o = to_create_order(&req(Side::Sell, "187.521", "1", Tif::Ioc, Class::Close, true), NVDA).unwrap();
        assert_eq!((o.price, o.is_ask, o.reduce_only), (18_753, true, true));
        // CRCL：price_decimals = 3
        let crcl = MarketSpec { market_index: 24, size_decimals: 3, price_decimals: 3 };
        let o = to_create_order(&req(Side::Sell, "67.215", "10", Tif::Ioc, Class::Open, false), crcl).unwrap();
        assert_eq!((o.price, o.base_amount), (67_215, 10_000));
        assert_eq!(to_create_order(&req(Side::Buy, "1", "1", Tif::Alo, Class::Open, false), NVDA).unwrap().time_in_force, 2);
        // 数量低于最小精度 → 错误
        assert!(to_create_order(&req(Side::Buy, "187", "0.00001", Tif::Ioc, Class::Open, false), NVDA).is_err());
    }

    #[test]
    fn key_routing_keeps_guard_off_the_open_stream() {
        let (open, guard) = (KeyRef { api_key_index: 4, account_index: 1 }, KeyRef { api_key_index: 5, account_index: 1 });
        assert_eq!(key_for(Class::Open, open, guard), open);
        assert_eq!(key_for(Class::Requote, open, guard), open);
        for c in [Class::Guard, Class::Close, Class::Cancel] {
            assert_eq!(key_for(c, open, guard), guard);
        }
    }

    #[test]
    fn send_tx_response_and_account_parsing() {
        let r = parse_send_tx(&json!({"code":200,"message":"","tx_hash":"0xabc","predicted_execution_time_ms":300,"volume_quota_remaining":1234,"remaining_send_tx":55}));
        assert!(r.ok() && r.tx_hash == "0xabc" && r.volume_quota_remaining == Some(1234) && r.remaining_send_tx == Some(55));
        let r = parse_send_tx(&json!({"code":21733,"message":"fat finger"}));
        assert!(!r.ok() && r.code == 21733);
        let acct = json!({"code":200,"accounts":[{"index":1,"collateral":"5000.5","available_balance":"4200.1","total_asset_value":"5010.25","cross_initial_margin_requirement":"800.0",
            "positions":[{"market_id":15,"sign":-1,"position":"2.6660","liquidation_price":"240.5"},{"market_id":24,"sign":1,"position":"10","liquidation_price":"0"},{"market_id":9,"sign":1,"position":"0.0000"}]}]});
        let a = parse_account(&acct).unwrap();
        assert!((a.margin.equity_usd - 5010.25).abs() < 1e-9 && a.margin.margin_used_usd == 800.0);
        assert_eq!((a.positions[0].market_id, a.positions[0].size, a.positions[0].liq_px), (15, Qty::parse("-2.666").unwrap(), Some(240.5)));
        assert_eq!((a.positions[1].market_id, a.positions[1].size, a.positions[1].liq_px), (24, Qty::parse("10").unwrap(), None));
        assert_eq!((a.account_index, a.l1_address.as_deref()), (Some(1), None));
        assert!(parse_account(&json!({"x":1})).is_none());
        // WS 持仓映射
        let ws = json!({"positions":{"15":{"market_id":15,"sign":1,"position":"3.5"}},"type":"update/account_all_positions"});
        assert_eq!(parse_ws_positions(&ws), vec![(15, Qty::parse("3.5").unwrap(), None)]);
    }

    fn upd(coi: u64, status: &str, filled: &str, quote: f64) -> LtOrderUpdate {
        LtOrderUpdate { client_order_index: coi as i64, order_index: 1, market: 15, status: status.into(), initial_base: Qty::parse("3"), filled_base: Qty::parse(filled), remaining_base: None, filled_quote: Some(quote), price: Some(188.0) }
    }

    #[test]
    fn fill_tracker_is_idempotent_and_computes_incremental_prices() {
        let cid = ClientId { lane: 0, intent: 5, leg: 1, attempt: 0 };
        let mut t = FillTracker::default();
        let coi = cid.to_lt();
        // 第一次：部分成交 1 @ 187
        let e = t.on_update(&upd(coi, "open", "1", 187.0), 100, 0.0);
        assert!(matches!(&e[..], [OrderEvent { kind: OrderEventKind::Fill { qty, px, .. }, .. }] if *qty == Qty::parse("1").unwrap() && (px.to_f64() - 187.0).abs() < 1e-6));
        // 重复推送同一状态：不重复成交
        assert!(t.on_update(&upd(coi, "open", "1", 187.0), 101, 0.0).is_empty());
        // 再成交 2 @ 189.5（累计额 187 + 379 = 566）→ 增量均价 189.5，然后终态
        let e = t.on_update(&upd(coi, "filled", "3", 566.0), 102, 0.0);
        assert_eq!(e.len(), 2);
        assert!(matches!(&e[0].kind, OrderEventKind::Fill { qty, px, .. } if *qty == Qty::parse("2").unwrap() && (px.to_f64() - 189.5).abs() < 1e-6));
        assert!(matches!(&e[1].kind, OrderEventKind::Done { reason: DoneReason::Filled }));
        assert_eq!(e[0].cid, cid);
        // 终态之后的重复更新：什么都不发
        assert!(t.on_update(&upd(coi, "filled", "3", 566.0), 103, 0.0).is_empty());
    }

    #[test]
    fn ioc_cancel_is_expired_and_open_is_acked_once() {
        let cid = ClientId { lane: 1, intent: 8, leg: 0, attempt: 0 };
        let mut t = FillTracker::default();
        let e = t.on_update(&upd(cid.to_lt(), "open", "0", 0.0), 1, 0.0);
        assert!(matches!(&e[..], [OrderEvent { kind: OrderEventKind::Acked, .. }]));
        let e = t.on_update(&upd(cid.to_lt(), "canceled-too-much-slippage", "0", 0.0), 2, 0.0);
        assert!(matches!(&e[..], [OrderEvent { kind: OrderEventKind::Done { reason: DoneReason::Expired }, .. }]));
        assert!(t.on_update(&LtOrderUpdate { client_order_index: -1, ..upd(1, "filled", "1", 1.0) }, 3, 0.0).is_empty());
    }

    #[test]
    fn ws_orders_parsing_accepts_numbers_and_strings() {
        let v = json!({"channel":"account_all_orders:1","orders":{"15":[{"order_index":77,"client_order_index":4321,"market_index":15,"status":"open","initial_base_amount":"3.0000","remaining_base_amount":2.0,"filled_base_amount":"1.0000","filled_quote_amount":"187.0","price":"188.00"}]},"type":"update/account_all_orders"});
        let u = parse_ws_orders(&v);
        assert_eq!(u.len(), 1);
        assert_eq!((u[0].client_order_index, u[0].order_index, u[0].market), (4321, 77, 15));
        assert_eq!(u[0].remaining_base, Qty::parse("2"));
        assert_eq!(u[0].filled_quote, Some(187.0));
        assert!(parse_ws_orders(&json!({"x":1})).is_empty());
    }

    #[tokio::test]
    async fn gateway_signs_with_the_right_key_and_nonce_sequence() {
        // 不发网络请求：直接检查签名器收到的 key/nonce（用 MockSigner 的确定性输出）
        let (open, guard) = (KeyRef { api_key_index: 4, account_index: 9 }, KeyRef { api_key_index: 5, account_index: 9 });
        let mut s = MockSigner::new();
        s.register_key("u", 466324, open, "k1").unwrap();
        s.register_key("u", 466324, guard, "k2").unwrap();
        let mut g = LighterGateway::new(reqwest::Client::new(), "http://127.0.0.1:1", Box::new(s), open, guard);
        g.nonces.insert(open, LighterNonce::new(100));
        g.nonces.insert(guard, LighterNonce::new(500));
        let r = req(Side::Buy, "187.52", "1", Tif::Ioc, Class::Open, false);
        // 发送会因连接失败返回错误，但 nonce 已经被取走（失败后下一次会重新同步，见 needs_resync）
        let _ = g.place(&r, NVDA).await;
        assert_eq!(g.nonces[&open].peek(), 101);
        assert_eq!(g.nonces[&guard].peek(), 500);
        let mut r2 = r.clone();
        r2.class = Class::Guard;
        let _ = g.place(&r2, NVDA).await;
        assert_eq!(g.nonces[&guard].peek(), 501);
    }

    #[test]
    fn account_rich_fields_are_optional() {
        let acct = json!({"code":200,"accounts":[{"index":42,"l1_address":"0xABCDEF0000000000000000000000000000000001","collateral":"100","total_asset_value":"100.5",
            "positions":[{"market_id":2,"symbol":"ETH","sign":1,"position":"0.5","avg_entry_price":"3000.5","position_value":"1510","unrealized_pnl":"-3.2","liquidation_price":"1200"}]}]});
        let a = parse_account(&acct).unwrap();
        assert_eq!((a.account_index, a.l1_address.as_deref()), (Some(42), Some("0xabcdef0000000000000000000000000000000001")));
        let p = &a.positions[0];
        assert_eq!((p.symbol.as_deref(), p.entry_px, p.position_value, p.unrealized_pnl, p.liq_px), (Some("ETH"), Some(3000.5), Some(1510.0), Some(-3.2), Some(1200.0)));
    }

    #[test]
    fn fill_tracker_prunes_old_done_orders_and_keeps_active_ones() {
        let mut t = FillTracker::default();
        let old_done = ClientId { lane: 0, intent: 1, leg: 0, attempt: 0 }.to_lt();
        let active = ClientId { lane: 0, intent: 2, leg: 0, attempt: 0 }.to_lt();
        let recent_done = ClientId { lane: 0, intent: 3, leg: 0, attempt: 0 }.to_lt();
        assert!(!t.on_update(&upd(old_done, "filled", "1", 100.0), 1_000, 0.0).is_empty());
        assert!(!t.on_update(&upd(active, "open", "0.5", 50.0), 1_000, 0.0).is_empty());
        assert!(!t.on_update(&upd(recent_done, "filled", "1", 100.0), 5_000_000, 0.0).is_empty());
        assert_eq!(t.len(), 3);
        t.prune(5_000_000 + 60_000);
        assert_eq!(t.len(), 2, "超过 1 小时的终结订单应被淘汰，未终结与近期终结订单保留");
        // 未终结订单仍能继续增量去重
        assert!(t.on_update(&upd(active, "open", "0.5", 50.0), 5_060_001, 0.0).is_empty());
    }
}
