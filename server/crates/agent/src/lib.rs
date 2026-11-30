//! moi-agent：Moi 的慢周期 Agent 控制面。
//!
//! - `policy`：四级安全权限门禁（L0 只读 / L1 纸面 / L2 人工审批提案 / L3 硬禁止）
//! - `tools`：统一工具注册表（封装 Store / Runtime / 执行诊断聚合）
//! - `mcp`：标准 MCP JSON-RPC 2.0 协议层（HTTP `/api/mcp` 与本机 `moid mcp-stdio` 共用）
//! - `llm`：多协议模型客户端（OpenAI 兼容 / Anthropic / Gemini，密钥程序内加密存储）
//! - `runner`：内嵌 Copilot ReAct 执行循环
//! - `patrol`：后台定时巡检与告警归因

pub mod llm;
pub mod mcp;
pub mod patrol;
pub mod policy;
pub mod runner;
pub mod tools;

use moi_runtime::{BotCmd, Runtime, SharedStore};
use moi_store::AgentProposalRow;
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};
use std::sync::Arc;

/// 计算 MCP Bearer Token 的不可逆哈希（库里只存哈希）
pub fn hash_agent_token(raw: &str) -> String {
    let mut hasher = Keccak256::new();
    hasher.update(b"moi:agent_token:v1:");
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

/// 生成一条高熵 MCP Bearer Token（`moi_ag_...`）
pub fn generate_agent_token() -> Result<(String, String, String), String> {
    let mut buf = [0u8; 24];
    getrandom::getrandom(&mut buf).map_err(|e| format!("系统随机数不可用：{e}"))?;
    let raw = format!("moi_ag_{}", hex::encode(buf));
    let hint = format!("{}...{}", &raw[..11], &raw[raw.len() - 4..]);
    let hash = hash_agent_token(&raw);
    Ok((raw, hash, hint))
}

/// 执行一条已被操作员人工批准的 L2 提案（仍经过 L3 硬禁止检查）。
pub async fn execute_approved_proposal(
    store: &SharedStore,
    runtime: Option<&Arc<Runtime>>,
    prop: &AgentProposalRow,
    actor: &str,
) -> Result<Value, String> {
    policy::check_action_not_forbidden(&prop.action_kind)?;
    let payload: Value = serde_json::from_str(&prop.payload_json).map_err(|e| format!("提案载荷无效：{e}"))?;
    let now = tools::now_ms();

    match prop.action_kind.as_str() {
        "apply_strategy_params" => {
            let strategy_id = payload.get("strategy_id").and_then(|v| v.as_i64()).ok_or("缺少 strategy_id")?;
            let expect_version = payload.get("expect_version").and_then(|v| v.as_i64()).ok_or("缺少 expect_version")?;
            let patch = payload.get("patch").filter(|v| v.is_object()).ok_or("缺少 patch")?;
            let s_clone = store.clone();
            let patch_clone = patch.clone();
            let actor_str = format!("{actor} (via agent:{})", prop.source);
            let note = format!("Agent 提案 #{}：{}", prop.id, prop.rationale);
            let (updated_ver, merged) = tokio::task::spawn_blocking(move || -> Result<_, String> {
                let mut s = s_clone.lock();
                let strat = s.get_strategy(strategy_id).map_err(|e| e.to_string())?.ok_or("策略模板不存在")?;
                let before: Value = serde_json::from_str(&strat.params_json).map_err(|e| e.to_string())?;
                let mut after = before.clone();
                tools::merge_json(&mut after, &patch_clone);
                let mut diffs = Vec::new();
                tools::diff_json("", &before, &after, &mut diffs);
                let after_str = serde_json::to_string(&after).map_err(|e| e.to_string())?;
                let diffs_str = serde_json::to_string(&diffs).map_err(|e| e.to_string())?;
                let row = s
                    .apply_strategy_params(strategy_id, expect_version, &after_str, &diffs_str, &actor_str, &note, now)
                    .map_err(|e| e.to_string())?;
                Ok((row.version, after))
            })
            .await
            .map_err(|e| e.to_string())??;
            if let Some(rt) = runtime {
                rt.on_raw_params_applied(strategy_id, updated_ver, merged);
            }
            Ok(json!({ "ok": true, "strategy_id": strategy_id, "new_version": updated_ver }))
        }
        "pause_bot" => {
            let bot_id = payload.get("target_id").and_then(|v| v.as_i64()).ok_or("缺少 target_id")?;
            let rt = runtime.ok_or("运行时未启用")?;
            rt.bot_cmd(bot_id, BotCmd::Pause).map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "bot_id": bot_id, "action": "pause" }))
        }
        "resume_bot" => {
            let bot_id = payload.get("target_id").and_then(|v| v.as_i64()).ok_or("缺少 target_id")?;
            let rt = runtime.ok_or("运行时未启用")?;
            rt.resume_bot(bot_id).await.map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true, "bot_id": bot_id, "action": "resume" }))
        }
        "disable_pair" => {
            let pair_id = payload.get("target_id").and_then(|v| v.as_i64()).ok_or("缺少 target_id")?;
            let rt = runtime.ok_or("运行时未启用")?;
            rt.set_pair_disabled(pair_id, true, format!("Agent 提案 #{}：{}", prop.id, prop.rationale)).await?;
            Ok(json!({ "ok": true, "pair_id": pair_id, "disabled": true }))
        }
        "enable_pair" => {
            let pair_id = payload.get("target_id").and_then(|v| v.as_i64()).ok_or("缺少 target_id")?;
            let rt = runtime.ok_or("运行时未启用")?;
            rt.set_pair_disabled(pair_id, false, format!("Agent 提案 #{} 重新启用", prop.id)).await?;
            Ok(json!({ "ok": true, "pair_id": pair_id, "disabled": false }))
        }
        "kill_l1" => {
            let rt = runtime.ok_or("运行时未启用")?;
            rt.set_kill(1).await?;
            Ok(json!({ "ok": true, "kill_level": 1 }))
        }
        "kill_l2" => {
            let rt = runtime.ok_or("运行时未启用")?;
            rt.set_kill(2).await?;
            Ok(json!({ "ok": true, "kill_level": 2 }))
        }
        other => Err(format!("不支持执行的提案类型：{other}")),
    }
}
