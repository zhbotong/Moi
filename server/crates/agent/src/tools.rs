//! 统一 Tool Registry：同时向内嵌 LLM Runner（Function Calling）和外部 MCP 客户端暴露 Moi 的核心能力，
//! 所有调用均经过四级权限门禁（`policy::check_tier`）。

use crate::llm::ToolSpec;
use crate::policy::{check_action_not_forbidden, check_tier, CallerContext, PermissionTier};
use moi_runtime::{BotCmd, Runtime, SharedStore};
use moi_store::NewAgentProposal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub spec: ToolSpec,
    pub tier: PermissionTier,
}

pub struct ToolContext {
    pub store: SharedStore,
    pub runtime: Option<Arc<Runtime>>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 所有内置工具的声明（包含名称、描述、JSON Schema 与权限等级）
pub fn all_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "get_overview".into(),
                description: "获取 Moi 系统总览：运行中 Bot 数量（实盘/纸面）、全局风控与 Kill 状态、待审批提案数、最近告警统计与行情连接数。".into(),
                input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "list_bots".into(),
                description: "列出所有 Bot 配置及其当前运行态摘要（模式、策略类型、是否运行/暂停、健康状态、当日已实现盈亏、未平名义额）。".into(),
                input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "get_bot_snapshot".into(),
                description: "获取指定 Bot 的实时运行快照，包括各品种健康诊断（为什么没开仓）、持仓、未平 lot、风险占用与实盘状态。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "bot_id": { "type": "integer", "description": "Bot ID" } },
                    "required": ["bot_id"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "get_bot_events".into(),
                description: "查询指定 Bot 最近的事件流（开仓、成交、平仓、守护、告警、执行诊断等）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "integer", "description": "Bot ID" },
                        "kind": { "type": "string", "description": "可选：按事件类型过滤" },
                        "limit": { "type": "integer", "description": "返回条数（1-200，默认 50）" }
                    },
                    "required": ["bot_id"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "analyze_execution_diagnostics".into(),
                description: "对指定 Bot 最近的执行与成交事件做原生聚合诊断：按事件类别计数、拒单/零成交原因分布、守护介入次数与最近异常样本。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "integer", "description": "Bot ID" },
                        "limit": { "type": "integer", "description": "扫描最近多少条事件（默认 300，最大 1000）" }
                    },
                    "required": ["bot_id"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "list_alerts".into(),
                description: "列出所有 Bot 最近的 P0 / P1 告警与冻结事件（按时间倒序）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "limit": { "type": "integer", "description": "返回条数（1-100，默认 30）" } }
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "list_market_pairs".into(),
                description: "列出市场目录中所有已确认的跨所匹配对（状态、当前价差 bp、共同下单限制与数据源健康度）。".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "list_strategies".into(),
                description: "列出所有策略模板（ID、名称、策略类型 kind、当前版本号与参数摘要）。".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "get_strategy_signals".into(),
                description: "获取指定策略模板的实时观察对信号快照（x、μ、σ、边际、阈值、预热状态与未交易检查项）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "strategy_id": { "type": "integer", "description": "策略模板 ID" } },
                    "required": ["strategy_id"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "list_backtests".into(),
                description: "列出最近的回测作业列表及核心汇总指标（或指定 job_id 获取单次回测完整报告摘要）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "integer", "description": "可选：指定回测作业 ID 查看详情" },
                        "limit": { "type": "integer", "description": "列表条数（默认 20）" }
                    }
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L0ReadOnly,
            spec: ToolSpec {
                name: "get_risk_status".into(),
                description: "获取全局风控配置、当前版本、Kill 等级（全局/交易所/账户作用域）以及被停用的匹配对列表。".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        },
        ToolDef {
            tier: PermissionTier::L1PaperOps,
            spec: ToolSpec {
                name: "preview_strategy_params".into(),
                description: "【L1 只读预览】计算对指定策略模板应用新参数后的差异清单（不会真正修改数据库）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "strategy_id": { "type": "integer", "description": "策略模板 ID" },
                        "patch": { "type": "object", "description": "要合并预览的参数 JSON 对象（嵌套结构）" }
                    },
                    "required": ["strategy_id", "patch"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L1PaperOps,
            spec: ToolSpec {
                name: "control_paper_bot".into(),
                description: "【L1 仅限纸面】对纸面（paper）Bot 执行 start / pause / resume / stop 操作；若目标为实盘 Bot 会直接拒绝（实盘请改用 propose_bot_action）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "integer", "description": "纸面 Bot ID" },
                        "action": { "type": "string", "enum": ["start", "pause", "resume", "stop"], "description": "控制动作" }
                    },
                    "required": ["bot_id", "action"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L1PaperOps,
            spec: ToolSpec {
                name: "push_paper_agent_signal".into(),
                description: "【L1 仅限纸面】向运行中的纸面 agent_signal Bot 注入方向性信号（long/short/flat、置信度 0-1、TTL 毫秒、理由），并写入信号审计表。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "integer", "description": "目标纸面 Bot ID" },
                        "symbol": { "type": "string", "description": "标的符号（例如 BTC / NVDA）" },
                        "bias": { "type": "string", "enum": ["long", "short", "flat"], "description": "方向偏向" },
                        "confidence": { "type": "number", "description": "置信度（0.0 - 1.0）" },
                        "ttl_ms": { "type": "integer", "description": "信号有效期（毫秒，默认 900000）" },
                        "max_notional_scale": { "type": "number", "description": "仓位缩放比例（0.1 - 1.0，默认 1.0）" },
                        "rationale": { "type": "string", "description": "信号研判理由" }
                    },
                    "required": ["bot_id", "symbol", "bias", "confidence"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L2ProposeHitl,
            spec: ToolSpec {
                name: "propose_strategy_params".into(),
                description: "【L2 人工审批提案】为指定策略模板提交一份参数调整提案（含 Diff 与理由），进入后台「待审批提案」队列由人确认后生效。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "strategy_id": { "type": "integer", "description": "策略模板 ID" },
                        "patch": { "type": "object", "description": "建议修改的参数字段（嵌套对象）" },
                        "rationale": { "type": "string", "description": "修改理由与预期影响" }
                    },
                    "required": ["strategy_id", "patch", "rationale"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L1PaperOps,
            spec: ToolSpec {
                name: "push_paper_agent_signal".into(),
                description: "【L1 仅限纸面】向运行中的纸面 agent_signal Bot 注入方向性信号（long/short/flat、置信度 0-1、TTL 毫秒、理由），并写入信号审计表。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "bot_id": { "type": "integer", "description": "目标纸面 Bot ID" },
                        "symbol": { "type": "string", "description": "标的符号（例如 BTC / NVDA）" },
                        "bias": { "type": "string", "enum": ["long", "short", "flat"], "description": "方向偏向" },
                        "confidence": { "type": "number", "description": "置信度（0.0 - 1.0）" },
                        "ttl_ms": { "type": "integer", "description": "信号有效期（毫秒，默认 900000）" },
                        "max_notional_scale": { "type": "number", "description": "仓位缩放比例（0.1 - 1.0，默认 1.0）" },
                        "rationale": { "type": "string", "description": "信号研判理由" }
                    },
                    "required": ["bot_id", "symbol", "bias", "confidence"]
                }),
            },
        },
        ToolDef {
            tier: PermissionTier::L2ProposeHitl,
            spec: ToolSpec {
                name: "propose_bot_action".into(),
                description: "【L2 人工审批提案】对实盘 Bot 或全局风控提交变更提案：pause_bot / resume_bot / disable_pair / enable_pair / kill_l1 / kill_l2。严禁 L3 操作（如 kill_l3/kill_l4/live_arm）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action_kind": {
                            "type": "string",
                            "enum": ["pause_bot", "resume_bot", "disable_pair", "enable_pair", "kill_l1", "kill_l2"],
                            "description": "提案动作类型"
                        },
                        "target_id": { "type": "integer", "description": "目标 ID（bot_id 或 market_pair_id；kill_l1/kill_l2 可填 0）" },
                        "rationale": { "type": "string", "description": "提交提案的详细依据与风险说明" }
                    },
                    "required": ["action_kind", "rationale"]
                }),
            },
        },
    ]
}

pub fn tool_specs_for_caller(ctx: &CallerContext) -> Vec<ToolSpec> {
    all_tools()
        .into_iter()
        .filter(|t| check_tier(t.tier, ctx).is_ok())
        .map(|t| t.spec)
        .collect()
}

pub fn find_tool(name: &str) -> Option<ToolDef> {
    all_tools().into_iter().find(|t| t.spec.name == name)
}

/// 递归合并 JSON patch（用于参数 preview 与提案）
pub fn merge_json(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                merge_json(b.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (b, p) => *b = p.clone(),
    }
}

/// 计算两个 JSON 对象之间的扁平路径 diff
pub fn diff_json(prefix: &str, before: &Value, after: &Value, out: &mut Vec<Value>) {
    match (before, after) {
        (Value::Object(b), Value::Object(a)) => {
            let mut keys: Vec<&String> = b.keys().chain(a.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                diff_json(&path, b.get(k).unwrap_or(&Value::Null), a.get(k).unwrap_or(&Value::Null), out);
            }
        }
        _ if before != after => {
            out.push(json!({ "path": prefix, "before": before, "after": after }));
        }
        _ => {}
    }
}

pub async fn execute_tool(tc: &ToolContext, caller: &CallerContext, name: &str, args: &Value) -> Result<Value, String> {
    let Some(def) = find_tool(name) else {
        return Err(format!("未知工具：{name}"));
    };
    check_tier(def.tier, caller)?;

    match name {
        "get_overview" => tool_get_overview(tc).await,
        "list_bots" => tool_list_bots(tc).await,
        "get_bot_snapshot" => tool_get_bot_snapshot(tc, args).await,
        "get_bot_events" => tool_get_bot_events(tc, args).await,
        "analyze_execution_diagnostics" => tool_analyze_execution(tc, args).await,
        "list_alerts" => tool_list_alerts(tc, args).await,
        "list_market_pairs" => tool_list_market_pairs(tc).await,
        "list_strategies" => tool_list_strategies(tc).await,
        "get_strategy_signals" => tool_get_strategy_signals(tc, args).await,
        "list_backtests" => tool_list_backtests(tc, args).await,
        "get_risk_status" => tool_get_risk_status(tc).await,
        "preview_strategy_params" => tool_preview_strategy_params(tc, args).await,
        "control_paper_bot" => tool_control_paper_bot(tc, args).await,
        "push_paper_agent_signal" => tool_push_paper_signal(tc, caller, args).await,
        "propose_strategy_params" => tool_propose_strategy_params(tc, caller, args).await,
        "propose_bot_action" => tool_propose_bot_action(tc, caller, args).await,
        _ => Err(format!("工具未实现：{name}")),
    }
}

async fn tool_get_overview(tc: &ToolContext) -> Result<Value, String> {
    let store = tc.store.clone();
    let now = now_ms();
    let (bots, alerts, pending_proposals, risk_kill) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let s = store.lock();
        let bots = s.list_bots().map_err(|e| e.to_string())?;
        let alerts = s.recent_alert_events(20).map_err(|e| e.to_string())?;
        let pending = s.count_pending_agent_proposals(now).map_err(|e| e.to_string())?;
        let risk = s.get_risk_settings().map_err(|e| e.to_string())?;
        Ok((bots, alerts, pending, risk.map(|r| r.kill_level).unwrap_or(0)))
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut running_paper = 0usize;
    let mut running_live = 0usize;
    if let Some(rt) = &tc.runtime {
        for b in &bots {
            if rt.bot_running(b.id) {
                if b.mode == "live" {
                    running_live += 1;
                } else {
                    running_paper += 1;
                }
            }
        }
    }
    let feeds = tc.runtime.as_ref().map(|r| r.feeds().len()).unwrap_or(0);
    let allow_live = tc.runtime.as_ref().map(|r| r.live_cfg().allow).unwrap_or(false);
    Ok(json!({
        "bots_total": bots.len(),
        "running_paper_bots": running_paper,
        "running_live_bots": running_live,
        "allow_live": allow_live,
        "global_kill_level": risk_kill,
        "pending_agent_proposals": pending_proposals,
        "recent_alerts_count": alerts.len(),
        "active_feeds": feeds,
    }))
}

async fn tool_list_bots(tc: &ToolContext) -> Result<Value, String> {
    let store = tc.store.clone();
    let bots = tokio::task::spawn_blocking(move || store.lock().list_bots().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let items: Vec<Value> = bots
        .into_iter()
        .map(|b| {
            let snap = tc.runtime.as_ref().and_then(|r| r.bot_snapshot(b.id));
            let running = tc.runtime.as_ref().is_some_and(|r| r.bot_running(b.id));
            json!({
                "id": b.id,
                "name": b.name,
                "mode": b.mode,
                "strategy_id": b.strategy_id,
                "running": running,
                "paused": snap.as_ref().map(|s| s.paused),
                "state": snap.as_ref().map(|s| s.state),
                "kill": snap.as_ref().map(|s| s.kill.as_str()),
                "notional_usd": snap.as_ref().map(|s| s.notional_usd),
                "health": snap.as_ref().map(|s| &s.health),
            })
        })
        .collect();
    Ok(json!({ "bots": items }))
}

async fn tool_get_bot_snapshot(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let bot_id = args.get("bot_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 bot_id")?;
    let store = tc.store.clone();
    let bot = tokio::task::spawn_blocking(move || store.lock().get_bot(bot_id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??
        .ok_or_else(|| format!("Bot #{bot_id} 不存在"))?;
    let snap = tc.runtime.as_ref().and_then(|r| r.bot_snapshot(bot_id));
    let running = tc.runtime.as_ref().is_some_and(|r| r.bot_running(bot_id));
    Ok(json!({
        "bot": { "id": bot.id, "name": bot.name, "mode": bot.mode, "strategy_id": bot.strategy_id, "running": running },
        "snapshot": snap.map(|s| serde_json::to_value(&*s).unwrap_or(Value::Null)),
    }))
}

async fn tool_get_bot_events(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let bot_id = args.get("bot_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 bot_id")?;
    let kind = args.get("kind").and_then(|v| v.as_str()).map(|s| s.to_string());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).clamp(1, 200) as usize;
    let store = tc.store.clone();
    let rows = tokio::task::spawn_blocking(move || store.lock().bot_events(bot_id, None, kind.as_deref(), limit).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let events: Vec<Value> = rows
        .into_iter()
        .map(|e| {
            json!({
                "id": e.id,
                "ts": e.ts,
                "kind": e.kind,
                "level": e.level,
                "payload": serde_json::from_str::<Value>(&e.json).unwrap_or(Value::String(e.json)),
            })
        })
        .collect();
    Ok(json!({ "bot_id": bot_id, "count": events.len(), "events": events }))
}

async fn tool_analyze_execution(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let bot_id = args.get("bot_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 bot_id")?;
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(300).clamp(10, 1000) as usize;
    let store = tc.store.clone();
    let rows = tokio::task::spawn_blocking(move || store.lock().bot_events(bot_id, None, None, limit).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;

    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut reject_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut zero_fill_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut recent_issues: Vec<Value> = Vec::new();

    for e in &rows {
        *by_kind.entry(e.kind.clone()).or_insert(0) += 1;
        let payload = serde_json::from_str::<Value>(&e.json).unwrap_or(Value::Null);
        if let Some(reason) = payload.get("zero_fill_reason").and_then(|v| v.as_str()) {
            *zero_fill_reasons.entry(reason.to_string()).or_insert(0) += 1;
        }
        if let Some(reason) = payload.get("reject_reason").or_else(|| payload.get("error")).and_then(|v| v.as_str()) {
            *reject_reasons.entry(reason.chars().take(80).collect()).or_insert(0) += 1;
        }
        if matches!(e.kind.as_str(), "alert" | "freeze" | "guard" | "error" | "reject") && recent_issues.len() < 10 {
            recent_issues.push(json!({ "id": e.id, "ts": e.ts, "kind": e.kind, "level": e.level, "payload": payload }));
        }
    }

    Ok(json!({
        "bot_id": bot_id,
        "scanned_events": rows.len(),
        "counts_by_kind": by_kind,
        "zero_fill_reasons": zero_fill_reasons,
        "reject_or_error_reasons": reject_reasons,
        "recent_issues": recent_issues,
    }))
}

async fn tool_list_alerts(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(30).clamp(1, 100) as usize;
    let store = tc.store.clone();
    let rows = tokio::task::spawn_blocking(move || store.lock().recent_alert_events(limit).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|a| {
            json!({
                "id": a.event.id,
                "bot_id": a.event.bot_id,
                "bot_name": a.bot_name,
                "live": a.live,
                "ts": a.event.ts,
                "kind": a.event.kind,
                "level": a.event.level,
                "payload": serde_json::from_str::<Value>(&a.event.json).unwrap_or(Value::String(a.event.json)),
            })
        })
        .collect();
    Ok(json!({ "alerts": items }))
}

async fn tool_list_market_pairs(tc: &ToolContext) -> Result<Value, String> {
    let store = tc.store.clone();
    let rows = tokio::task::spawn_blocking(move || store.lock().list_pairs().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|p| {
            json!({
                "id": p.pair.id,
                "symbol": p.pair.symbol,
                "state": p.pair.state,
                "hl_symbol": p.hl.symbol,
                "lt_symbol": p.lt.symbol,
                "dev_bp": p.pair.dev_bp,
                "note": p.pair.note,
            })
        })
        .collect();
    Ok(json!({ "pairs": items }))
}

async fn tool_list_strategies(tc: &ToolContext) -> Result<Value, String> {
    let store = tc.store.clone();
    let rows = tokio::task::spawn_blocking(move || store.lock().list_strategies(false).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "kind": s.kind,
                "version": s.version,
                "note": s.note,
                "params": serde_json::from_str::<Value>(&s.params_json).unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({ "strategies": items }))
}

async fn tool_get_strategy_signals(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let strategy_id = args.get("strategy_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 strategy_id")?;
    let snap = tc.runtime.as_ref().and_then(|r| r.snapshot(strategy_id));
    Ok(json!({
        "strategy_id": strategy_id,
        "snapshot": snap.map(|s| serde_json::to_value(&*s).unwrap_or(Value::Null)),
    }))
}

async fn tool_list_backtests(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let job_id = args.get("job_id").and_then(|v| v.as_i64());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 50) as usize;
    let store = tc.store.clone();
    if let Some(id) = job_id {
        let job = tokio::task::spawn_blocking(move || store.lock().get_backtest_job(id).map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())??
            .ok_or_else(|| format!("回测作业 #{id} 不存在"))?;
        let mut report = job.report_json.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null);
        // 裁剪超长明细，避免撑爆模型上下文
        if let Some(obj) = report.as_object_mut() {
            if let Some(closed) = obj.get("closed").and_then(|v| v.as_array()) {
                let total = closed.len();
                obj.insert("closed_count".into(), json!(total));
                obj.remove("closed");
            }
            obj.remove("equity_curve");
        }
        return Ok(json!({
            "id": job.id,
            "strategy_name": job.strategy_name,
            "strategy_version": job.strategy_version,
            "status": job.status,
            "error": job.error,
            "report_summary": report,
        }));
    }
    let jobs = tokio::task::spawn_blocking(move || store.lock().list_backtest_jobs(None, limit).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    let items: Vec<Value> = jobs
        .into_iter()
        .map(|j| {
            json!({
                "id": j.id,
                "strategy_id": j.strategy_id,
                "strategy_name": j.strategy_name,
                "strategy_version": j.strategy_version,
                "status": j.status,
                "progress": j.progress,
                "error": j.error,
                "created_at": j.created_at,
            })
        })
        .collect();
    Ok(json!({ "backtests": items }))
}

async fn tool_get_risk_status(tc: &ToolContext) -> Result<Value, String> {
    let store = tc.store.clone();
    let (settings, scopes, pairs) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let s = store.lock();
        let settings = s.get_risk_settings().map_err(|e| e.to_string())?;
        let scopes = s.list_kill_scopes().map_err(|e| e.to_string())?;
        let pairs = s.list_pair_states().map_err(|e| e.to_string())?;
        Ok((settings, scopes, pairs))
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(json!({
        "version": settings.as_ref().map(|r| r.version),
        "kill_level": settings.as_ref().map(|r| r.kill_level).unwrap_or(0),
        "limits": settings.as_ref().and_then(|r| serde_json::from_str::<Value>(&r.limits_json).ok()),
        "kill_scopes": scopes.into_iter().map(|k| json!({ "scope_type": k.scope_type, "scope_id": k.scope_id, "kill_level": k.kill_level, "reason": k.reason })).collect::<Vec<_>>(),
        "disabled_pairs": pairs.into_iter().filter(|p| p.disabled).map(|p| json!({ "market_pair_id": p.market_pair_id, "reason": p.reason })).collect::<Vec<_>>(),
    }))
}

async fn tool_preview_strategy_params(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let strategy_id = args.get("strategy_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 strategy_id")?;
    let patch = args.get("patch").filter(|v| v.is_object()).ok_or("缺少对象参数 patch")?;
    let store = tc.store.clone();
    let strat = tokio::task::spawn_blocking(move || store.lock().get_strategy(strategy_id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??
        .ok_or_else(|| format!("策略模板 #{strategy_id} 不存在"))?;
    let before: Value = serde_json::from_str(&strat.params_json).map_err(|e| e.to_string())?;
    let mut after = before.clone();
    merge_json(&mut after, patch);
    let mut diffs = Vec::new();
    diff_json("", &before, &after, &mut diffs);
    Ok(json!({
        "strategy_id": strat.id,
        "strategy_name": strat.name,
        "current_version": strat.version,
        "diff_count": diffs.len(),
        "diffs": diffs,
    }))
}

async fn tool_control_paper_bot(tc: &ToolContext, args: &Value) -> Result<Value, String> {
    let bot_id = args.get("bot_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 bot_id")?;
    let action = args.get("action").and_then(|v| v.as_str()).ok_or("缺少参数 action")?;
    let rt = tc.runtime.as_ref().ok_or("策略运行时未启用")?;
    let store = tc.store.clone();
    let bot = tokio::task::spawn_blocking(move || store.lock().get_bot(bot_id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??
        .ok_or_else(|| format!("Bot #{bot_id} 不存在"))?;
    if bot.mode != "paper" {
        return Err(format!("安全拦截：Bot「{}」是实盘模式，L1 工具无权直接操控实盘；请使用 propose_bot_action 提交人工审批提案", bot.name));
    }
    match action {
        "start" => rt.start_bot(bot_id).await.map_err(|e| e.to_string())?,
        "pause" => rt.bot_cmd(bot_id, BotCmd::Pause).map_err(|e| e.to_string())?,
        "resume" => rt.resume_bot(bot_id).await.map_err(|e| e.to_string())?,
        "stop" => {
            rt.stop_bot(bot_id, true).await.map_err(|e| e.to_string())?;
        }
        other => return Err(format!("不支持的纸面控制动作：{other}")),
    }
    Ok(json!({ "ok": true, "bot_id": bot_id, "bot_name": bot.name, "action": action }))
}

async fn tool_push_paper_signal(tc: &ToolContext, caller: &CallerContext, args: &Value) -> Result<Value, String> {
    let bot_id = args.get("bot_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 bot_id")?;
    let symbol = args.get("symbol").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or("缺少参数 symbol")?;
    let bias = args.get("bias").and_then(|v| v.as_str()).map(|s| s.trim().to_ascii_lowercase()).ok_or("缺少参数 bias")?;
    if !matches!(bias.as_str(), "long" | "short" | "flat") {
        return Err("bias 必须为 long / short / flat".into());
    }
    let confidence = args.get("confidence").and_then(|v| v.as_f64()).ok_or("缺少数值参数 confidence")?.clamp(0.0, 1.0);
    let ttl_ms = args.get("ttl_ms").and_then(|v| v.as_i64()).unwrap_or(900_000).clamp(5_000, 24 * 3600 * 1000);
    let scale = args.get("max_notional_scale").and_then(|v| v.as_f64()).unwrap_or(1.0).clamp(0.1, 1.0);
    let rationale = args.get("rationale").and_then(|v| v.as_str()).unwrap_or("").to_string();

    let store = tc.store.clone();
    let bot = tokio::task::spawn_blocking(move || store.lock().get_bot(bot_id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??
        .ok_or_else(|| format!("Bot #{bot_id} 不存在"))?;
    if bot.mode != "paper" {
        return Err(format!("安全拦截：Bot「{}」是实盘模式，L1 工具不能直接注入实盘信号", bot.name));
    }

    let payload = json!({
        "symbol": symbol,
        "bias": bias,
        "confidence": confidence,
        "ttl_ms": ttl_ms,
        "max_notional_scale": scale,
        "rationale": rationale,
        "source": caller.source,
    });
    let (accepted, reject_reason) = match tc.runtime.as_ref() {
        Some(rt) => match rt.bot_cmd(bot_id, BotCmd::InjectSignal(payload.clone())) {
            Ok(()) => (true, String::new()),
            Err(e) => (false, e.to_string()),
        },
        None => (false, "策略运行时未启用".into()),
    };

    let now = now_ms();
    let rec = moi_store::NewAgentSignal {
        bot_id,
        symbol: symbol.clone(),
        bias: bias.clone(),
        confidence,
        ttl_ms,
        max_notional_scale: scale,
        rationale,
        source: caller.source.clone(),
        accepted,
        reject_reason: reject_reason.clone(),
    };
    let store = tc.store.clone();
    let saved = tokio::task::spawn_blocking(move || store.lock().record_agent_signal(&rec, now).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;

    Ok(json!({
        "signal_id": saved.id,
        "accepted": accepted,
        "reject_reason": reject_reason,
        "bot_id": bot_id,
        "symbol": symbol,
        "bias": bias,
        "confidence": confidence,
        "ttl_ms": ttl_ms,
    }))
}

async fn tool_propose_strategy_params(tc: &ToolContext, caller: &CallerContext, args: &Value) -> Result<Value, String> {
    let strategy_id = args.get("strategy_id").and_then(|v| v.as_i64()).ok_or("缺少整数参数 strategy_id")?;
    let patch = args.get("patch").filter(|v| v.is_object()).ok_or("缺少对象参数 patch")?;
    let rationale = args.get("rationale").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if rationale.is_empty() {
        return Err("提交提案必须提供 rationale 理由说明".into());
    }
    let preview = tool_preview_strategy_params(tc, args).await?;
    let strat_name = preview.get("strategy_name").and_then(|v| v.as_str()).unwrap_or("策略");
    let cur_ver = preview.get("current_version").and_then(|v| v.as_i64()).unwrap_or(1);
    let payload = json!({
        "strategy_id": strategy_id,
        "expect_version": cur_ver,
        "patch": patch,
    });
    let now = now_ms();
    let prop = NewAgentProposal {
        session_id: caller.session_id,
        source: caller.source.clone(),
        action_kind: "apply_strategy_params".into(),
        target_summary: format!("策略「{strat_name}」(#{strategy_id} v{cur_ver})"),
        payload_json: serde_json::to_string(&payload).map_err(|e| e.to_string())?,
        preview_json: serde_json::to_string(&preview).map_err(|e| e.to_string())?,
        rationale,
        expires_at: now + 24 * 3600 * 1000,
    };
    let store = tc.store.clone();
    let created = tokio::task::spawn_blocking(move || store.lock().create_agent_proposal(&prop, now).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    Ok(json!({
        "proposal_id": created.id,
        "status": created.status,
        "message": "已创建 L2 参数修改提案，等待操作员在「Agent 中心 → 待审批提案」中核对并批准后生效。",
        "preview": preview,
    }))
}

async fn tool_propose_bot_action(tc: &ToolContext, caller: &CallerContext, args: &Value) -> Result<Value, String> {
    let action_kind = args.get("action_kind").and_then(|v| v.as_str()).ok_or("缺少参数 action_kind")?;
    check_action_not_forbidden(action_kind)?;
    if !matches!(action_kind, "pause_bot" | "resume_bot" | "disable_pair" | "enable_pair" | "kill_l1" | "kill_l2") {
        return Err(format!("不支持的提案动作：{action_kind}"));
    }
    let target_id = args.get("target_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let rationale = args.get("rationale").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if rationale.is_empty() {
        return Err("提交提案必须提供 rationale 理由说明".into());
    }
    let target_summary = match action_kind {
        "pause_bot" => format!("暂停 Bot #{target_id}"),
        "resume_bot" => format!("恢复 Bot #{target_id}"),
        "disable_pair" => format!("全局停用匹配对 #{target_id}"),
        "enable_pair" => format!("重新启用匹配对 #{target_id}"),
        "kill_l1" => "触发全局 Kill L1（禁止开仓）".into(),
        "kill_l2" => "触发全局 Kill L2（只减仓）".into(),
        _ => format!("{action_kind} #{target_id}"),
    };
    let payload = json!({ "action_kind": action_kind, "target_id": target_id });
    let now = now_ms();
    let prop = NewAgentProposal {
        session_id: caller.session_id,
        source: caller.source.clone(),
        action_kind: action_kind.into(),
        target_summary: target_summary.clone(),
        payload_json: serde_json::to_string(&payload).map_err(|e| e.to_string())?,
        preview_json: serde_json::to_string(&json!({ "action": action_kind, "target_id": target_id })).unwrap_or_else(|_| "{}".into()),
        rationale,
        expires_at: now + 12 * 3600 * 1000,
    };
    let store = tc.store.clone();
    let created = tokio::task::spawn_blocking(move || store.lock().create_agent_proposal(&prop, now).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;
    Ok(json!({
        "proposal_id": created.id,
        "status": created.status,
        "target_summary": target_summary,
        "message": "已提交 L2 人工审批提案，需操作员在后台手动批准后才会执行。",
    }))
}
