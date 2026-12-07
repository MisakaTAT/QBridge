use super::{Error, MessageTransaction, Store, database};
use qbridge_ob11::{Event, MessageFormat};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;
use tokio::sync::watch;

pub(crate) const WEBSOCKET: &str = "ws";

#[derive(Clone)]
pub(crate) struct Outbox {
    pub(crate) store: Store,
    pub(crate) format: MessageFormat,
    pub(crate) destinations: Arc<[String]>,
    pub(crate) changed: watch::Sender<()>,
}

impl MessageTransaction<'_> {
    pub(crate) fn enqueue_delivery(
        &self,
        outbox: &Outbox,
        id: i32,
        event: &Event,
    ) -> Result<(), Error> {
        if outbox.destinations.is_empty() {
            return Ok(());
        }
        let payload = serde_json::to_string(&event.to_value(outbox.format))?;
        self.transaction
            .execute(
                "INSERT INTO message_delivery(message_id, payload) VALUES(?1, ?2)",
                params![id, payload],
            )
            .map_err(database)?;
        let mut insert = self
            .transaction
            .prepare_cached(
                "INSERT INTO message_destination(destination, message_id) VALUES(?1, ?2)",
            )
            .map_err(database)?;
        for destination in outbox.destinations.iter() {
            insert.execute(params![destination, id]).map_err(database)?;
        }
        Ok(())
    }
}

impl Outbox {
    pub(crate) async fn next(&self, destination: String) -> Result<Option<(i32, String)>, Error> {
        self.store.call(move |db| {
            db.prepare_cached(
                "SELECT message_id, payload FROM message_destination JOIN message_delivery USING(message_id)
                 WHERE destination=?1 ORDER BY message_id LIMIT 1",
            ).map_err(database)?.query_row([destination], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional().map_err(database)
        }).await
    }

    pub(crate) async fn complete(&self, destination: String, id: i32) -> Result<(), Error> {
        self.store
            .call(move |db| {
                let transaction = db.transaction().map_err(database)?;
                transaction
                    .execute(
                        "DELETE FROM message_destination WHERE destination=?1 AND message_id=?2",
                        params![destination, id],
                    )
                    .map_err(database)?;
                transaction
                    .execute(
                        "DELETE FROM message_delivery WHERE message_id=?1 AND NOT EXISTS
                    (SELECT 1 FROM message_destination WHERE message_id=?1)",
                        [id],
                    )
                    .map_err(database)?;
                transaction.commit().map_err(database)
            })
            .await
    }
}
