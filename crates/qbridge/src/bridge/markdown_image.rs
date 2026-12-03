//! QQ Markdown 图片的素材上传与正文渲染。

use super::{Bridge, markdown::link_destination, plan::MediaSource};
use crate::error::ActionError;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::path::Path;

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

pub(super) async fn resolve(
    bridge: &Bridge,
    source: &MediaSource,
    file_name: &str,
) -> Result<String, ActionError> {
    let data = match source {
        MediaSource::Url(url) => return Ok(render(url, None)),
        MediaSource::Base64(encoded) => STANDARD
            .decode(encoded)
            .map_err(|error| ActionError::BadParam(format!("invalid image base64: {error}")))?,
        MediaSource::File(path) => read_file(path).await?,
    };
    let image = upload(bridge, &data, file_name).await?;
    Ok(render(&image.url, image.dimensions))
}

pub(super) async fn read_file(path: &Path) -> Result<Vec<u8>, ActionError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| ActionError::BadParam(format!("cannot inspect image file: {error}")))?;
    if !metadata.is_file() || metadata.len() > qbridge_qq::limits::MARKDOWN_IMAGE_MAX_BYTES as u64 {
        return Err(ActionError::BadParam(
            "markdown image must be a regular file of at most 10 MB".into(),
        ));
    }
    tokio::fs::read(path)
        .await
        .map_err(|error| ActionError::BadParam(format!("cannot read image file: {error}")))
}

pub(super) async fn upload(
    bridge: &Bridge,
    data: &[u8],
    file_name: &str,
) -> Result<MarkdownImage, ActionError> {
    let dimensions = imagesize::blob_size(data).ok().and_then(|size| {
        let width = u32::try_from(size.width).ok()?;
        let height = u32::try_from(size.height).ok()?;
        (width > 0 && height > 0).then_some((width, height))
    });
    let url = bridge
        .qq
        .upload_markdown_image(data, file_name, content_type(file_name))
        .await?;
    Ok(MarkdownImage { url, dimensions })
}

fn content_type(file_name: &str) -> &'static str {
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
