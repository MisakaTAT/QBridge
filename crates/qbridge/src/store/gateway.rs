//! Gateway 会话持久化。

use super::{Error, Store, database};
use qbridge_qq::{Session, gateway::SessionStore};
use rusqlite::{OptionalExtension, params};

impl Store {
    pub async fn gateway_session(&self, shard_id: u32) -> Result<Option<Session>, Error> {
        let shard_id = i64::from(shard_id);
        self.read(move |connection| {
            let mut statement = connection
                .prepare_cached(
                    "SELECT session_id, seq, intents, shard_count FROM gateway_session \
                     WHERE shard_id=?1",
                )
                .map_err(database)?;
            statement
                .query_row(params![shard_id], |row| {
                        let counter = |index| -> rusqlite::Result<u64> {
                            let value: i64 = row.get(index)?;
                            value
                                .try_into()
                                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
                        };
                        Ok(Session {
                            session_id: row.get(0)?,
                            seq: counter(1)?,
                            intents: counter(2)?,
                            shard_count: row.get::<_, std::num::NonZeroU32>(3)?.get(),
                        })
                    },
                )
                .optional()
                .map_err(database)
        })
        .await
    }

    pub async fn save_gateway_session(
        &self,
        shard_id: u32,
        session: &Session,
    ) -> Result<(), Error> {
        let shard_id = i64::from(shard_id);
        let session_id = session.session_id.clone();
        let counter = |value| {
            i64::try_from(value)
                .map_err(|error: std::num::TryFromIntError| Error::Database(error.to_string()))
        };
        let seq = counter(session.seq)?;
        let intents = counter(session.intents)?;
        let shard_count = i64::from(session.shard_count.max(1));
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO gateway_session(shard_id, session_id, seq, intents, shard_count) \
                     VALUES(?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(shard_id) DO UPDATE SET \
                     session_id=excluded.session_id, seq=excluded.seq, intents=excluded.intents, \
                     shard_count=excluded.shard_count",
                    params![shard_id, session_id, seq, intents, shard_count],
                )
                .map_err(database)?;
            Ok(())
        })
        .await
    }

    pub async fn clear_gateway_session(&self, shard_id: u32) -> Result<(), Error> {
        let shard_id = i64::from(shard_id);
        self.call(move |connection| {
            connection
                .execute(
                    "DELETE FROM gateway_session WHERE shard_id=?1",
                    params![shard_id],
                )
                .map_err(database)?;
            Ok(())
        })
        .await
    }
}

#[async_trait::async_trait]
impl SessionStore for Store {
    async fn load(&self, shard_id: u32) -> Result<Option<Session>, qbridge_qq::Error> {
        self.gateway_session(shard_id).await.map_err(|error| {
            qbridge_qq::Error::decode(format!("cannot load Gateway session: {error}"))
        })
    }

    async fn save(&self, shard_id: u32, session: &Session) -> Result<(), qbridge_qq::Error> {
        self.save_gateway_session(shard_id, session)
            .await
            .map_err(|error| {
                qbridge_qq::Error::decode(format!("cannot save Gateway session: {error}"))
            })
    }

    async fn clear(&self, shard_id: u32) -> Result<(), qbridge_qq::Error> {
        self.clear_gateway_session(shard_id).await.map_err(|error| {
            qbridge_qq::Error::decode(format!("cannot clear Gateway session: {error}"))
        })
    }
}
