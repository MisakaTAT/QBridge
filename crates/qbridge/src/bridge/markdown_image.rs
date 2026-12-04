//! QQ Markdown 图片的素材上传与正文渲染。

use super::{
    Bridge,
    local_image::LocalImage,
    markdown::{link_destination, push_text},
    plan::MediaSource,
    remote_image::{ImageBytes, host_for_log},
};
use crate::error::ActionError;
use qbridge_qq::limits::MARKDOWN_IMAGE_MAX_BYTES;
use std::collections::HashMap;

pub(super) const TOO_LARGE: &str = "[图片过大]";

pub(super) struct MarkdownImage {
    pub url: String,
    pub dimensions: Option<(u32, u32)>,
}

pub(super) fn render(url: &str, dimensions: Option<(u32, u32)>) -> String {
    let url = link_destination(url);
    match dimensions {
        Some((width, height)) => format!("![图片 #{width}px #{height}px]({url})"),
        None => format!("![图片]({url})"),
    }
}

/// 同一条消息内重复引用相同 URL 时共用解析结果
#[derive(Default)]
pub(super) struct RemoteImages(HashMap<String, Result<MarkdownImage, ActionError>>);

impl RemoteImages {
    pub(super) async fn get(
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
    let remote = &bridge.remote_images;
    if remote.uses_material(url)? {
        let image = remote.download(url).await?;
        check_download_size(&image)?;
        return upload(bridge, &image, image.file_name).await;
    }
    let dimensions = match remote.probe(url).await {
        Ok(Some(size)) => Some(size),
        Err(ActionError::ShuttingDown) => return Err(ActionError::ShuttingDown),
        result => {
            tracing::warn!(
                host = host_for_log(url),
                reason = result.err().map(|error| error.message()),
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

pub(super) fn check_download_size(image: &ImageBytes) -> Result<(), ActionError> {
    if image.bytes.len() > MARKDOWN_IMAGE_MAX_BYTES {
        return Err(ActionError::ImageTooLarge {
            bytes: image.bytes.len() as u64,
            limit_bytes: MARKDOWN_IMAGE_MAX_BYTES,
        });
    }
    Ok(())
}

pub(super) async fn resolve(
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

pub(super) async fn upload_file(
    bridge: &Bridge,
    path: &std::path::Path,
    file_name: &str,
) -> Result<MarkdownImage, ActionError> {
    let image = bridge
        .local_images
        .load(&bridge.image_tasks, path, MARKDOWN_IMAGE_MAX_BYTES)
        .await?;
    let LocalImage::Memory(image) = &**image else {
        unreachable!()
    };
    upload(bridge, image, file_name).await
}

pub(super) async fn upload(
    bridge: &Bridge,
    image: &ImageBytes,
    file_name: &str,
) -> Result<MarkdownImage, ActionError> {
    let url = bridge.materials.reuse_or_upload(image, file_name).await?;
    Ok(MarkdownImage {
        url,
        dimensions: image.dimensions,
    })
}

pub(super) fn log_replacement(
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

pub(super) fn push_placeholder(output: &mut String, following: bool) {
    push_text(output, TOO_LARGE);
    if following {
        push_text(output, "\n");
    }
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
