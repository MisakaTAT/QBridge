//! QQ 平台错误。桥接层把它映射为 `ActionError::Platform`。

use crate::limits::codes;
use std::fmt;

/// QQ 官方 API、鉴权、网络和响应解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// 鉴权失败：凭证无效、token 被拒绝或权限不足。
    Auth(String),
    /// 平台返回了非 0 的业务错误码。
    Api {
        http_status: u16,
        code: Option<i64>,
        message: String,
        /// QQ 平台链路追踪 ID（响应体 `trace_id` 或响应头 `X-Tps-trace-ID`）。
        trace_id: Option<String>,
    },
    /// 连接失败、超时或响应读取失败。
    Network(String),
    /// 响应无法解析或缺少必需字段。
    Decode(String),
}

impl Error {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth(message.into())
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::Network(message.into())
    }

    pub fn decode(message: impl Into<String>) -> Self {
        Self::Decode(message.into())
    }

    /// 返回平台业务错误码（如果存在）。
    pub fn code(&self) -> Option<i64> {
        match self {
            Self::Api { code, .. } => *code,
            _ => None,
        }
    }

    /// 返回平台链路追踪 ID（如果存在）。
    pub fn trace_id(&self) -> Option<&str> {
        match self {
            Self::Api { trace_id, .. } => trace_id.as_deref().filter(|id| !id.is_empty()),
            _ => None,
        }
    }

    /// 是否属于 QQ 平台权限不足错误码（如 `11253`、`11254`）。
    pub fn is_permission_denied(&self) -> bool {
        self.code()
            .is_some_and(|code| codes::PERMISSION_DENIED.contains(&code))
    }

    /// 是否属于分片上传可退避重试的错误（网络错误、429、5xx 或平台临时码）。
    pub fn is_chunk_retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::Api {
                http_status, code, ..
            } => {
                *http_status == 429
                    || *http_status >= 500
                    || code.is_some_and(|code| codes::CHUNK_UPLOAD_RETRYABLE.contains(&code))
            }
            _ => false,
        }
    }

    /// 是否属于 QQ 明确拒绝被动回复（`msg_id` 过期、次数超限或 `msg_seq` 去重）的 4xx 错误。
    pub fn is_passive_reply_rejected(&self) -> bool {
        let Self::Api {
            http_status,
            code,
            message,
            ..
        } = self
        else {
            return false;
        };
        if !(400..500).contains(http_status) {
            return false;
        }
        if code.is_some_and(|code| codes::PASSIVE_REPLY_REJECTED.contains(&code)) {
            return true;
        }
        let lower = message.to_ascii_lowercase();
        lower.contains("msg_id") || lower.contains("msg_seq") || message.contains("被动")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(message) => write!(formatter, "QQ authentication failed: {message}"),
            Self::Api {
                http_status,
                code,
                message,
                trace_id,
            } => {
                let trace = trace_id.as_deref().filter(|id| !id.is_empty());
                match (code, trace) {
                    (Some(code), Some(trace)) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code {code}, trace_id {trace}): {message}"
                    ),
                    (Some(code), None) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code {code}): {message}"
                    ),
                    (None, Some(trace)) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code none, trace_id {trace}): {message}"
                    ),
                    (None, None) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code none): {message}"
                    ),
                }
            }
            Self::Network(message) => write!(formatter, "QQ network error: {message}"),
            Self::Decode(message) => write!(formatter, "QQ response decode error: {message}"),
        }
    }
}

impl std::error::Error for Error {}
