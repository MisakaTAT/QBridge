//! 数据库结构、自动迁移与内容写入辅助。

use super::{Error, database};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// 正式版自动迁移基线结构版本（v0.1.0）。早于该版本的旧 Beta 数据库不支持自动迁移。
const BASELINE_SCHEMA_VERSION: i64 = 20261206;

/// 当前程序支持的最新结构版本。
#[cfg(test)]
const SCHEMA_VERSION: i64 = latest_schema_version(MIGRATIONS);

/// 单步有序数据库迁移定义。
#[derive(Clone, Copy)]
struct Migration {
    from_version: i64,
    to_version: i64,
    /// SQLite 表重建需要在事务外临时关闭外键检查，提交前通过 `PRAGMA foreign_key_check` 校验完整性。
    disable_foreign_keys: bool,
    apply: fn(&Transaction<'_>) -> Result<(), Error>,
}

/// 从 `BASELINE_SCHEMA_VERSION` 起的有序迁移表。
/// 新增结构变更时在此追加一步，并保证 `from_version` 衔接上一步的 `to_version` 且严格递增。
const MIGRATIONS: &[Migration] = &[Migration {
    from_version: BASELINE_SCHEMA_VERSION,
    to_version: 20261212,
    disable_foreign_keys: false,
    apply: |transaction| {
        transaction.execute_batch(
            "CREATE TABLE webhook_inbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT UNIQUE,
                payload BLOB,
                dedup_until INTEGER,
                CHECK ((payload IS NULL) = (dedup_until IS NOT NULL))
             );
             CREATE INDEX webhook_pending ON webhook_inbox(id) WHERE payload IS NOT NULL;
             CREATE INDEX webhook_dedup ON webhook_inbox(dedup_until) WHERE dedup_until IS NOT NULL;
             CREATE TABLE identity_policy (
                id INTEGER PRIMARY KEY CHECK(id=1),
                mode TEXT NOT NULL,
                salt TEXT NOT NULL,
                bits INTEGER NOT NULL
             );
             ALTER TABLE message_delivery ADD COLUMN enqueued_at INTEGER;
             UPDATE message_delivery SET enqueued_at=(SELECT created FROM message WHERE id=message_id);",
        ).map_err(database)
    },
}];

const BASELINE_20261206_PATCH: &str =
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
 CREATE INDEX IF NOT EXISTS message_destination_message ON message_destination(message_id);";

const fn latest_schema_version(migrations: &[Migration]) -> i64 {
    if migrations.is_empty() {
        BASELINE_SCHEMA_VERSION
    } else {
        migrations[migrations.len() - 1].to_version
    }
}

/// 准备数据库结构：新建库执行初始化并运行全部迁移；已有库在校验 `app_id` 后按需备份并自动迁移。
pub(super) fn prepare(
    connection: &mut Connection,
    db_path: Option<&Path>,
    app_id: Option<&str>,
) -> Result<(), Error> {
    prepare_with_migrations(connection, db_path, app_id, MIGRATIONS)
}

fn prepare_with_migrations(
    connection: &mut Connection,
    db_path: Option<&Path>,
    app_id: Option<&str>,
    migrations: &[Migration],
) -> Result<(), Error> {
    let target_version = latest_schema_version(migrations);
    let version = read_user_version(connection)?;

    if version == 0 {
        initialize(connection)?;
        apply_migrations(
            connection,
            BASELINE_SCHEMA_VERSION,
            target_version,
            migrations,
        )?;
        return Ok(());
    }

    if version < BASELINE_SCHEMA_VERSION {
        return Err(Error::SchemaVersion(version));
    }
    if version > target_version {
        return Err(Error::SchemaVersionTooNew {
            found: version,
            supported: target_version,
        });
    }

    // 对已有库先校验 app_id，避免拿错配置时改动其他应用的数据库。
    if let Some(expected_app_id) = app_id {
        verify_existing_app_id(connection, expected_app_id)?;
    }

    if version == target_version {
        if version == BASELINE_SCHEMA_VERSION {
            ensure_baseline_20261206(connection)?;
        }
        return Ok(());
    }

    let plan = plan_migrations(version, target_version, migrations)?;
    if let Some(path) = db_path.filter(|path| is_backupable_file(path)) {
        let backup = backup_before_migration(connection, path, version)?;
        tracing::info!(
            from = version,
            to = target_version,
            backup = %backup.display(),
            "created pre-migration database backup"
        );
    }

    if version == BASELINE_SCHEMA_VERSION {
        ensure_baseline_20261206(connection)?;
    }

    tracing::info!(
        from = version,
        to = target_version,
        steps = plan.len(),
        "migrating database schema"
    );
    for migration in plan {
        run_migration(connection, migration)?;
    }
    tracing::info!(
        from = version,
        to = target_version,
        "database schema migration completed"
    );
    Ok(())
}

fn read_user_version(connection: &Connection) -> Result<i64, Error> {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(database)
}

fn verify_existing_app_id(connection: &Connection, expected_app_id: &str) -> Result<(), Error> {
    let stored: Option<String> = connection
        .query_row("SELECT app_id FROM meta WHERE id=1", [], |row| row.get(0))
        .optional()
        .map_err(database)?;
    if let Some(stored) = stored
        && stored != expected_app_id
    {
        return Err(Error::AppMismatch);
    }
    Ok(())
}

fn ensure_baseline_20261206(connection: &mut Connection) -> Result<(), Error> {
    let existing: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE (type='index' AND name IN (
                 'message_reference',
                 'image_url_dimensions_expiry',
                 'image_url_md5_expiry',
                 'media_image_url',
                 'private_image_file_info_expiry',
                 'group_image_file_info_expiry',
                 'message_destination_message'
             )) OR (type='table' AND name IN (
                 'message_delivery',
                 'message_destination'
             ))",
            [],
            |row| row.get(0),
        )
        .map_err(database)?;
    if existing == 9 {
        return Ok(());
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database)?;
    transaction
        .execute_batch(BASELINE_20261206_PATCH)
        .map_err(database)?;
    transaction.commit().map_err(database)
}

fn plan_migrations(
    from_version: i64,
    target_version: i64,
    migrations: &[Migration],
) -> Result<Vec<&Migration>, Error> {
    let mut plan = Vec::new();
    let mut current = from_version;
    while current < target_version {
        let Some(next) = migrations.iter().find(|step| step.from_version == current) else {
            return Err(Error::MigrationPathMissing {
                from: current,
                target: target_version,
            });
        };
        if next.to_version <= current || next.to_version > target_version {
            return Err(Error::MigrationPathMissing {
                from: current,
                target: target_version,
            });
        }
        plan.push(next);
        current = next.to_version;
    }
    Ok(plan)
}

fn apply_migrations(
    connection: &mut Connection,
    from_version: i64,
    target_version: i64,
    migrations: &[Migration],
) -> Result<(), Error> {
    if from_version == target_version {
        return Ok(());
    }
    let plan = plan_migrations(from_version, target_version, migrations)?;
    for migration in plan {
        run_migration(connection, migration)?;
    }
    Ok(())
}

fn run_migration(connection: &mut Connection, migration: &Migration) -> Result<(), Error> {
    if migration.disable_foreign_keys {
        connection
            .execute_batch("PRAGMA foreign_keys=OFF;")
            .map_err(database)?;
    }
    let result = apply_migration_transaction(connection, migration);
    if migration.disable_foreign_keys {
        let restore = connection
            .execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(database);
        if result.is_ok() {
            restore?;
        }
    }
    result
}

fn apply_migration_transaction(
    connection: &mut Connection,
    migration: &Migration,
) -> Result<(), Error> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database)?;
    (migration.apply)(&transaction)?;
    if migration.disable_foreign_keys {
        check_foreign_keys(&transaction)?;
    }
    transaction
        .execute_batch(&format!("PRAGMA user_version={};", migration.to_version))
        .map_err(database)?;
    transaction.commit().map_err(database)
}

fn check_foreign_keys(transaction: &Transaction<'_>) -> Result<(), Error> {
    let violation: Option<(String, Option<i64>, String)> = transaction
        .query_row("PRAGMA foreign_key_check", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(database)?;
    if let Some((table, rowid, parent)) = violation {
        return Err(Error::Database(format!(
            "foreign key check failed after migration on table {table} (rowid {rowid:?} -> {parent})"
        )));
    }
    Ok(())
}

fn is_backupable_file(path: &Path) -> bool {
    path != Path::new(":memory:") && !path.as_os_str().is_empty() && path.is_file()
}

fn backup_before_migration(
    connection: &Connection,
    db_path: &Path,
    from_version: i64,
) -> Result<PathBuf, Error> {
    let target = next_backup_path(db_path, from_version)?;
    let target_str = target.to_str().ok_or_else(|| {
        Error::Database("database backup path contains non-UTF-8 characters".into())
    })?;
    connection
        .execute("VACUUM INTO ?1", params![target_str])
        .map_err(database)?;
    Ok(target)
}

fn next_backup_path(db_path: &Path, from_version: i64) -> Result<PathBuf, Error> {
    let file_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Database("invalid database file path for backup".into()))?;
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let base = format!("{file_name}.bak-{from_version}");
    let candidate = parent.join(&base);
    if !candidate.exists() {
        return Ok(candidate);
    }
    for suffix in 1_u32..=1000 {
        let candidate = parent.join(format!("{base}.{suffix}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(Error::Database(format!(
        "too many existing migration backups for schema version {from_version}"
    )))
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
        .execute_batch(BASELINE_20261206_PATCH)
        .map_err(database)?;
    transaction
        .execute_batch(&format!("PRAGMA user_version={BASELINE_SCHEMA_VERSION};"))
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

    fn temp_db_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qbridge.sqlite");
        (dir, path)
    }

    #[test]
    fn migrations_table_is_contiguous_and_monotonic() {
        let mut expected = BASELINE_SCHEMA_VERSION;
        for migration in MIGRATIONS {
            assert_eq!(migration.from_version, expected);
            assert!(migration.to_version > migration.from_version);
            expected = migration.to_version;
        }
        assert_eq!(SCHEMA_VERSION, expected);
    }

    #[test]
    fn initializes_fresh_database_at_current_schema_version() {
        let mut connection = Connection::open_in_memory().unwrap();
        prepare(&mut connection, None, None).unwrap();
        assert_eq!(read_user_version(&connection).unwrap(), SCHEMA_VERSION);
        prepare(&mut connection, None, None).unwrap();
    }

    #[test]
    fn upgrades_existing_delivery_rows_and_keeps_a_baseline_backup() {
        let (_dir, path) = temp_db_path();
        let mut db = Connection::open(&path).unwrap();
        initialize(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO meta(id,app_id) VALUES(1,'app');
             INSERT INTO user_mapping(openid,auto_id) VALUES('U',123);
             INSERT INTO message(id,type,user_openid,source_type,content,event_type,official_id,created,expires)
             VALUES(17,'private','U',0,'{}','C2C_MESSAGE_CREATE','old',111,222);
             INSERT INTO message_delivery(message_id,payload) VALUES(17,'pending');
             INSERT INTO message_destination(destination,message_id) VALUES('ws',17);",
        ).unwrap();
        prepare(&mut db, Some(&path), Some("app")).unwrap();
        let delivery: (String, i64) = db.query_row(
            "SELECT payload,enqueued_at FROM message_delivery JOIN message_destination USING(message_id) WHERE destination='ws'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(delivery, ("pending".into(), 111));
        assert_eq!(read_user_version(&db).unwrap(), SCHEMA_VERSION);
        let backup = Connection::open(path.with_file_name("qbridge.sqlite.bak-20261206")).unwrap();
        assert_eq!(read_user_version(&backup).unwrap(), BASELINE_SCHEMA_VERSION);
        assert!(!backup.table_exists(None, "webhook_inbox").unwrap());
        assert!(db.table_exists(None, "webhook_inbox").unwrap());
        assert!(db.table_exists(None, "identity_policy").unwrap());
    }

    #[test]
    fn adds_a_non_unique_reference_index_to_an_existing_database() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection).unwrap();
        // 模拟 beta.9~beta.11 的 20261206 旧库，缺少后来补齐的索引和投递表。
        connection
            .execute_batch(
                "DROP INDEX message_reference;
                 DROP TABLE message_destination;
                 DROP TABLE message_delivery;",
            )
            .unwrap();
        prepare(&mut connection, None, None).unwrap();
        prepare(&mut connection, None, None).unwrap();
        let unique: bool = connection
            .query_row(
                r#"SELECT "unique" FROM pragma_index_list('message') WHERE name='message_reference'"#,
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!unique);
        let delivery_tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('message_delivery', 'message_destination')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivery_tables, 2);
    }

    #[test]
    fn adds_image_cache_indexes_and_uses_them_in_query_plans() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection).unwrap();
        connection
            .execute_batch(
                "DROP INDEX image_url_dimensions_expiry;
                 DROP INDEX image_url_md5_expiry;
                 DROP INDEX media_image_url;
                 DROP INDEX private_image_file_info_expiry;
                 DROP INDEX group_image_file_info_expiry;",
            )
            .unwrap();
        prepare(&mut connection, None, None).unwrap();
        prepare(&mut connection, None, None).unwrap();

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
        prepare(&mut connection, None, None).unwrap();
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
    fn rejects_unsupported_old_and_newer_schema_versions() {
        for unsupported in [1_i64, 3, 4, 20261203, 20261204, 20261205] {
            let mut connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(&format!("PRAGMA user_version={unsupported};"))
                .unwrap();
            assert!(matches!(
                prepare(&mut connection, None, None),
                Err(Error::SchemaVersion(version)) if version == unsupported
            ));
        }

        let future = SCHEMA_VERSION + 1;
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!("PRAGMA user_version={future};"))
            .unwrap();
        assert!(matches!(
            prepare(&mut connection, None, None),
            Err(Error::SchemaVersionTooNew {
                found,
                supported,
            }) if found == future && supported == SCHEMA_VERSION
        ));
    }

    #[test]
    fn migrates_incrementally_and_backs_up_existing_file_database() {
        let (_dir, path) = temp_db_path();
        let mut connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .unwrap();
        initialize(&mut connection).unwrap();
        connection
            .execute("INSERT INTO meta(id, app_id) VALUES (1, 'app-1')", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO user_mapping(openid, auto_id) VALUES ('U1', 42)",
                [],
            )
            .unwrap();

        let migrations = [
            Migration {
                from_version: BASELINE_SCHEMA_VERSION,
                to_version: BASELINE_SCHEMA_VERSION + 1,
                disable_foreign_keys: false,
                apply: |tx| {
                    tx.execute_batch(
                        "CREATE TABLE migration_v1 (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
                    )
                    .map_err(database)
                },
            },
            Migration {
                from_version: BASELINE_SCHEMA_VERSION + 1,
                to_version: BASELINE_SCHEMA_VERSION + 2,
                disable_foreign_keys: false,
                apply: |tx| {
                    tx.execute("INSERT INTO migration_v1(k, v) VALUES ('step', 'two')", [])
                        .map_err(database)?;
                    Ok(())
                },
            },
        ];

        prepare_with_migrations(&mut connection, Some(&path), Some("app-1"), &migrations).unwrap();
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION + 2
        );
        let value: String = connection
            .query_row("SELECT v FROM migration_v1 WHERE k='step'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, "two");

        // 备份文件存在、版本仍为旧基线且包含原数据。
        let backup_path = path
            .parent()
            .unwrap()
            .join(format!("qbridge.sqlite.bak-{BASELINE_SCHEMA_VERSION}"));
        assert!(backup_path.is_file());
        let backup = Connection::open(&backup_path).unwrap();
        assert_eq!(read_user_version(&backup).unwrap(), BASELINE_SCHEMA_VERSION);
        let backed_up_id: i64 = backup
            .query_row(
                "SELECT auto_id FROM user_mapping WHERE openid='U1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backed_up_id, 42);
        drop(backup);

        // 再次运行应幂等，不重复创建第二个备份。
        prepare_with_migrations(&mut connection, Some(&path), Some("app-1"), &migrations).unwrap();
        let second_backup = path
            .parent()
            .unwrap()
            .join(format!("qbridge.sqlite.bak-{BASELINE_SCHEMA_VERSION}.1"));
        assert!(!second_backup.exists());
    }

    #[test]
    fn rolls_back_failed_migration_without_advancing_user_version() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        initialize(&mut connection).unwrap();

        let migrations = [
            Migration {
                from_version: BASELINE_SCHEMA_VERSION,
                to_version: BASELINE_SCHEMA_VERSION + 1,
                disable_foreign_keys: false,
                apply: |tx| {
                    tx.execute_batch("CREATE TABLE step_one (id INTEGER PRIMARY KEY);")
                        .map_err(database)
                },
            },
            Migration {
                from_version: BASELINE_SCHEMA_VERSION + 1,
                to_version: BASELINE_SCHEMA_VERSION + 2,
                disable_foreign_keys: false,
                apply: |tx| {
                    tx.execute_batch("CREATE TABLE step_two (id INTEGER PRIMARY KEY);")
                        .map_err(database)?;
                    Err(Error::Database("simulated migration failure".into()))
                },
            },
        ];

        let error = prepare_with_migrations(&mut connection, None, None, &migrations).unwrap_err();
        assert!(matches!(error, Error::Database(_)));
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION + 1
        );
        let step_one_exists: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='step_one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let step_two_exists: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='step_two'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(step_one_exists, 1);
        assert_eq!(step_two_exists, 0);
    }

    #[test]
    fn supports_foreign_key_disabled_table_rebuild_and_enforces_foreign_key_check() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        initialize(&mut connection).unwrap();
        connection
            .execute("INSERT INTO meta(id, app_id) VALUES (1, 'app')", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO user_mapping(openid, auto_id) VALUES ('U1', 1)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO private_profile_cache(app_id, user_openid, updated_at, expires_at)
                 VALUES ('app', 'U1', 1, 10)",
                [],
            )
            .unwrap();

        // 破坏外键引用的迁移会被 foreign_key_check 拦截并回滚，且恢复 foreign_keys=ON。
        let broken = [Migration {
            from_version: BASELINE_SCHEMA_VERSION,
            to_version: BASELINE_SCHEMA_VERSION + 1,
            disable_foreign_keys: true,
            apply: |tx| {
                tx.execute("DELETE FROM user_mapping WHERE openid='U1'", [])
                    .map_err(database)?;
                Ok(())
            },
        }];
        let error =
            prepare_with_migrations(&mut connection, None, Some("app"), &broken).unwrap_err();
        assert!(
            error.to_string().contains("foreign key check failed"),
            "{error}"
        );
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION
        );
        let fk_enabled: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fk_enabled, 1);

        // 合法的重建表迁移能通过校验并恢复 foreign_keys=ON。
        let rebuild = [Migration {
            from_version: BASELINE_SCHEMA_VERSION,
            to_version: BASELINE_SCHEMA_VERSION + 1,
            disable_foreign_keys: true,
            apply: |tx| {
                tx.execute_batch(
                    "CREATE TABLE user_mapping_new (
                        openid TEXT PRIMARY KEY NOT NULL,
                        auto_id INTEGER,
                        custom_id INTEGER,
                        onebot_id INTEGER AS (COALESCE(custom_id, auto_id)) STORED NOT NULL UNIQUE,
                        seen_private INTEGER NOT NULL DEFAULT 0 CHECK(seen_private IN (0,1)),
                        CHECK(auto_id > 0),
                        CHECK(custom_id > 0)
                     );
                     INSERT INTO user_mapping_new(openid, auto_id, custom_id, seen_private)
                     SELECT openid, auto_id, custom_id, seen_private FROM user_mapping;
                     DROP TABLE user_mapping;
                     ALTER TABLE user_mapping_new RENAME TO user_mapping;
                     CREATE INDEX user_auto_id ON user_mapping(auto_id);",
                )
                .map_err(database)
            },
        }];
        prepare_with_migrations(&mut connection, None, Some("app"), &rebuild).unwrap();
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION + 1
        );
        let fk_enabled: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fk_enabled, 1);
    }

    #[test]
    fn checks_app_id_before_running_migrations() {
        let (_dir, path) = temp_db_path();
        let mut connection = Connection::open(&path).unwrap();
        initialize(&mut connection).unwrap();
        connection
            .execute("INSERT INTO meta(id, app_id) VALUES (1, 'app-a')", [])
            .unwrap();

        let migrations = [Migration {
            from_version: BASELINE_SCHEMA_VERSION,
            to_version: BASELINE_SCHEMA_VERSION + 1,
            disable_foreign_keys: false,
            apply: |tx| {
                tx.execute_batch("CREATE TABLE should_not_exist (id INTEGER PRIMARY KEY);")
                    .map_err(database)
            },
        }];

        let error =
            prepare_with_migrations(&mut connection, Some(&path), Some("app-b"), &migrations)
                .unwrap_err();
        assert!(matches!(error, Error::AppMismatch));
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION
        );
        let backup_path = path
            .parent()
            .unwrap()
            .join(format!("qbridge.sqlite.bak-{BASELINE_SCHEMA_VERSION}"));
        assert!(!backup_path.exists());
    }

    #[test]
    fn rejects_missing_migration_path_without_backup() {
        let (_dir, path) = temp_db_path();
        let mut connection = Connection::open(&path).unwrap();
        initialize(&mut connection).unwrap();
        connection
            .execute("INSERT INTO meta(id, app_id) VALUES (1, 'app')", [])
            .unwrap();

        let gapped = [Migration {
            from_version: BASELINE_SCHEMA_VERSION + 1,
            to_version: BASELINE_SCHEMA_VERSION + 2,
            disable_foreign_keys: false,
            apply: |_| Ok(()),
        }];
        let error = prepare_with_migrations(&mut connection, Some(&path), Some("app"), &gapped)
            .unwrap_err();
        assert!(matches!(
            error,
            Error::MigrationPathMissing {
                from,
                target,
            } if from == BASELINE_SCHEMA_VERSION && target == BASELINE_SCHEMA_VERSION + 2
        ));
        let backup_path = path
            .parent()
            .unwrap()
            .join(format!("qbridge.sqlite.bak-{BASELINE_SCHEMA_VERSION}"));
        assert!(!backup_path.exists());
    }

    #[test]
    fn fresh_database_runs_all_migrations_without_creating_backup() {
        let (_dir, path) = temp_db_path();
        let mut connection = Connection::open(&path).unwrap();
        let migrations = [Migration {
            from_version: BASELINE_SCHEMA_VERSION,
            to_version: BASELINE_SCHEMA_VERSION + 1,
            disable_foreign_keys: false,
            apply: |tx| {
                tx.execute_batch("CREATE TABLE fresh_migrated (id INTEGER PRIMARY KEY);")
                    .map_err(database)
            },
        }];

        prepare_with_migrations(&mut connection, Some(&path), Some("app"), &migrations).unwrap();
        assert_eq!(
            read_user_version(&connection).unwrap(),
            BASELINE_SCHEMA_VERSION + 1
        );
        let backup_path = path
            .parent()
            .unwrap()
            .join(format!("qbridge.sqlite.bak-{BASELINE_SCHEMA_VERSION}"));
        assert!(!backup_path.exists());
    }
}
