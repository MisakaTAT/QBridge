//! QQ Markdown 图片的素材上传与正文渲染。

use super::remote_image::{ImageBytes, host_for_log};
use crate::{
    bridge::{
        Bridge,
        markdown::{link_destination, push_text},
        plan::MediaSource,
    },
    error::ActionError,
};
use qbridge_qq::limits::MARKDOWN_IMAGE_MAX_BYTES;
use std::collections::HashMap;

pub(in crate::bridge) const TOO_LARGE: &str = "[图片过大]";

pub(in crate::bridge) struct MarkdownImage {
    pub url: String,
    pub dimensions: Option<(u32, u32)>,
}

pub(in crate::bridge) fn render(url: &str, dimensions: Option<(u32, u32)>) -> String {
    let url = link_destination(url);
    match dimensions {
        Some((width, height)) => format!("![图片 #{width}px #{height}px]({url})"),
        None => format!("![图片]({url})"),
    }
}

/// 同一条消息内重复引用相同 URL 时共用解析结果
#[derive(Default)]
pub(in crate::bridge) struct RemoteImages(HashMap<String, Result<MarkdownImage, ActionError>>);

impl RemoteImages {
    pub(in crate::bridge) async fn get(
        &mut self,
        bridge: &Bridge,
        url: &str,
    ) -> Result<&MarkdownImage, ActionError> {
        use std::collections::hash_map::Entry;
        let result = match self.0.entry(url.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(resolve_remote(bridge, url).await),
        };
        result.as_ref().map_err(Clone::clone)
    }
}

async fn resolve_remote(bridge: &Bridge, url: &str) -> Result<MarkdownImage, ActionError> {
    let remote = &bridge.media.remote_images;
    if remote.uses_material(url)? {
        let image = remote.download(url).await?;
        return upload_with_origin(
            bridge,
            &image,
            image.file_name,
            super::materials::ImageOrigin::Downloaded,
        )
        .await;
    }
    let dimensions = match remote.probe(url).await {
        Ok(Some(size)) => Some(size),
        Err(ActionError::ShuttingDown) => return Err(ActionError::ShuttingDown),
        result => {
            let reason = result.as_ref().err().map(ActionError::message);
            tracing::warn!(
                host = host_for_log(url),
                reason = reason.as_deref(),
                "image dimensions unavailable; sending original URL"
            );
            None
        }
    };
    Ok(MarkdownImage {
        url: url.to_owned(),
        dimensions,
    })
}

pub(in crate::bridge) async fn resolve(
    bridge: &Bridge,
    images: &mut RemoteImages,
    source: &MediaSource,
    file_name: &str,
) -> Result<String, ActionError> {
    let image = match source {
        MediaSource::Url(url) => {
            let image = images.get(bridge, url).await?;
            return Ok(render(&image.url, image.dimensions));
        }
        MediaSource::Bytes(bytes) => {
            upload(bridge, &ImageBytes::new(bytes.clone()), file_name).await?
        }
        MediaSource::File(path) => upload_file(bridge, path, file_name).await?,
    };
    Ok(render(&image.url, image.dimensions))
}

pub(in crate::bridge) async fn upload_file(
    bridge: &Bridge,
    path: &std::path::Path,
    file_name: &str,
) -> Result<MarkdownImage, ActionError> {
    let image = bridge
        .media
        .local_images
        .load(&bridge.media.tasks, path, MARKDOWN_IMAGE_MAX_BYTES)
        .await?;
    upload(bridge, image.as_memory()?, file_name).await
}

pub(in crate::bridge) async fn upload(
    bridge: &Bridge,
    image: &ImageBytes,
    file_name: &str,
) -> Result<MarkdownImage, ActionError> {
    upload_with_origin(
        bridge,
        image,
        file_name,
        super::materials::ImageOrigin::LocalOrInline,
    )
    .await
}

async fn upload_with_origin(
    bridge: &Bridge,
    image: &ImageBytes,
    file_name: &str,
    origin: super::materials::ImageOrigin,
) -> Result<MarkdownImage, ActionError> {
    let url = bridge
        .media
        .materials
        .reuse_or_upload(image, file_name, origin)
        .await?;
    Ok(MarkdownImage {
        url,
        dimensions: image.dimensions,
    })
}

pub(in crate::bridge) fn log_replacement(
    error: ActionError,
    entry: &str,
    url: &str,
) -> Result<(), ActionError> {
    let ActionError::ImageTooLarge { bytes, limit_bytes } = error else {
        return Err(error);
    };
    tracing::warn!(
        entry,
        host = host_for_log(url),
        bytes,
        limit_bytes,
        "oversized markdown image replaced with text"
    );
    Ok(())
}

pub(in crate::bridge) fn push_placeholder(output: &mut String) {
    push_text(output, TOO_LARGE);
}

pub(super) fn content_type(file_name: &str) -> &'static str {
    match file_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heif" => "image/heif",
        "jxl" => "image/jxl",
        "bin" => "application/octet-stream",
        _ => "image/png",
    }
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn markdown_image_uses_dimensions_only_when_known() {
        assert_eq!(
            render("https://example.com/a.png", Some((290, 75))),
            "![图片 #290px #75px](https://example.com/a.png)"
        );
        assert_eq!(
            render("https://example.com/a.png", None),
            "![图片](https://example.com/a.png)"
        );
    }
}
