//! 后台主动巡检（Patrol）：定时检查新告警与 Bot 健康状态，生成归因摘要会话与 L2 处置建议（永不自动执行实盘写操作）。

use crate::llm::{LlmClient, LlmConfig};
use crate::policy::CallerContext;
use crate::runner::{run_session_turn, RunOptions};
use crate::tools::{now_ms, ToolContext};
use moi_accounts::vault::MasterKey;
use moi_runtime::{Runtime, SharedStore};
use moi_store::NewAgentMessage;
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct PatrolConfig {
    pub enabled: bool,
    pub interval_minutes: u64,
    pub max_steps: usize,
}

impl Default for PatrolConfig {
    fn default() -> Self {
        Self { enabled: false, interval_minutes: 30, max_steps: 6 }
    }
}

pub fn spawn_patrol(
    cfg: PatrolConfig,
    store: SharedStore,
    runtime: Option<Arc<Runtime>>,
    master_key: Arc<RwLock<Option<Arc<MasterKey>>>>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !cfg.enabled || cfg.interval_minutes == 0 {
        return;
    }
    let interval = Duration::from_secs(cfg.interval_minutes.max(1) * 60);
    tokio::spawn(async move {
        let client = LlmClient::new();
        let mut last_alert_id: i64 = 0;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 首次 tick 延后一个周期，避免启动瞬间无谓消耗 Token
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if let Err(e) = run_one_patrol(&client, &cfg, &store, &runtime, &master_key, &mut last_alert_id).await {
                        tracing::warn!("Agent 定时巡检跳过/失败：{e}");
                    }
                }
            }
        }
    });
}

async fn run_one_patrol(
    client: &LlmClient,
    cfg: &PatrolConfig,
    store: &SharedStore,
    runtime: &Option<Arc<Runtime>>,
    master_key: &Arc<RwLock<Option<Arc<MasterKey>>>>,
    last_alert_id: &mut i64,
) -> Result<(), String> {
    let s_clone = store.clone();
    let (provider_opt, latest_alerts) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let s = s_clone.lock();
        let p = s.get_default_agent_provider().map_err(|e| e.to_string())?;
        let alerts = s.recent_alert_events(10).map_err(|e| e.to_string())?;
        Ok((p, alerts))
    })
    .await
    .map_err(|e| e.to_string())??;

    let Some(provider) = provider_opt else {
        return Ok(()); // 未配置模型，安静跳过
    };

    let newest_id = latest_alerts.first().map(|a| a.event.id).unwrap_or(0);
    let has_new_alert = newest_id > *last_alert_id;
    let has_running_bot = runtime.as_ref().is_some_and(|r| !r.feeds().is_empty());
    if !has_new_alert && !has_running_bot {
        return Ok(());
    }
    *last_alert_id = newest_id;

    let api_key = if provider.has_api_key {
        let mk_opt = master_key.read().clone();
        let Some(mk) = mk_opt else {
            return Err("密钥库已锁定，跳过需要密钥的定时巡检".into());
        };
        let s_clone = store.clone();
        let pid = provider.id;
        tokio::task::spawn_blocking(move || s_clone.lock().decrypt_agent_provider_key(pid, &mk).map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())??
    } else {
        None
    };

    let llm_cfg = LlmConfig {
        protocol: provider.protocol,
        base_url: provider.base_url,
        model: provider.model,
        api_key,
        timeout_ms: provider.timeout_ms.max(5000) as u64,
        max_tokens: provider.max_tokens.clamp(256, 8192) as u32,
    };

    let now = now_ms();
    let title = if has_new_alert {
        format!("自动巡检 · 新告警归因 ({})", chrono::Utc::now().format("%m-%d %H:%M"))
    } else {
        format!("自动巡检 · 健康报告 ({})", chrono::Utc::now().format("%m-%d %H:%M"))
    };
    let s_clone = store.clone();
    let pid = provider.id;
    let session = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let s = s_clone.lock();
        let sess = s.create_agent_session(&title, "patrol", Some(pid), now).map_err(|e| e.to_string())?;
        s.append_agent_message(
            &NewAgentMessage {
                session_id: sess.id,
                role: "user".into(),
                content: "请执行一次例行巡检：检查系统总览、运行中 Bot 健康状态与最近告警，输出简洁的异常归因摘要；如有明确需要人工处置的风险，可提交 L2 审批提案。".into(),
                tool_calls_json: None,
                tool_call_id: None,
                tool_name: None,
                usage_json: None,
            },
            now,
        )
        .map_err(|e| e.to_string())?;
        Ok(sess)
    })
    .await
    .map_err(|e| e.to_string())??;

    let tc = ToolContext { store: store.clone(), runtime: runtime.clone() };
    let caller = CallerContext::patrol(session.id);
    let summary = run_session_turn(client, &llm_cfg, &tc, &caller, session.id, RunOptions { max_steps: cfg.max_steps, extra_context: None }).await?;

    if has_new_alert {
        if let Some(rt) = runtime {
            let short: String = summary.chars().take(600).collect();
            let _ = rt.announce(&format!("[Moi Agent 巡检归因]\n{short}")).await;
        }
    }
    Ok(())
}
