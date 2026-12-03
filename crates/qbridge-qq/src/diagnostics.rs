//! 失败时保留库的原始错误；忽略请求地址和可由对端控制的标头内容。

use crate::redact;
use std::{error::Error, fmt::Write};
use tokio_tungstenite::tungstenite::{Error as WsError, error::ProtocolError};

pub fn http(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut detail = error.to_string();
    let mut cause = error.source();
    while let Some(source) = cause {
        let _ = write!(detail, ": {}", redact::text(&source.to_string()));
        cause = source.source();
    }
    detail
}

pub fn websocket(error: &WsError) -> String {
    match error {
        WsError::Protocol(ProtocolError::InvalidHeader(_)) => "invalid WebSocket header".into(),
        _ => redact::text(&error.to_string()),
    }
}
