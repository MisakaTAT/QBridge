//! 正向与反向 WebSocket 共用的会话循环。
//!
//! 每个连接最多保留 64 个请求任务。达到上限时暂停读取请求，继续发送已完成的响应和事件。

use super::{ActionIds, Hub, ws::Ws};
use crate::error::ActionError;
use qbridge_ob11::{
    Call, Event, EventKind, Response,
    event::{LifecycleType, MetaEvent},
};
use serde_json::Value;
use std::sync::Arc;
use tokio::{sync::broadcast, task::JoinSet};
use tokio_util::sync::CancellationToken;

const CONCURRENT_REQUESTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Universal,
    Api,
    Event,
}

impl Role {
    pub fn header(self) -> &'static str {
        match self {
            Self::Universal => "Universal",
            Self::Api => "API",
            Self::Event => "Event",
        }
    }

    pub(crate) fn accepts_events(self) -> bool {
        matches!(self, Self::Universal | Self::Event)
    }

    fn accepts_actions(self) -> bool {
        matches!(self, Self::Universal | Self::Api)
    }
}

pub async fn run(hub: Arc<Hub>, role: Role, ws: Ws, cancel: CancellationToken) {
    run_with_observer(hub, role, ws, cancel, |_| {}).await;
}

async fn run_with_observer(
    hub: Arc<Hub>,
    role: Role,
    mut ws: Ws,
    cancel: CancellationToken,
    mut on_tasks_len: impl FnMut(usize),
) {
    let connect = Event {
        time: crate::infra::unix_now(),
        self_id: hub.self_id(),
        kind: EventKind::MetaEvent(MetaEvent::Lifecycle {
            sub_type: LifecycleType::Connect,
        }),
    };
    let text = serde_json::to_string(&connect.to_value(hub.message_format()))
        .expect("meta events serialize to JSON");
    if !ws.send_text(&text).await {
        return;
    }
    let mut events = role.accepts_events().then(|| hub.subscribe());
    let mut tasks = JoinSet::<Response>::new();
    let shutdown = hub.cancellation();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = shutdown.cancelled() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                match result {
                    Ok(response) => {
                        if !ws.send_text(&serde_json::to_string(&response).unwrap_or_default()).await {
                            break;
                        }
                    }
                    Err(error) if error.is_panic() => tracing::warn!("OB11 WebSocket request task panicked"),
                    Err(_) => {}
                }
                on_tasks_len(tasks.len());
            }
            incoming = ws.next_text(), if tasks.len() < CONCURRENT_REQUESTS => {
                let Some(text) = incoming else { break };
                let immediate = if role.accepts_actions() {
                    handle_request(&hub, &text, &mut tasks)
                } else {
                    Some(failure(ActionError::UnknownAction))
                };
                if let Some(response) = immediate
                    && !ws.send_text(&serde_json::to_string(&response).unwrap_or_default()).await {
                    break;
                }
                on_tasks_len(tasks.len());
            }
            event = next_event(&mut events), if role.accepts_events() => {
                match event {
                    EventResult::Text(text) => {
                        if !ws.send_text(&text).await {
                            break;
                        }
                        hub.notify_ws_consumed();
                    }
                    EventResult::Lagged => {
                        tracing::warn!("OB11 WebSocket client fell behind the event broadcast; closing the connection");
                        break;
                    }
                    EventResult::Closed => break,
                    EventResult::Pending => {}
                }
            }
        }
    }
    tasks.abort_all();
    ws.close().await;
}

fn handle_request(hub: &Arc<Hub>, text: &str, tasks: &mut JoinSet<Response>) -> Option<Response> {
    let payload: Value = match serde_json::from_str(text) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                reason = %qbridge_qq::redact::text(&error.to_string()),
                "OB11 WebSocket request is not valid JSON"
            );
            return None;
        }
    };
    let Value::Object(mut object) = payload else {
        tracing::warn!("OB11 WebSocket request must be an object");
        return None;
    };
    let Some(Value::String(action)) = object.remove("action") else {
        tracing::warn!("OB11 WebSocket request omitted its action");
        return None;
    };
    let params = match object.remove("params") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => {
            tracing::warn!("OB11 WebSocket request params must be an object");
            return None;
        }
    };
    let echo = object.remove("echo");
    tracing::debug!(
        transport = "ws",
        action,
        echo = echo
            .as_ref()
            .map(qbridge_qq::redact::value)
            .map(tracing::field::display),
        params = %qbridge_qq::redact::map(&params),
        "OB11 inbound request"
    );
    let ids = ActionIds::from_params(&params);
    let call = match Call::parse(&action, params) {
        Ok(call) => call,
        Err(error) => {
            let error = ActionError::from(error);
            tracing::warn!(
                transport = "ws",
                action,
                user_id = ids.user_id,
                group_id = ids.group_id,
                retcode = error.retcode(),
                reason = error.reason(),
                detail = %error.log_detail(),
                "OB11 inbound request rejected"
            );
            return Some(with_echo(failure(error), echo));
        }
    };
    let hub = hub.clone();
    tasks.spawn(async move { with_echo(hub.dispatch_with_ids(call, ids).await, echo) });
    None
}

fn failure(error: ActionError) -> Response {
    Response::failed(error.retcode(), error.reason(), error.message())
}

fn with_echo(response: Response, echo: Option<Value>) -> Response {
    match echo {
        Some(echo) => response.with_echo(Some(echo)),
        None => response,
    }
}

enum EventResult {
    Text(Arc<str>),
    Lagged,
    Closed,
    Pending,
}

async fn next_event(events: &mut Option<broadcast::Receiver<Arc<str>>>) -> EventResult {
    let Some(receiver) = events else {
        std::future::pending::<()>().await;
        return EventResult::Pending;
    };
    match receiver.recv().await {
        Ok(text) => EventResult::Text(text),
        Err(broadcast::error::RecvError::Lagged(_)) => EventResult::Lagged,
        Err(broadcast::error::RecvError::Closed) => EventResult::Closed,
    }
}

#[cfg(test)]
mod tests;
