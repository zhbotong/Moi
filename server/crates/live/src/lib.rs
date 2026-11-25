//! moi-live：真实网关。把交易核心的 `Command` 变成对 Hyperliquid / Lighter 的网络调用，
//! 把交易所的回报、持仓与保证金变成 `GwMsg` 送回交易核心。
//!
//! 移植自 Top 的 `arb-live`，规则不变：
//! - 持仓只取交易所持仓流（真相）；HL 成交取 userFills 的逐笔价格与真实手续费，Lighter 成交取私有订单流；
//! - 回报丢失由 `Command::Reconcile` 触发的对账补回，HL 按 tid 去重，Lighter 按累计成交量去重；
//! - **结果不明的订单（传输错误 / 响应无法识别）一律不下结论、不重发**，只对账；
//! - 全撤只动 cloid 能还原出本程序前缀、且属于该 lane 的挂单，手工单和别的程序的单不碰。
//!
//! 和 Top 不同的地方（因为这里是常驻服务，Bot 会反复启停）：
//! - 私有流 / 轮询任务由 `PrivateTasks` 持有，网关停掉时一起 abort，不会泄漏；
//! - 私有 WebSocket 经 `moi_venue_api::ws_connect` 建连，和 REST 一样遵守系统代理；
//! - Lighter 私有流掉线 / HL 持仓轮询连续失败会发 `Alert`，由运行时据此自动暂停。
//!
//! 回归测试全部使用本地 mock 交易所，不会发出真实交易。

mod diagnostics;

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use moi_core::trade::{AlertLevel, ClientId, Command, DoneReason, LaneId, LiqUpdate, MarginView, OrderEvent, OrderEventKind, OrderReq, PositionUpdate};
use moi_core::{now_wall_ms, Qty, Venue};
use moi_sim::{LiveSink, SimOut};
use moi_venue_hl::exchange::{outcome_to_events, parse_cancel_response, parse_order_response, parse_ws_order_updates, parse_ws_user_fills, post_prepared, CancelOutcome, HlExchange, HlFill, HlOrderUpdate, OrderStatus, PlaceOutcome};
use moi_venue_lighter::signer::KeyRef;
use moi_venue_lighter::trade::{parse_ws_orders, parse_ws_positions, FillTracker, LighterGateway, MarketSpec};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// 网关 / 私有流发回交易核心的消息
#[derive(Debug)]
pub enum GwMsg {
    Order(OrderEvent),
    Position(PositionUpdate),
    Liq(LiqUpdate),
    Leverage { lane: LaneId, venue: Venue, pair: u16, leverage: u32, round: u64, ok: bool, reason: String },
    Margin { lane: LaneId, venue: Venue, view: MarginView },
    Alert(AlertLevel, String),
}

/// 一个品种对在两所的下单参数
#[derive(Clone, Debug)]
pub struct PairSpec {
    /// Hyperliquid 币名，如 `io:NVDA`
    pub coin: String,
    pub asset_id: u32,
    /// 市场目录明确确认这个 HIP-3 标的可用全仓；主 dex 保留原有的逐仓设置路径。
    pub hl_cross_supported: bool,
    pub lighter: MarketSpec,
    pub fee_a_bp: f64,
    pub fee_b_bp: f64,
    pub enabled: bool,
}

pub struct Lane {
    pub id: LaneId,
    pub hl: tokio::sync::Mutex<HlExchange>,
    pub lt: tokio::sync::Mutex<LighterGateway>,
    pub lighter_account_index: i64,
    pub key_guard: KeyRef,
}

#[derive(Clone, Debug)]
struct OrderLive {
    venue: Venue,
    pair: u16,
    cloid: String,
    /// 已处理下单 HTTP 响应；逐笔成交及终态另由 filled / done_sent 去重。
    reported: bool,
    /// 挂单（ALO）：成交与终态都走私有流（userFills / orderUpdates），HTTP 响应只代表“已挂出或被拒”
    via_ws: bool,
    qty: Qty,
    filled: Qty,
    acked: bool,
    done_sent: bool,
    /// 终态要求的成交数量。HTTP 可报告部分 IOC；明细凑齐才发终态，不能用估算手续费结算。
    pending_done: Option<(DoneReason, i64, Qty)>,
}

/// 启动时从两所拉到的状态
#[derive(Default, Debug)]
pub struct StartupSnapshot {
    pub positions: Vec<PositionUpdate>,
    pub liqs: Vec<LiqUpdate>,
    pub margins: Vec<(LaneId, Venue, MarginView)>,
}

/// 网关的健康状态（运行时 / 界面读它）
#[derive(Default)]
pub struct GwHealth {
    /// Lighter 私有订单流是否连着（Lighter 下单的结果只来自它）
    pub lighter_stream_up: AtomicBool,
    /// Hyperliquid 私有流是否连着
    pub hl_stream_up: AtomicBool,
    /// Hyperliquid 持仓轮询正处于“连续失败”（已经发过告警）。轮询成功一次就清掉。运行时据此判断自动暂停的原因是否已经消失
    pub hl_poll_failing: AtomicBool,
    /// Lighter 账户（保证金 / 持仓）轮询正处于“连续失败”；同上
    pub lighter_poll_failing: AtomicBool,
    /// Lighter 全仓账户上有本 Bot 未管理的持仓，禁止新轮次。
    pub lighter_external_positions: AtomicBool,
    /// Hyperliquid 全仓账户在这个 dex 有 Bot 未管理的仓位，禁止开启新对冲轮次。
    pub hl_external_positions: AtomicBool,
    /// Lighter 私有订单流累计断开次数（出错断开才算，6 小时一次的主动重连不算）。
    /// 运行时靠它发现“告警被 60 秒去重吞掉的短暂断线”，自动恢复的稳定计时要因此重来
    pub lighter_stream_drops: AtomicU64,
}

/// 网关告警里“只是连接出了问题、连上就好”的几种的关键字。运行时用 [`is_link_alert`] 判断一次自动暂停能不能自动恢复：
/// 只有全是这几种才可以；全撤失败、拒单这类说明“交易所里的状态可能不对”的，仍然必须人工处理。
/// 告警文本由这里的常量拼出来，所以改措辞不会让分类悄悄失效（见 `link_alert_texts_are_classified`）。
pub mod link_alert {
    pub const LIGHTER_STREAM: &str = "Lighter 私有订单流断开";
    pub const HL_POLL: &str = "Hyperliquid 持仓流连续";
    pub const LIGHTER_POLL: &str = "Lighter 账户（保证金 / 持仓）连续";
}

/// 这条网关告警是不是“只是连接问题”（私有流断开、持仓轮询连续失败）
pub fn is_link_alert(msg: &str) -> bool {
    [link_alert::LIGHTER_STREAM, link_alert::HL_POLL, link_alert::LIGHTER_POLL].iter().any(|k| msg.contains(k))
}

/// 私有任务的所有权：丢弃 = 全部 abort。网关停掉时必须丢弃，否则轮询和重连会一直跑下去。
#[derive(Default)]
pub struct PrivateTasks(Vec<JoinHandle<()>>);

impl Drop for PrivateTasks {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

#[derive(Clone)]
pub struct LiveGateways {
    tx: UnboundedSender<GwMsg>,
    specs: Arc<Vec<PairSpec>>,
    lanes: HashMap<u16, Arc<Lane>>,
    orders: Arc<Mutex<HashMap<ClientId, OrderLive>>>,
    seen_tids: Arc<Mutex<HashSet<u64>>>,
    dex: String,
    pub health: Arc<GwHealth>,
    diagnostics: diagnostics::Diagnostics,
}

fn send(tx: &UnboundedSender<GwMsg>, m: GwMsg) {
    let _ = tx.send(m);
}

/// HL 的 cloid（0x + 32 位十六进制）还原成 `ClientId`；不是本程序的订单返回 None
fn cid_of(cloid: Option<&str>) -> Option<ClientId> {
    cloid.and_then(|c| u128::from_str_radix(c.trim_start_matches("0x"), 16).ok()).and_then(ClientId::from_hl)
}

impl LiveGateways {
    pub fn new(tx: UnboundedSender<GwMsg>, specs: Vec<PairSpec>, lanes: Vec<Lane>, hl_dex: &str) -> Self {
        Self {
            tx,
            specs: Arc::new(specs),
            lanes: lanes.into_iter().map(|l| (l.id.0, Arc::new(l))).collect(),
            orders: Arc::new(Mutex::new(HashMap::new())),
            seen_tids: Arc::new(Mutex::new(HashSet::new())),
            dex: hl_dex.to_string(),
            health: Arc::new(GwHealth::default()),
            diagnostics: diagnostics::Diagnostics::default(),
        }
    }

    // ---------------------------------------------------------------- 下单

    fn place(&self, req: OrderReq, decision_ms: i64) {
        let submitted_ms = now_wall_ms();
        let diagnostics = self.diagnostics.clone();
        diagnostics.record(&req, decision_ms, submitted_ms, "decision", serde_json::json!({}));
        let (Some(lane), Some(spec)) = (self.lanes.get(&req.cid.lane).cloned(), self.specs.get(req.pair as usize).cloned()) else {
            diagnostics.record(&req, decision_ms, now_wall_ms(), "response", serde_json::json!({"outcome":"prepare_error", "message":"lane 或品种没有配置网关"}));
            send(&self.tx, GwMsg::Order(OrderEvent { ts_ms: now_wall_ms(), cid: req.cid, kind: OrderEventKind::Rejected { reason: "lane 或品种没有配置网关".into() } }));
            return;
        };
        self.orders.lock().insert(
            req.cid,
            OrderLive { venue: req.venue, pair: req.pair, cloid: String::new(), reported: false, via_ws: req.tif == moi_core::trade::Tif::Alo && req.venue == Venue::Hyperliquid, qty: req.qty, filled: Qty::ZERO, acked: false, done_sent: false, pending_done: None },
        );
        let (tx, orders) = (self.tx.clone(), self.orders.clone());
        match req.venue {
            Venue::Hyperliquid => {
                let gw = self.clone();
                tokio::spawn(async move {
                    let prepared = {
                        let mut g = lane.hl.lock().await;
                        g.prepare_place(&req, spec.asset_id, now_wall_ms()).map(|(body, cloid)| (g.exchange_url(), g.http(), body, cloid))
                    };
                    let (url, http, body, cloid) = match prepared {
                        Ok(p) => p,
                        Err(e) => {
                            diagnostics.record(&req, decision_ms, now_wall_ms(), "response", serde_json::json!({"outcome":"sign_error", "message":format!("{e:#}")}));
                            send(&tx, GwMsg::Order(OrderEvent { ts_ms: now_wall_ms(), cid: req.cid, kind: OrderEventKind::Rejected { reason: format!("签名失败: {e:#}") } }));
                            return;
                        }
                    };
                    if let Some(o) = orders.lock().get_mut(&req.cid) {
                        o.cloid = cloid;
                    }
                    let sent_ms = now_wall_ms();
                    diagnostics.record(&req, decision_ms, sent_ms, "send", serde_json::json!({"queue_ms":sent_ms.saturating_sub(submitted_ms)}));
                    let http_started = std::time::Instant::now();
                    let res = post_prepared(&http, &url, body).await;
                    let ts = now_wall_ms();
                    let mut response = match &res {
                        Ok(v) => {
                            let outcome = match parse_order_response(v) {
                                Ok(PlaceOutcome::Filled { .. }) => "filled",
                                Ok(PlaceOutcome::NoFill { .. }) => "no_fill",
                                Ok(PlaceOutcome::Resting { .. }) => "resting",
                                Ok(PlaceOutcome::Rejected { .. }) => "rejected",
                                Err(_) if v.get("status").and_then(|s| s.as_str()) == Some("err") => "rejected",
                                Err(_) => "invalid_response",
                            };
                            serde_json::json!({"outcome":outcome, "response_status":v.get("status"),
                                "order_status":v.pointer("/response/data/statuses/0"),
                                "message":v.get("response").and_then(|r| r.as_str())})
                        }
                        Err(e) => serde_json::json!({"outcome":"transport_error", "message":format!("{e:#}")}),
                    };
                    response["sent_ms"] = sent_ms.into();
                    response["http_elapsed_ms"] = (http_started.elapsed().as_millis() as u64).into();
                    diagnostics.record(&req, decision_ms, ts, "response", response);
                    let outcome = match res {
                        Ok(v) => match parse_order_response(&v) {
                            Ok(o) => Ok(o),
                            // 只有交易所明确返回 status=err 才算拒单；无法识别的响应按“结果不明”处理，交给对账
                            Err(e) if v.get("status").and_then(|s| s.as_str()) == Some("err") => Err(format!("{e:#}")),
                            Err(e) => {
                                tracing::warn!("HL 响应无法识别（待对账）: {e:#}");
                                return;
                            }
                        },
                        Err(e) => {
                            // 传输错误：订单可能已到达也可能没有——不下结论，交给 T1 超时与对账
                            tracing::warn!("HL 下单传输错误（待对账）: {e:#}");
                            return;
                        }
                    };
                    // 同一 HTTP 结果只处理一次；WS / REST 的成交另按 tid 去重。
                    {
                        let mut g = orders.lock();
                        match g.get_mut(&req.cid) {
                            Some(o) if o.reported => return,
                            Some(o) => o.reported = true,
                            None => {}
                        }
                    }
                    match outcome {
                        Ok(out) => {
                            if let PlaceOutcome::Filled { total_sz, .. } = &out {
                                // HTTP 的均价经过取整且不含手续费。先接收 userFills 的逐笔价格和实际费用；
                                // 私有流通常比 HTTP 更早，缺失时主动 REST 对账，按 tid 去重。
                                let reason = if total_sz.0 >= req.qty.0 { DoneReason::Filled } else { DoneReason::Expired };
                                gw.expect_hl_fills(req.cid, *total_sz, reason, ts);
                                gw.reconcile(req.cid);
                                return;
                            }
                            let via_ws = orders.lock().get(&req.cid).is_some_and(|o| o.via_ws);
                            for ev in outcome_to_events(req.cid, req.qty, &out, ts, spec.fee_a_bp) {
                                // 挂单的成交与终态只认私有流（带 tid，可去重）；HTTP 响应只说明“已挂出”或“被拒”
                                if via_ws && !matches!(ev.kind, OrderEventKind::Acked | OrderEventKind::Rejected { .. }) {
                                    continue;
                                }
                                let mut orders = orders.lock();
                                let Some(o) = orders.get_mut(&req.cid) else { continue };
                                if o.done_sent { continue; }
                                match ev.kind {
                                    OrderEventKind::Acked if o.acked => continue,
                                    OrderEventKind::Acked => o.acked = true,
                                    OrderEventKind::Done { .. } | OrderEventKind::Rejected { .. } => o.done_sent = true,
                                    _ => {}
                                }
                                send(&tx, GwMsg::Order(ev));
                            }
                        }
                        Err(msg) => send(&tx, GwMsg::Order(OrderEvent { ts_ms: ts, cid: req.cid, kind: OrderEventKind::Rejected { reason: msg } })),
                    }
                });
            }
            Venue::Lighter => {
                tokio::spawn(async move {
                    let mut sent = None;
                    let res = {
                        let mut g = lane.lt.lock().await;
                        g.place_observed(&req, spec.lighter, || {
                            let ts = now_wall_ms();
                            diagnostics.record(&req, decision_ms, ts, "send", serde_json::json!({"queue_ms":ts.saturating_sub(submitted_ms)}));
                            sent = Some((ts, std::time::Instant::now()));
                        }).await
                    };
                    let mut response = match &res {
                        Ok(r) => serde_json::json!({"outcome":if r.ok() {"accepted"} else {"rejected"}, "code":r.code, "message":r.message}),
                        Err(e) => serde_json::json!({"outcome":if sent.is_some() {"transport_error"} else {"prepare_error"}, "message":format!("{e:#}")}),
                    };
                    if let Some((ts, timer)) = sent {
                        response["sent_ms"] = ts.into();
                        response["http_elapsed_ms"] = (timer.elapsed().as_millis() as u64).into();
                    }
                    diagnostics.record(&req, decision_ms, now_wall_ms(), "response", response);
                    match res {
                        Ok(r) if r.ok() => { /* 已被接受；成交与终态由私有订单流给出 */ }
                        Ok(r) => send(&tx, GwMsg::Order(OrderEvent { ts_ms: now_wall_ms(), cid: req.cid, kind: OrderEventKind::Rejected { reason: format!("sendTx {}: {}", r.code, r.message) } })),
                        Err(e) => tracing::warn!("Lighter 下单失败（待对账）: {e:#}"),
                    }
                });
            }
        }
    }

    // ---------------------------------------------------------------- 撤单

    /// 撤掉一笔 Hyperliquid 挂单。撤成功就地报告 Canceled；“已不在簿上”要对账才知道是成交还是撤掉。
    fn cancel(&self, cid: ClientId) {
        let Some(live) = self.orders.lock().get(&cid).cloned() else { return };
        if live.venue != Venue::Hyperliquid {
            tracing::warn!("Lighter 撤单尚未实现：{cid:?}");
            return;
        }
        let (Some(lane), Some(spec)) = (self.lanes.get(&cid.lane).cloned(), self.specs.get(live.pair as usize).cloned()) else { return };
        let gw = self.clone();
        tokio::spawn(async move {
            let cloid = gw.orders.lock().get(&cid).map(|o| o.cloid.clone()).unwrap_or_default();
            if cloid.is_empty() {
                // 挂单请求还没发出（或签名失败）：不盲撤，交给对账
                gw.reconcile(cid);
                return;
            }
            let prepared = {
                let mut g = lane.hl.lock().await;
                g.prepare_cancel(spec.asset_id, &cloid, now_wall_ms()).map(|b| (g.exchange_url(), g.http(), b))
            };
            let (url, http, body) = match prepared {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("HL 撤单签名失败: {e:#}");
                    return;
                }
            };
            match post_prepared(&http, &url, body).await.map(|v| parse_cancel_response(&v)) {
                Ok(CancelOutcome::Success) => gw.finish(cid, DoneReason::Canceled, now_wall_ms()),
                Ok(CancelOutcome::AlreadyGone(m)) => {
                    tracing::info!("HL 撤单：订单已不在簿上（{m}），对账确认");
                    gw.reconcile(cid);
                }
                Ok(CancelOutcome::Error(m)) => tracing::warn!("HL 撤单失败: {m}"),
                Err(e) => tracing::warn!("HL 撤单传输错误（等撤单超时后对账）: {e:#}"),
            }
        });
    }

    /// 撤掉某 lane 在 Hyperliquid 的全部本程序挂单（kill / 启动清理）。只动 cloid 能还原出本程序前缀的订单。
    fn cancel_all(&self, lane_id: LaneId, venue: Venue, pair: Option<u16>) {
        if venue != Venue::Hyperliquid {
            return; // Lighter 一侧没有挂单
        }
        let Some(lane) = self.lanes.get(&lane_id.0).cloned() else { return };
        let gw = self.clone();
        tokio::spawn(async move {
            let open = { lane.hl.lock().await.open_orders(&gw.dex).await };
            let open = match open {
                Ok(o) => o,
                Err(e) => {
                    send(&gw.tx, GwMsg::Alert(AlertLevel::P0, format!("lane {} 全撤失败：无法读取挂单（{e:#}）", lane_id.0)));
                    return;
                }
            };
            for (coin, cloid) in open {
                let (Some(cl), Some(c)) = (cloid.clone(), cid_of(cloid.as_deref())) else { continue };
                let Some((idx, spec)) = gw.specs.iter().enumerate().find(|(_, s)| s.coin == coin) else { continue };
                if c.lane != lane_id.0 || pair.is_some_and(|p| p as usize != idx) {
                    continue;
                }
                let prepared = {
                    let mut g = lane.hl.lock().await;
                    g.prepare_cancel(spec.asset_id, &cl, now_wall_ms()).map(|b| (g.exchange_url(), g.http(), b))
                };
                let Ok((url, http, body)) = prepared else { continue };
                match post_prepared(&http, &url, body).await.map(|v| parse_cancel_response(&v)) {
                    Ok(CancelOutcome::Success) => gw.finish(c, DoneReason::Canceled, now_wall_ms()),
                    Ok(CancelOutcome::AlreadyGone(_)) => gw.reconcile(c),
                    Ok(CancelOutcome::Error(m)) => send(&gw.tx, GwMsg::Alert(AlertLevel::P1, format!("全撤中一笔失败: {m}"))),
                    Err(e) => send(&gw.tx, GwMsg::Alert(AlertLevel::P1, format!("全撤中一笔传输错误: {e:#}"))),
                }
            }
        });
    }

    // ---------------------------------------------------------------- 订单回报（HL 私有流 / 对账共用）

    /// 订单终态：同一订单只报告一次
    fn finish(&self, cid: ClientId, reason: DoneReason, ts_ms: i64) {
        {
            let mut g = self.orders.lock();
            match g.get_mut(&cid) {
                Some(o) if !o.done_sent => {
                    o.done_sent = true;
                    o.pending_done = None;
                }
                _ => return,
            }
        }
        send(&self.tx, GwMsg::Order(OrderEvent { ts_ms, cid, kind: OrderEventKind::Done { reason } }));
    }

    fn ack(&self, cid: ClientId, ts_ms: i64) {
        {
            let mut g = self.orders.lock();
            match g.get_mut(&cid) {
                Some(o) if !o.acked && !o.done_sent => o.acked = true,
                _ => return,
            }
        }
        send(&self.tx, GwMsg::Order(OrderEvent { ts_ms, cid, kind: OrderEventKind::Acked }));
    }

    fn expect_hl_fills(&self, cid: ClientId, qty: Qty, reason: DoneReason, ts: i64) {
        self.ack(cid, ts);
        let enough = {
            let mut orders = self.orders.lock();
            let Some(o) = orders.get_mut(&cid) else { return };
            if o.done_sent { return; }
            o.pending_done = Some((reason, ts, qty));
            o.filled.0 >= qty.0
        };
        if enough { self.finish(cid, reason, ts); }
    }

    /// 所有 HL 订单共用逐笔真实成交（包括 IOC），按 tid 去重。HTTP 不再生成估算成交。
    fn on_hl_fill(&self, f: &HlFill) {
        let Some(cid) = cid_of(f.cloid.as_deref()) else { return };
        let mut evs = Vec::new();
        {
            let mut g = self.orders.lock();
            let Some(o) = g.get_mut(&cid) else { return }; // 不是本次运行下的单（历史成交快照）
            if o.venue != Venue::Hyperliquid || !f.cloid.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&o.cloid))
                || o.filled.0 >= o.qty.0 || !self.seen_tids.lock().insert(f.tid) {
                return;
            }
            o.filled.0 += f.sz.0;
            if !o.acked && !o.done_sent {
                o.acked = true;
                evs.push(OrderEventKind::Acked);
            }
            evs.push(OrderEventKind::Fill { qty: f.sz, px: f.px, fee_usd: f.fee_usd });
            // 之前收到“已成交”但明细没到齐：现在凑够了就补发终态
            if let Some((reason, _, target)) = o.pending_done {
                if o.filled.0 >= target.0 && !o.done_sent {
                    o.done_sent = true;
                    o.pending_done = None;
                    evs.push(OrderEventKind::Done { reason });
                }
            } else if o.filled.0 >= o.qty.0 && !o.done_sent {
                o.done_sent = true;
                evs.push(OrderEventKind::Done { reason: DoneReason::Filled });
            }
            // 同一把锁内发布，避免 HTTP/REST 的终态抢在成交消息之前到达 Trader。
            for kind in evs {
                send(&self.tx, GwMsg::Order(OrderEvent { ts_ms: f.time_ms, cid, kind }));
            }
        }
        if let Some(lane) = self.lanes.get(&cid.lane) {
            nudge_positions(lane.clone(), self.specs.clone(), self.tx.clone(), self.dex.clone());
        }
    }

    /// 订单状态变化（orderUpdates 推送）
    fn on_hl_update(&self, u: &HlOrderUpdate) {
        let Some(cid) = cid_of(u.cloid.as_deref()) else { return };
        if !self.orders.lock().get(&cid).is_some_and(|o| o.venue == Venue::Hyperliquid
            && u.cloid.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&o.cloid))) { return; }
        // IOC 的部分成交终态需要 HTTP 的 totalSz 或 REST 成交明细，不能让 WS 的取消
        // 抢先结束第一腿，随后把迟到成交丢在已删除的意图之外。
        if self.orders.lock().get(&cid).is_some_and(|o| !o.via_ws) {
            self.reconcile(cid);
            return;
        }
        let ts = if u.ts_ms > 0 { u.ts_ms } else { now_wall_ms() };
        let mut want_reconcile = false;
        match u.status.as_str() {
            "open" => self.ack(cid, ts),
            "filled" => {
                let enough = {
                    let mut g = self.orders.lock();
                    let Some(o) = g.get_mut(&cid) else { return };
                    if !o.via_ws || o.done_sent {
                        return;
                    }
                    if o.filled.0 >= o.qty.0 {
                        true
                    } else {
                        // 状态先于成交明细到达：等明细（userFills 通常紧随其后），超时再对账
                        o.pending_done = Some((DoneReason::Filled, ts, o.qty));
                        want_reconcile = true;
                        false
                    }
                };
                if enough {
                    self.finish(cid, DoneReason::Filled, ts);
                }
            }
            s if s == "rejected" || s.ends_with("Rejected") => {
                let had_fill = self.orders.lock().get(&cid).is_some_and(|o| o.filled.0 > 0);
                if had_fill {
                    self.finish(cid, DoneReason::Canceled, ts);
                } else if self.orders.lock().get_mut(&cid).is_some_and(|o| {
                    let first = o.via_ws && !o.done_sent;
                    if first {
                        o.done_sent = true;
                    }
                    first
                }) {
                    send(&self.tx, GwMsg::Order(OrderEvent { ts_ms: ts, cid, kind: OrderEventKind::Rejected { reason: format!("HL 订单状态 {}", u.status) } }));
                }
            }
            s if s.to_lowercase().contains("cancel") => {
                if self.orders.lock().get(&cid).is_some_and(|o| o.via_ws) {
                    self.finish(cid, DoneReason::Canceled, ts);
                }
            }
            _ => {}
        }
        if want_reconcile {
            let gw = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                gw.reconcile(cid);
            });
        }
    }

    /// 处理 HL 私有 WS 的一条消息
    pub fn on_hl_ws(&self, v: &serde_json::Value) {
        match v.get("channel").and_then(|c| c.as_str()) {
            Some("userFills") => {
                // 快照里的历史成交会被“订单表里没有这笔订单”过滤；断线期间漏掉的成交则借此补回
                let (_snapshot, fills) = parse_ws_user_fills(v);
                for f in fills {
                    self.on_hl_fill(&f);
                }
            }
            Some("orderUpdates") => {
                for u in parse_ws_order_updates(v) {
                    self.on_hl_update(&u);
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------- 对账

    fn reconcile(&self, cid: ClientId) {
        let Some(live) = self.orders.lock().get(&cid).cloned() else { return };
        let Some(lane) = self.lanes.get(&cid.lane).cloned() else { return };
        let gw = self.clone();
        match live.venue {
            Venue::Hyperliquid => {
                tokio::spawn(async move {
                    // 先看订单状态，再取成交；两者都拿到才报告，避免“成交已有、终态还没”的半截状态
                    let cloid = gw.orders.lock().get(&cid).map(|o| o.cloid.clone()).unwrap_or_default();
                    let (fills, status) = {
                        let g = lane.hl.lock().await;
                        let st = if cloid.is_empty() { Ok(OrderStatus::Unknown) } else { g.order_status(&cloid).await };
                        (g.user_fills().await, st)
                    };
                    let (Ok(fills), Ok(status)) = (fills, status) else {
                        tracing::warn!("HL 对账失败，稍后由守护按持仓处理");
                        return;
                    };
                    let ts = now_wall_ms();
                    for f in fills.iter().filter(|f| cid_of(f.cloid.as_deref()) == Some(cid)) {
                        gw.on_hl_fill(f);
                    }
                    let Some(current) = gw.orders.lock().get(&cid).cloned() else { return };
                    if current.done_sent { return; }
                    // 已知 HTTP 成交数量但明细未齐时，不能用一个较早的订单状态结束它。
                    if let Some((reason, _, target)) = current.pending_done {
                        if current.filled.0 >= target.0 { gw.finish(cid, reason, ts); }
                        return;
                    }
                    match status {
                        OrderStatus::Open => gw.ack(cid, ts),
                        OrderStatus::Filled => gw.expect_hl_fills(cid, current.qty, DoneReason::Filled, ts),
                        OrderStatus::Canceled if current.via_ws => gw.finish(cid, DoneReason::Canceled, ts),
                        // IOC 的 canceled 不带累计成交量；只收到部分明细不能证明已收齐。
                        // Unknown 也不等于未成交。保留未决订单，等待 HTTP 数量或继续对账。
                        OrderStatus::Canceled | OrderStatus::Unknown | OrderStatus::Other(_) => {}
                    }
                });
            }
            Venue::Lighter => {
                // Lighter 的结果走私有订单流；这里立刻拉一次持仓真相，守护据此判断敞口
                tokio::spawn(async move {
                    if let Err(e) = poll_lighter_once(&lane, &gw.specs, &gw.tx).await {
                        tracing::warn!("Lighter 对账拉取持仓失败: {e:#}");
                    }
                });
            }
        }
    }

    /// 私有流（重新）连上后，对所有还没结束的 HL 订单补一次对账，找回断线期间漏掉的成交与状态
    fn reconcile_open_hl_orders(&self, lane: LaneId) {
        let cids: Vec<ClientId> = self.orders.lock().iter().filter(|(c, o)| c.lane == lane.0 && o.venue == Venue::Hyperliquid && !o.done_sent).map(|(c, _)| *c).collect();
        for c in cids {
            self.reconcile(c);
        }
    }

    // ---------------------------------------------------------------- 私有流

    /// 为每条 lane 启动私有数据任务：HL 用 REST 轮询 clearinghouseState（持仓与保证金）；
    /// Lighter 用带鉴权的 WS 订阅订单与持仓，并定期用 REST 校正。返回的 `PrivateTasks` 丢弃时全部停掉。
    pub fn spawn_private(&self, hl_poll: Duration, lt_ws_url: &str, hl_ws_url: &str) -> PrivateTasks {
        let mut tasks = Vec::new();
        for lane in self.lanes.values() {
            let (l, tx, specs, dex) = (lane.clone(), self.tx.clone(), self.specs.clone(), self.dex.clone());
            let poll_health = self.health.clone();
            tasks.push(tokio::spawn(async move { hl_poll_loop(l, specs, tx, dex, hl_poll, poll_health).await }));
            let (l, tx, specs, url) = (lane.clone(), self.tx.clone(), self.specs.clone(), lt_ws_url.to_string());
            let poll_l = l.clone();
            let (poll_specs, poll_tx, poll_health) = (specs.clone(), tx.clone(), self.health.clone());
            tasks.push(tokio::spawn(async move { lighter_poll_loop(poll_l, poll_specs, poll_tx, LT_POLL, poll_health).await }));
            let gw = self.clone();
            tasks.push(tokio::spawn(async move { lighter_private_loop(gw, l, url).await }));
            let (gw, l, url) = (self.clone(), lane.clone(), hl_ws_url.to_string());
            tasks.push(tokio::spawn(async move { hl_private_loop(gw, l, url).await }));
        }
        PrivateTasks(tasks)
    }

    /// 启动时拉取所有 lane 在两所的持仓和保证金（持仓用于对账与初始真相；保证金必须在第一个 tick 之前就位——
    /// 风控把“权益未知”当作 100% 占用，没有保证金数据会立刻把 Bot 打进 kill L2）
    pub async fn snapshot(&self) -> Result<StartupSnapshot> {
        let mut out = StartupSnapshot::default();
        for lane in self.lanes.values() {
            let (ups, m, liqs, external) = fetch_hl_positions(lane, &self.specs, &self.dex).await?;
            out.positions.extend(ups);
            out.liqs.extend(liqs);
            self.health.hl_external_positions.store(external, Ordering::Relaxed);
            out.margins.push((lane.id, Venue::Hyperliquid, m));
            let (ups, m, liqs, external) = fetch_lighter_positions(lane, &self.specs).await?;
            out.positions.extend(ups);
            out.liqs.extend(liqs);
            self.health.lighter_external_positions.store(external, Ordering::Relaxed);
            out.margins.push((lane.id, Venue::Lighter, m));
        }
        Ok(out)
    }

    /// 只要持仓
    pub async fn snapshot_positions(&self) -> Result<Vec<PositionUpdate>> {
        Ok(self.snapshot().await?.positions)
    }

    /// 为每个 (lane, 启用品种) 设置两所杠杆；HIP-3 只用全仓。
    pub async fn setup_leverage(&self, leverage: u32) -> Vec<String> {
        let mut errs = Vec::new();
        for lane in self.lanes.values() {
            for s in self.specs.iter().filter(|s| s.enabled) {
                let hip3 = s.asset_id >= 100_000;
                if hip3 && !s.hl_cross_supported {
                    errs.push(format!("lane {} {} 尚未确认支持 Hyperliquid 全仓，不设置逐仓杠杆", lane.id.0, s.coin));
                    continue;
                }
                let mut g = lane.hl.lock().await;
                match g.update_leverage(s.asset_id, leverage, hip3, now_wall_ms()).await {
                    Ok(v) if v.get("status").and_then(|x| x.as_str()) == Some("ok") => {}
                    Ok(v) => errs.push(format!("lane {} {} 设置杠杆失败: {v}", lane.id.0, s.coin)),
                    Err(e) => errs.push(format!("lane {} {} 设置杠杆失败: {e:#}", lane.id.0, s.coin)),
                }
                drop(g);
                let mut lt = lane.lt.lock().await;
                match lt.update_leverage(s.lighter.market_index, leverage).await {
                    Ok(v) if v.ok() => {}
                    Ok(v) => errs.push(format!("lane {} {} Lighter 设置杠杆失败: {}", lane.id.0, s.coin, v.message)),
                    Err(e) => errs.push(format!("lane {} {} Lighter 设置杠杆失败: {e:#}", lane.id.0, s.coin)),
                }
            }
        }
        errs
    }

    fn set_leverage(&self, lane_id: LaneId, venue: Venue, pair: u16, leverage: u32, round: u64) {
        let tx = self.tx.clone();
        let Some(lane) = self.lanes.get(&lane_id.0).cloned() else {
            send(&tx, GwMsg::Leverage { lane: lane_id, venue, pair, leverage, round, ok: false, reason: "交易账户不存在".into() });
            return;
        };
        let Some(spec) = self.specs.get(pair as usize).cloned() else {
            send(&tx, GwMsg::Leverage { lane: lane_id, venue, pair, leverage, round, ok: false, reason: "标的不存在".into() });
            return;
        };
        tokio::spawn(async move {
            let result: Result<()> = async { match venue {
                Venue::Hyperliquid => {
                    if spec.asset_id >= 100_000 && !spec.hl_cross_supported {
                        return Err(anyhow!("{} 尚未确认支持 Hyperliquid 全仓，拒绝改成逐仓", spec.coin));
                    }
                    let mut hl = lane.hl.lock().await;
                    let v = hl.update_leverage(spec.asset_id, leverage, spec.asset_id >= 100_000, now_wall_ms()).await?;
                    if v.get("status").and_then(|x| x.as_str()) != Some("ok") { Err(anyhow!("Hyperliquid 拒绝设置杠杆：{v}")) } else { Ok(()) }
                }
                Venue::Lighter => {
                    let mut lt = lane.lt.lock().await;
                    let v = lt.update_leverage(spec.lighter.market_index, leverage).await?;
                    if !v.ok() { Err(anyhow!("Lighter 拒绝设置杠杆 {}：{}", v.code, v.message)) } else { Ok(()) }
                }
            } }.await;
            let (ok, reason) = match result { Ok(()) => (true, String::new()), Err(e) => (false, format!("{e:#}")) };
            send(&tx, GwMsg::Leverage { lane: lane_id, venue, pair, leverage, round, ok, reason });
        });
    }

    /// 处理一条交易命令（`Place` / `Cancel` / `CancelAll` / `Reconcile`；其它命令网关不管）
    pub fn handle(&mut self, cmd: &Command, now_ms: i64) {
        match cmd {
            Command::Place(req) => self.place(req.clone(), now_ms),
            Command::Reconcile { cid } => self.reconcile(*cid),
            Command::Cancel { cid } => self.cancel(*cid),
            Command::CancelAll { lane, venue, pair } => self.cancel_all(*lane, *venue, *pair),
            Command::Timer { .. } | Command::Alert { .. } => {}
            Command::SetLeverage { lane, venue, pair, leverage, round } => self.set_leverage(*lane, *venue, *pair, *leverage, *round),
        }
    }
}

// ---------------------------------------------------------------- 接到 Runner

/// 网关 + 它的消息通道 + 私有任务：实现 `LiveSink`，交给 `moi_sim::Runner`。丢弃它就停掉所有私有任务。
pub struct LiveLink {
    pub gw: LiveGateways,
    rx: UnboundedReceiver<GwMsg>,
    _tasks: PrivateTasks,
}

impl LiveLink {
    pub fn new(gw: LiveGateways, rx: UnboundedReceiver<GwMsg>, tasks: PrivateTasks) -> Self {
        Self { gw, rx, _tasks: tasks }
    }
}

impl LiveSink for LiveLink {
    fn update_books(&mut self, pair: u16, books: [moi_core::BookTrace; 2]) {
        self.gw.diagnostics.update(pair, books);
    }
    fn take_diagnostics(&mut self) -> Vec<serde_json::Value> { self.gw.diagnostics.take() }

    fn submit(&mut self, cmd: &Command, now_ms: i64) {
        self.gw.handle(cmd, now_ms);
    }
    fn poll(&mut self) -> Vec<SimOut> {
        let mut out = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            out.push(match m {
                GwMsg::Order(e) => SimOut::Order(e),
                GwMsg::Position(p) => SimOut::Position(p),
                GwMsg::Liq(u) => SimOut::Liq(u),
                GwMsg::Leverage { lane, venue, pair, leverage, round, ok, reason } => SimOut::Leverage { lane, venue, pair, leverage, round, ok, reason },
                GwMsg::Margin { lane, venue, view } => SimOut::Margin { lane, venue, view },
                GwMsg::Alert(l, msg) => SimOut::Alert(l, msg),
            });
        }
        out
    }
}

// ---------------------------------------------------------------- 持仓拉取

async fn fetch_hl_positions(lane: &Lane, specs: &[PairSpec], dex: &str) -> Result<(Vec<PositionUpdate>, MarginView, Vec<LiqUpdate>, bool)> {
    // 注意：这里不能只读 perp 侧的 clearinghouseState——统一账户的钱在现货里，会读成权益 0，
    // 风控把“权益未知”当作 100% 占用，Bot 一启动就会进 kill L2。
    let snap = lane.hl.lock().await.account(dex).await?;
    let ts = snap.time_ms.unwrap_or_else(now_wall_ms);
    let ups = specs
        .iter()
        .enumerate()
        .filter(|(_, s)| s.enabled)
        .map(|(i, s)| {
            let size = snap.positions.iter().find(|p| p.coin == s.coin).map_or(Qty::ZERO, |p| p.size);
            PositionUpdate { ts_ms: ts, lane: lane.id, venue: Venue::Hyperliquid, pair: i as u16, size }
        })
        .collect();
    let liqs = specs.iter().enumerate().filter(|(_, s)| s.enabled).map(|(i, s)| {
        let liq_px = snap.positions.iter().find(|p| p.coin == s.coin && p.size != Qty::ZERO).and_then(|p| p.liq_px);
        LiqUpdate { ts_ms: ts, lane: lane.id, venue: Venue::Hyperliquid, pair: i as u16, liq_px }
    }).collect();
    let external = snap.positions.iter().any(|p| p.size != Qty::ZERO && !specs.iter().any(|s| s.enabled && s.coin == p.coin));
    let m = MarginView { equity_usd: snap.equity_usd, margin_used_usd: snap.margin_used_usd, available_usd: (snap.equity_usd - snap.margin_used_usd).max(0.0) };
    Ok((ups, m, liqs, external))
}

async fn fetch_lighter_positions(lane: &Lane, specs: &[PairSpec]) -> Result<(Vec<PositionUpdate>, MarginView, Vec<LiqUpdate>, bool)> {
    let gateway = lane.lt.lock().await;
    // REST 没有可用的状态时间时，最多只能证明请求开始时的状态。
    // 不能把请求途中到达的新 WS 持仓用“响应接收时间更晚”的旧 REST 数据盖回去。
    let ts = now_wall_ms();
    let snap = gateway.account(lane.lighter_account_index).await?;
    drop(gateway);
    let ups = specs
        .iter()
        .enumerate()
        .filter(|(_, s)| s.enabled)
        .map(|(i, s)| {
            let size = snap.positions.iter().find(|p| i64::from(p.market_id) == s.lighter.market_index).map_or(Qty::ZERO, |p| p.size);
            PositionUpdate { ts_ms: ts, lane: lane.id, venue: Venue::Lighter, pair: i as u16, size }
        })
        .collect();
    let liqs = specs.iter().enumerate().filter(|(_, s)| s.enabled).map(|(i, s)| {
        let liq_px = snap.positions.iter().find(|p| i64::from(p.market_id) == s.lighter.market_index && p.size != Qty::ZERO).and_then(|p| p.liq_px);
        LiqUpdate { ts_ms: ts, lane: lane.id, venue: Venue::Lighter, pair: i as u16, liq_px }
    }).collect();
    let external = snap.positions.iter().any(|p| p.size != Qty::ZERO && !specs.iter().any(|s| s.enabled && s.lighter.market_index == i64::from(p.market_id)));
    Ok((ups, snap.margin, liqs, external))
}

/// 成交之后立刻（和稍后一次）重新拉两所的持仓与保证金。
///
/// 为什么：实盘的持仓只认交易所的持仓流（真相），而守护是看“两腿持仓之和”判断有没有未对冲敞口、给第二腿
/// `t_grace`（约 0.8 秒）的时间。第二腿成交后如果持仓数据迟迟不更新（比如只靠 5 秒一次的轮询），守护会以为
/// 第二腿根本没成交，去补一张反向单——**真的造出未对冲敞口**（测试里复现过）。所以每次成交都主动校一遍。
fn nudge_positions(lane: Arc<Lane>, specs: Arc<Vec<PairSpec>>, tx: UnboundedSender<GwMsg>, dex: String) {
    tokio::spawn(async move {
        for delay_ms in [0u64, 400] {
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            let (hl, lt) = tokio::join!(fetch_hl_positions(&lane, &specs, &dex), poll_lighter_once(&lane, &specs, &tx));
            match hl {
                Ok((ups, m, liqs, _)) => {
                    for u in ups {
                        send(&tx, GwMsg::Position(u));
                    }
                    for u in liqs { send(&tx, GwMsg::Liq(u)); }
                    send(&tx, GwMsg::Margin { lane: lane.id, venue: Venue::Hyperliquid, view: m });
                }
                Err(e) => tracing::warn!("成交后校验 HL 持仓失败: {e:#}"),
            }
            if let Err(e) = lt {
                tracing::warn!("成交后校验 Lighter 持仓失败: {e:#}");
            }
        }
    });
}

/// Lighter 账户 REST 校正的间隔
const LT_POLL: Duration = Duration::from_secs(5);

async fn poll_lighter_once(lane: &Lane, specs: &[PairSpec], tx: &UnboundedSender<GwMsg>) -> Result<bool> {
    let (ups, m, liqs, external) = fetch_lighter_positions(lane, specs).await?;
    for u in ups {
        send(tx, GwMsg::Position(u));
    }
    for u in liqs { send(tx, GwMsg::Liq(u)); }
    send(tx, GwMsg::Margin { lane: lane.id, venue: Venue::Lighter, view: m });
    Ok(external)
}

/// 轮询连续失败的计数：连续 5 次 = 对持仓“看不见”，要告警（运行时据此自动暂停）；之后每 30 次再提醒一次。成功一次就清零
#[derive(Default)]
struct PollFails(u32);

impl PollFails {
    fn ok(&mut self) {
        self.0 = 0;
    }
    /// 记一次失败。返回 `Some(连续次数)` 表示这次该发告警
    fn failed(&mut self) -> Option<u32> {
        self.0 = self.0.saturating_add(1);
        (self.0 == 5 || (self.0 > 5 && self.0.is_multiple_of(30))).then_some(self.0)
    }
}

async fn hl_poll_loop(lane: Arc<Lane>, specs: Arc<Vec<PairSpec>>, tx: UnboundedSender<GwMsg>, dex: String, every: Duration, health: Arc<GwHealth>) {
    let mut fails = PollFails::default();
    loop {
        match fetch_hl_positions(&lane, &specs, &dex).await {
            Ok((ups, m, liqs, external)) => {
                fails.ok();
                health.hl_poll_failing.store(false, Ordering::Relaxed);
                let old = health.hl_external_positions.swap(external, Ordering::Relaxed);
                if external && !old { send(&tx, GwMsg::Alert(AlertLevel::P2, "Hyperliquid 全仓账户出现不属于这个 Bot 的持仓，暂停开启新轮次".into())); }
                for u in ups {
                    send(&tx, GwMsg::Position(u));
                }
                for u in liqs { send(&tx, GwMsg::Liq(u)); }
                send(&tx, GwMsg::Margin { lane: lane.id, venue: Venue::Hyperliquid, view: m });
            }
            Err(e) => {
                tracing::warn!("lane {} HL 持仓轮询失败（第 {} 次）: {e:#}", lane.id.0, fails.0 + 1);
                // 连续失败 = 对持仓“看不见”：告警，运行时据此自动暂停
                if let Some(n) = fails.failed() {
                    health.hl_poll_failing.store(true, Ordering::Relaxed);
                    send(&tx, GwMsg::Alert(AlertLevel::P1, format!("lane {} 的 {} {n} 次失败", lane.id.0, link_alert::HL_POLL)));
                }
            }
        }
        tokio::time::sleep(every).await;
    }
}

/// HL 私有 WS：`userFills`（逐笔成交，带 tid）与 `orderUpdates`（挂出/撤销/拒绝）。断线自动重连，重连后对账。
async fn hl_private_loop(gw: LiveGateways, lane: Arc<Lane>, url: String) {
    let mut attempt = 0u32;
    loop {
        let started = std::time::Instant::now();
        if let Err(e) = hl_private_session(&gw, &lane, &url).await {
            tracing::warn!("lane {} HL 私有流断开: {e:#}", lane.id.0);
        }
        gw.health.hl_stream_up.store(false, Ordering::Relaxed);
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        }
        tokio::time::sleep(Duration::from_millis(500 * (1u64 << attempt.min(5)))).await;
        attempt = attempt.saturating_add(1);
    }
}

async fn hl_private_session(gw: &LiveGateways, lane: &Lane, url: &str) -> Result<()> {
    let user = lane.hl.lock().await.user.clone();
    let ws = tokio::time::timeout(Duration::from_secs(10), moi_venue_api::ws_connect(url)).await.map_err(|_| anyhow!("连接超时"))??;
    let (mut w, mut r) = ws.split();
    for ty in ["userFills", "orderUpdates"] {
        w.send(Message::text(serde_json::json!({"method":"subscribe","subscription":{"type":ty,"user":user}}).to_string())).await?;
    }
    gw.health.hl_stream_up.store(true, Ordering::Relaxed);
    // 断线期间可能漏掉成交或撤单回报：连上后对未结束的 HL 订单补一次对账
    gw.reconcile_open_hl_orders(lane.id);
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = ping.tick() => { w.send(Message::text(r#"{"method":"ping"}"#)).await?; }
            m = r.next() => {
                let Some(m) = m else { return Err(anyhow!("对端关闭")) };
                let Message::Text(t) = m? else { continue };
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) { gw.on_hl_ws(&v); }
            }
        }
    }
}

/// 周期性 REST 校正：Lighter 保证金与持仓
async fn lighter_poll_loop(lane: Arc<Lane>, specs: Arc<Vec<PairSpec>>, tx: UnboundedSender<GwMsg>, every: Duration, health: Arc<GwHealth>) {
    let mut fails = PollFails::default();
    loop {
        match poll_lighter_once(&lane, &specs, &tx).await {
            Ok(external) => {
                fails.ok();
                health.lighter_poll_failing.store(false, Ordering::Relaxed);
                let old = health.lighter_external_positions.swap(external, Ordering::Relaxed);
                if external && !old { send(&tx, GwMsg::Alert(AlertLevel::P2, "Lighter 全仓账户出现不属于这个 Bot 的持仓，暂停开启新轮次".into())); }
            }
            Err(e) => {
                tracing::warn!("lane {} Lighter 账户轮询失败（第 {} 次）: {e:#}", lane.id.0, fails.0 + 1);
                // 和 Hyperliquid 一样：连续失败 = 保证金和持仓“看不见”（WS 的持仓推送不带保证金），告警并让运行时自动暂停
                if let Some(n) = fails.failed() {
                    health.lighter_poll_failing.store(true, Ordering::Relaxed);
                    send(&tx, GwMsg::Alert(AlertLevel::P1, format!("lane {} 的 {} {n} 次轮询失败", lane.id.0, link_alert::LIGHTER_POLL)));
                }
            }
        }
        tokio::time::sleep(every).await;
    }
}

async fn lighter_private_loop(gw: LiveGateways, lane: Arc<Lane>, url: String) {
    let (tx, health) = (&gw.tx, &gw.health);
    let mut attempt = 0u32;
    let mut alerted_at: Option<std::time::Instant> = None;
    // 成交跟踪器**跨重连保留**：它记着每笔订单已经报告过多少成交、有没有发过终态。
    // 以前每次重连都新建一个：如果重连后订阅快照里带着最近的订单（部分成交后被撤的 IOC 就是典型），
    // 它们的累计成交会被当成“新”成交再报一遍，lot 数量算多，持仓对不上，最后冻结。
    let mut tracker = FillTracker::default();
    loop {
        let started = std::time::Instant::now();
        let res = lighter_private_session(&gw, &lane, &url, &mut tracker).await;
        health.lighter_stream_up.store(false, Ordering::Relaxed);
        if let Err(e) = res {
            tracing::warn!("lane {} Lighter 私有流断开: {e:#}", lane.id.0);
            health.lighter_stream_drops.fetch_add(1, Ordering::Relaxed);
            // Lighter 下单的结果只来自这条流：掉线期间发出的单“看不见”。告警（运行时据此自动暂停），60 秒内不重复
            if alerted_at.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                alerted_at = Some(std::time::Instant::now());
                send(&tx, GwMsg::Alert(AlertLevel::P1, format!("lane {} 的 {}：下单结果暂时看不到", lane.id.0, link_alert::LIGHTER_STREAM)));
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            attempt = 0;
        }
        tokio::time::sleep(Duration::from_millis(500 * (1u64 << attempt.min(5)))).await;
        attempt = attempt.saturating_add(1);
    }
}

async fn lighter_private_session(gw: &LiveGateways, lane: &Arc<Lane>, url: &str, tracker: &mut FillTracker) -> Result<()> {
    let (specs, tx, health, dex) = (&gw.specs, &gw.tx, &gw.health, &gw.dex);
    let deadline = now_wall_ms() / 1000 + 6 * 3600; // 令牌最长 8 小时，6 小时后主动重连刷新
    let token = lane.lt.lock().await.auth_token(lane.key_guard, deadline)?;
    let ws = tokio::time::timeout(Duration::from_secs(10), moi_venue_api::ws_connect(url)).await.map_err(|_| anyhow!("连接超时"))??;
    let (mut w, mut r) = ws.split();
    let acct = lane.lighter_account_index;
    w.send(Message::text(serde_json::json!({"type":"subscribe","channel":format!("account_all_orders/{acct}"),"auth":token}).to_string())).await?;
    w.send(Message::text(serde_json::json!({"type":"subscribe","channel":format!("account_all_positions/{acct}")}).to_string())).await?;
    health.lighter_stream_up.store(true, Ordering::Relaxed);
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    let refresh_at = std::time::Instant::now() + Duration::from_secs(6 * 3600);
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if std::time::Instant::now() > refresh_at { return Ok(()); }
                w.send(Message::text(r#"{"type":"ping"}"#)).await?;
            }
            m = r.next() => {
                let Some(m) = m else { return Err(anyhow!("对端关闭")) };
                let Message::Text(t) = m? else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
                let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if ty == "ping" { w.send(Message::text(r#"{"type":"pong"}"#)).await?; continue; }
                let now = now_wall_ms();
                if ty.ends_with("account_all_orders") {
                    for u in parse_ws_orders(&v) {
                        if u.client_order_index <= 0 { continue; }
                        let cid = ClientId::from_lt(u.client_order_index as u64);
                        let known = gw.orders.lock().get(&cid).is_some_and(|o| o.venue == Venue::Lighter
                            && specs.get(o.pair as usize).is_some_and(|s| s.lighter.market_index == i64::from(u.market)));
                        if !known { continue; } // 手工/其他程序也可能使用非零 client_order_index
                        let fee = specs.iter().find(|s| s.lighter.market_index == i64::from(u.market)).map_or(0.0, |s| s.fee_b_bp);
                        let mut filled = false;
                        for ev in tracker.on_update(&u, now, fee) {
                            filled |= matches!(ev.kind, OrderEventKind::Fill { .. });
                            send(tx, GwMsg::Order(ev));
                        }
                        // 成交了就立刻校一次持仓，见 `nudge_positions`
                        if filled { nudge_positions(lane.clone(), specs.clone(), tx.clone(), dex.to_string()); }
                    }
                } else if ty.ends_with("account_all_positions") {
                    let pos = parse_ws_positions(&v);
                    let snapshot = ty.starts_with("subscribed");
                    for (i, s) in specs.iter().enumerate().filter(|(_, s)| s.enabled) {
                        match pos.iter().find(|p| i64::from(p.0) == s.lighter.market_index) {
                            Some(p) => send(tx, GwMsg::Position(PositionUpdate { ts_ms: now, lane: lane.id, venue: Venue::Lighter, pair: i as u16, size: p.1 })),
                            None if snapshot => send(tx, GwMsg::Position(PositionUpdate { ts_ms: now, lane: lane.id, venue: Venue::Lighter, pair: i as u16, size: Qty::ZERO })),
                            None => {}
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 建网关

/// 一条 lane 的签名材料。密钥由调用方（API 层）从保险库取出、注册进签名器后交过来；这个 crate 不接触任何明文私钥。
pub struct LaneBuild {
    pub hl_signer: moi_venue_hl::sign::HlSigner,
    /// Hyperliquid 主 / 子账户地址（查询用，不是 agent 地址）
    pub hl_user: String,
    pub hl_vault: Option<[u8; 20]>,
    /// Lighter 签名器（对应的 API key 已经注册好）
    pub lighter_signer: Box<dyn moi_venue_lighter::signer::LighterSigner>,
    pub lighter_account_index: i64,
    pub key_open: u8,
    pub key_guard: u8,
}

pub struct GatewayBuild {
    pub hl_rest: String,
    pub hl_dex: String,
    pub hl_ws: String,
    pub lt_rest: String,
    pub lt_ws: String,
    pub specs: Vec<PairSpec>,
    pub lane: LaneBuild,
    /// `Some(n)` = 启动时设置 Hyperliquid 杠杆；HIP-3 用全仓，主 dex 沿用逐仓设置。
    pub leverage: Option<u32>,
    pub hl_poll: Duration,
}

pub struct BuiltGateway {
    pub link: LiveLink,
    pub snapshot: StartupSnapshot,
    pub leverage_errors: Vec<String>,
    pub health: Arc<GwHealth>,
}

/// 建立两所网关：初始化 Lighter nonce、拉启动持仓与保证金、（可选）设置杠杆、启动私有流。
/// 任何一步失败都直接返回错误（不会留下半截的后台任务：私有流是最后一步才启动的）。
pub async fn build(cfg: GatewayBuild) -> Result<BuiltGateway> {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).user_agent("moi/0.1").build()?;
    let l = cfg.lane;
    let hl = HlExchange::new(http.clone(), &cfg.hl_rest, l.hl_signer, l.hl_vault, &l.hl_user);
    let (ko, kg) = (KeyRef { api_key_index: l.key_open, account_index: l.lighter_account_index }, KeyRef { api_key_index: l.key_guard, account_index: l.lighter_account_index });
    let mut lt = LighterGateway::new(http, &cfg.lt_rest, l.lighter_signer, ko, kg);
    lt.init_nonces().await.map_err(|e| anyhow!("初始化 Lighter nonce 失败：{e:#}"))?;
    let lane = Lane { id: LaneId(0), hl: tokio::sync::Mutex::new(hl), lt: tokio::sync::Mutex::new(lt), lighter_account_index: l.lighter_account_index, key_guard: kg };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let gw = LiveGateways::new(tx, cfg.specs, vec![lane], &cfg.hl_dex);
    let snapshot = gw.snapshot().await.map_err(|e| anyhow!("读取两所的启动持仓失败：{e:#}"))?;
    for u in &snapshot.liqs { send(&gw.tx, GwMsg::Liq(u.clone())); }
    if gw.health.lighter_external_positions.load(Ordering::Relaxed) {
        send(&gw.tx, GwMsg::Alert(AlertLevel::P2, "Lighter 全仓账户有不属于这个 Bot 的持仓，暂停开启新轮次".into()));
    }
    let leverage_errors = match cfg.leverage {
        Some(n) => gw.setup_leverage(n).await,
        None => vec![],
    };
    if !leverage_errors.is_empty() {
        return Err(anyhow!("交易所杠杆设置失败，拒绝启动：{}", leverage_errors.join("；")));
    }
    let health = gw.health.clone();
    let tasks = gw.spawn_private(cfg.hl_poll, &cfg.lt_ws, &cfg.hl_ws);
    Ok(BuiltGateway { link: LiveLink::new(gw, rx, tasks), snapshot, leverage_errors, health })
}

#[cfg(test)]
mod tests;
