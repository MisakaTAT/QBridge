//! 保存 QQ Webhook 事件，供桥接服务在重启后继续处理。
//!
//! 待处理记录保留事件正文。处理完成后清除正文，并保留事件 ID 以识别 QQ 的重复推送。

use super::{Error, Store, database};
use bytes::Bytes;
use qbridge_qq::{
    Envelope,
    webhook::{DEDUP_TTL, WebhookInbox},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::sync::Arc;
use tokio::sync::watch;

fn dedup_seconds() -> i64 {
    i64::try_from(DEDUP_TTL.as_secs()).unwrap_or(i64::MAX)
}

pub(crate) struct Inbox {
    store: Store,
    capacity: usize,
    changed: watch::Sender<()>,
}

impl Inbox {
    pub(crate) fn new(store: Store, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            store,
            capacity: capacity.max(1),
            changed: watch::channel(()).0,
        })
    }

    pub(crate) fn reader(self: &Arc<Self>) -> InboxReader {
        InboxReader {
            inbox: self.clone(),
            changed: self.changed.subscribe(),
            cursor: 0,
        }
    }
}

#[async_trait::async_trait]
impl WebhookInbox for Inbox {
    async fn enqueue(&self, event_id: Option<String>, body: Bytes) -> Result<(), String> {
        let capacity = self.capacity;
        let changed = self.changed.clone();
        let now = self.store.now();
        self.store
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                if let Some(id) = &event_id {
                    let existing = transaction
                        .query_row(
                            "SELECT dedup_until FROM webhook_inbox WHERE event_id=?1",
                            [id],
                            |row| row.get::<_, Option<i64>>(0),
                        )
                        .optional()
                        .map_err(database)?;
                    match existing {
                        Some(None) => return Ok(()),
                        Some(Some(until)) if until >= now => return Ok(()),
                        Some(_) => {
                            transaction
                                .execute("DELETE FROM webhook_inbox WHERE event_id=?1", [id])
                                .map_err(database)?;
                        }
                        None => {}
                    }
                }
                let pending: i64 = transaction
                    .query_row(
                        "SELECT count(*) FROM webhook_inbox WHERE payload IS NOT NULL",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(database)?;
                if pending >= i64::try_from(capacity).unwrap_or(i64::MAX) {
                    return Err(Error::InboxFull);
                }
                transaction
                    .execute(
                        "INSERT INTO webhook_inbox(event_id,payload) VALUES(?1,?2)",
                        params![event_id, body.as_ref()],
                    )
                    .map_err(database)?;
                transaction.commit().map_err(database)?;
                changed.send_replace(());
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())
    }
}

/// `cursor` 只记录本次运行已读取的位置。只有调用 `complete` 才会将事件标记为已处理，
/// 因此重启后仍能读到上次已读取但尚未完成的事件。
pub(crate) struct InboxReader {
    inbox: Arc<Inbox>,
    changed: watch::Receiver<()>,
    cursor: i64,
}

impl InboxReader {
    pub(crate) async fn next(&mut self) -> Result<(Envelope, i64), Error> {
        loop {
            let _ = self.changed.borrow_and_update();
            let cursor = self.cursor;
            let next = self.inbox.store.read(move |connection| {
                connection.query_row(
                    "SELECT id, payload FROM webhook_inbox WHERE id>?1 AND payload IS NOT NULL ORDER BY id LIMIT 1",
                    [cursor],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
                ).optional().map_err(database)
            }).await?;
            if let Some((id, payload)) = next {
                match serde_json::from_slice(&payload)
                    .ok()
                    .and_then(Envelope::from_json)
                {
                    Some(event) => {
                        self.cursor = id;
                        return Ok((event, id));
                    }
                    None => {
                        tracing::error!(
                            inbox_id = id,
                            "invalid webhook inbox record; discarding poison row"
                        );
                        self.complete(id).await?;
                        self.cursor = id;
                        continue;
                    }
                }
            }
            self.changed
                .changed()
                .await
                .map_err(|_| Error::Database("webhook inbox closed".into()))?;
        }
    }

    pub(crate) async fn complete(&self, id: i64) -> Result<(), Error> {
        let until = self.inbox.store.now().saturating_add(dedup_seconds());
        self.inbox
            .store
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let deleted = transaction
                    .execute(
                        "DELETE FROM webhook_inbox WHERE id=?1 AND event_id IS NULL",
                        params![id],
                    )
                    .map_err(database)?;
                if deleted == 0 {
                    transaction
                        .execute(
                            "UPDATE webhook_inbox SET payload=NULL,dedup_until=?2 WHERE id=?1",
                            params![id, until],
                        )
                        .map_err(database)?;
                }
                transaction.commit().map_err(database)?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[tokio::test]
    async fn capacity_deduplication_and_replay_use_committed_records() {
        let store = Store::open(Path::new(":memory:"), "app").unwrap();
        let inbox = Inbox::new(store.clone(), 1);
        let body = Bytes::from_static(br#"{"t":"READY","id":"one","d":{}}"#);
        let first = Some("one".to_owned());
        let (left, right) = tokio::join!(
            inbox.enqueue(first.clone(), body.clone()),
            inbox.enqueue(first.clone(), body.clone()),
        );
        left.unwrap();
        right.unwrap();
        assert!(inbox.enqueue(None, body.clone()).await.is_err());
        let (_, id) = inbox.reader().next().await.unwrap();
        let mut reader = inbox.reader();
        assert_eq!(reader.next().await.unwrap().1, id);
        reader.complete(id).await.unwrap();
        inbox.enqueue(first.clone(), body.clone()).await.unwrap();
        inbox.enqueue(None, body.clone()).await.unwrap();
        let (_, next) = reader.next().await.unwrap();
        assert!(next > id);
        reader.complete(next).await.unwrap();
        store
            .clean_expired(store.now() + dedup_seconds() + 1)
            .await
            .unwrap();
        inbox.enqueue(first, body).await.unwrap();
        assert!(reader.next().await.unwrap().1 > next);
    }

    #[tokio::test]
    async fn discards_poison_rows_and_deletes_null_event_id_on_complete() {
        let store = Store::open(Path::new(":memory:"), "app").unwrap();
        let inbox = Inbox::new(store.clone(), 4);
        inbox
            .enqueue(None, Bytes::from_static(b"{not-valid-json"))
            .await
            .unwrap();
        inbox
            .enqueue(None, Bytes::from_static(br#"{"t":"READY","d":{}}"#))
            .await
            .unwrap();
        let mut reader = inbox.reader();
        let (event, id) = reader.next().await.unwrap();
        assert!(
            matches!(event.dispatch, qbridge_qq::Dispatch::Unknown { ref t, .. } if t == "READY")
        );
        reader.complete(id).await.unwrap();
        let remaining: i64 = store
            .read(|connection| {
                connection
                    .query_row("SELECT count(*) FROM webhook_inbox", [], |row| row.get(0))
                    .map_err(database)
            })
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
