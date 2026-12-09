//! 群聊与单聊分别按内容 MD5 共享富媒体上传凭据

use super::{
    flight::Flights,
    local_image::{LoadedImage, LocalImage},
    remote_image::{DownloadedImage, ImageBytes},
};
use crate::{
    bridge::{
        Bridge,
        plan::{MediaPlan, MediaSource},
        send,
    },
    error::ActionError,
    store::images::ImageScene,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_qq::{Client, MediaUpload, Peer, UploadedMedia, limits};

#[derive(Default)]
pub(super) struct RichImages {
    group: Flights<String, String>,
    private: Flights<String, String>,
}

enum Image {
    Remote(DownloadedImage),
    Local(LoadedImage),
    Inline(ImageBytes),
}

impl Image {
    fn md5(&self) -> &str {
        match self {
            Self::Remote(image) => &image.md5,
            Self::Local(image) => image.md5(),
            Self::Inline(image) => &image.md5,
        }
    }

    async fn upload(
        &self,
        qq: &Client,
        peer: &Peer,
        name: &str,
    ) -> Result<UploadedMedia, ActionError> {
        let (image, name) = match self {
            Self::Remote(image) => (&***image, image.file_name),
            Self::Inline(image) => (image, name),
            Self::Local(image) => match &***image {
                LocalImage::Memory(image) => (image, name),
                LocalImage::File { key, file, hashes } => {
                    key.check_path().await?;
                    let result = qq
                        .upload_open_file_chunked(peer, 1, name, file, hashes)
                        .await;
                    // 文件变化时丢弃本次凭据，再用新版本重新计算摘要
                    key.check_path().await?;
                    return Ok(result?);
                }
            },
        };
        if image.bytes.len() > limits::DIRECT_MEDIA_MAX_BYTES {
            return Ok(qq
                .upload_bytes_chunked(peer, 1, name, &image.bytes, &image.md5)
                .await?);
        }
        let upload = MediaUpload {
            file_type: 1,
            source: qbridge_qq::MediaSource::Data {
                file_data: STANDARD.encode(&image.bytes),
                file_name: name.to_owned(),
            },
        };
        Ok(qq.upload_media(peer, &upload).await?)
    }
}

impl RichImages {
    pub(super) async fn upload(
        &self,
        bridge: &Bridge,
        peer: Peer,
        media: &MediaPlan,
    ) -> Result<String, ActionError> {
        let (scene, scene_name, flights) = match peer {
            Peer::Group(_) => (ImageScene::Group, "group", &self.group),
            Peer::User(_) => (ImageScene::Private, "private", &self.private),
        };
        let store = &bridge.store;
        if let MediaSource::Url(url) = &media.source
            && let Some(md5) = store.images().image_md5(url, store.now()).await?
        {
            if let Some(info) = store
                .images()
                .image_file_info(scene, &md5, store.now())
                .await?
            {
                tracing::debug!(scene = scene_name, cache_hit = true, "rich image file_info");
                return Ok(info);
            }
            if let Some(existing) = flights.existing(&md5) {
                match existing.await {
                    Ok(info) => return Ok(info.as_str().to_owned()),
                    Err(ActionError::LocalImageChanged) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        for attempt in 1..=3 {
            let image = match &media.source {
                MediaSource::Url(url) => {
                    Image::Remote(bridge.media.remote_images.download(url).await?)
                }
                MediaSource::Bytes(bytes) => Image::Inline(ImageBytes::new(bytes.clone())),
                MediaSource::File(path) => Image::Local(
                    bridge
                        .media
                        .local_images
                        .load(&bridge.media.tasks, path, limits::CHUNKED_MEDIA_MAX_BYTES)
                        .await?,
                ),
            };
            let md5 = image.md5().to_owned();
            if let Some(info) = store
                .images()
                .image_file_info(scene, &md5, store.now())
                .await?
            {
                tracing::debug!(scene = scene_name, cache_hit = true, "rich image file_info");
                return Ok(info);
            }
            let store = store.clone();
            let qq = bridge.qq.clone();
            let peer = peer.clone();
            let name = media.file_name.clone();
            let result = flights.run(&bridge.media.tasks, scene_name, md5.clone(), false, move || async move {
                if let Some(info) = store.images().image_file_info(scene, &md5, store.now()).await? {
                    return Ok(info);
                }
                let uploaded = image.upload(&qq, &peer, &name).await?;
                let ttl = uploaded.ttl;
                let info = send::file_info(uploaded)?;
                if let Some(ttl) = ttl {
                    let expires_at = (ttl > 0).then(|| store.now().saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)));
                    if let Err(error) = store.images().save_image_file_info(scene, md5, info.clone(), expires_at).await {
                        tracing::warn!(scene = scene_name, reason = %error, "could not cache rich image file_info");
                    }
                } else {
                    tracing::warn!(scene = scene_name, "QQ rich image upload omitted ttl");
                }
                Ok(info)
            }).await;
            match result {
                Ok(info) => return Ok(info.as_str().to_owned()),
                Err(ActionError::LocalImageChanged) if attempt < 3 => {
                    tracing::debug!(
                        scene = scene_name,
                        attempt,
                        "local image changed during upload"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }
}
