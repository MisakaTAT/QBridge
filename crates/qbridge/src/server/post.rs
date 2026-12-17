//! 每个 HTTP POST 上报地址独立发送事件。每处理完一批数据库中的消息，
//! 就检查内存队列并发送一条等待中的事件，避免通知和心跳因消息积压而长期等待。
//! 首次发送失败后最多重试 3 次，消息过期后不再重试。

use super::{Hub, OUTBOX_BATCH, OUTBOX_POLL, PostTargetConfig};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha1::Sha1;
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MAX_ATTEMPTS: usize = 4;
const INTERLEAVE_EVERY: usize = 2;
const INTERLEAVE_INTERVAL: Duration = Duration::from_secs(2);

pub struct Delivery {
    pub text: Arc<str>,
    pub value: Arc<Value>,
}

pub fn spawn(
    hub: &Arc<Hub>,
    config: PostTargetConfig,
    mut receiver: mpsc::Receiver<Delivery>,
    index: usize,
) {
    let weak = Arc::downgrade(hub);
    let cancel = hub.cancellation();
    let outbox = hub.outbox().cloned();
    let destination = outbox
        .as_ref()
        .and_then(|outbox| outbox.destination(index).map(str::to_owned));
    let mut changed = destination
        .as_ref()
        .and_then(|_| outbox.as_ref().map(|outbox| outbox.subscribe()));
    hub.spawn_background(async move {
        loop {
            if cancel.is_cancelled() {
                break;
            }
            if let Some(changed) = changed.as_mut() {
                let _ = changed.borrow_and_update();
            }
            let mut retry_poll = false;
            let pending = if let (Some(outbox), Some(destination)) = (&outbox, &destination) {
                match outbox.pending(destination.clone(), OUTBOX_BATCH).await {
                    Ok(pending) => pending,
                    Err(error) => {
                        retry_poll = true;
                        tracing::warn!(target = index, reason = %error, "could not read POST message outbox");
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            if pending.is_empty() {
                let delivery = tokio::select! {
                    _ = cancel.cancelled() => break,
                    delivery = receiver.recv() => {
                        let Some(delivery) = delivery else { break };
                        delivery
                    }
                    () = async {
                        let changed = changed.as_mut().expect("outbox watch receiver");
                        let _ = changed.changed().await;
                    }, if changed.is_some() => continue,
                    _ = tokio::time::sleep(OUTBOX_POLL), if retry_poll => continue,
                };
                let Some(hub) = weak.upgrade() else { break };
                send_memory(&hub, &config, &delivery, index).await;
                continue;
            }

            let Some(hub) = weak.upgrade() else { break };
            let Some((outbox, destination)) = outbox.as_ref().zip(destination.as_ref()) else { break };
            let mut completed = Vec::with_capacity(pending.len());
            let mut since_flush = Instant::now();
            let mut since_memory = Instant::now();
            let mut sent_since_memory = 0usize;
            for item in pending {
                if cancel.is_cancelled() {
                    break;
                }
                let value = match serde_json::from_str(&item.payload) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::error!(message_id = item.id, reason = %error, "invalid POST message outbox record");
                        completed.push(item.id);
                        continue;
                    }
                };
                let delivery = Delivery { text: item.payload.into(), value: Arc::new(value) };
                let Ok(operation) = send_with_retry(
                    &hub,
                    &config,
                    &delivery,
                    index,
                    Some((item.expires, outbox.as_ref())),
                )
                .await
                else {
                    break;
                };
                completed.push(item.id);
                sent_since_memory += 1;
                if let Some(operation) = operation {
                    if !complete(outbox.as_ref(), destination, &mut completed, &cancel).await {
                        return;
                    }
                    since_flush = Instant::now();
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        () = hub.quick_operation(&delivery.value, &operation) => {}
                    }
                } else if since_flush.elapsed() >= INTERLEAVE_INTERVAL {
                    if !complete(outbox.as_ref(), destination, &mut completed, &cancel).await {
                        return;
                    }
                    since_flush = Instant::now();
                }
                if !cancel.is_cancelled()
                    && (sent_since_memory >= INTERLEAVE_EVERY
                        || since_memory.elapsed() >= INTERLEAVE_INTERVAL)
                {
                    sent_since_memory = 0;
                    if let Ok(delivery) = receiver.try_recv() {
                        send_memory(&hub, &config, &delivery, index).await;
                    }
                    since_memory = Instant::now();
                }
            }
            if !complete(outbox.as_ref(), destination, &mut completed, &cancel).await {
                break;
            }
            if !cancel.is_cancelled()
                && sent_since_memory > 0
                && let Ok(delivery) = receiver.try_recv()
            {
                send_memory(&hub, &config, &delivery, index).await;
            }
        }
    });
}

async fn send_memory(hub: &Arc<Hub>, config: &PostTargetConfig, delivery: &Delivery, index: usize) {
    if let Ok(Some(operation)) = send_with_retry(hub, config, delivery, index, None).await {
        let cancel = hub.cancellation();
        tokio::select! {
            _ = cancel.cancelled() => {}
            () = hub.quick_operation(&delivery.value, &operation) => {}
        }
    }
}

async fn complete(
    outbox: &dyn crate::infra::OutboxStore,
    destination: &str,
    completed: &mut Vec<i32>,
    cancel: &tokio_util::sync::CancellationToken,
) -> bool {
    while !completed.is_empty() {
        match outbox.complete(destination.to_owned(), completed).await {
            Ok(()) => completed.clear(),
            Err(error) => {
                tracing::warn!(reason = %error, "could not complete POST message delivery");
                tokio::select! {
                    _ = cancel.cancelled() => return false,
                    _ = tokio::time::sleep(OUTBOX_POLL) => {}
                }
            }
        }
    }
    true
}

async fn send_with_retry(
    hub: &Hub,
    config: &PostTargetConfig,
    delivery: &Delivery,
    index: usize,
    expires: Option<(i64, &dyn crate::infra::OutboxStore)>,
) -> Result<Option<Value>, ()> {
    let cancel = hub.cancellation();
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            let delay = Duration::from_secs(1 << (attempt - 1));
            tokio::select! {
                _ = cancel.cancelled() => return Err(()),
                _ = tokio::time::sleep(delay) => {}
            }
        }
        if let Some((until, outbox)) = expires
            && until <= outbox.now()
        {
            tracing::debug!(
                target = index,
                expires = until,
                "skipping expired POST message delivery"
            );
            return Ok(None);
        }
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(()),
            result = deliver(hub, config, delivery) => result,
        };
        match result {
            Ok(value) => return Ok(value),
            Err(reason) if attempt + 1 == MAX_ATTEMPTS => {
                hub.post_targets[index]
                    .exhausted
                    .fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    target = index,
                    attempts = MAX_ATTEMPTS,
                    reason,
                    "HTTP POST delivery failed and was dropped"
                );
            }
            Err(reason) => tracing::debug!(
                target = index,
                attempt = attempt + 1,
                reason,
                "HTTP POST delivery attempt failed"
            ),
        }
    }
    Ok(None)
}

async fn deliver(
    hub: &Hub,
    config: &PostTargetConfig,
    delivery: &Delivery,
) -> Result<Option<Value>, String> {
    let mut request = hub
        .post_client
        .post(config.url.clone())
        .header("Content-Type", "application/json")
        .header("X-Self-ID", hub.self_id())
        .timeout(config.timeout)
        .body(delivery.text.as_bytes().to_vec());
    if let Some(secret) = &config.secret {
        let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
            .map_err(|error| format!("invalid signature key: {error}"))?;
        mac.update(delivery.text.as_bytes());
        let signature = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        request = request.header("X-Signature", format!("sha1={signature}"));
    }
    let response = request
        .send()
        .await
        .map_err(qbridge_qq::diagnostics::http)?;
    if !response.status().is_success() {
        return Err(format!(
            "HTTP POST returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(qbridge_qq::diagnostics::http)?
    {
        if body.len() + chunk.len() > hub.max_body_bytes() {
            tracing::warn!(
                "HTTP POST response exceeded the size limit; ignoring its quick operation"
            );
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    if body.is_empty() {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            tracing::debug!(
                reason = %qbridge_qq::redact::text(&error.to_string()),
                "HTTP POST response was not JSON; no quick operation"
            );
            Ok(None)
        }
    }
}
