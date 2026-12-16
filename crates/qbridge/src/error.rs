//! 动作错误。`retcode` 与 `reason` 只在本模块定义。

use crate::store;
use qbridge_ob11::ParseError;
use qbridge_qq::Error as QqError;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedKind {
    Action,
    Segment,
    GroupMemberMentionsDisabled,
    MessageCombination,
    SegmentOption,
    ForwardMedia,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotFoundKind {
    MessageNotCached,
    MediaNotFound,
    UnknownTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyContextKind {
    Unavailable,
    LimitExceeded,
    QuoteReferenceUnavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActionError {
    BadParam(String),
    ImageTooLarge { bytes: u64, limit_bytes: usize },
    LocalImageChanged,
    UnknownAction,
    Unsupported(UnsupportedKind),
    NotFound(NotFoundKind),
    QueueFull,
    ShuttingDown,
    IdExhausted,
    Storage(String),
    ReplyContext(ReplyContextKind),
    SendOutcomeUnknown,
    NotOwned,
    Platform(QqError),
}

impl ActionError {
    pub fn retcode(&self) -> i64 {
        match self {
            Self::BadParam(_) | Self::ImageTooLarge { .. } | Self::LocalImageChanged => 1400,
            Self::UnknownAction => 1404,
            Self::Unsupported(_) => 100,
            Self::NotFound(_) => 101,
            Self::QueueFull => 102,
            Self::ShuttingDown => 103,
            Self::IdExhausted => 106,
            Self::Storage(_) => 110,
            Self::ReplyContext(_) => 111,
            Self::SendOutcomeUnknown => 112,
            Self::NotOwned => 113,
            Self::Platform(error) => match error {
                QqError::Api { .. } => 120,
                QqError::Auth(_) => 121,
                QqError::Network(_) => 122,
                QqError::Decode(_) => 123,
                QqError::InvalidInput(_) => 1400,
                QqError::Io(_) => 124,
            },
        }
    }

    pub fn reason(&self) -> &'static str {
        match self {
            Self::BadParam(_) | Self::ImageTooLarge { .. } | Self::LocalImageChanged => {
                "BAD_PARAMETER"
            }
            Self::UnknownAction => "UNKNOWN_ACTION",
            Self::Unsupported(kind) => match kind {
                UnsupportedKind::Action => "UNSUPPORTED_ACTION",
                UnsupportedKind::Segment | UnsupportedKind::GroupMemberMentionsDisabled => {
                    "UNSUPPORTED_SEGMENT"
                }
                UnsupportedKind::MessageCombination => "UNSUPPORTED_MESSAGE_COMBINATION",
                UnsupportedKind::SegmentOption => "UNSUPPORTED_SEGMENT_OPTION",
                UnsupportedKind::ForwardMedia => "UNSUPPORTED_FORWARD_MEDIA",
            },
            Self::NotFound(kind) => match kind {
                NotFoundKind::MessageNotCached => "MESSAGE_NOT_CACHED",
                NotFoundKind::MediaNotFound => "MEDIA_NOT_FOUND",
                NotFoundKind::UnknownTarget => "UNKNOWN_TARGET",
            },
            Self::QueueFull => "QUEUE_FULL",
            Self::ShuttingDown => "SHUTTING_DOWN",
            Self::IdExhausted => "MESSAGE_ID_EXHAUSTED",
            Self::Storage(_) => "STORAGE_ERROR",
            Self::ReplyContext(kind) => match kind {
                ReplyContextKind::Unavailable => "REPLY_CONTEXT_UNAVAILABLE",
                ReplyContextKind::LimitExceeded => "REPLY_LIMIT_EXCEEDED",
                ReplyContextKind::QuoteReferenceUnavailable => "QUOTE_REFERENCE_UNAVAILABLE",
            },
            Self::SendOutcomeUnknown => "SEND_OUTCOME_UNKNOWN",
            Self::NotOwned => "MESSAGE_NOT_OWNED",
            Self::Platform(error) => match error {
                QqError::Api { .. } => "QQ_API_ERROR",
                QqError::Auth(_) => "QQ_AUTH_ERROR",
                QqError::Network(_) => "QQ_NETWORK_ERROR",
                QqError::Decode(_) => "QQ_DECODE_ERROR",
                QqError::InvalidInput(_) => "BAD_PARAMETER",
                QqError::Io(_) => "QQ_IO_ERROR",
            },
        }
    }

    /// 日志保留原始错误说明，只截断长 Base64 载荷。
    pub(crate) fn log_detail(&self) -> String {
        match self {
            Self::Platform(error) => error.log_detail(),
            Self::BadParam(message) => qbridge_qq::redact::text(message),
            _ => self.message().into_owned(),
        }
    }

    /// 面向调用方的说明，不用于机器判断。
    pub fn message(&self) -> Cow<'_, str> {
        match self {
            Self::BadParam(message) => Cow::Borrowed(message),
            Self::ImageTooLarge { limit_bytes, .. } => Cow::Owned(format!(
                "image exceeds the {} MB limit",
                limit_bytes / 1_000_000
            )),
            Self::LocalImageChanged => {
                Cow::Borrowed("local image changed while being read or uploaded")
            }
            Self::UnknownAction => Cow::Borrowed("unknown action"),
            Self::Unsupported(kind) => Cow::Borrowed(match kind {
                UnsupportedKind::Action => "this action is not supported",
                UnsupportedKind::Segment => "this message segment is not supported",
                UnsupportedKind::GroupMemberMentionsDisabled => {
                    "group member mentions are disabled by qq.group_member_mentions"
                }
                UnsupportedKind::MessageCombination => {
                    "this combination of message segments is not supported"
                }
                UnsupportedKind::SegmentOption => "this message segment option is not supported",
                UnsupportedKind::ForwardMedia => {
                    "cached forward images require an HTTP(S) URL or QQ material reference"
                }
            }),
            Self::NotFound(kind) => Cow::Borrowed(match kind {
                NotFoundKind::MessageNotCached => "message is not cached",
                NotFoundKind::MediaNotFound => "media is not cached",
                NotFoundKind::UnknownTarget => "unknown target",
            }),
            Self::QueueFull => Cow::Borrowed("action queue is full"),
            Self::ShuttingDown => Cow::Borrowed("bridge is shutting down"),
            Self::IdExhausted => Cow::Borrowed("message id space is exhausted"),
            Self::Storage(detail) => Cow::Borrowed(detail),
            Self::ReplyContext(kind) => Cow::Borrowed(match kind {
                ReplyContextKind::Unavailable => "reply context is unavailable",
                ReplyContextKind::LimitExceeded => "reply limit exceeded",
                ReplyContextKind::QuoteReferenceUnavailable => "quote reference is unavailable",
            }),
            Self::SendOutcomeUnknown => {
                Cow::Borrowed("QQ accepted the message but local caching failed; do not retry")
            }
            Self::NotOwned => {
                Cow::Borrowed("only bot messages and group member messages can be recalled")
            }
            Self::Platform(error) => Cow::Owned(error.to_string()),
        }
    }
}

impl From<ParseError> for ActionError {
    fn from(error: ParseError) -> Self {
        match error {
            ParseError::Unsupported(_) => Self::Unsupported(UnsupportedKind::Action),
            ParseError::BadParam(message) => Self::BadParam(message),
        }
    }
}

impl From<store::Error> for ActionError {
    fn from(error: store::Error) -> Self {
        match error {
            store::Error::UnknownTarget => Self::NotFound(NotFoundKind::UnknownTarget),
            store::Error::MessageNotCached => Self::NotFound(NotFoundKind::MessageNotCached),
            store::Error::ReplyContextUnavailable => {
                Self::ReplyContext(ReplyContextKind::Unavailable)
            }
            store::Error::ReplyLimitExceeded => Self::ReplyContext(ReplyContextKind::LimitExceeded),
            store::Error::QuoteReferenceUnavailable => {
                Self::ReplyContext(ReplyContextKind::QuoteReferenceUnavailable)
            }
            store::Error::NotOwned => Self::NotOwned,
            store::Error::IdExhausted => Self::IdExhausted,
            store::Error::InvalidConfig
            | store::Error::Database(_)
            | store::Error::AppMismatch
            | store::Error::SchemaVersion(_)
            | store::Error::SchemaVersionTooNew { .. }
            | store::Error::MigrationPathMissing { .. }
            | store::Error::IdentityCollision
            | store::Error::SelfIdConflict(_)
            | store::Error::IdentityPolicyMismatch
            | store::Error::MappingConflict
            | store::Error::MappingFile(_)
            | store::Error::Json(_)
            | store::Error::InboxFull
            | store::Error::InvalidContent => Self::Storage(error.to_string()),
        }
    }
}

impl From<store::IdentityError> for ActionError {
    fn from(error: store::IdentityError) -> Self {
        store::Error::from(error).into()
    }
}

impl From<store::ReplyError> for ActionError {
    fn from(error: store::ReplyError) -> Self {
        store::Error::from(error).into()
    }
}

impl From<QqError> for ActionError {
    fn from(error: QqError) -> Self {
        Self::Platform(error)
    }
}

impl From<ActionError> for qbridge_ob11::Response {
    fn from(error: ActionError) -> Self {
        Self::failed(
            error.retcode(),
            error.reason(),
            error.message().into_owned(),
        )
    }
}
