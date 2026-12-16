//! 素材清单同步、复用、上传和满库清理

use super::{
    flight::{Flights, ImageTasks},
    remote_image::ImageBytes,
};
use crate::{
    error::ActionError,
    store::{Store, images::MaterialImage},
};
use bytes::Bytes;
use futures_util::stream::{self, StreamExt};
use qbridge_qq::{
    Client, Error as QqError, MediaImageUploadError, UploadedMediaImage,
    limits::MARKDOWN_IMAGE_MAX_BYTES,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{RwLock, RwLockReadGuard};
use tracing::Instrument;

const LIBRARY_FULL: i64 = 40035007;
const PROACTIVE_EVICT_THRESHOLD: usize = 95;
const EVICT_BATCH_SIZE: usize = 10;
const DELETE_CONCURRENCY: usize = 4;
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
    proactive_cleanup: AtomicBool,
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
            proactive_cleanup: AtomicBool::new(false),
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
        self.sync_remote_locked().await.map(|_| ())
    }

    async fn sync_remote_locked(&self) -> Result<usize, ActionError> {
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
        let count = images.len();
        self.store.images().sync_materials(images).await?;
        Ok(count)
    }

    pub(super) async fn reuse_or_upload(
        self: &Arc<Self>,
        image: &ImageBytes,
        file_name: &str,
        origin: ImageOrigin,
    ) -> Result<String, ActionError> {
        check_size(&image.bytes, origin)?;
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
                    if let Some(url) = state
                        .store
                        .images()
                        .material_url(&md5, state.store.now())
                        .await?
                    {
                        tracing::debug!(cache_hit = true, "material image");
                        return Ok(url);
                    }
                    Ok(state.upload(permit, &bytes, &md5, &file_name).await?.url)
                },
            )
            .await?;
        Ok(url.as_str().to_owned())
    }

    pub(super) async fn upload_explicit(
        self: &Arc<Self>,
        image: &ImageBytes,
        file_name: &str,
    ) -> Result<UploadedMediaImage, ActionError> {
        self.upload_explicit_with_origin(image, file_name, ImageOrigin::LocalOrInline)
            .await
    }

    pub(super) async fn upload_explicit_with_origin(
        self: &Arc<Self>,
        image: &ImageBytes,
        file_name: &str,
        origin: ImageOrigin,
    ) -> Result<UploadedMediaImage, ActionError> {
        check_size(&image.bytes, origin)?;
        self.upload(
            self.maintenance.read().await,
            &image.bytes,
            &image.md5,
            file_name,
        )
        .await
    }

    async fn upload<'a>(
        self: &'a Arc<Self>,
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
                    let should_evict = self.cache_upload(&uploaded, md5).await;
                    drop(permit);
                    if should_evict {
                        self.schedule_proactive_cleanup();
                    }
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

    async fn cache_upload(&self, uploaded: &UploadedMediaImage, md5: &str) -> bool {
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
            return false;
        };
        let image = MaterialImage {
            image_id: uploaded.image_id.clone(),
            url: uploaded.url.clone(),
            expires_at: self.store.now().saturating_add(ttl),
        };
        if let Err(error) = self
            .store
            .images()
            .save_material(image, md5.to_owned())
            .await
        {
            tracing::warn!(image_id = uploaded.image_id, reason = %error, "could not cache uploaded material");
            return false;
        }
        match self.store.images().material_count().await {
            Ok(count) => count >= PROACTIVE_EVICT_THRESHOLD,
            Err(error) => {
                tracing::warn!(reason = %error, "could not count cached materials after upload");
                false
            }
        }
    }

    fn schedule_proactive_cleanup(self: &Arc<Self>) {
        if self
            .proactive_cleanup
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let state = self.clone();
        self.tasks.spawn(
            async move {
                struct Reset<'a>(&'a AtomicBool);
                impl Drop for Reset<'_> {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(&state.proactive_cleanup);
                state.run_proactive_cleanup().await;
            }
            .instrument(tracing::debug_span!(
                parent: None,
                "proactive_material_cleanup"
            )),
        );
    }

    async fn run_proactive_cleanup(&self) {
        let _maintenance = self.maintenance.write().await;
        let count = match self.store.images().material_count().await {
            Ok(count) => count,
            Err(error) => {
                tracing::warn!(
                    reason = %error,
                    "could not count cached materials for proactive cleanup"
                );
                return;
            }
        };
        if count < PROACTIVE_EVICT_THRESHOLD {
            return;
        }
        tracing::debug!(
            cached_count = count,
            target = EVICT_BATCH_SIZE,
            "starting proactive QQ material cleanup"
        );
        if let Err(error) = self.delete_oldest_target(EVICT_BATCH_SIZE).await {
            tracing::warn!(
                reason = %error.log_detail(),
                "proactive QQ material cleanup could not update the local list"
            );
        }
    }

    async fn clear_batch(&self, batch: Batch) -> Result<(), ActionError> {
        let mut maintenance = self.maintenance.write().await;
        if let Some(result) = batch.get() {
            tracing::debug!("sharing result of material cleanup");
            return result.clone();
        }
        let result = self.cleanup_on_full_locked().await;
        if let Err(error) = &result {
            tracing::error!(reason = %error.log_detail(), "material cleanup could not update the local list");
        }
        let _ = batch.set(result.clone());
        *maintenance = Batch::default();
        result
    }

    async fn cleanup_on_full_locked(&self) -> Result<(), ActionError> {
        match self.sync_remote_locked().await {
            Ok(remote_count) => {
                tracing::debug!(
                    remote_count,
                    "synced QQ material list before full-library cleanup"
                );
            }
            Err(error) => {
                tracing::warn!(
                    reason = %error.log_detail(),
                    "could not sync QQ material list before cleanup; falling back to local cache"
                );
            }
        }
        self.delete_oldest_target(EVICT_BATCH_SIZE).await
    }

    #[cfg(test)]
    async fn delete_oldest(&self) -> Result<(), ActionError> {
        self.delete_oldest_target(EVICT_BATCH_SIZE).await
    }

    async fn delete_oldest_target(&self, target: usize) -> Result<(), ActionError> {
        if target == 0 {
            return Ok(());
        }
        let mut cursor: Option<(i64, String)> = None;
        let mut attempted_count = 0usize;
        let mut remote_deleted_count = 0usize;
        let mut local_only_count = 0usize;
        let mut aborted = false;

        while remote_deleted_count < target {
            let remaining = target - remote_deleted_count;
            let wave_size = remaining.min(DELETE_CONCURRENCY);
            let candidates = self
                .store
                .images()
                .oldest_materials_after(cursor.clone(), wave_size)
                .await?;
            if candidates.is_empty() {
                break;
            }
            if let Some((last_id, last_expires_at)) = candidates.last() {
                cursor = Some((*last_expires_at, last_id.clone()));
            }
            attempted_count += candidates.len();

            let results: Vec<(String, Result<(), QqError>)> =
                stream::iter(candidates.into_iter().map(|(id, _)| async move {
                    let result = self.delete_remote(&id).await;
                    (id, result)
                }))
                .buffer_unordered(DELETE_CONCURRENCY)
                .collect()
                .await;

            let mut wave_progress = false;
            let mut wave_systemic = false;
            let mut wave_transient = false;

            for (id, result) in results {
                let remove_local = match &result {
                    Ok(()) => true,
                    Err(error) => error.is_media_image_missing(),
                };
                if remove_local {
                    self.store.images().delete_material(id.clone()).await?;
                    wave_progress = true;
                }
                match result {
                    Ok(()) => {
                        remote_deleted_count += 1;
                        tracing::debug!(image_id = id, "deleted QQ image material and local row");
                    }
                    Err(error) if remove_local => {
                        local_only_count += 1;
                        tracing::warn!(
                            image_id = id,
                            code = error.code(),
                            reason = %error.log_detail(),
                            "QQ material already missing; removed local row"
                        );
                    }
                    Err(error) => {
                        if is_systemic_delete_error(&error) {
                            wave_systemic = true;
                        } else if is_transient_delete_error(&error) {
                            wave_transient = true;
                        }
                        tracing::warn!(
                            image_id = id,
                            code = error.code(),
                            reason = %error.log_detail(),
                            "QQ material deletion unconfirmed; keeping local row"
                        );
                    }
                }
            }

            if wave_systemic || (!wave_progress && wave_transient) {
                aborted = true;
                break;
            }
        }

        tracing::debug!(
            target,
            attempted_count,
            remote_deleted_count,
            local_only_count,
            aborted,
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
        match self.delete_remote(id).await {
            Ok(()) => {
                self.store.images().delete_material(id.to_owned()).await?;
                Ok(())
            }
            Err(error) => {
                if error.is_media_image_missing()
                    && let Err(store_error) =
                        self.store.images().delete_material(id.to_owned()).await
                {
                    tracing::warn!(
                        image_id = id,
                        reason = %store_error,
                        "could not remove missing material from local cache"
                    );
                }
                Err(error.into())
            }
        }
    }

    pub(super) async fn used(&self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        let used_at = self.store.now();
        let _permit = self.maintenance.read().await;
        if let Err(error) = self
            .store
            .images()
            .extend_materials(urls, used_at.saturating_add(MATERIAL_TTL))
            .await
        {
            tracing::warn!(reason = %error, "could not extend cached material expiry after sending");
        }
    }
}

fn is_systemic_delete_error(error: &QqError) -> bool {
    matches!(error, QqError::Auth(_)) || error.is_rate_limited() || error.is_permission_denied()
}

fn is_transient_delete_error(error: &QqError) -> bool {
    matches!(error, QqError::Network(_)) || matches!(error.http_status(), Some(408 | 500..))
}

#[derive(Clone, Copy)]
pub(super) enum ImageOrigin {
    Downloaded,
    LocalOrInline,
}

fn check_size(bytes: &[u8], origin: ImageOrigin) -> Result<(), ActionError> {
    if bytes.is_empty() {
        return Err(ActionError::BadParam(
            "media image must be between 1 byte and 10 MB".into(),
        ));
    }
    if bytes.len() > MARKDOWN_IMAGE_MAX_BYTES {
        return match origin {
            ImageOrigin::Downloaded => Err(ActionError::ImageTooLarge {
                bytes: bytes.len() as u64,
                limit_bytes: MARKDOWN_IMAGE_MAX_BYTES,
            }),
            ImageOrigin::LocalOrInline => Err(ActionError::BadParam(
                "media image must be between 1 byte and 10 MB".into(),
            )),
        };
    }
    Ok(())
}

async fn retry_delay(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(100 << (attempt - 1))).await;
}

#[cfg(test)]
mod tests;
