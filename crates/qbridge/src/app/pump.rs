//! 按会话调度 QQ 事件源（Gateway / Webhook），按接收顺序确认本地检查点。

use crate::{
    bridge::{Bridge, events},
    server::Hub,
    store::{InboxReader, Outbox},
};
use qbridge_qq::{
    Dispatch, Envelope, Peer,
    gateway::{GatewayAcknowledgement, GatewayStream},
    webhook::WebhookServer,
};
use std::{
    collections::VecDeque,
    io,
    ops::ControlFlow,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tokio::task::{Id, JoinSet};
use tokio_util::sync::CancellationToken;

const DB_RETRY_MAX_ATTEMPTS: u32 = 4;
const DB_RETRY_BASE_MS: u64 = 100;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct DbRetry {
    attempt: u32,
    base_ms: u64,
    context: &'static str,
}

impl DbRetry {
    fn new(context: &'static str) -> Self {
        Self {
            attempt: 0,
            base_ms: DB_RETRY_BASE_MS,
            context,
        }
    }

    async fn should_retry(&mut self, error: &impl std::fmt::Display, transient: bool) -> bool {
        if !transient || self.attempt >= DB_RETRY_MAX_ATTEMPTS {
            return false;
        }
        tracing::warn!(reason = %error, attempt = self.attempt, "{}", self.context);
        tokio::time::sleep(Duration::from_millis(self.base_ms << self.attempt)).await;
        self.attempt += 1;
        true
    }
}

pub(super) enum EventSource {
    Gateway(GatewayStream),
    Webhook(WebhookServer, InboxReader),
}

enum Acknowledgement {
    Gateway(Option<GatewayAcknowledgement>),
    Webhook(i64),
}

impl EventSource {
    pub(super) fn online(&self) -> Arc<AtomicBool> {
        match self {
            Self::Gateway(stream) => stream.online(),
            Self::Webhook(server, _) => server.online(),
        }
    }

    pub(super) async fn stop(self) {
        match self {
            Self::Gateway(stream) => stream.stop().await,
            Self::Webhook(server, _) => server.stop().await,
        }
    }

    async fn next_dispatch(&mut self) -> io::Result<Option<(Envelope, Acknowledgement)>> {
        match self {
            Self::Gateway(stream) => Ok(stream
                .next_dispatch()
                .await
                .map(|(event, ack)| (event, Acknowledgement::Gateway(ack)))),
            Self::Webhook(server, inbox) => {
                let mut retry = DbRetry::new("retrying webhook inbox read after database error");
                loop {
                    let result = tokio::select! {
                        _ = server.stopped() => return Ok(None),
                        item = inbox.next() => item,
                    };
                    match result {
                        Ok((event, id)) => {
                            return Ok(Some((event, Acknowledgement::Webhook(id))));
                        }
                        Err(error) if retry.should_retry(&error, error.is_transient()).await => {}
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
            }
        }
    }

    /// 按接收顺序保存 Gateway 恢复进度，或将已完成的 Webhook 事件标记为已处理。
    /// Webhook 在写入数据库时已向 QQ 确认接收，此处只更新本地记录。
    async fn drain_completed(&mut self, window: &mut VecDeque<Entry>) -> io::Result<()> {
        match self {
            Self::Gateway(_) => {
                while window.front().is_some_and(Entry::done) {
                    if let Some(entry) = window.pop_front()
                        && let Acknowledgement::Gateway(Some(ack)) = entry.acknowledgement
                    {
                        ack.acknowledge().await;
                    }
                }
            }
            Self::Webhook(_, inbox) => {
                let mut index = 0;
                while index < window.len() {
                    if window[index].done() {
                        let entry = window.remove(index).expect("checked index");
                        if let Acknowledgement::Webhook(id) = entry.acknowledgement {
                            let mut retry = DbRetry::new(
                                "retrying webhook inbox completion after database error",
                            );
                            loop {
                                match inbox.complete(id).await {
                                    Ok(()) => break,
                                    Err(error)
                                        if retry
                                            .should_retry(&error, error.is_transient())
                                            .await => {}
                                    Err(error) => return Err(io::Error::other(error)),
                                }
                            }
                        }
                    } else {
                        index += 1;
                    }
                }
            }
        }
        Ok(())
    }
}

struct Entry {
    peer: Option<Peer>,
    barrier: bool,
    envelope: Option<Arc<Envelope>>,
    reply: Option<Id>,
    acknowledgement: Acknowledgement,
}

impl Entry {
    fn done(&self) -> bool {
        self.envelope.is_none() && self.reply.is_none()
    }
}

/// 如果早先的命令还在回复，保留同会话的原事件。READY 和可能修改映射的
/// 命令需要等之前的本地转换完成，并在本地变更生效之前阻挡之后的事件。
fn next_ready(window: &VecDeque<Entry>) -> Option<usize> {
    let mut waiting = false;
    for (index, entry) in window.iter().enumerate() {
        if entry.envelope.is_none() {
            continue;
        }
        let busy = entry.peer.is_some()
            && window
                .iter()
                .take(index)
                .any(|prior| !prior.done() && prior.peer == entry.peer);
        if !(busy || entry.barrier && waiting) {
            return Some(index);
        }
        if entry.barrier {
            break;
        }
        waiting = true;
    }
    None
}

/// 仅在数据库访问失败时重试事件处理。内置指令的回复由调用方发送，避免重试时重复发送。
/// 若在重试退避期间收到取消信号，返回 `Ok(None)`，由调用方保留原事件不予确认。
async fn prepare_with_retry(
    bridge: &Bridge,
    envelope: Arc<Envelope>,
    outbox: Option<&Outbox>,
    cancel: &CancellationToken,
) -> io::Result<Option<events::Prepared>> {
    let mut retry = DbRetry::new("retrying QQ event before acknowledgement");
    loop {
        match events::prepare(bridge, envelope.clone(), outbox).await {
            Ok(prepared) => return Ok(Some(prepared)),
            Err(reason) if reason.is_skippable() => {
                tracing::warn!(%reason, "invalid QQ event skipped");
                return Ok(Some(ControlFlow::Continue(None)));
            }
            Err(error) => {
                let retrying = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    retrying = retry.should_retry(&error, error.is_transient()) => retrying,
                };
                if !retrying {
                    return Err(io::Error::other(error));
                }
            }
        }
    }
}

pub(super) async fn pump(
    source: &mut EventSource,
    bridge: Arc<Bridge>,
    hub: &Hub,
    outbox: Option<&Outbox>,
    capacity: usize,
    cancel: CancellationToken,
) -> io::Result<()> {
    // 已处理的事件在确认前仍占用窗口容量。仅内置指令的 QQ 回复在独立任务中执行。
    let capacity = capacity.clamp(1, 32);
    let mut window = VecDeque::<Entry>::new();
    let mut replies = JoinSet::new();
    let mut open = true;
    loop {
        source.drain_completed(&mut window).await?;
        if cancel.is_cancelled() {
            break;
        }
        if let Some(index) = next_ready(&window) {
            let envelope = window[index]
                .envelope
                .as_ref()
                .expect("next_ready returns a waiting event")
                .clone();
            let Some(prepared) = prepare_with_retry(&bridge, envelope, outbox, &cancel).await?
            else {
                break;
            };
            let entry = &mut window[index];
            entry.envelope = None;
            match prepared {
                ControlFlow::Continue(Some(event)) => hub.publish_inbound(event),
                ControlFlow::Continue(None) => {}
                ControlFlow::Break(reply) => {
                    let bridge = bridge.clone();
                    entry.peer = Some(reply.peer.clone());
                    let task = replies.spawn(async move { reply.send(&bridge).await });
                    entry.reply = Some(task.id());
                }
            }
            continue;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(result) = replies.join_next_with_id(), if !replies.is_empty() => {
                finish_reply(&mut window, result);
            }
            item = source.next_dispatch(), if open && window.len() < capacity => {
                let Some((envelope, acknowledgement)) = item? else {
                    open = false;
                    continue;
                };
                let peer = if window.is_empty() {
                    None
                } else {
                    dispatch_peer(&envelope.dispatch)
                };
                let barrier = !window.is_empty() && (bridge.may_change_mapping(&envelope.dispatch)
                    || matches!(&envelope.dispatch, Dispatch::Unknown { t, .. } if t == "READY"));
                window.push_back(Entry {
                    peer,
                    barrier,
                    envelope: Some(Arc::new(envelope)),
                    reply: None,
                    acknowledgement,
                });
            }
            else => return Err(io::Error::other("QQ event source terminated unexpectedly")),
        }
    }

    // 停机/重载时在有限时间内收尾进行中的命令回复并刷出已完成事件的本地确认，减少重复投递。
    let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    let _ = tokio::time::timeout_at(deadline, async {
        if let Err(error) = source.drain_completed(&mut window).await {
            tracing::warn!(reason = %error, "failed to drain completed QQ events on shutdown");
            return;
        }
        while let Some(result) = replies.join_next_with_id().await {
            finish_reply(&mut window, result);
            if let Err(error) = source.drain_completed(&mut window).await {
                tracing::warn!(reason = %error, "failed to drain completed QQ events on shutdown");
                return;
            }
        }
    })
    .await;
    replies.abort_all();
    Ok(())
}

fn finish_reply(window: &mut VecDeque<Entry>, result: Result<(Id, ()), tokio::task::JoinError>) {
    let id = match result {
        Ok((id, ())) => id,
        Err(error) => {
            tracing::warn!(reason = %error, "identity command reply task stopped");
            error.id()
        }
    };
    if let Some(entry) = window.iter_mut().find(|entry| entry.reply == Some(id)) {
        entry.reply = None;
    }
}

fn dispatch_peer(dispatch: &Dispatch) -> Option<Peer> {
    use qbridge_qq::{GroupOpenId, UserOpenId};
    let group = |id: &str| GroupOpenId::new(id).ok().map(Peer::Group);
    let user = |id: &str| UserOpenId::new(id).ok().map(Peer::User);
    match dispatch {
        Dispatch::C2cMessage(msg) => user(msg.author.user_openid()?),
        Dispatch::GroupMessage(msg) | Dispatch::GroupAtMessage(msg) => group(&msg.group_openid),
        Dispatch::FriendAdd(e)
        | Dispatch::FriendDel(e)
        | Dispatch::C2cMsgReceive(e)
        | Dispatch::C2cMsgReject(e) => user(&e.openid),
        Dispatch::GroupAddRobot(e)
        | Dispatch::GroupDelRobot(e)
        | Dispatch::GroupMsgReceive(e)
        | Dispatch::GroupMsgReject(e) => group(&e.group_openid),
        Dispatch::GroupMemberAdd(e) | Dispatch::GroupMemberRemove(e) => group(&e.group_openid),
        Dispatch::GroupJoinRequest(e) => group(&e.group_openid),
        Dispatch::Interaction(e) => match e.chat_type {
            Some(1) => group(e.group_openid.as_deref()?),
            Some(2) => user(e.user_openid.as_deref()?),
            _ => None,
        },
        Dispatch::Unknown { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Error as StoreError;

    #[tokio::test]
    async fn db_retry_bounds_transient_attempts_and_rejects_permanent_errors() {
        let mut retry = DbRetry {
            attempt: 0,
            base_ms: 0,
            context: "test",
        };
        let transient = StoreError::Database("busy".into());
        for expected in 1..=DB_RETRY_MAX_ATTEMPTS {
            assert!(
                retry
                    .should_retry(&transient, transient.is_transient())
                    .await
            );
            assert_eq!(retry.attempt, expected);
        }
        assert!(
            !retry
                .should_retry(&transient, transient.is_transient())
                .await
        );

        let mut retry = DbRetry {
            attempt: 0,
            base_ms: 0,
            context: "test",
        };
        let permanent = StoreError::InvalidContent;
        assert!(
            !retry
                .should_retry(&permanent, permanent.is_transient())
                .await
        );
        assert_eq!(retry.attempt, 0);
    }

    #[test]
    fn event_error_classifies_skippable_and_transient_variants() {
        assert!(events::EventError::Invalid("bad".into()).is_skippable());
        assert!(!events::EventError::Invalid("bad".into()).is_transient());
        assert!(events::EventError::Storage(StoreError::InvalidContent).is_skippable());
        assert!(events::EventError::Storage(StoreError::SelfIdConflict(1)).is_skippable());
        assert!(events::EventError::Storage(StoreError::Database("io".into())).is_transient());
        assert!(!events::EventError::Storage(StoreError::Database("io".into())).is_skippable());
        assert!(!events::EventError::Storage(StoreError::AppMismatch).is_skippable());
        assert!(!events::EventError::Storage(StoreError::AppMismatch).is_transient());
    }
}
