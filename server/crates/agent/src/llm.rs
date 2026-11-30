//! 多协议大模型客户端：统一封装 OpenAI 兼容协议（OpenAI / DeepSeek / Ollama / vLLM / OpenRouter）、
//! Anthropic Messages API 与 Gemini generateContent API，支持工具调用（Function Calling）。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub protocol: String, // "openai" | "anthropic" | "gemini"
    pub base_url: String,
    pub model: String,
    pub api_key: Option<Zeroizing<String>>,
    pub timeout_ms: u64,
    pub max_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String, // "system" | "user" | "assistant" | "tool"
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("不支持的模型协议：{0}")]
    UnsupportedProtocol(String),
    #[error("HTTP 请求失败：{0}")]
    Http(String),
    #[error("模型服务返回错误（HTTP {status}）：{body}")]
    Api { status: u16, body: String },
    #[error("解析模型响应失败：{0}")]
    Parse(String),
}

pub struct LlmClient {
    http: reqwest::Client,
}

impl LlmClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder().user_agent("moi-agent/0.1").build().expect("reqwest client");
        Self { http }
    }

    /// 测试 Provider 连通性（发送极简 ping 消息，不带工具）
    pub async fn test_connection(&self, cfg: &LlmConfig) -> Result<String, LlmError> {
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "Reply with OK only.".into(),
            tool_calls: vec![],
            tool_call_id: None,
            tool_name: None,
        }];
        let mut quick = cfg.clone();
        quick.max_tokens = quick.max_tokens.min(32).max(8);
        let resp = self.chat(&quick, &msgs, &[]).await?;
        Ok(resp.content.trim().chars().take(120).collect())
    }

    pub async fn chat(&self, cfg: &LlmConfig, messages: &[ChatMessage], tools: &[ToolSpec]) -> Result<LlmResponse, LlmError> {
        match cfg.protocol.as_str() {
            "openai" => self.chat_openai(cfg, messages, tools).await,
            "anthropic" => self.chat_anthropic(cfg, messages, tools).await,
            "gemini" => self.chat_gemini(cfg, messages, tools).await,
            other => Err(LlmError::UnsupportedProtocol(other.to_string())),
        }
    }

    async fn chat_openai(&self, cfg: &LlmConfig, messages: &[ChatMessage], tools: &[ToolSpec]) -> Result<LlmResponse, LlmError> {
        let base = cfg.base_url.trim_end_matches('/');
        let url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        };

        let mut wire_msgs = Vec::with_capacity(messages.len());
        for m in messages {
            match m.role.as_str() {
                "assistant" if !m.tool_calls.is_empty() => {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".into())
                                }
                            })
                        })
                        .collect();
                    wire_msgs.push(json!({
                        "role": "assistant",
                        "content": if m.content.is_empty() { Value::Null } else { Value::String(m.content.clone()) },
                        "tool_calls": tcs,
                    }));
                }
                "tool" => {
                    wire_msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": m.content,
                    }));
                }
                _ => {
                    wire_msgs.push(json!({ "role": m.role, "content": m.content }));
                }
            }
        }

        let mut body = json!({
            "model": cfg.model,
            "messages": wire_msgs,
            "max_tokens": cfg.max_tokens,
        });
        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(wire_tools);
        }

        let mut req = self.http.post(&url).timeout(Duration::from_millis(cfg.timeout_ms.max(3000))).json(&body);
        if let Some(key) = &cfg.api_key {
            if !key.trim().is_empty() {
                req = req.bearer_auth(key.trim());
            }
        }
        let resp = req.send().await.map_err(|e| LlmError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| LlmError::Http(e.to_string()))?;
        if status >= 400 {
            return Err(LlmError::Api { status, body: text.chars().take(500).collect() });
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Parse(e.to_string()))?;
        let msg = v
            .pointer("/choices/0/message")
            .ok_or_else(|| LlmError::Parse("缺少 choices[0].message".into()))?;
        let content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
        let mut tool_calls = Vec::new();
        if let Some(arr) = msg.get("tool_calls").and_then(|c| c.as_array()) {
            for (idx, tc) in arr.iter().enumerate() {
                let id = tc.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()).unwrap_or_else(|| format!("call_{idx}"));
                let name = tc.pointer("/function/name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let args_raw = tc.pointer("/function/arguments").and_then(|x| x.as_str()).unwrap_or("{}");
                let arguments = serde_json::from_str::<Value>(args_raw).unwrap_or_else(|_| json!({}));
                if !name.is_empty() {
                    tool_calls.push(ToolCall { id, name, arguments });
                }
            }
        }
        let usage = TokenUsage {
            input_tokens: v.pointer("/usage/prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            output_tokens: v.pointer("/usage/completion_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
        };
        Ok(LlmResponse { content, tool_calls, usage })
    }

    async fn chat_anthropic(&self, cfg: &LlmConfig, messages: &[ChatMessage], tools: &[ToolSpec]) -> Result<LlmResponse, LlmError> {
        let base = cfg.base_url.trim_end_matches('/');
        let url = if base.ends_with("/messages") { base.to_string() } else { format!("{base}/messages") };

        let mut system_parts = Vec::new();
        let mut wire_msgs = Vec::new();
        for m in messages {
            match m.role.as_str() {
                "system" => system_parts.push(m.content.clone()),
                "user" => wire_msgs.push(json!({ "role": "user", "content": m.content })),
                "assistant" => {
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() {
                        blocks.push(json!({ "type": "text", "text": m.content }));
                    }
                    for tc in &m.tool_calls {
                        blocks.push(json!({ "type": "tool_use", "id": tc.id, "name": tc.name, "input": tc.arguments }));
                    }
                    wire_msgs.push(json!({ "role": "assistant", "content": blocks }));
                }
                "tool" => {
                    wire_msgs.push(json!({
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                            "content": m.content
                        }]
                    }));
                }
                _ => {}
            }
        }

        let mut body = json!({
            "model": cfg.model,
            "max_tokens": cfg.max_tokens,
            "messages": wire_msgs,
        });
        if !system_parts.is_empty() {
            body["system"] = Value::String(system_parts.join("\n\n"));
        }
        if !tools.is_empty() {
            let wire_tools: Vec<Value> = tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.input_schema }))
                .collect();
            body["tools"] = Value::Array(wire_tools);
        }

        let mut req = self
            .http
            .post(&url)
            .timeout(Duration::from_millis(cfg.timeout_ms.max(3000)))
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(key) = &cfg.api_key {
            if !key.trim().is_empty() {
                req = req.header("x-api-key", key.trim());
            }
        }
        let resp = req.send().await.map_err(|e| LlmError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| LlmError::Http(e.to_string()))?;
        if status >= 400 {
            return Err(LlmError::Api { status, body: text.chars().take(500).collect() });
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Parse(e.to_string()))?;
        let mut content_parts = Vec::new();
        let mut tool_calls = Vec::new();
        if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
            for (idx, b) in arr.iter().enumerate() {
                match b.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(|x| x.as_str()) {
                            content_parts.push(t.to_string());
                        }
                    }
                    "tool_use" => {
                        let id = b.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()).unwrap_or_else(|| format!("toolu_{idx}"));
                        let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let arguments = b.get("input").cloned().unwrap_or_else(|| json!({}));
                        if !name.is_empty() {
                            tool_calls.push(ToolCall { id, name, arguments });
                        }
                    }
                    _ => {}
                }
            }
        }
        let usage = TokenUsage {
            input_tokens: v.pointer("/usage/input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            output_tokens: v.pointer("/usage/output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
        };
        Ok(LlmResponse { content: content_parts.join("\n"), tool_calls, usage })
    }

    async fn chat_gemini(&self, cfg: &LlmConfig, messages: &[ChatMessage], tools: &[ToolSpec]) -> Result<LlmResponse, LlmError> {
        let base = cfg.base_url.trim_end_matches('/');
        let mut url = if base.contains(":generateContent") {
            base.to_string()
        } else {
            format!("{base}/models/{}:generateContent", cfg.model)
        };
        if let Some(key) = &cfg.api_key {
            if !key.trim().is_empty() && !url.contains("key=") {
                let sep = if url.contains('?') { '&' } else { '?' };
                url.push_str(&format!("{sep}key={}", key.trim()));
            }
        }

        let mut system_parts = Vec::new();
        let mut contents = Vec::new();
        for m in messages {
            match m.role.as_str() {
                "system" => system_parts.push(m.content.clone()),
                "user" => contents.push(json!({ "role": "user", "parts": [{ "text": m.content }] })),
                "assistant" => {
                    let mut parts = Vec::new();
                    if !m.content.is_empty() {
                        parts.push(json!({ "text": m.content }));
                    }
                    for tc in &m.tool_calls {
                        parts.push(json!({ "functionCall": { "name": tc.name, "args": tc.arguments } }));
                    }
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
                "tool" => {
                    let resp_val = serde_json::from_str::<Value>(&m.content).unwrap_or_else(|_| json!({ "output": m.content }));
                    contents.push(json!({
                        "role": "user",
                        "parts": [{
                            "functionResponse": {
                                "name": m.tool_name.clone().unwrap_or_else(|| "tool".into()),
                                "response": { "result": resp_val }
                            }
                        }]
                    }));
                }
                _ => {}
            }
        }

        let mut body = json!({
            "contents": contents,
            "generationConfig": { "maxOutputTokens": cfg.max_tokens }
        });
        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({ "parts": [{ "text": system_parts.join("\n\n") }] });
        }
        if !tools.is_empty() {
            let decls: Vec<Value> = tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "parameters": t.input_schema }))
                .collect();
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }

        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_millis(cfg.timeout_ms.max(3000)))
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| LlmError::Http(e.to_string()))?;
        if status >= 400 {
            return Err(LlmError::Api { status, body: text.chars().take(500).collect() });
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Parse(e.to_string()))?;
        let mut content_parts = Vec::new();
        let mut tool_calls = Vec::new();
        if let Some(parts) = v.pointer("/candidates/0/content/parts").and_then(|p| p.as_array()) {
            for (idx, p) in parts.iter().enumerate() {
                if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                    content_parts.push(t.to_string());
                }
                if let Some(fc) = p.get("functionCall") {
                    let name = fc.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                    if !name.is_empty() {
                        tool_calls.push(ToolCall { id: format!("gemini_call_{idx}"), name, arguments });
                    }
                }
            }
        }
        let usage = TokenUsage {
            input_tokens: v.pointer("/usageMetadata/promptTokenCount").and_then(|x| x.as_u64()).unwrap_or(0),
            output_tokens: v.pointer("/usageMetadata/candidatesTokenCount").and_then(|x| x.as_u64()).unwrap_or(0),
        };
        Ok(LlmResponse { content: content_parts.join("\n"), tool_calls, usage })
    }
}

impl Default for LlmClient {
    fn default() -> Self {
        Self::new()
    }
}
