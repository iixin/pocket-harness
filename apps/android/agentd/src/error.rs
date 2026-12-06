use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentError {
    RateLimit { retry_after: Option<Duration> },
    ContextOverflow,
    Timeout,
    ToolError(String),
    Auth,
    Transient(String),
}

impl AgentError {
    pub fn classify_http(status: u16, retry_after: Option<u64>, body: &str) -> Self {
        let lower = body.to_ascii_lowercase();
        let overflow = lower.contains("context length")
            || lower.contains("context window")
            || lower.contains("maximum context")
            || lower.contains("too many tokens")
            || lower.contains("input is too long");
        match status {
            401 | 403 => Self::Auth,
            429 => Self::RateLimit {
                retry_after: retry_after.map(Duration::from_secs),
            },
            408 | 504 => Self::Timeout,
            400 if overflow => Self::ContextOverflow,
            500..=599 => Self::Transient(format!("HTTP {status}: {body}")),
            _ if overflow => Self::ContextOverflow,
            _ => Self::ToolError(format!("HTTP {status}: {body}")),
        }
    }

    pub fn classify_transport(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("timed out") || lower.contains("timeout") {
            Self::Timeout
        } else {
            Self::Transient(message.to_string())
        }
    }

    pub fn is_context_overflow(message: &str) -> bool {
        message.contains("ContextOverflow") || message.contains("上下文超限")
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimit { retry_after } => match retry_after {
                Some(delay) => write!(f, "限流，{} 秒后重试", delay.as_secs()),
                None => write!(f, "限流"),
            },
            Self::ContextOverflow => write!(f, "上下文超限"),
            Self::Timeout => write!(f, "请求超时"),
            Self::ToolError(message) => write!(f, "工具错误：{message}"),
            Self::Auth => write!(f, "鉴权失败"),
            Self::Transient(message) => write!(f, "临时错误：{message}"),
        }
    }
}
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self { status, code: code.into(), message: message.into() }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not-found", message)
    }

    pub fn bad_request(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn conflict(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "ok": false,
            "error": { "code": self.code, "message": self.message }
        });
        (self.status, axum::Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::AgentError;

    #[test]
    fn classifies_http_errors() {
        assert!(matches!(AgentError::classify_http(429, Some(5), ""), AgentError::RateLimit { .. }));
        assert!(matches!(AgentError::classify_http(401, None, ""), AgentError::Auth));
        assert!(matches!(AgentError::classify_http(503, None, ""), AgentError::Transient(_)));
        assert!(matches!(AgentError::classify_http(504, None, ""), AgentError::Timeout));
        assert!(matches!(
            AgentError::classify_http(400, None, "maximum context length exceeded"),
            AgentError::ContextOverflow
        ));
        assert!(matches!(
            AgentError::classify_http(400, None, "invalid tool"),
            AgentError::ToolError(_)
        ));
        assert!(matches!(AgentError::classify_transport("request timed out"), AgentError::Timeout));
        assert!(matches!(AgentError::classify_transport("connection reset"), AgentError::Transient(_)));
    }
}