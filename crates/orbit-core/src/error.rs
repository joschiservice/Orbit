use serde::{Deserialize, Serialize};

pub type Result<T, E = OrbitError> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    InvalidInput,
    /// Target node, service or model tier is offline. Callers may retry later.
    Unavailable,
    PermissionDenied,
    /// The call needs user approval. `data` carries `{"approval_id": "..."}`.
    ApprovalRequired,
    RateLimited,
    Unauthenticated,
    Conflict,
    Internal,
}

impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorCode::NotFound => "not_found",
            ErrorCode::InvalidInput => "invalid_input",
            ErrorCode::Unavailable => "unavailable",
            ErrorCode::PermissionDenied => "permission_denied",
            ErrorCode::ApprovalRequired => "approval_required",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::Unauthenticated => "unauthenticated",
            ErrorCode::Conflict => "conflict",
            ErrorCode::Internal => "internal",
        }
    }
    pub fn parse(s: &str) -> ErrorCode {
        serde_json::from_value(serde_json::Value::String(s.to_string()))
            .unwrap_or(ErrorCode::Internal)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct OrbitError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

impl OrbitError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        OrbitError {
            code,
            message: message.into(),
            data: serde_json::Value::Null,
        }
    }
    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = data;
        self
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, m)
    }
    pub fn invalid(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, m)
    }
    pub fn unavailable(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, m)
    }
    pub fn denied(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, m)
    }
    pub fn approval_required(approval_id: &str, m: impl Into<String>) -> Self {
        Self::new(ErrorCode::ApprovalRequired, m)
            .with_data(serde_json::json!({ "approval_id": approval_id }))
    }
    pub fn rate_limited(retry_after_secs: u64, m: impl Into<String>) -> Self {
        Self::new(ErrorCode::RateLimited, m)
            .with_data(serde_json::json!({ "retry_after_secs": retry_after_secs }))
    }
}

impl From<anyhow::Error> for OrbitError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast::<OrbitError>() {
            Ok(o) => o,
            Err(e) => OrbitError::internal(format!("{e:#}")),
        }
    }
}

impl From<serde_json::Error> for OrbitError {
    fn from(e: serde_json::Error) -> Self {
        OrbitError::invalid(e.to_string())
    }
}

impl From<std::io::Error> for OrbitError {
    fn from(e: std::io::Error) -> Self {
        OrbitError::internal(e.to_string())
    }
}
