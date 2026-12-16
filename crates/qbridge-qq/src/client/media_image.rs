use super::{
    Client,
    http::{log_media_put, network_error, path_segment, upload_put_error},
    upload::{md5_hex_async, sha1_hex_async},
};
use crate::{error::Error, message::UploadedMediaImage};
use bytes::Bytes;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Instant;

const MEDIA_IMAGES: &str = "/v2/media-images";
const MEDIA_IMAGE_PREPARE: &str = "/v2/media-images/prepare";
const MEDIA_IMAGE_COMPLETE: &str = "/v2/media-images/complete";
const MEDIA_IMAGE_DELETE: &str = "/v2/media-images/{image_id}/delete";

#[derive(Debug, Deserialize)]
struct MediaImagePrepare {
    upload_id: String,
    presigned_url: String,
}

/// 区分素材库返回的错误与预签名 PUT 失败
#[derive(Debug)]
pub enum MediaImageUploadError {
    Qq(Error),
    Put(Error),
}

impl MediaImageUploadError {
    pub fn into_error(self) -> Error {
        match self {
            Self::Qq(error) | Self::Put(error) => error,
        }
    }
}

impl Client {
    /// 上传 Markdown 图片素材，返回素材信息（含 `image_id` 与 `qqbot-media://` URL）。
    pub async fn upload_media_image(
        &self,
        data: &[u8],
        file_name: &str,
        content_type: &str,
    ) -> Result<UploadedMediaImage, Error> {
        if data.is_empty() || data.len() > crate::limits::MARKDOWN_IMAGE_MAX_BYTES {
            return Err(Error::invalid_input(
                "markdown image must be 1 byte to 10 MB",
            ));
        }
        let bytes = Bytes::copy_from_slice(data);
        let md5 = md5_hex_async(bytes.clone()).await?;
        self.upload_media_image_bytes(bytes, file_name, content_type, &md5)
            .await
            .map_err(MediaImageUploadError::into_error)
    }

    /// 用共享正文上传素材，md5 必须来自同一份完整字节
    pub async fn upload_media_image_bytes(
        &self,
        data: Bytes,
        file_name: &str,
        content_type: &str,
        md5: &str,
    ) -> Result<UploadedMediaImage, MediaImageUploadError> {
        if data.is_empty() || data.len() > crate::limits::MARKDOWN_IMAGE_MAX_BYTES {
            return Err(MediaImageUploadError::Qq(Error::invalid_input(
                "markdown image must be 1 byte to 10 MB",
            )));
        }
        let sha1 = sha1_hex_async(data.clone())
            .await
            .map_err(MediaImageUploadError::Qq)?;
        let prepared: MediaImagePrepare = self
            .request(
                Method::POST,
                MEDIA_IMAGE_PREPARE,
                &[],
                &[],
                Some(&json!({
                    "file_name": file_name,
                    "file_size": data.len(),
                    "content_type": content_type,
                    "md5": md5,
                    "sha1": sha1,
                })),
            )
            .await
            .map_err(MediaImageUploadError::Qq)?;
        if prepared.upload_id.is_empty() || prepared.presigned_url.is_empty() {
            return Err(MediaImageUploadError::Qq(Error::decode(
                "media-image prepare omitted upload fields",
            )));
        }
        let started = Instant::now();
        let size = data.len();
        let response = self
            .http
            .put(&prepared.presigned_url)
            .header("Content-Type", content_type)
            .body(data)
            .send()
            .await;
        log_media_put("material", 1, size, started, &response);
        let response =
            response.map_err(|error| MediaImageUploadError::Put(network_error(error)))?;
        if !response.status().is_success() {
            return Err(MediaImageUploadError::Put(
                upload_put_error(response, "markdown image upload failed").await,
            ));
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim_matches('"').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| md5.to_owned());
        let completed: UploadedMediaImage = self
            .request(
                Method::POST,
                MEDIA_IMAGE_COMPLETE,
                &[],
                &[],
                Some(&json!({"upload_id": prepared.upload_id, "md5": etag})),
            )
            .await
            .map_err(MediaImageUploadError::Qq)?;
        if !completed.url.starts_with("qqbot-media://") {
            return Err(MediaImageUploadError::Qq(Error::decode(
                "media-image complete omitted a usable url",
            )));
        }
        Ok(completed)
    }

    /// 上传 Markdown 图片素材，返回 `qqbot-media://image/v1/<token>`。
    pub async fn upload_markdown_image(
        &self,
        data: &[u8],
        file_name: &str,
        content_type: &str,
    ) -> Result<String, Error> {
        Ok(self
            .upload_media_image(data, file_name, content_type)
            .await?
            .url)
    }

    /// 分页查询有效 Markdown 图片素材列表。
    pub async fn media_images(&self, cursor: Option<&str>) -> Result<Value, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor));
        }
        self.request(Method::GET, MEDIA_IMAGES, &[], &query, None)
            .await
    }

    /// 删除已上传的 Markdown 图片素材，释放配额。
    pub async fn delete_media_image(&self, image_id: &str) -> Result<(), Error> {
        let image_id = path_segment(image_id, "image_id")?;
        self.request::<serde::de::IgnoredAny>(
            Method::DELETE,
            MEDIA_IMAGE_DELETE,
            &[image_id],
            &[],
            None,
        )
        .await
        .map(|_| ())
    }
}
