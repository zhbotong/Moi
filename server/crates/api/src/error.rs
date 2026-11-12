//! 统一的错误体：`{ "error": { "code": "...", "message": "..." } }`。
//! message 是给人看的中文说明，**绝不回显请求体里的内容**（里面可能有私钥）。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use moi_store::StoreError;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// 给前端用的结构化补充信息（例如价差超阈值时的两边价格）。不放任何机密。
    pub details: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), details: None }
    }
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }
    pub fn unprocessable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
    }
    pub fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, code, message)
    }
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
    /// 保险库还没解锁（HTTP 423 Locked）
    pub fn locked() -> Self {
        Self::new(StatusCode::LOCKED, "vault_locked", "密钥库已锁定，请先解锁")
    }
    /// 口令类操作尝试太多（HTTP 429）：`wait` 是这个来源还要等多久
    pub fn too_many_attempts(wait: std::time::Duration) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", format!("尝试次数过多，请 {} 秒后再试", wait.as_secs() + 1))
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::warn!(code = self.code, "请求失败: {}", self.message);
        }
        let mut body = json!({ "error": { "code": self.code, "message": self.message } });
        if let Some(d) = self.details {
            body["error"]["details"] = d;
        }
        (self.status, axum::Json(body)).into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::LabelTaken(_) => ApiError::conflict("label_taken", e.to_string()),
            StoreError::NotFound => ApiError::not_found("记录不存在"),
            StoreError::VaultExists => ApiError::conflict("vault_exists", e.to_string()),
            StoreError::InUse(_) => ApiError::conflict("in_use", e.to_string()),
            StoreError::PairExists => ApiError::conflict("pair_exists", e.to_string()),
            // 乐观并发：调用方看到的版本已经过期。details 里带上当前版本，前端据此提示“刷新后重试”
            StoreError::VersionConflict { current } => {
                ApiError::conflict("version_conflict", e.to_string()).with_details(serde_json::json!({ "current_version": current }))
            }
            StoreError::Vault(_) => ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "vault_error", "密钥库数据异常（口令错误或数据已损坏）"),
            StoreError::Sql(_) | StoreError::Data(_) => ApiError::internal("数据库读写失败"),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// 替换 axum 自带的 `Json` 提取器：请求体不合法时返回统一错误体，并且不回显 serde 的错误细节
/// （类似 `invalid type: string "0x…"` 的报错会把私钥原样带回去）。
pub struct ApiJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for ApiJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::rejection::JsonRejection;
        match axum::Json::<T>::from_request(req, state).await {
            Ok(axum::Json(v)) => Ok(ApiJson(v)),
            Err(JsonRejection::MissingJsonContentType(_)) => Err(ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_content_type", "请求必须是 application/json")),
            Err(JsonRejection::BytesRejection(_)) => Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large", "请求体过大")),
            Err(_) => Err(ApiError::bad_request("bad_json", "请求体不是合法的 JSON，或字段缺失 / 类型不对")),
        }
    }
}
