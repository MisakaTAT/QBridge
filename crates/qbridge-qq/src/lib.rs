//! QQ 官方机器人 API v2 客户端与事件源。
//!
//! 本 crate 只封装 QQ 平台：HTTP 接口、Gateway WebSocket 和 Webhook 事件源。
//! 它不依赖 OneBot v11，也不做 OB11 与 QQ 之间的消息转换。

#![forbid(unsafe_code)]

pub mod client;
pub mod diagnostics;
pub mod dispatch;
pub mod error;
pub mod gateway;
pub mod limits;
pub mod message;
pub mod openid;
pub mod redact;
pub mod webhook;

pub use client::{
    Client, GatewayBot, Intents, MediaHashes, MediaImageUploadError, SessionStartLimit,
    StreamRequest,
};
pub use dispatch::{Dispatch, Envelope};
pub use error::Error;
pub use gateway::{GatewayConfig, GatewayStream, Session, SessionStore, Shard, ShardConfig};
pub use message::{
    Ark, ArkKv, ArkObj, ArkObjKv, BlacklistOp, BotProfile, Card, CardContent, GroupInfo, Keyboard,
    KeyboardContent, Markdown, MarkdownParam, MediaSource, MediaUpload, Member, MemberPage,
    MessageReference, MuteOp, OutgoingMessage, SentMessage, UploadedMedia, UploadedMediaImage,
    UserInfo,
};
pub use openid::{GroupOpenId, MemberOpenId, OpenIdError, Peer, UserOpenId};
pub use webhook::{Webhook, WebhookConfig, WebhookStream};

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}
