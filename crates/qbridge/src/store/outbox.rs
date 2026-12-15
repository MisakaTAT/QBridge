use super::{Error, MessageTransaction, Store, database};
use crate::infra::{Backlog, OutboxStore, PendingDelivery, WEBSOCKET_OUTBOX};
use qbridge_ob11::{Event, MessageFormat};
use rusqlite::params;
use sha1::{Digest, Sha1};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct Outbox {
    store: Store,
    format: MessageFormat,
    post_destinations: Arc<[String]>,
    websocket: bool,
    changed: watch::Sender<()>,
}

impl Outbox {
    #[cfg(test)]
    pub(crate) fn new(store: Store, format: MessageFormat, destinations: Vec<String>) -> Self {
        let mut post_destinations = Vec::with_capacity(destinations.len());
        let mut websocket = false;
        for destination in destinations {
            if destination == WEBSOCKET_OUTBOX {
                websocket = true;
            } else {
                post_destinations.push(destination);
            }
        }
        Self {
            store,
            format,
            post_destinations: post_destinations.into(),
            websocket,
            changed: watch::channel(()).0,
        }
    }

    pub(crate) fn for_delivery<'a>(
        store: Store,
        format: MessageFormat,
        targets: impl Iterator<Item = &'a url::Url>,
        websocket: bool,
    ) -> Option<Self> {
        let mut post_destinations = Vec::new();
        for url in targets {
            let digest = format!("post:{:x}:", Sha1::digest(url.as_str()));
            let number = post_destinations
                .iter()
                .filter(|key: &&String| key.starts_with(&digest))
                .count();
            post_destinations.push(format!("{digest}{number}"));
        }
        (!post_destinations.is_empty() || websocket).then(|| Self {
            store,
            format,
            post_destinations: post_destinations.into(),
            websocket,
            changed: watch::channel(()).0,
        })
    }
}

impl MessageTransaction<'_> {
    pub(crate) fn enqueue_delivery(
        &self,
        outbox: &Outbox,
        id: i32,
        event: &Event,
    ) -> Result<(), Error> {
        if outbox.post_destinations.is_empty() && !outbox.websocket {
            return Ok(());
        }
        let payload = serde_json::to_string(&event.to_value(outbox.format))?;
        self.transaction
            .execute(
                "INSERT INTO message_delivery(message_id, payload, enqueued_at) VALUES(?1, ?2, ?3)",
                params![id, payload, self.now],
            )
            .map_err(database)?;
        let mut insert = self
            .transaction
            .prepare_cached(
                "INSERT INTO message_destination(destination, message_id) VALUES(?1, ?2)",
            )
            .map_err(database)?;
        for destination in outbox.post_destinations.iter() {
            insert.execute(params![destination, id]).map_err(database)?;
        }
        if outbox.websocket {
            insert
                .execute(params![WEBSOCKET_OUTBOX, id])
                .map_err(database)?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl OutboxStore for Outbox {
    fn now(&self) -> i64 {
        self.store.now()
    }

    fn notify(&self) {
        self.changed.send_replace(());
    }

    fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    fn destination(&self, index: usize) -> Option<&str> {
        self.post_destinations.get(index).map(String::as_str)
    }

    async fn pending(
        &self,
        destination: String,
        limit: usize,
    ) -> Result<Vec<PendingDelivery>, String> {
        let now = self.store.now();
        self.store.read(move |db| {
            let mut select = db.prepare_cached(
                "SELECT message_id, payload, expires FROM message_destination JOIN message_delivery USING(message_id)
                 JOIN message ON message.id=message_id
                 WHERE destination=?1 AND expires>?2 ORDER BY message_id LIMIT ?3",
            ).map_err(database)?;
            select.query_map(params![destination, now, i64::try_from(limit).unwrap_or(i64::MAX)], |row| Ok(PendingDelivery {
                id: row.get(0)?, payload: row.get(1)?, expires: row.get(2)?,
            }))
                .map_err(database)?.collect::<Result<_, _>>().map_err(database)
        }).await.map_err(|error| error.to_string())
    }

    /// 按目标统计尚未完成且未过期的消息。发送中的消息仍在统计范围内，
    /// 等待时间从首次加入上报队列时算起，不因重试而重置。
    async fn backlogs(&self) -> Result<HashMap<String, Backlog>, String> {
        let now = self.store.now();
        self.store
            .read(move |db| {
                let mut select = db
                    .prepare_cached(
                        "SELECT destination, count(*), min(coalesce(enqueued_at, created))
                 FROM message_destination JOIN message_delivery USING(message_id)
                 JOIN message ON message.id=message_id WHERE expires>?1 GROUP BY destination",
                    )
                    .map_err(database)?;
                select
                    .query_map([now], |row| {
                        let oldest = row.get::<_, i64>(2)?;
                        Ok((
                            row.get(0)?,
                            Backlog {
                                pending: row.get::<_, i64>(1)? as u64,
                                oldest_wait_secs: now.saturating_sub(oldest).max(0) as u64,
                            },
                        ))
                    })
                    .map_err(database)?
                    .collect::<Result<_, _>>()
                    .map_err(database)
            })
            .await
            .map_err(|error| error.to_string())
    }

    async fn complete(&self, destination: String, ids: &[i32]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let ids = ids.to_vec();
        self.store
            .call(move |db| {
                let transaction = db.transaction().map_err(database)?;
                {
                    let mut finish_destination = transaction.prepare_cached(
                        "DELETE FROM message_destination WHERE destination=?1 AND message_id=?2",
                    ).map_err(database)?;
                    let mut finish_message = transaction
                        .prepare_cached(
                            "DELETE FROM message_delivery WHERE message_id=?1 AND NOT EXISTS
                    (SELECT 1 FROM message_destination WHERE message_id=?1)",
                        )
                        .map_err(database)?;
                    for id in ids {
                        finish_destination
                            .execute(params![destination, id])
                            .map_err(database)?;
                        finish_message.execute([id]).map_err(database)?;
                    }
                }
                transaction.commit().map_err(database)
            })
            .await
            .map_err(|error| error.to_string())
    }
}
