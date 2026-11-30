//! Agent 持久化层（迁移 v17）：
//! - `agent_providers`：程序内配置的 LLM Provider（API Key 通过现有 `MasterKey` 加密存储，支持免密本地模型）
//! - `agent_tokens`：外部 MCP 客户端的独立作用域 Bearer 令牌（仅存哈希）
//! - `agent_sessions` / `agent_messages`：Copilot 与巡检会话及工具调用轨迹
//! - `agent_proposals`：L2 实盘/风控变更人工审批（HITL）提案队列
//! - `agent_signals`：`agent_signal` 策略信号注入审计日志

use crate::{Result, Store, StoreError};
use moi_accounts::vault::{MasterKey, Sealed};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub(crate) const SCHEMA_V17: &str = "
CREATE TABLE agent_providers (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  name         TEXT NOT NULL UNIQUE,
  protocol     TEXT NOT NULL CHECK (protocol IN ('openai','anthropic','gemini')),
  base_url     TEXT NOT NULL,
  model        TEXT NOT NULL,
  api_key_hint TEXT NOT NULL DEFAULT '',
  secret_nonce BLOB,
  secret_ct    BLOB,
  is_default   INTEGER NOT NULL DEFAULT 0,
  enabled      INTEGER NOT NULL DEFAULT 1,
  timeout_ms   INTEGER NOT NULL DEFAULT 60000,
  max_tokens   INTEGER NOT NULL DEFAULT 4096,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE agent_tokens (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  name         TEXT NOT NULL UNIQUE,
  token_hash   TEXT NOT NULL UNIQUE,
  token_hint   TEXT NOT NULL,
  scope        TEXT NOT NULL CHECK (scope IN ('readonly','paper_ops')),
  revoked_at   INTEGER,
  last_used_at INTEGER,
  created_at   INTEGER NOT NULL
);

CREATE TABLE agent_sessions (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  title       TEXT NOT NULL,
  source      TEXT NOT NULL DEFAULT 'copilot',
  provider_id INTEGER REFERENCES agent_providers(id) ON DELETE SET NULL,
  status      TEXT NOT NULL DEFAULT 'idle',
  last_error  TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);

CREATE TABLE agent_messages (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id      INTEGER NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
  role            TEXT NOT NULL,
  content         TEXT NOT NULL DEFAULT '',
  tool_calls_json TEXT,
  tool_call_id    TEXT,
  tool_name       TEXT,
  usage_json      TEXT,
  created_at      INTEGER NOT NULL
);
CREATE INDEX idx_agent_messages_session ON agent_messages(session_id, id ASC);

CREATE TABLE agent_proposals (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id     INTEGER REFERENCES agent_sessions(id) ON DELETE SET NULL,
  source         TEXT NOT NULL,
  action_kind    TEXT NOT NULL,
  target_summary TEXT NOT NULL,
  payload_json   TEXT NOT NULL,
  preview_json   TEXT NOT NULL DEFAULT '{}',
  rationale      TEXT NOT NULL DEFAULT '',
  status         TEXT NOT NULL DEFAULT 'pending',
  result_json    TEXT,
  reviewed_by    TEXT,
  reviewed_at    INTEGER,
  expires_at     INTEGER NOT NULL,
  created_at     INTEGER NOT NULL
);
CREATE INDEX idx_agent_proposals_status ON agent_proposals(status, created_at DESC);

CREATE TABLE agent_signals (
  id                 INTEGER PRIMARY KEY AUTOINCREMENT,
  bot_id             INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  symbol             TEXT NOT NULL,
  bias               TEXT NOT NULL,
  confidence         REAL NOT NULL,
  ttl_ms             INTEGER NOT NULL,
  max_notional_scale REAL NOT NULL DEFAULT 1.0,
  rationale          TEXT NOT NULL DEFAULT '',
  source             TEXT NOT NULL DEFAULT 'copilot',
  accepted           INTEGER NOT NULL DEFAULT 1,
  reject_reason      TEXT NOT NULL DEFAULT '',
  created_at         INTEGER NOT NULL
);
CREATE INDEX idx_agent_signals_bot ON agent_signals(bot_id, created_at DESC);
";

fn provider_aad(id: i64) -> Vec<u8> {
    format!("moi:v1:agent_provider:{id}").into_bytes()
}

pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProviderRow {
    pub id: i64,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    pub api_key_hint: String,
    pub has_api_key: bool,
    pub is_default: bool,
    pub enabled: bool,
    pub timeout_ms: i64,
    pub max_tokens: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAgentProvider {
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub model: String,
    pub is_default: bool,
    pub enabled: bool,
    pub timeout_ms: i64,
    pub max_tokens: i64,
}

#[derive(Debug, Clone, Default)]
pub struct PatchAgentProvider {
    pub name: Option<String>,
    pub protocol: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub is_default: Option<bool>,
    pub enabled: Option<bool>,
    pub timeout_ms: Option<i64>,
    pub max_tokens: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTokenRow {
    pub id: i64,
    pub name: String,
    pub token_hint: String,
    pub scope: String,
    pub revoked_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSessionRow {
    pub id: i64,
    pub title: String,
    pub source: String,
    pub provider_id: Option<i64>,
    pub status: String,
    pub last_error: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageRow {
    pub id: i64,
    pub session_id: i64,
    pub role: String,
    pub content: String,
    pub tool_calls_json: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    pub usage_json: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAgentMessage {
    pub session_id: i64,
    pub role: String,
    pub content: String,
    pub tool_calls_json: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    pub usage_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProposalRow {
    pub id: i64,
    pub session_id: Option<i64>,
    pub source: String,
    pub action_kind: String,
    pub target_summary: String,
    pub payload_json: String,
    pub preview_json: String,
    pub rationale: String,
    pub status: String,
    pub result_json: Option<String>,
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<i64>,
    pub expires_at: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAgentProposal {
    pub session_id: Option<i64>,
    pub source: String,
    pub action_kind: String,
    pub target_summary: String,
    pub payload_json: String,
    pub preview_json: String,
    pub rationale: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSignalRow {
    pub id: i64,
    pub bot_id: i64,
    pub symbol: String,
    pub bias: String,
    pub confidence: f64,
    pub ttl_ms: i64,
    pub max_notional_scale: f64,
    pub rationale: String,
    pub source: String,
    pub accepted: bool,
    pub reject_reason: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAgentSignal {
    pub bot_id: i64,
    pub symbol: String,
    pub bias: String,
    pub confidence: f64,
    pub ttl_ms: i64,
    pub max_notional_scale: f64,
    pub rationale: String,
    pub source: String,
    pub accepted: bool,
    pub reject_reason: String,
}

fn read_provider(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentProviderRow> {
    let ct: Option<Vec<u8>> = r.get(6)?;
    Ok(AgentProviderRow {
        id: r.get(0)?,
        name: r.get(1)?,
        protocol: r.get(2)?,
        base_url: r.get(3)?,
        model: r.get(4)?,
        api_key_hint: r.get(5)?,
        has_api_key: ct.as_ref().is_some_and(|v| !v.is_empty()),
        is_default: r.get::<_, i64>(7)? != 0,
        enabled: r.get::<_, i64>(8)? != 0,
        timeout_ms: r.get(9)?,
        max_tokens: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn read_token(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentTokenRow> {
    Ok(AgentTokenRow {
        id: r.get(0)?,
        name: r.get(1)?,
        token_hint: r.get(2)?,
        scope: r.get(3)?,
        revoked_at: r.get(4)?,
        last_used_at: r.get(5)?,
        created_at: r.get(6)?,
    })
}

fn read_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSessionRow> {
    Ok(AgentSessionRow {
        id: r.get(0)?,
        title: r.get(1)?,
        source: r.get(2)?,
        provider_id: r.get(3)?,
        status: r.get(4)?,
        last_error: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn read_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentMessageRow> {
    Ok(AgentMessageRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        role: r.get(2)?,
        content: r.get(3)?,
        tool_calls_json: r.get(4)?,
        tool_call_id: r.get(5)?,
        tool_name: r.get(6)?,
        usage_json: r.get(7)?,
        created_at: r.get(8)?,
    })
}

fn read_proposal(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentProposalRow> {
    Ok(AgentProposalRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        source: r.get(2)?,
        action_kind: r.get(3)?,
        target_summary: r.get(4)?,
        payload_json: r.get(5)?,
        preview_json: r.get(6)?,
        rationale: r.get(7)?,
        status: r.get(8)?,
        result_json: r.get(9)?,
        reviewed_by: r.get(10)?,
        reviewed_at: r.get(11)?,
        expires_at: r.get(12)?,
        created_at: r.get(13)?,
    })
}

fn read_signal(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentSignalRow> {
    Ok(AgentSignalRow {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        symbol: r.get(2)?,
        bias: r.get(3)?,
        confidence: r.get(4)?,
        ttl_ms: r.get(5)?,
        max_notional_scale: r.get(6)?,
        rationale: r.get(7)?,
        source: r.get(8)?,
        accepted: r.get::<_, i64>(9)? != 0,
        reject_reason: r.get(10)?,
        created_at: r.get(11)?,
    })
}

const PROVIDER_COLS: &str = "id, name, protocol, base_url, model, api_key_hint, secret_ct, is_default, enabled, timeout_ms, max_tokens, created_at, updated_at";

impl Store {
    // ------------------------------------------------------------ Providers

    pub fn list_agent_providers(&self) -> Result<Vec<AgentProviderRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {PROVIDER_COLS} FROM agent_providers ORDER BY is_default DESC, id ASC"))?;
        let rows = st.query_map([], read_provider)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_agent_provider(&self, id: i64) -> Result<Option<AgentProviderRow>> {
        Ok(self.conn.query_row(&format!("SELECT {PROVIDER_COLS} FROM agent_providers WHERE id = ?1"), params![id], read_provider).optional()?)
    }

    pub fn get_default_agent_provider(&self) -> Result<Option<AgentProviderRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {PROVIDER_COLS} FROM agent_providers WHERE enabled = 1 ORDER BY is_default DESC, id ASC LIMIT 1"))?;
        Ok(st.query_row([], read_provider).optional()?)
    }

    pub fn create_agent_provider(&self, p: &NewAgentProvider, api_key: Option<(&str, &MasterKey)>, now_ms: i64) -> Result<AgentProviderRow> {
        if p.is_default {
            self.conn.execute("UPDATE agent_providers SET is_default = 0", [])?;
        }
        let res = self.conn.execute(
            "INSERT INTO agent_providers (name, protocol, base_url, model, is_default, enabled, timeout_ms, max_tokens, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![p.name, p.protocol, p.base_url, p.model, p.is_default as i64, p.enabled as i64, p.timeout_ms, p.max_tokens, now_ms],
        );
        if let Err(rusqlite::Error::SqliteFailure(e, _)) = &res {
            if e.code == rusqlite::ErrorCode::ConstraintViolation {
                return Err(StoreError::LabelTaken(p.name.clone()));
            }
        }
        res?;
        let id = self.conn.last_insert_rowid();
        if let Some((raw_key, mk)) = api_key {
            self.set_agent_provider_key(id, raw_key, mk, now_ms)?;
        }
        self.get_agent_provider(id)?.ok_or(StoreError::NotFound)
    }

    pub fn set_agent_provider_key(&self, id: i64, raw_key: &str, mk: &MasterKey, now_ms: i64) -> Result<()> {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            let n = self.conn.execute(
                "UPDATE agent_providers SET api_key_hint = '', secret_nonce = NULL, secret_ct = NULL, updated_at = ?2 WHERE id = ?1",
                params![id, now_ms],
            )?;
            return if n == 0 { Err(StoreError::NotFound) } else { Ok(()) };
        }
        let sealed = mk.seal(&provider_aad(id), trimmed.as_bytes())?;
        let hint = mask_api_key(trimmed);
        let n = self.conn.execute(
            "UPDATE agent_providers SET api_key_hint = ?2, secret_nonce = ?3, secret_ct = ?4, updated_at = ?5 WHERE id = ?1",
            params![id, hint, sealed.nonce.as_slice(), sealed.ct.as_slice(), now_ms],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub fn clear_agent_provider_key(&self, id: i64, now_ms: i64) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE agent_providers SET api_key_hint = '', secret_nonce = NULL, secret_ct = NULL, updated_at = ?2 WHERE id = ?1",
            params![id, now_ms],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub fn decrypt_agent_provider_key(&self, id: i64, mk: &MasterKey) -> Result<Option<Zeroizing<String>>> {
        let row: Option<(Option<Vec<u8>>, Option<Vec<u8>>)> = self
            .conn
            .query_row("SELECT secret_nonce, secret_ct FROM agent_providers WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((nonce_opt, ct_opt)) = row else {
            return Err(StoreError::NotFound);
        };
        let (Some(nonce_vec), Some(ct)) = (nonce_opt, ct_opt) else {
            return Ok(None);
        };
        if nonce_vec.len() != 24 {
            return Err(StoreError::Data("Provider 密文 nonce 长度异常".into()));
        }
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&nonce_vec);
        let plain = mk.open(&provider_aad(id), &Sealed { nonce, ct })?;
        let s = String::from_utf8(plain.to_vec()).map_err(|_| StoreError::Data("Provider 密钥不是有效的 UTF-8".into()))?;
        Ok(Some(Zeroizing::new(s)))
    }

    pub fn patch_agent_provider(&self, id: i64, patch: &PatchAgentProvider, now_ms: i64) -> Result<AgentProviderRow> {
        let cur = self.get_agent_provider(id)?.ok_or(StoreError::NotFound)?;
        let name = patch.name.as_deref().unwrap_or(&cur.name);
        let protocol = patch.protocol.as_deref().unwrap_or(&cur.protocol);
        let base_url = patch.base_url.as_deref().unwrap_or(&cur.base_url);
        let model = patch.model.as_deref().unwrap_or(&cur.model);
        let is_default = patch.is_default.unwrap_or(cur.is_default);
        let enabled = patch.enabled.unwrap_or(cur.enabled);
        let timeout_ms = patch.timeout_ms.unwrap_or(cur.timeout_ms);
        let max_tokens = patch.max_tokens.unwrap_or(cur.max_tokens);
        if is_default && !cur.is_default {
            self.conn.execute("UPDATE agent_providers SET is_default = 0", [])?;
        }
        let res = self.conn.execute(
            "UPDATE agent_providers SET name=?2, protocol=?3, base_url=?4, model=?5, is_default=?6, enabled=?7, timeout_ms=?8, max_tokens=?9, updated_at=?10 WHERE id=?1",
            params![id, name, protocol, base_url, model, is_default as i64, enabled as i64, timeout_ms, max_tokens, now_ms],
        );
        if let Err(rusqlite::Error::SqliteFailure(e, _)) = &res {
            if e.code == rusqlite::ErrorCode::ConstraintViolation {
                return Err(StoreError::LabelTaken(name.to_string()));
            }
        }
        res?;
        self.get_agent_provider(id)?.ok_or(StoreError::NotFound)
    }

    pub fn delete_agent_provider(&self, id: i64) -> Result<()> {
        let n = self.conn.execute("DELETE FROM agent_providers WHERE id = ?1", params![id])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    // ------------------------------------------------------------ MCP Tokens

    pub fn list_agent_tokens(&self) -> Result<Vec<AgentTokenRow>> {
        let mut st = self.conn.prepare("SELECT id, name, token_hint, scope, revoked_at, last_used_at, created_at FROM agent_tokens ORDER BY id DESC")?;
        let rows = st.query_map([], read_token)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn create_agent_token(&self, name: &str, token_hash: &str, token_hint: &str, scope: &str, now_ms: i64) -> Result<AgentTokenRow> {
        let res = self.conn.execute(
            "INSERT INTO agent_tokens (name, token_hash, token_hint, scope, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![name, token_hash, token_hint, scope, now_ms],
        );
        if let Err(rusqlite::Error::SqliteFailure(e, _)) = &res {
            if e.code == rusqlite::ErrorCode::ConstraintViolation {
                return Err(StoreError::LabelTaken(name.to_string()));
            }
        }
        res?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .query_row("SELECT id, name, token_hint, scope, revoked_at, last_used_at, created_at FROM agent_tokens WHERE id = ?1", params![id], read_token)
            .map_err(StoreError::from)
    }

    pub fn find_active_agent_token(&self, token_hash: &str) -> Result<Option<AgentTokenRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, token_hint, scope, revoked_at, last_used_at, created_at FROM agent_tokens WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![token_hash],
                read_token,
            )
            .optional()?)
    }

    pub fn touch_agent_token(&self, id: i64, now_ms: i64) -> Result<()> {
        self.conn.execute("UPDATE agent_tokens SET last_used_at = ?2 WHERE id = ?1", params![id, now_ms])?;
        Ok(())
    }

    pub fn revoke_agent_token(&self, id: i64, now_ms: i64) -> Result<()> {
        let n = self.conn.execute("UPDATE agent_tokens SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL", params![id, now_ms])?;
        if n == 0 {
            let exists: Option<i64> = self.conn.query_row("SELECT id FROM agent_tokens WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ Sessions & Messages

    pub fn list_agent_sessions(&self, limit: usize) -> Result<Vec<AgentSessionRow>> {
        let mut st = self.conn.prepare("SELECT id, title, source, provider_id, status, last_error, created_at, updated_at FROM agent_sessions ORDER BY updated_at DESC, id DESC LIMIT ?1")?;
        let rows = st.query_map(params![limit as i64], read_session)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_agent_session(&self, id: i64) -> Result<Option<AgentSessionRow>> {
        Ok(self
            .conn
            .query_row("SELECT id, title, source, provider_id, status, last_error, created_at, updated_at FROM agent_sessions WHERE id = ?1", params![id], read_session)
            .optional()?)
    }

    pub fn create_agent_session(&self, title: &str, source: &str, provider_id: Option<i64>, now_ms: i64) -> Result<AgentSessionRow> {
        self.conn.execute(
            "INSERT INTO agent_sessions (title, source, provider_id, status, last_error, created_at, updated_at) VALUES (?1, ?2, ?3, 'idle', '', ?4, ?4)",
            params![title, source, provider_id, now_ms],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_agent_session(id)?.ok_or(StoreError::NotFound)
    }

    pub fn set_agent_session_status(&self, id: i64, status: &str, last_error: &str, now_ms: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE agent_sessions SET status = ?2, last_error = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, status, last_error, now_ms],
        )?;
        Ok(())
    }

    pub fn delete_agent_session(&self, id: i64) -> Result<()> {
        let n = self.conn.execute("DELETE FROM agent_sessions WHERE id = ?1", params![id])?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub fn list_agent_messages(&self, session_id: i64) -> Result<Vec<AgentMessageRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, session_id, role, content, tool_calls_json, tool_call_id, tool_name, usage_json, created_at
             FROM agent_messages WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = st.query_map(params![session_id], read_message)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn append_agent_message(&self, msg: &NewAgentMessage, now_ms: i64) -> Result<AgentMessageRow> {
        self.conn.execute(
            "INSERT INTO agent_messages (session_id, role, content, tool_calls_json, tool_call_id, tool_name, usage_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![msg.session_id, msg.role, msg.content, msg.tool_calls_json, msg.tool_call_id, msg.tool_name, msg.usage_json, now_ms],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn.execute("UPDATE agent_sessions SET updated_at = ?2 WHERE id = ?1", params![msg.session_id, now_ms])?;
        self.conn
            .query_row(
                "SELECT id, session_id, role, content, tool_calls_json, tool_call_id, tool_name, usage_json, created_at FROM agent_messages WHERE id = ?1",
                params![id],
                read_message,
            )
            .map_err(StoreError::from)
    }

    // ------------------------------------------------------------ Proposals (HITL)

    pub fn create_agent_proposal(&self, p: &NewAgentProposal, now_ms: i64) -> Result<AgentProposalRow> {
        self.conn.execute(
            "INSERT INTO agent_proposals (session_id, source, action_kind, target_summary, payload_json, preview_json, rationale, status, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9)",
            params![p.session_id, p.source, p.action_kind, p.target_summary, p.payload_json, p.preview_json, p.rationale, p.expires_at, now_ms],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_agent_proposal(id)?.ok_or(StoreError::NotFound)
    }

    pub fn get_agent_proposal(&self, id: i64) -> Result<Option<AgentProposalRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, session_id, source, action_kind, target_summary, payload_json, preview_json, rationale, status, result_json, reviewed_by, reviewed_at, expires_at, created_at
                 FROM agent_proposals WHERE id = ?1",
                params![id],
                read_proposal,
            )
            .optional()?)
    }

    pub fn list_agent_proposals(&self, status: Option<&str>, limit: usize, now_ms: i64) -> Result<Vec<AgentProposalRow>> {
        // 自动标记过期提案
        self.conn.execute("UPDATE agent_proposals SET status = 'expired' WHERE status = 'pending' AND expires_at < ?1", params![now_ms])?;
        let mut rows = Vec::new();
        if let Some(st_filter) = status {
            let mut st = self.conn.prepare(
                "SELECT id, session_id, source, action_kind, target_summary, payload_json, preview_json, rationale, status, result_json, reviewed_by, reviewed_at, expires_at, created_at
                 FROM agent_proposals WHERE status = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            for r in st.query_map(params![st_filter, limit as i64], read_proposal)? {
                rows.push(r?);
            }
        } else {
            let mut st = self.conn.prepare(
                "SELECT id, session_id, source, action_kind, target_summary, payload_json, preview_json, rationale, status, result_json, reviewed_by, reviewed_at, expires_at, created_at
                 FROM agent_proposals ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, id DESC LIMIT ?1",
            )?;
            for r in st.query_map(params![limit as i64], read_proposal)? {
                rows.push(r?);
            }
        }
        Ok(rows)
    }

    pub fn count_pending_agent_proposals(&self, now_ms: i64) -> Result<usize> {
        self.conn.execute("UPDATE agent_proposals SET status = 'expired' WHERE status = 'pending' AND expires_at < ?1", params![now_ms])?;
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM agent_proposals WHERE status = 'pending'", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    pub fn finish_agent_proposal(&self, id: i64, status: &str, reviewed_by: &str, result_json: Option<&str>, now_ms: i64) -> Result<AgentProposalRow> {
        let n = self.conn.execute(
            "UPDATE agent_proposals SET status = ?2, reviewed_by = ?3, reviewed_at = ?4, result_json = ?5 WHERE id = ?1 AND status = 'pending'",
            params![id, status, reviewed_by, now_ms, result_json],
        )?;
        if n == 0 {
            return Err(StoreError::Data("提案不存在或已处理".into()));
        }
        self.get_agent_proposal(id)?.ok_or(StoreError::NotFound)
    }

    // ------------------------------------------------------------ Signals

    pub fn record_agent_signal(&self, s: &NewAgentSignal, now_ms: i64) -> Result<AgentSignalRow> {
        self.conn.execute(
            "INSERT INTO agent_signals (bot_id, symbol, bias, confidence, ttl_ms, max_notional_scale, rationale, source, accepted, reject_reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![s.bot_id, s.symbol, s.bias, s.confidence, s.ttl_ms, s.max_notional_scale, s.rationale, s.source, s.accepted as i64, s.reject_reason, now_ms],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .query_row(
                "SELECT id, bot_id, symbol, bias, confidence, ttl_ms, max_notional_scale, rationale, source, accepted, reject_reason, created_at
                 FROM agent_signals WHERE id = ?1",
                params![id],
                read_signal,
            )
            .map_err(StoreError::from)
    }

    pub fn list_agent_signals(&self, bot_id: Option<i64>, limit: usize) -> Result<Vec<AgentSignalRow>> {
        let mut rows = Vec::new();
        if let Some(bid) = bot_id {
            let mut st = self.conn.prepare(
                "SELECT id, bot_id, symbol, bias, confidence, ttl_ms, max_notional_scale, rationale, source, accepted, reject_reason, created_at
                 FROM agent_signals WHERE bot_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            for r in st.query_map(params![bid, limit as i64], read_signal)? {
                rows.push(r?);
            }
        } else {
            let mut st = self.conn.prepare(
                "SELECT id, bot_id, symbol, bias, confidence, ttl_ms, max_notional_scale, rationale, source, accepted, reject_reason, created_at
                 FROM agent_signals ORDER BY id DESC LIMIT ?1",
            )?;
            for r in st.query_map(params![limit as i64], read_signal)? {
                rows.push(r?);
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moi_accounts::vault::{KdfParams, VaultHeader};

    #[test]
    fn provider_key_roundtrip_and_proposals_lifecycle() {
        let store = Store::open_memory().unwrap();
        let (_hdr, mk) = VaultHeader::create_with("test-passphrase-1234", KdfParams { m_kib: 1024, t: 1, p: 1 }).unwrap();
        let p = store
            .create_agent_provider(
                &NewAgentProvider {
                    name: "OpenAI 主模型".into(),
                    protocol: "openai".into(),
                    base_url: "https://api.openai.com/v1".into(),
                    model: "gpt-4o".into(),
                    is_default: true,
                    enabled: true,
                    timeout_ms: 30_000,
                    max_tokens: 2048,
                },
                Some(("sk-secret-key-9876", &mk)),
                1000,
            )
            .unwrap();
        assert!(p.has_api_key);
        assert_eq!(p.api_key_hint, "sk-...9876");
        let dec = store.decrypt_agent_provider_key(p.id, &mk).unwrap().unwrap();
        assert_eq!(dec.as_str(), "sk-secret-key-9876");

        let prop = store
            .create_agent_proposal(
                &NewAgentProposal {
                    session_id: None,
                    source: "copilot".into(),
                    action_kind: "pause_bot".into(),
                    target_summary: "Bot #1".into(),
                    payload_json: r#"{"bot_id":1}"#.into(),
                    preview_json: r#"{}"#.into(),
                    rationale: "异常拒单".into(),
                    expires_at: 5000,
                },
                1000,
            )
            .unwrap();
        assert_eq!(store.count_pending_agent_proposals(2000).unwrap(), 1);
        let done = store.finish_agent_proposal(prop.id, "executed", "admin@127.0.0.1", Some(r#"{"ok":true}"#), 2500).unwrap();
        assert_eq!(done.status, "executed");
        assert_eq!(store.count_pending_agent_proposals(2600).unwrap(), 0);
    }
}
