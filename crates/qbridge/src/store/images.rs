//! 图片尺寸、内容摘要、富媒体凭据和 QQ 素材清单的持久缓存

use super::{Error, Store, database};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub(crate) struct MaterialImage {
    pub image_id: String,
    pub url: String,
    #[serde(deserialize_with = "qbridge_ob11::lenient::int")]
    pub expires_at: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum ImageScene {
    Private,
    Group,
}

impl ImageScene {
    fn select_file_info_sql(self) -> &'static str {
        match self {
            Self::Private => {
                "SELECT file_info FROM private_image_file_info WHERE md5=?1 AND (expires_at IS NULL OR expires_at>?2)"
            }
            Self::Group => {
                "SELECT file_info FROM group_image_file_info WHERE md5=?1 AND (expires_at IS NULL OR expires_at>?2)"
            }
        }
    }

    fn upsert_file_info_sql(self) -> &'static str {
        match self {
            Self::Private => {
                "INSERT INTO private_image_file_info VALUES(?1, ?2, ?3) ON CONFLICT(md5) DO UPDATE \
                 SET file_info=excluded.file_info, expires_at=excluded.expires_at"
            }
            Self::Group => {
                "INSERT INTO group_image_file_info VALUES(?1, ?2, ?3) ON CONFLICT(md5) DO UPDATE \
                 SET file_info=excluded.file_info, expires_at=excluded.expires_at"
            }
        }
    }
}

pub(crate) struct Images<'a>(pub(super) &'a Store);

impl Images<'_> {
    pub(crate) async fn image_dimensions(
        &self,
        url: &str,
        now: i64,
    ) -> Result<Option<(u32, u32)>, Error> {
        let url = url.to_owned();
        self.0
            .read(move |db| {
                let mut statement = db
                .prepare_cached(
                    "SELECT width, height FROM image_url_dimensions WHERE url=?1 AND expires_at>?2",
                )
                .map_err(database)?;
                statement
                    .query_row(params![url, now], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()
                    .map_err(database)
            })
            .await
    }

    pub(crate) async fn save_probed_dimensions(
        &self,
        url: String,
        (width, height): (u32, u32),
        now: i64,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0
            .call(move |db| {
                db.execute(
                    "INSERT INTO image_url_dimensions VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(url) DO UPDATE SET width=excluded.width, height=excluded.height,
                    expires_at=excluded.expires_at WHERE image_url_dimensions.expires_at<=?5",
                    params![url, width, height, expires_at, now],
                )
                .map_err(database)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn image_md5(&self, url: &str, now: i64) -> Result<Option<String>, Error> {
        let url = url.to_owned();
        self.0
            .read(move |db| {
                let mut statement = db
                    .prepare_cached("SELECT md5 FROM image_url_md5 WHERE url=?1 AND expires_at>?2")
                    .map_err(database)?;
                statement
                    .query_row(params![url, now], |row| row.get(0))
                    .optional()
                    .map_err(database)
            })
            .await
    }

    pub(crate) async fn save_downloaded_image(
        &self,
        url: String,
        md5: String,
        dimensions: Option<(u32, u32)>,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0
            .call(move |db| {
                let tx = db
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                tx.execute(
                    "INSERT INTO image_url_md5 VALUES(?1, ?2, ?3)
                 ON CONFLICT(url) DO UPDATE SET md5=excluded.md5, expires_at=excluded.expires_at",
                    params![url, md5, expires_at],
                )
                .map_err(database)?;
                if let Some((width, height)) = dimensions {
                    tx.execute(
                        "INSERT INTO image_url_dimensions VALUES(?1, ?2, ?3, ?4)
                     ON CONFLICT(url) DO UPDATE SET width=excluded.width, height=excluded.height,
                        expires_at=excluded.expires_at",
                        params![url, width, height, expires_at],
                    )
                    .map_err(database)?;
                } else {
                    tx.execute(
                        "DELETE FROM image_url_dimensions WHERE url=?1",
                        params![url],
                    )
                    .map_err(database)?;
                }
                tx.commit().map_err(database)
            })
            .await
    }

    pub(crate) async fn image_file_info(
        &self,
        scene: ImageScene,
        md5: &str,
        now: i64,
    ) -> Result<Option<String>, Error> {
        let md5 = md5.to_owned();
        self.0
            .read(move |db| {
                let mut statement = db
                    .prepare_cached(scene.select_file_info_sql())
                    .map_err(database)?;
                statement
                    .query_row(params![md5, now], |row| row.get(0))
                    .optional()
                    .map_err(database)
            })
            .await
    }

    pub(crate) async fn save_image_file_info(
        &self,
        scene: ImageScene,
        md5: String,
        file_info: String,
        expires_at: Option<i64>,
    ) -> Result<(), Error> {
        self.0
            .call(move |db| {
                let mut statement = db
                    .prepare_cached(scene.upsert_file_info_sql())
                    .map_err(database)?;
                statement
                    .execute(params![md5, file_info, expires_at])
                    .map_err(database)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn material_url(&self, md5: &str, now: i64) -> Result<Option<String>, Error> {
        let md5 = md5.to_owned();
        self.0
            .read(move |db| {
                let mut statement = db
                    .prepare_cached(
                        "SELECT url FROM media_image_cache WHERE md5=?1 AND expires_at>?2 \
                     ORDER BY expires_at DESC, image_id ASC LIMIT 1",
                    )
                    .map_err(database)?;
                statement
                    .query_row(params![md5, now], |row| row.get(0))
                    .optional()
                    .map_err(database)
            })
            .await
    }

    pub(crate) async fn save_material(
        &self,
        image: MaterialImage,
        md5: String,
    ) -> Result<(), Error> {
        self.0.call(move |db| {
            db.execute(
                "INSERT INTO media_image_cache(image_id, url, expires_at, md5) VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(image_id) DO UPDATE SET url=excluded.url,
                    expires_at=excluded.expires_at, md5=excluded.md5",
                params![image.image_id, image.url, image.expires_at, md5],
            )
            .map_err(database)?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn sync_materials(
        &self,
        images: BTreeMap<String, MaterialImage>,
    ) -> Result<(), Error> {
        self.0.call(move |db| {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database)?;
            for id in material_ids(&tx, "SELECT image_id FROM media_image_cache")? {
                if !images.contains_key(&id) {
                    tx.execute("DELETE FROM media_image_cache WHERE image_id=?1", params![id])
                        .map_err(database)?;
                }
            }
            {
                let mut upsert = tx.prepare_cached(
                    "INSERT INTO media_image_cache(image_id, url, expires_at) VALUES(?1, ?2, ?3)
                     ON CONFLICT(image_id) DO UPDATE SET url=excluded.url, expires_at=excluded.expires_at",
                ).map_err(database)?;
                for image in images.into_values() {
                    upsert.execute(params![image.image_id, image.url, image.expires_at])
                        .map_err(database)?;
                }
            }
            tx.commit().map_err(database)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn oldest_materials(&self) -> Result<Vec<String>, Error> {
        self.0
            .read(|db| {
                material_ids(
                    db,
                    "SELECT image_id FROM media_image_cache ORDER BY expires_at, image_id LIMIT 10",
                )
            })
            .await
    }

    pub(crate) async fn material_count(&self) -> Result<usize, Error> {
        self.0
            .read(|db| {
                let count: i64 = db
                    .query_row("SELECT COUNT(*) FROM media_image_cache", [], |row| {
                        row.get(0)
                    })
                    .map_err(database)?;
                Ok(count.max(0) as usize)
            })
            .await
    }

    pub(crate) async fn oldest_materials_after(
        &self,
        cursor: Option<(i64, String)>,
        limit: usize,
    ) -> Result<Vec<(String, i64)>, Error> {
        self.0
            .read(move |db| {
                let limit = i64::try_from(limit).unwrap_or(i64::MAX);
                match cursor {
                    None => {
                        let mut query = db
                            .prepare_cached(
                                "SELECT image_id, expires_at FROM media_image_cache
                             ORDER BY expires_at, image_id LIMIT ?1",
                            )
                            .map_err(database)?;
                        query
                            .query_map(params![limit], |row| Ok((row.get(0)?, row.get(1)?)))
                            .map_err(database)?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(database)
                    }
                    Some((expires_at, image_id)) => {
                        let mut query = db
                            .prepare_cached(
                                "SELECT image_id, expires_at FROM media_image_cache
                             WHERE (expires_at, image_id) > (?1, ?2)
                             ORDER BY expires_at, image_id LIMIT ?3",
                            )
                            .map_err(database)?;
                        query
                            .query_map(params![expires_at, image_id, limit], |row| {
                                Ok((row.get(0)?, row.get(1)?))
                            })
                            .map_err(database)?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(database)
                    }
                }
            })
            .await
    }

    pub(crate) async fn delete_material(&self, id: String) -> Result<(), Error> {
        self.0
            .call(move |db| {
                db.execute(
                    "DELETE FROM media_image_cache WHERE image_id=?1",
                    params![id],
                )
                .map_err(database)?;
                Ok(())
            })
            .await
    }

    pub(crate) async fn extend_materials(
        &self,
        urls: Vec<String>,
        expires_at: i64,
    ) -> Result<(), Error> {
        self.0
            .call(move |db| {
                let tx = db.transaction().map_err(database)?;
                {
                    let mut update = tx
                    .prepare_cached(
                        "UPDATE media_image_cache SET expires_at=?2 WHERE url=?1 AND expires_at<?2",
                    )
                    .map_err(database)?;
                    for url in urls {
                        update.execute(params![url, expires_at]).map_err(database)?;
                    }
                }
                tx.commit().map_err(database)
            })
            .await
    }
}

fn material_ids(db: &Connection, sql: &str) -> Result<Vec<String>, Error> {
    let mut query = db.prepare_cached(sql).map_err(database)?;
    query
        .query_map([], |row| row.get(0))
        .map_err(database)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)
}

pub(super) fn clean_expired(db: &Connection, now: i64) -> Result<(), Error> {
    for sql in [
        "DELETE FROM image_url_md5 WHERE expires_at<=?1",
        "DELETE FROM image_url_dimensions WHERE expires_at<=?1",
        "DELETE FROM private_image_file_info WHERE expires_at<=?1",
        "DELETE FROM group_image_file_info WHERE expires_at<=?1",
    ] {
        let mut statement = db.prepare_cached(sql).map_err(database)?;
        statement.execute(params![now]).map_err(database)?;
    }
    Ok(())
}
