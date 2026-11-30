//! 四级权限门禁（服务端硬编码，不可被 Prompt 或配置文件绕过）。
//!
//! - `L0ReadOnly`：只读查询、诊断、统计聚合，默认放行；
//! - `L1PaperOps`：投研回测、参数 preview、纸面 Bot 启停与纸面信号注入，可由 Copilot / `paper_ops` 令牌直接执行；
//! - `L2ProposeHitl`：实盘/全局风控变更，Agent **只能生成待审批提案**（`agent_proposals`），必须由人在后台核对 Diff 后手动批准执行；
//! - `L3Forbidden`：解锁密钥库、导出私钥、修改 `allow_live`、实盘武装、Kill L3/L4、删除账户/Bot——永久禁止。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    L0ReadOnly,
    L1PaperOps,
    L2ProposeHitl,
    L3Forbidden,
}

/// 调用方上下文（Copilot 会话 / 外部 MCP 令牌 / 后台 Patrol 巡检）
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub source: String,
    pub session_id: Option<i64>,
    pub allow_paper_ops: bool,
    pub allow_propose: bool,
}

impl CallerContext {
    pub fn copilot(session_id: i64) -> Self {
        Self { source: "copilot".into(), session_id: Some(session_id), allow_paper_ops: true, allow_propose: true }
    }

    pub fn mcp(scope: &str, token_name: &str) -> Self {
        let paper = scope == "paper_ops";
        Self { source: format!("mcp:{token_name}"), session_id: None, allow_paper_ops: paper, allow_propose: true }
    }

    pub fn patrol(session_id: i64) -> Self {
        Self { source: "patrol".into(), session_id: Some(session_id), allow_paper_ops: false, allow_propose: true }
    }
}

/// L3 永久禁止的操作关键字（作为额外防御层，防止任何工具或提案越权）
pub const FORBIDDEN_ACTIONS: &[&str] = &[
    "vault_unlock",
    "vault_init",
    "export_key",
    "read_private_key",
    "live_arm",
    "live_start",
    "enable_live",
    "kill_l3",
    "kill_l4",
    "delete_account",
    "delete_bot",
];

pub fn check_tier(tier: PermissionTier, ctx: &CallerContext) -> Result<(), String> {
    match tier {
        PermissionTier::L0ReadOnly => Ok(()),
        PermissionTier::L1PaperOps => {
            if ctx.allow_paper_ops {
                Ok(())
            } else {
                Err("当前调用作用域为只读，不允许执行 L1 纸面/投研写操作".into())
            }
        }
        PermissionTier::L2ProposeHitl => {
            if ctx.allow_propose {
                Ok(())
            } else {
                Err("当前调用作用域不允许提交 L2 审批提案".into())
            }
        }
        PermissionTier::L3Forbidden => Err("该操作属于 L3 永久禁止项（密钥/实盘武装/不可逆强平），Agent 无权触达".into()),
    }
}

pub fn check_action_not_forbidden(action_kind: &str) -> Result<(), String> {
    let lower = action_kind.trim().to_ascii_lowercase();
    if FORBIDDEN_ACTIONS.iter().any(|f| *f == lower) {
        return Err(format!("操作「{action_kind}」属于 L3 永久禁止项，不允许创建或执行提案"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_four_tier_boundaries() {
        let ro = CallerContext::mcp("readonly", "ext");
        assert!(check_tier(PermissionTier::L0ReadOnly, &ro).is_ok());
        assert!(check_tier(PermissionTier::L1PaperOps, &ro).is_err());
        assert!(check_tier(PermissionTier::L2ProposeHitl, &ro).is_ok());
        assert!(check_tier(PermissionTier::L3Forbidden, &ro).is_err());

        let copilot = CallerContext::copilot(1);
        assert!(check_tier(PermissionTier::L1PaperOps, &copilot).is_ok());
        assert!(check_tier(PermissionTier::L3Forbidden, &copilot).is_err());
        assert!(check_action_not_forbidden("live_arm").is_err());
        assert!(check_action_not_forbidden("kill_l3").is_err());
        assert!(check_action_not_forbidden("pause_bot").is_ok());
    }
}
