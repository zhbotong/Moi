//! 标准 MCP（Model Context Protocol）JSON-RPC 2.0 协议层。
//!
//! 同时服务于：
//! - HTTP 端点 `POST /api/mcp`（通过独立作用域 Bearer 令牌鉴权）
//! - 本机 CLI 子命令 `moid mcp-stdio <config.toml>`（通过 stdin/stdout 逐行 JSON-RPC 通信）

use crate::policy::CallerContext;
use crate::tools::{execute_tool, tool_specs_for_caller, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self { jsonrpc: "2.0", id, result: Some(result), error: None }
    }
    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self { jsonrpc: "2.0", id, result: None, error: Some(json!({ "code": code, "message": message.into() })) }
    }
}

pub async fn handle_rpc(tc: &ToolContext, caller: &CallerContext, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    // JSON-RPC 通知没有 id，无需响应
    let id = match req.id {
        Some(v) => v,
        None => return None,
    };

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "moi-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = tool_specs_for_caller(caller)
                .into_iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.input_schema }))
                .collect();
            JsonRpcResponse::ok(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let Some(name) = req.params.get("name").and_then(|v| v.as_str()) else {
                return Some(JsonRpcResponse::err(id, -32602, "缺少工具名称 name"));
            };
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match execute_tool(tc, caller, name, &args).await {
                Ok(val) => JsonRpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()) }],
                        "isError": false
                    }),
                ),
                Err(msg) => JsonRpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": msg }],
                        "isError": true
                    }),
                ),
            }
        }
        "resources/list" => JsonRpcResponse::ok(
            id,
            json!({
                "resources": [
                    { "uri": "moi://overview", "name": "Moi 系统总览", "mimeType": "application/json" },
                    { "uri": "moi://bots", "name": "Bot 列表与健康状态", "mimeType": "application/json" },
                    { "uri": "moi://alerts", "name": "最近 P0/P1 告警", "mimeType": "application/json" },
                    { "uri": "moi://risk", "name": "全局风控与 Kill 状态", "mimeType": "application/json" }
                ]
            }),
        ),
        "resources/read" => {
            let uri = req.params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            let tool = match uri {
                "moi://overview" => Some("get_overview"),
                "moi://bots" => Some("list_bots"),
                "moi://alerts" => Some("list_alerts"),
                "moi://risk" => Some("get_risk_status"),
                _ => None,
            };
            match tool {
                Some(t) => match execute_tool(tc, caller, t, &json!({})).await {
                    Ok(val) => JsonRpcResponse::ok(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                            }]
                        }),
                    ),
                    Err(e) => JsonRpcResponse::err(id, -32000, e),
                },
                None => JsonRpcResponse::err(id, -32602, format!("未知资源 URI：{uri}")),
            }
        }
        "prompts/list" => JsonRpcResponse::ok(
            id,
            json!({
                "prompts": [
                    { "name": "diagnose_no_trades", "description": "诊断运行中 Bot 为什么没有成交，并检查盘口新鲜度、风控停用与阈值" },
                    { "name": "triage_alerts", "description": "汇总并归因最近 24 小时 P0/P1 告警，给出处置建议或 L2 提案" },
                    { "name": "review_backtests", "description": "对比最近回测报告并给出策略参数调整建议" }
                ]
            }),
        ),
        "prompts/get" => {
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let text = match name {
                "diagnose_no_trades" => "请调用 list_bots 和 get_bot_snapshot / analyze_execution_diagnostics，检查当前运行中的 Bot 为何没有成交，列出各品种的受限/预热/门控原因并给出建议。",
                "triage_alerts" => "请调用 list_alerts 和 get_risk_status，对最近的 P0/P1 告警做根因归类，指出是否需要人工介入或提交 L2 处置提案。",
                "review_backtests" => "请调用 list_backtests 和 list_strategies，对比最新回测指标与当前模板参数，如需调参请先用 preview_strategy_params 验证 diff。",
                _ => return Some(JsonRpcResponse::err(id, -32602, format!("未知 prompt：{name}"))),
            };
            JsonRpcResponse::ok(
                id,
                json!({
                    "description": name,
                    "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
                }),
            )
        }
        other => JsonRpcResponse::err(id, -32601, format!("不支持的方法：{other}")),
    };
    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_store::Store;
    use parking_lot::Mutex;
    use std::sync::Arc;

    #[tokio::test]
    async fn mcp_initialize_and_tools_list_respect_scope() {
        let store = Arc::new(Mutex::new(Store::open_memory().unwrap()));
        let tc = ToolContext { store, runtime: None };
        let ro = CallerContext::mcp("readonly", "test-ro");

        let init = handle_rpc(&tc, &ro, JsonRpcRequest { jsonrpc: Some("2.0".into()), id: Some(json!(1)), method: "initialize".into(), params: json!({}) })
            .await
            .unwrap();
        assert!(init.error.is_none());

        let list = handle_rpc(&tc, &ro, JsonRpcRequest { jsonrpc: Some("2.0".into()), id: Some(json!(2)), method: "tools/list".into(), params: json!({}) })
            .await
            .unwrap();
        let tools = list.result.unwrap()["tools"].as_array().unwrap().clone();
        assert!(tools.iter().any(|t| t["name"] == "get_overview"));
        // readonly scope 不包含 L1 control_paper_bot
        assert!(!tools.iter().any(|t| t["name"] == "control_paper_bot"));
    }
}
