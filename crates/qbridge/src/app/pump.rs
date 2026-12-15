//! 按会话调度 QQ 事件源（Gateway / Webhook），按接收顺序确认本地检查点。

use crate::{
    bridge::{Bridge, events},
    server::Hub,
    store::{Error as StoreError, InboxReader, Outbox},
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
                let mut attempt = 0u32;
                loop {
                    let result = tokio::select! {
                        _ = server.stopped() => return Ok(None),
                        item = inbox.next() => item,
                    };
                    match result {
                        Ok((event, id)) => {
                            return Ok(Some((event, Acknowledgement::Webhook(id))));
                        }
                        Err(reason @ StoreError::Database(_)) if attempt < 4 => {
                            tracing::warn!(
                                %reason,
                                attempt,
                                "retrying webhook inbox read after database error"
                            );
                            tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
                            attempt += 1;
                        }
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
            }
        }
    }

    /// 按接收顺序保存 Gateway 恢复进度，或将 Webhook 事件标记为已处理。
    /// Webhook 在写入数据库时已向 QQ 确认接收，此处只更新本地记录。
    async fn acknowledge(&mut self, ack: Acknowledgement) -> io::Result<()> {
        match (self, ack) {
            (Self::Gateway(_), Acknowledgement::Gateway(Some(ack))) => ack.acknowledge().await,
            (Self::Gateway(_), Acknowledgement::Gateway(None)) => {}
            (Self::Webhook(_, inbox), Acknowledgement::Webhook(id)) => {
                let mut attempt = 0u32;
                loop {
                    match inbox.complete(id).await {
                        Ok(()) => break,
                        Err(reason @ StoreError::Database(_)) if attempt < 4 => {
                            tracing::warn!(
                                inbox_id = id,
                                %reason,
                                attempt,
                                "retrying webhook inbox completion after database error"
                            );
                            tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
                            attempt += 1;
                        }
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
            }
            _ => unreachable!("event source changed during dispatch"),
        }
        Ok(())
    }
}

struct Entry {
    peer: Option<Peer>,
    barrier: bool,
    envelope: Option<Envelope>,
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
async fn prepare_with_retry(
    bridge: &Bridge,
    envelope: Envelope,
    outbox: Option<&Outbox>,
) -> io::Result<events::Prepared> {
    let envelope = Arc::new(envelope);
    let mut attempt = 0;
    loop {
        match events::prepare(bridge, envelope.clone(), outbox).await {
            Ok(prepared) => return Ok(prepared),
            Err(
                reason @ (events::EventError::Invalid(_)
                | events::EventError::Storage(
                    StoreError::InvalidContent
                    | StoreError::InvalidConfig
                    | StoreError::SelfIdConflict(_)
                    | StoreError::IdentityCollision
                    | StoreError::IdExhausted
                    | StoreError::Json(_),
                )),
            ) => {
                tracing::warn!(%reason, "invalid QQ event skipped");
                return Ok(ControlFlow::Continue(None));
            }
            Err(reason @ events::EventError::Storage(StoreError::Database(_))) if attempt < 4 => {
                tracing::warn!(%reason, attempt, "retrying QQ event before acknowledgement");
                tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
                attempt += 1;
            }
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

pub(super) async fn pump(
    source: &mut EventSource,
    bridge: Arc<Bridge>,
    hub: &Hub,
    outbox: Option<&Outbox>,
    capacity: usize,
) -> io::Result<()> {
    // 已处理的事件在确认前仍占用窗口容量。仅内置指令的 QQ 回复在独立任务中执行。
    let capacity = capacity.clamp(1, 32);
    let mut window = VecDeque::<Entry>::new();
    let mut replies = JoinSet::new();
    let mut open = true;
    loop {
        if matches!(source, EventSource::Webhook(_, _)) {
            let mut index = 0;
            while index < window.len() {
                if window[index].done() {
                    let entry = window.remove(index).expect("checked index");
                    source.acknowledge(entry.acknowledgement).await?;
                } else {
                    index += 1;
                }
            }
        } else {
            while window.front().is_some_and(Entry::done) {
                if let Some(entry) = window.pop_front() {
                    source.acknowledge(entry.acknowledgement).await?;
                }
            }
        }
        if let Some(index) = next_ready(&window) {
            let entry = &mut window[index];
            let envelope = entry
                .envelope
                .take()
                .expect("next_ready returns a waiting event");
            match prepare_with_retry(&bridge, envelope, outbox).await? {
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
            Some(result) = replies.join_next_with_id(), if !replies.is_empty() => {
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
                    envelope: Some(envelope),
                    reply: None,
                    acknowledgement,
                });
            }
            else => return Err(io::Error::other("QQ event source terminated unexpectedly")),
        }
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
