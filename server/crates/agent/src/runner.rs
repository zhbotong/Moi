//! 内嵌 Agent 执行循环（ReAct + Tool Calling），每一步落库到 `agent_messages`。

use crate::llm::{ChatMessage, LlmClient, LlmConfig};
use crate::policy::CallerContext;
use crate::tools::{execute_tool, now_ms, tool_specs_for_caller, ToolContext};
use moi_store::NewAgentMessage;
use serde_json::{json, Value};

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
你是 Moi 量化交易系统的智能运维与投研 Agent。
你的职责是协助操作员监控盘面、诊断 Bot 异常/无成交原因、分析执行日志与回测报告，并在必要时提出结构化的参数或风控调整提案。

严格安全准则：
1. 任何结论必须先调用只读工具获取真实数据，严禁编造持仓、盈亏或参数。
2. 你无权解锁密钥库、读取私钥、武装实盘或触发 Kill L3/L4。
3. 对实盘 Bot 或全局风控的任何写操作，只能通过 propose_* 工具提交 L2 人工审批提案，并在 rationale 中说明依据与风险。
4. 回答保持简洁、结构化，关键数字标注单位（USD / bp / 秒）。";

pub struct RunOptions {
    pub max_steps: usize,
    pub extra_context: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self { max_steps: 8, extra_context: None }
    }
}

/// 在指定会话上执行一轮完整的 Agent ReAct 循环（假设用户的最新消息已经写入 `agent_messages`）。
pub async fn run_session_turn(
    client: &LlmClient,
    llm_cfg: &LlmConfig,
    tc: &ToolContext,
    caller: &CallerContext,
    session_id: i64,
    opts: RunOptions,
) -> Result<String, String> {
    let store = tc.store.clone();
    let start_ts = now_ms();
    tokio::task::spawn_blocking(move || store.lock().set_agent_session_status(session_id, "running", "", start_ts))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    let result = run_loop(client, llm_cfg, tc, caller, session_id, opts).await;

    let store = tc.store.clone();
    let end_ts = now_ms();
    match &result {
        Ok(_) => {
            let _ = tokio::task::spawn_blocking(move || store.lock().set_agent_session_status(session_id, "idle", "", end_ts)).await;
        }
        Err(err) => {
            let err_msg = err.clone();
            let _ = tokio::task::spawn_blocking(move || store.lock().set_agent_session_status(session_id, "error", &err_msg, end_ts)).await;
        }
    }
    result
}

async fn run_loop(
    client: &LlmClient,
    llm_cfg: &LlmConfig,
    tc: &ToolContext,
    caller: &CallerContext,
    session_id: i64,
    opts: RunOptions,
) -> Result<String, String> {
    let store = tc.store.clone();
    let history = tokio::task::spawn_blocking(move || store.lock().list_agent_messages(session_id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())??;

    let mut sys = DEFAULT_SYSTEM_PROMPT.to_string();
    if let Some(ctx) = opts.extra_context.filter(|s| !s.trim().is_empty()) {
        sys.push_str("\n\n当前界面上下文：\n");
        sys.push_str(&ctx);
    }

    let mut messages = vec![ChatMessage {
        role: "system".into(),
        content: sys,
        tool_calls: vec![],
        tool_call_id: None,
        tool_name: None,
    }];
    for m in history {
        let tool_calls = m
            .tool_calls_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        messages.push(ChatMessage {
            role: m.role,
            content: m.content,
            tool_calls,
            tool_call_id: m.tool_call_id,
            tool_name: m.tool_name,
        });
    }

    let tools = tool_specs_for_caller(caller);
    let max_steps = opts.max_steps.clamp(1, 16);

    for _step in 0..max_steps {
        let resp = client.chat(llm_cfg, &messages, &tools).await.map_err(|e| e.to_string())?;
        let tc_json = if resp.tool_calls.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&resp.tool_calls).unwrap_or_else(|_| "[]".into()))
        };
        let usage_json = serde_json::to_string(&resp.usage).ok();

        let store = tc.store.clone();
        let ts = now_ms();
        let content_clone = resp.content.clone();
        let tc_json_clone = tc_json.clone();
        tokio::task::spawn_blocking(move || {
            store.lock().append_agent_message(
                &NewAgentMessage {
                    session_id,
                    role: "assistant".into(),
                    content: content_clone,
                    tool_calls_json: tc_json_clone,
                    tool_call_id: None,
                    tool_name: None,
                    usage_json,
                },
                ts,
            )
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        messages.push(ChatMessage {
            role: "assistant".into(),
            content: resp.content.clone(),
            tool_calls: resp.tool_calls.clone(),
            tool_call_id: None,
            tool_name: None,
        });

        if resp.tool_calls.is_empty() {
            return Ok(resp.content);
        }

        for tc_item in resp.tool_calls {
            let out: Value = match execute_tool(tc, caller, &tc_item.name, &tc_item.arguments).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e }),
            };
            let out_str = serde_json::to_string(&out).unwrap_or_else(|_| "{}".into());
            // 防止超长工具输出撑爆上下文
            let clipped: String = out_str.chars().take(12_000).collect();

            let store = tc.store.clone();
            let ts = now_ms();
            let call_id = tc_item.id.clone();
            let tool_name = tc_item.name.clone();
            let clipped_clone = clipped.clone();
            tokio::task::spawn_blocking(move || {
                store.lock().append_agent_message(
                    &NewAgentMessage {
                        session_id,
                        role: "tool".into(),
                        content: clipped_clone,
                        tool_calls_json: None,
                        tool_call_id: Some(call_id),
                        tool_name: Some(tool_name),
                        usage_json: None,
                    },
                    ts,
                )
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;

            messages.push(ChatMessage {
                role: "tool".into(),
                content: clipped,
                tool_calls: vec![],
                tool_call_id: Some(tc_item.id),
                tool_name: Some(tc_item.name),
            });
        }
    }

    Err("Agent 达到最大工具调用步数上限，请缩小问题范围后重试".into())
}
