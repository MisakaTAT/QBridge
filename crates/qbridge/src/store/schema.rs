//! 数据库结构与内容写入辅助。

use super::{Error, database};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::Value;

const SCHEMA_VERSION: i64 = 20261206;

pub(super) fn prepare(connection: &mut Connection) -> Result<(), Error> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(database)?;
    if version == 0 {
        initialize(connection)?;
    } else if version != SCHEMA_VERSION {
        return Err(Error::SchemaVersion(version));
    }
    connection
        .execute_batch(
            "CREATE INDEX IF NOT EXISTS message_reference ON message(reference)
              WHERE reference IS NOT NULL;
             CREATE INDEX IF NOT EXISTS image_url_dimensions_expiry
              ON image_url_dimensions(expires_at);
             CREATE INDEX IF NOT EXISTS image_url_md5_expiry
              ON image_url_md5(expires_at);
             CREATE INDEX IF NOT EXISTS media_image_url
              ON media_image_cache(url);
             CREATE INDEX IF NOT EXISTS private_image_file_info_expiry
              ON private_image_file_info(expires_at);
             CREATE INDEX IF NOT EXISTS group_image_file_info_expiry
              ON group_image_file_info(expires_at);
             CREATE TABLE IF NOT EXISTS message_delivery (
                message_id INTEGER PRIMARY KEY REFERENCES message(id) ON DELETE CASCADE,
                payload TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS message_destination (
                destination TEXT NOT NULL,
                message_id INTEGER NOT NULL REFERENCES message_delivery(message_id) ON DELETE CASCADE,
                PRIMARY KEY(destination, message_id)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS message_destination_message ON message_destination(message_id);",
        )
        .map_err(database)
}

fn initialize(connection: &mut Connection) -> Result<(), Error> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database)?;
    transaction
        .execute_batch(
            "CREATE TABLE meta (
                id INTEGER PRIMARY KEY CHECK(id=1),
                app_id TEXT NOT NULL UNIQUE
             );
             CREATE TABLE user_mapping (
                openid TEXT PRIMARY KEY NOT NULL,
                auto_id INTEGER,
                custom_id INTEGER,
                onebot_id INTEGER AS (COALESCE(custom_id, auto_id)) STORED NOT NULL UNIQUE,
                seen_private INTEGER NOT NULL DEFAULT 0 CHECK(seen_private IN (0,1)),
                CHECK(auto_id > 0),
                CHECK(custom_id > 0)
             );
             CREATE TABLE group_mapping (
                openid TEXT PRIMARY KEY NOT NULL,
                auto_id INTEGER,
                custom_id INTEGER,
                onebot_id INTEGER AS (COALESCE(custom_id, auto_id)) STORED NOT NULL UNIQUE,
                CHECK(auto_id > 0),
                CHECK(custom_id > 0)
             );
             CREATE INDEX user_auto_id ON user_mapping(auto_id);
             CREATE INDEX group_auto_id ON group_mapping(auto_id);
             CREATE TABLE private_profile_cache (
                app_id TEXT NOT NULL REFERENCES meta(app_id),
                user_openid TEXT NOT NULL REFERENCES user_mapping(openid),
                nickname TEXT,
                avatar_url TEXT,
                union_openid TEXT,
                is_bot INTEGER CHECK(is_bot IN (0,1)),
                allow_proactive_msg INTEGER CHECK(allow_proactive_msg IN (0,1)),
                updated_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                PRIMARY KEY(app_id, user_openid)
             );
             CREATE INDEX private_profile_expiry ON private_profile_cache(expires_at);
             CREATE TABLE group_profile_cache (
                app_id TEXT NOT NULL REFERENCES meta(app_id),
                group_openid TEXT NOT NULL REFERENCES group_mapping(openid),
                user_openid TEXT NOT NULL REFERENCES user_mapping(openid),
                nickname TEXT,
                card TEXT,
                role TEXT CHECK(role IN ('owner','admin','member')),
                join_time INTEGER,
                last_sent_time INTEGER,
                avatar_url TEXT,
                union_openid TEXT,
                is_bot INTEGER CHECK(is_bot IN (0,1)),
                updated_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                PRIMARY KEY(app_id, group_openid, user_openid)
             );
             CREATE TABLE message (
                id INTEGER PRIMARY KEY AUTOINCREMENT CHECK(id<=2147483647),
                type TEXT NOT NULL CHECK(type IN ('private','group')),
                user_openid TEXT REFERENCES user_mapping(openid),
                group_openid TEXT REFERENCES group_mapping(openid),
                official_id TEXT,
                source_type INTEGER NOT NULL CHECK(source_type IN (0,1,2)),
                created INTEGER NOT NULL,
                expires INTEGER NOT NULL,
                content TEXT,
                onebot_content TEXT,
                event_type TEXT,
                event_id TEXT,
                bot_mention_id TEXT,
                reference TEXT,
                next_seq INTEGER NOT NULL DEFAULT 1,
                CHECK((type='private' AND user_openid IS NOT NULL AND group_openid IS NULL)
                   OR (type='group' AND group_openid IS NOT NULL AND ((user_openid IS NOT NULL)=(source_type=0)))),
                CHECK((official_id IS NULL)=(source_type=2)),
                CHECK(source_type<>2 OR (reference IS NOT NULL AND reference<>'')),
                CHECK((source_type=0 AND content IS NOT NULL AND onebot_content IS NULL AND event_type IS NOT NULL)
                   OR (source_type IN (1,2) AND content IS NULL AND onebot_content IS NOT NULL
                       AND event_type IS NULL AND event_id IS NULL AND bot_mention_id IS NULL))
             );
             CREATE UNIQUE INDEX message_private_official ON message(user_openid, official_id) WHERE type='private';
             CREATE UNIQUE INDEX message_group_official ON message(group_openid, official_id) WHERE type='group';
             CREATE INDEX message_expiry ON message(expires);
             CREATE INDEX message_private_reply ON message(user_openid, created, id)
                WHERE type='private' AND source_type=0;
             CREATE INDEX message_group_reply ON message(group_openid, created, id)
                WHERE type='group' AND source_type=0;
             CREATE TABLE message_image (
                alias TEXT NOT NULL,
                message_id INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
                url TEXT NOT NULL,
                PRIMARY KEY(alias, message_id)
             ) WITHOUT ROWID;
             CREATE INDEX message_image_message ON message_image(message_id);
             CREATE TABLE image_url_dimensions (
                url TEXT PRIMARY KEY NOT NULL,
                width INTEGER NOT NULL CHECK(width>0),
                height INTEGER NOT NULL CHECK(height>0),
                expires_at INTEGER NOT NULL
             );
             CREATE TABLE image_url_md5 (
                url TEXT PRIMARY KEY NOT NULL,
                md5 TEXT NOT NULL,
                expires_at INTEGER NOT NULL
             );
             CREATE TABLE media_image_cache (
                image_id TEXT PRIMARY KEY NOT NULL,
                md5 TEXT,
                url TEXT NOT NULL,
                expires_at INTEGER NOT NULL
             );
             CREATE INDEX media_image_md5 ON media_image_cache(md5, expires_at);
             CREATE INDEX media_image_expiry ON media_image_cache(expires_at, image_id);
             CREATE TABLE private_image_file_info (
                md5 TEXT PRIMARY KEY NOT NULL,
                file_info TEXT NOT NULL,
                expires_at INTEGER
             );
             CREATE TABLE group_image_file_info (
                md5 TEXT PRIMARY KEY NOT NULL,
                file_info TEXT NOT NULL,
                expires_at INTEGER
             );
             CREATE TABLE gateway_session (
                shard_id INTEGER PRIMARY KEY CHECK(shard_id>=0),
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                intents INTEGER NOT NULL DEFAULT 0,
                shard_count INTEGER NOT NULL DEFAULT 1
             );",
        )
        .map_err(database)?;
    transaction
        .execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))
        .map_err(database)?;
    transaction.commit().map_err(database)
}

/// 本地消息 ID 必须能表示为 OneBot 的 int32。
pub(super) fn ensure_id_available(transaction: &rusqlite::Transaction<'_>) -> Result<(), Error> {
    let used: i64 = transaction
        .query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='message'), 0)",
            [],
            |row| row.get(0),
        )
        .map_err(database)?;
    if used >= i64::from(i32::MAX) {
        return Err(Error::IdExhausted);
    }
    Ok(())
}

pub(super) fn index_images(
    transaction: &Transaction<'_>,
    id: i32,
    segments: &Value,
) -> Result<(), Error> {
    let Some(segments) = segments.as_array() else {
        return Ok(());
    };
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(data) = segment.get("data").and_then(Value::as_object) else {
            continue;
        };
        let file = data.get("file").and_then(Value::as_str);
        let raw_url = data.get("url").and_then(Value::as_str);
        let Some(url) = raw_url
            .filter(|url| is_http(url))
            .or_else(|| file.filter(|url| is_http(url)))
        else {
            continue;
        };
        // 保留同一消息内第一个命中的图片段。
        let mut insert = transaction
            .prepare_cached(
                "INSERT INTO message_image(alias, message_id, url) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(alias, message_id) DO NOTHING",
            )
            .map_err(database)?;
        for alias in [file, raw_url.filter(|alias| Some(*alias) != file)]
            .into_iter()
            .flatten()
        {
            insert.execute(params![alias, id, url]).map_err(database)?;
        }
    }
    Ok(())
}

fn is_http(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_fresh_database_at_current_schema_version() {
        let mut connection = Connection::open_in_memory().unwrap();
        prepare(&mut connection).unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        prepare(&mut connection).unwrap();
    }

    #[test]
    fn adds_a_non_unique_reference_index_to_an_existing_database() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection).unwrap();
        prepare(&mut connection).unwrap();
        prepare(&mut connection).unwrap();
        let unique: bool = connection
            .query_row(
                r#"SELECT "unique" FROM pragma_index_list('message') WHERE name='message_reference'"#,
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!unique);
    }

    #[test]
    fn adds_image_cache_indexes_and_uses_them_in_query_plans() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection).unwrap();
        prepare(&mut connection).unwrap();
        prepare(&mut connection).unwrap();

        let queries = [
            (
                "DELETE FROM image_url_dimensions WHERE expires_at<=100",
                "image_url_dimensions_expiry",
            ),
            (
                "DELETE FROM image_url_md5 WHERE expires_at<=100",
                "image_url_md5_expiry",
            ),
            (
                "DELETE FROM private_image_file_info WHERE expires_at<=100",
                "private_image_file_info_expiry",
            ),
            (
                "DELETE FROM group_image_file_info WHERE expires_at<=100",
                "group_image_file_info_expiry",
            ),
            (
                "UPDATE media_image_cache SET expires_at=200 WHERE url='qqbot-media://x' AND expires_at<200",
                "media_image_url",
            ),
        ];

        for (sql, expected_index) in queries {
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let details: Vec<String> = statement
                .query_map([], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                details.iter().any(|detail| detail.contains(expected_index)),
                "query `{sql}` did not use index `{expected_index}`: {details:?}"
            );
        }
    }

    #[test]
    fn enforces_message_identity_and_body_shapes() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        prepare(&mut connection).unwrap();
        connection
            .execute_batch(
                "INSERT INTO user_mapping(openid, auto_id) VALUES ('U', 1);
             INSERT INTO group_mapping(openid, auto_id) VALUES ('G', 1);",
            )
            .unwrap();
        let insert = |kind, user, group, source, raw, segments, id| {
            connection.execute(
                "INSERT INTO message(type,user_openid,group_openid,source_type,content,onebot_content,
                                     event_type,official_id,created,expires,reference)
                 VALUES (?1,?2,?3,?4,?5,?6,CASE WHEN ?4=0 THEN 'EVENT' END,?7,0,1,'REFIDX')",
                params![kind, user, group, source, raw, segments, id],
            )
        };
        let text = Some(r#"[{"type":"text","data":{"text":"hi"}}]"#);
        let valid = [
            ("private", Some("U"), None, 0, Some("{}"), None, Some("IN")),
            (
                "group",
                Some("U"),
                Some("G"),
                0,
                Some("{}"),
                None,
                Some("IN"),
            ),
            ("private", Some("U"), None, 1, None, text, Some("OUT")),
            ("group", None, Some("G"), 1, None, text, Some("OUT")),
            ("private", Some("U"), None, 2, None, text, None),
            ("group", None, Some("G"), 2, None, text, None),
        ];
        for (kind, user, group, source, raw, segments, id) in valid {
            insert(kind, user, group, source, raw, segments, id).unwrap();
            if id.is_some() {
                assert!(insert(kind, user, group, source, raw, segments, id).is_err());
            }
        }
        let invalid = [
            (
                "group",
                None,
                Some("G"),
                0,
                Some("{}"),
                None,
                Some("INVALID"),
            ),
            (
                "group",
                Some("U"),
                Some("G"),
                1,
                None,
                text,
                Some("INVALID"),
            ),
            (
                "private",
                Some("U"),
                Some("G"),
                0,
                Some("{}"),
                None,
                Some("INVALID"),
            ),
            ("private", None, None, 0, Some("{}"), None, Some("INVALID")),
            (
                "private",
                Some("U"),
                None,
                0,
                Some("{}"),
                text,
                Some("INVALID"),
            ),
            ("private", Some("U"), None, 1, None, None, Some("INVALID")),
            ("private", Some("U"), None, 1, None, text, None),
            ("group", Some("U"), Some("G"), 2, None, text, None),
            ("group", None, Some("G"), 2, None, text, Some("INVALID")),
            ("group", None, Some("G"), 3, None, text, None),
        ];
        for (kind, user, group, source, raw, segments, id) in invalid {
            let error = insert(kind, user, group, source, raw, segments, id).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            );
        }
    }

    #[test]
    fn rejects_mismatched_schema_versions() {
        for unsupported in [
            1_i64,
            3,
            4,
            20261203,
            20261204,
            20261205,
            SCHEMA_VERSION + 1,
        ] {
            let mut connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(&format!("PRAGMA user_version={unsupported};"))
                .unwrap();
            assert!(matches!(
                prepare(&mut connection),
                Err(Error::SchemaVersion(version)) if version == unsupported
            ));
        }
    }
}
