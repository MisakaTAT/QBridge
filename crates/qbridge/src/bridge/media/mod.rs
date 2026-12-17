//! 图片与素材媒体管线：统一管理远程探测/下载、本地文件读取、富媒体上传与素材库同步。

mod flight;
mod local_image;
pub(super) mod markdown_image;
mod materials;
pub(super) mod remote_image;
mod rich_image;

use crate::{
    bridge::{Bridge, plan::MediaPlan},
    error::ActionError,
    store::Store,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_qq::{Client, Peer, UploadedMediaImage};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) use remote_image::{ImageBytes, detect_image_file_name, host_for_log, is_http_url};

pub(super) enum LocalMedia {
    Bytes(bytes::Bytes),
    File(PathBuf),
}

fn format_byte_limit(limit: usize) -> String {
    if limit.is_multiple_of(1024 * 1024) {
        format!("{} MiB", limit / (1024 * 1024))
    } else if limit.is_multiple_of(1_000_000) {
        format!("{} MB", limit / 1_000_000)
    } else {
        format!("{limit} bytes")
    }
}

/// 统一解析 `base64://` 与 `file://` 本地媒体来源；若非这两种协议则返回 `Ok(None)`。
pub(super) fn decode_local_media(
    raw: &str,
    max_base64_bytes: usize,
    label: &str,
) -> Result<Option<LocalMedia>, ActionError> {
    if let Some(encoded) = raw.strip_prefix("base64://") {
        let size_error = || {
            ActionError::BadParam(format!(
                "{label} must contain 1 byte to {}",
                format_byte_limit(max_base64_bytes)
            ))
        };
        let max_encoded_len = max_base64_bytes.div_ceil(3).saturating_mul(4);
        if encoded.is_empty() || encoded.len() > max_encoded_len {
            return Err(size_error());
        }
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|error| ActionError::BadParam(format!("invalid {label} base64: {error}")))?;
        if bytes.is_empty() || bytes.len() > max_base64_bytes {
            return Err(size_error());
        }
        return Ok(Some(LocalMedia::Bytes(bytes.into())));
    }
    if raw.starts_with("file://") {
        let path = super::send::parse_file_uri(raw)?;
        return Ok(Some(LocalMedia::File(path)));
    }
    Ok(None)
}

/// 桥接层的媒体子系统，聚合后台任务生命周期、远程/本地图片缓存、素材库与富媒体上传。
pub(crate) struct MediaPipeline {
    tasks: flight::ImageTasks,
    remote_images: remote_image::RemoteImages,
    local_images: local_image::LocalImages,
    materials: Arc<materials::Materials>,
    rich_images: rich_image::RichImages,
}

impl Drop for MediaPipeline {
    fn drop(&mut self) {
        self.tasks.cancel();
    }
}

impl MediaPipeline {
    pub(super) fn new(store: Store, qq: Arc<Client>) -> Self {
        let tasks = flight::ImageTasks::default();
        Self {
            remote_images: remote_image::RemoteImages::new(store.clone(), tasks.clone()),
            local_images: local_image::LocalImages::default(),
            materials: Arc::new(materials::Materials::new(store, qq, tasks.clone())),
            rich_images: rich_image::RichImages::default(),
            tasks,
        }
    }

    pub(super) fn resolve_host(&mut self, host: &str, address: SocketAddr) {
        self.remote_images.resolve_host(host, address);
    }

    pub(super) fn configure_download(
        &mut self,
        proxy: Option<reqwest::Proxy>,
        domains: Vec<String>,
        budget_bytes: usize,
        url_ttl_secs: i64,
    ) {
        self.remote_images
            .configure(proxy, domains, budget_bytes, url_ttl_secs);
    }

    pub(super) async fn sync_materials(&self) -> Result<(), ActionError> {
        self.materials.refresh().await
    }

    pub(super) async fn stop_tasks(&self) {
        self.tasks.stop().await;
    }

    pub(super) async fn mark_materials_used(&self, urls: Vec<String>) {
        self.materials.used(urls).await;
    }

    pub(super) async fn delete_material(&self, image_id: &str) -> Result<(), ActionError> {
        self.materials.delete_explicit(image_id).await
    }

    pub(super) async fn upload_rich_image(
        &self,
        bridge: &Bridge,
        peer: Peer,
        media: &MediaPlan,
    ) -> Result<String, ActionError> {
        self.rich_images.upload(bridge, peer, media).await
    }

    pub(super) async fn upload_material_url(
        &self,
        url: &str,
        name: Option<&str>,
    ) -> Result<UploadedMediaImage, ActionError> {
        let image = self.remote_images.download(url).await?;
        self.materials
            .upload_explicit_with_origin(
                &image,
                name.unwrap_or(image.file_name),
                materials::ImageOrigin::Downloaded,
            )
            .await
    }

    pub(super) async fn upload_material_bytes(
        &self,
        bytes: bytes::Bytes,
        name: Option<&str>,
    ) -> Result<UploadedMediaImage, ActionError> {
        let image = ImageBytes::new(bytes);
        self.materials
            .upload_explicit(&image, name.unwrap_or(image.file_name))
            .await
    }

    pub(super) async fn upload_material_file(
        &self,
        path: &Path,
        file_name: &str,
    ) -> Result<UploadedMediaImage, ActionError> {
        let image = self
            .local_images
            .load(
                &self.tasks,
                path,
                qbridge_qq::limits::MARKDOWN_IMAGE_MAX_BYTES,
            )
            .await?;
        self.materials
            .upload_explicit(image.as_memory()?, file_name)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_local_media_enforces_base64_limits_and_formats_units() {
        let err = decode_local_media("base64://", 10_000_000, "media image")
            .err()
            .expect("empty base64 must fail");
        assert!(matches!(err, ActionError::BadParam(msg) if msg.contains("10 MB")));

        let oversized_encoded = format!("base64://{}", "A".repeat(16));
        let err = decode_local_media(&oversized_encoded, 10, "media image")
            .err()
            .expect("oversized base64 must fail before decode");
        assert!(matches!(err, ActionError::BadParam(msg) if msg.contains("10 bytes")));

        let err = decode_local_media("base64://", 10 * 1024 * 1024, "direct media")
            .err()
            .expect("empty direct media must fail");
        assert!(matches!(err, ActionError::BadParam(msg) if msg.contains("10 MiB")));

        let ok = decode_local_media("base64://YWJj", 3, "media image").unwrap();
        assert!(matches!(ok, Some(LocalMedia::Bytes(bytes)) if bytes.as_ref() == b"abc"));
    }
}
