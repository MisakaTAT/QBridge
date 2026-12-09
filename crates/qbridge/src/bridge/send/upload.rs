//! 富媒体上传与统一本地 `file://` URI 解析辅助。

use crate::{
    bridge::{
        Bridge,
        plan::{MediaKind, MediaPlan, MediaSource},
    },
    error::ActionError,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_qq::{Peer, limits};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use url::Url;

/// 严格解析 `file://` URI，统一供 `plan`、`extension` 与 `forward` 复用。
pub(crate) fn parse_file_uri(raw: &str) -> Result<PathBuf, ActionError> {
    let url =
        Url::parse(raw).map_err(|_| ActionError::BadParam("invalid local file URI".into()))?;
    if url.scheme() != "file"
        || url.host_str().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ActionError::BadParam("invalid local file URI".into()));
    }
    url.to_file_path()
        .map_err(|_| ActionError::BadParam("invalid local file URI".into()))
}

pub(super) async fn upload(
    bridge: &Bridge,
    peer: &Peer,
    media: &MediaPlan,
) -> Result<String, ActionError> {
    if media.kind == MediaKind::Image {
        return bridge
            .media
            .upload_rich_image(bridge, peer.clone(), media)
            .await;
    }
    let source = match &media.source {
        MediaSource::Url(url) => qbridge_qq::MediaSource::Url {
            url: url.clone(),
            file_name: (media.kind == MediaKind::File).then(|| media.file_name.clone()),
        },
        MediaSource::Bytes(bytes) => qbridge_qq::MediaSource::Data {
            file_data: STANDARD.encode(bytes),
            file_name: media.file_name.clone(),
        },
        MediaSource::File(path) => {
            return upload_local_file(bridge, peer, media.kind, &media.file_name, path).await;
        }
    };
    let upload = qbridge_qq::MediaUpload {
        file_type: media.kind.file_type(),
        source,
    };
    file_info(bridge.qq.upload_media(peer, &upload).await?)
}

async fn upload_local_file(
    bridge: &Bridge,
    peer: &Peer,
    kind: MediaKind,
    file_name: &str,
    path: &Path,
) -> Result<String, ActionError> {
    let file = tokio::fs::File::open(path).await.map_err(|error| {
        ActionError::BadParam(format!("cannot inspect local media file: {error}"))
    })?;
    let metadata = file.metadata().await.map_err(|error| {
        ActionError::BadParam(format!("cannot inspect local media file: {error}"))
    })?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(ActionError::BadParam(
            "local media must be a regular nonempty file".into(),
        ));
    }
    if metadata.len() > limits::CHUNKED_MEDIA_MAX_BYTES as u64 {
        return Err(ActionError::BadParam(
            "local media exceeds the 200 MiB QQ limit".into(),
        ));
    }
    if metadata.len() > limits::DIRECT_MEDIA_MAX_BYTES as u64 {
        let uploaded = bridge
            .qq
            .upload_file_chunked(peer, kind.file_type(), file_name, path)
            .await?;
        return file_info(uploaded);
    }
    // 使用已打开句柄 + 有界 take 读取，避免 metadata 与 read 之间文件变大导致无界内存分配。
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((limits::DIRECT_MEDIA_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| ActionError::BadParam(format!("cannot read local media file: {error}")))?;
    if bytes.is_empty() || bytes.len() > limits::DIRECT_MEDIA_MAX_BYTES {
        return Err(ActionError::BadParam(
            "local media must be 1 byte to 5 MiB for direct upload".into(),
        ));
    }
    let upload = qbridge_qq::MediaUpload {
        file_type: kind.file_type(),
        source: qbridge_qq::MediaSource::Data {
            file_data: STANDARD.encode(bytes),
            file_name: file_name.to_owned(),
        },
    };
    file_info(bridge.qq.upload_media(peer, &upload).await?)
}

pub(in crate::bridge) fn file_info(
    uploaded: qbridge_qq::UploadedMedia,
) -> Result<String, ActionError> {
    if uploaded.file_info.is_empty() {
        return Err(ActionError::Platform(qbridge_qq::Error::decode(
            "QQ upload response omitted file_info",
        )));
    }
    Ok(uploaded.file_info)
}
