//! 素材清单同步、复用、上传和满库清理

use super::{
    flight::{Flights, ImageTasks},
    remote_image::ImageBytes,
    unix_now,
};
use crate::{
    error::ActionError,
    store::{Store, images::MaterialImage},
};
use bytes::Bytes;
use qbridge_qq::{
    Client, Error as QqError, MediaImageUploadError, UploadedMediaImage,
    limits::MARKDOWN_IMAGE_MAX_BYTES,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{RwLock, RwLockReadGuard};
use tracing::Instrument;

const LIBRARY_FULL: i64 = 40035007;
const MATERIAL_TTL: i64 = 90 * 24 * 60 * 60;
const ATTEMPTS: u32 = 3;

type Batch = Arc<OnceLock<Result<(), ActionError>>>;

pub(super) struct Materials {
    store: Store,
    qq: Arc<Client>,
    tasks: ImageTasks,
    maintenance: RwLock<Batch>,
    uploads: Flights<String, String>,
    refresh: Flights<(), ()>,
}

#[derive(Deserialize)]
struct Page {
    images: Vec<MaterialImage>,
    next_cursor: String,
    #[serde(default)]
    total: Option<serde_json::Value>,
}

impl Materials {
    pub(super) fn new(store: Store, qq: Arc<Client>, tasks: ImageTasks) -> Self {
        Self {
            store,
            qq,
            tasks,
            maintenance: RwLock::default(),
            uploads: Flights::default(),
            refresh: Flights::default(),
        }
    }

    pub(super) async fn refresh(self: &Arc<Self>) -> Result<(), ActionError> {
        let state = self.clone();
        self.refresh.run(&self.tasks, "sync_materials", (), false, move || async move {
            for attempt in 1..=ATTEMPTS {
                let result = state.refresh_once().await;
                match result {
                    Ok(()) => return Ok(()),
                    Err(error) if attempt == ATTEMPTS => {
                        tracing::warn!(attempt, reason = %error.log_detail(), "material refresh failed; using last snapshot");
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!(attempt, reason = %error.log_detail(), "retrying material refresh");
                        retry_delay(attempt).await;
                    }
                }
            }
            unreachable!()
        }).await?;
        Ok(())
    }

    async fn refresh_once(&self) -> Result<(), ActionError> {
        let _maintenance = self.maintenance.write().await;
        let mut images = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        for page in 1.. {
            let value = self.qq.media_images(cursor.as_deref()).await?;
            let result: Page = serde_json::from_value(value)
                .map_err(|error| QqError::decode(format!("invalid material list: {error}")))?;
            tracing::debug!(
                page,
                total = result
                    .total
                    .as_ref()
                    .and_then(|total| qbridge_ob11::lenient::uint(total).ok()),
                count = result.images.len(),
                "material list page"
            );
            for image in result.images {
                if image.image_id.is_empty()
                    || !image.url.starts_with("qqbot-media://")
                    || image.expires_at <= 0
                {
                    return Err(QqError::decode("invalid material list item").into());
                }
                images.insert(image.image_id.clone(), image);
            }
            if result.next_cursor.is_empty() {
                break;
            }
            if !seen.insert(result.next_cursor.clone()) {
                return Err(QqError::decode("material list cursor repeated").into());
            }
            cursor = Some(result.next_cursor);
        }
        self.store.sync_materials(images).await?;
        Ok(())
    }

    pub(super) async fn reuse_or_upload(
        self: &Arc<Self>,
        image: &ImageBytes,
        file_name: &str,
    ) -> Result<String, ActionError> {
        check_size(&image.bytes)?;
        if let Some(url) = self.store.material_url(&image.md5, unix_now()).await? {
            tracing::debug!(cache_hit = true, "material image");
            return Ok(url);
        }
        let state = self.clone();
        let bytes = image.bytes.clone();
        let md5 = image.md5.clone();
        let file_name = file_name.to_owned();
        let url = self
            .uploads
            .run(
                &self.tasks,
                "upload_material",
                md5.clone(),
                false,
                move || async move {
                    let permit = state.maintenance.read().await;
                    if let Some(url) = state.store.material_url(&md5, unix_now()).await? {
                        return Ok(url);
                    }
                    Ok(state.upload(permit, &bytes, &md5, &file_name).await?.url)
                },
            )
            .await?;
        Ok(url.as_str().to_owned())
    }

    pub(super) async fn upload_explicit(
        &self,
        image: &ImageBytes,
        file_name: &str,
    ) -> Result<UploadedMediaImage, ActionError> {
        check_size(&image.bytes)?;
        self.upload(
            self.maintenance.read().await,
            &image.bytes,
            &image.md5,
            file_name,
        )
        .await
    }

    async fn upload<'a>(
        &'a self,
        mut permit: RwLockReadGuard<'a, Batch>,
        bytes: &Bytes,
        md5: &str,
        file_name: &str,
    ) -> Result<UploadedMediaImage, ActionError> {
        for attempt in 1..=ATTEMPTS {
            let uploaded = self
                .qq
                .upload_media_image_bytes(
                    bytes.clone(),
                    file_name,
                    super::markdown_image::content_type(file_name),
                    md5,
                )
                .instrument(tracing::debug_span!("material_upload", attempt))
                .await;
            let error = match uploaded {
                Ok(uploaded) => {
                    self.cache_upload(&uploaded, md5).await;
                    return Ok(uploaded);
                }
                Err(MediaImageUploadError::Qq(error)) if error.code() == Some(LIBRARY_FULL) => {
                    error
                }
                Err(error) => return Err(error.into_error().into()),
            };
            let batch = permit.clone();
            drop(permit);
            tracing::warn!(
                attempt,
                code = LIBRARY_FULL,
                "QQ image material library is full"
            );
            self.clear_batch(batch).await?;
            if attempt == ATTEMPTS {
                tracing::error!(attempt, reason = %error.log_detail(), "material upload exhausted its attempts");
                return Err(error.into());
            }
            permit = self.maintenance.read().await;
        }
        unreachable!()
    }

    async fn cache_upload(&self, uploaded: &UploadedMediaImage, md5: &str) {
        let ttl = uploaded
            .extra
            .get("ttl")
            .and_then(serde_json::Value::as_i64)
            .filter(|ttl| *ttl > 0);
        let Some(ttl) = ttl.filter(|_| !uploaded.image_id.is_empty()) else {
            tracing::warn!(
                image_id = uploaded.image_id,
                "material upload omitted image_id or a valid ttl"
            );
            return;
        };
        let image = MaterialImage {
            image_id: uploaded.image_id.clone(),
            url: uploaded.url.clone(),
            expires_at: unix_now().saturating_add(ttl),
        };
        if let Err(error) = self.store.save_material(image, md5.to_owned()).await {
            tracing::warn!(image_id = uploaded.image_id, reason = %error, "could not cache uploaded material");
        }
    }

    async fn clear_batch(&self, batch: Batch) -> Result<(), ActionError> {
        let mut maintenance = self.maintenance.write().await;
        if let Some(result) = batch.get() {
            tracing::debug!("sharing result of material cleanup");
            return result.clone();
        }
        let result = self.delete_oldest().await;
        if let Err(error) = &result {
            tracing::error!(reason = %error.log_detail(), "material cleanup could not update the local list");
        }
        let _ = batch.set(result.clone());
        *maintenance = Batch::default();
        result
    }

    async fn delete_oldest(&self) -> Result<(), ActionError> {
        let candidates = self.store.oldest_materials().await?;
        let candidate_count = candidates.len();
        let mut remote_deleted_count = 0;
        let mut local_only_count = 0;
        for id in candidates {
            let result = self.delete_remote(&id).await;
            let remove_local = match &result {
                Ok(()) => true,
                // 仅在远端已确认不存在或 4xx（非 429）时清理本地记录；瞬时网络/鉴权/5xx 保留记录供下次重试。
                Err(QqError::Api { http_status, .. })
                    if *http_status < 500 && *http_status != 429 =>
                {
                    true
                }
                Err(_) => false,
            };
            if remove_local {
                self.store.delete_material(id.clone()).await?;
            }
            match result {
                Ok(()) => {
                    remote_deleted_count += 1;
                    tracing::debug!(image_id = id, "deleted QQ image material and local row");
                }
                Err(error) if remove_local => {
                    local_only_count += 1;
                    tracing::warn!(image_id = id, code = error.code(), reason = %error.log_detail(),
                        "QQ material deletion failed; removed local row");
                }
                Err(error) => {
                    tracing::warn!(image_id = id, code = error.code(), reason = %error.log_detail(),
                        "QQ material deletion failed transiently; keeping local row");
                }
            }
        }
        tracing::debug!(
            candidate_count,
            remote_deleted_count,
            local_only_count,
            "material cleanup finished"
        );
        Ok(())
    }

    async fn delete_remote(&self, id: &str) -> Result<(), QqError> {
        for attempt in 1..=ATTEMPTS {
            let result = self
                .qq
                .delete_media_image(id)
                .instrument(tracing::debug_span!(
                    "material_delete",
                    image_id = id,
                    attempt
                ))
                .await;
            if matches!(result, Err(QqError::Network(_))) && attempt < ATTEMPTS {
                retry_delay(attempt).await;
            } else {
                return result;
            }
        }
        unreachable!()
    }

    pub(super) async fn delete_explicit(&self, id: &str) -> Result<(), ActionError> {
        let _permit = self.maintenance.write().await;
        self.delete_remote(id).await?;
        self.store.delete_material(id.to_owned()).await?;
        Ok(())
    }

    pub(super) async fn used(&self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        let used_at = unix_now();
        let _permit = self.maintenance.read().await;
        if let Err(error) = self
            .store
            .extend_materials(urls, used_at.saturating_add(MATERIAL_TTL))
            .await
        {
            tracing::warn!(reason = %error, "could not extend cached material expiry after sending");
        }
    }
}

fn check_size(bytes: &[u8]) -> Result<(), ActionError> {
    if bytes.is_empty() || bytes.len() > MARKDOWN_IMAGE_MAX_BYTES {
        return Err(ActionError::BadParam(
            "media image must be between 1 byte and 10 MB".into(),
        ));
    }
    Ok(())
}

async fn retry_delay(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(100 << (attempt - 1))).await;
}

#[cfg(test)]
mod tests;
