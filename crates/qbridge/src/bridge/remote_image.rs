//! 将调用方提供的 HTTP(S) 图片流式写入临时文件，探测尺寸后交给 QQ 上传。

use crate::error::ActionError;
use reqwest::{Client, dns, redirect};
use std::{
    io::{self, BufRead, BufReader, Seek},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt;
use url::{Host, Url};

pub(super) struct RemoteImage {
    pub path: TempPath,
    pub dimensions: (u32, u32),
    pub file_name: &'static str,
}

pub(super) fn is_http_url(value: &str) -> bool {
    value.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
                || matches!(
                    ip.octets(),
                    [0, ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [198, 18..=19, ..]
                        | [240..=255, ..]
                ))
        }
        // 仅接受全局单播，排除 6to4 和文档地址。
        IpAddr::V6(ip) => {
            (ip.segments()[0] & 0xe000) == 0x2000
                && !matches!(ip.segments(), [0x2002, ..] | [0x2001, 0 | 0xdb8, ..])
        }
    }
}

fn public_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host() {
            Some(Host::Domain(host)) => {
                let host = host.trim_end_matches('.');
                host != "localhost" && !host.ends_with(".localhost") && !host.ends_with(".local")
            }
            Some(Host::Ipv4(ip)) => public_ip(ip.into()),
            Some(Host::Ipv6(ip)) => public_ip(ip.into()),
            None => false,
        }
}

struct PublicDns;
impl dns::Resolve for PublicDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            let addrs: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| public_ip(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(io::Error::other("image host has no public address").into());
            }
            Ok(Box::new(addrs.into_iter()) as dns::Addrs)
        })
    }
}

pub(super) fn client_builder(proxy: Option<reqwest::Proxy>) -> reqwest::ClientBuilder {
    let builder = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .redirect(redirect::Policy::custom(|attempt| {
            if !public_url(attempt.url()) {
                attempt.error("image redirect requires a public HTTP(S) URL")
            } else if attempt.previous().len() >= 10 {
                attempt.error("too many image redirects")
            } else {
                attempt.follow()
            }
        }));
    match proxy {
        Some(proxy) => builder.proxy(proxy),
        None => builder.dns_resolver(Arc::new(PublicDns)),
    }
}

fn http_error(error: reqwest::Error) -> ActionError {
    ActionError::BadParam(format!(
        "cannot download image: {}",
        qbridge_qq::diagnostics::http(error)
    ))
}

fn file_error(error: io::Error) -> ActionError {
    ActionError::Storage(format!("cannot access temporary image file: {error}"))
}

pub(super) async fn download(
    client: &Client,
    url: &str,
    limit: usize,
) -> Result<RemoteImage, ActionError> {
    let url = Url::parse(url)
        .map_err(|error| ActionError::BadParam(format!("invalid image URL: {error}")))?;
    if !public_url(&url) {
        return Err(ActionError::BadParam(
            "image requires a public HTTP(S) URL without credentials".into(),
        ));
    }
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(http_error)?;
    let too_large = || {
        ActionError::BadParam(format!(
            "downloaded image exceeds the {limit} byte upload limit"
        ))
    };
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(too_large());
    }
    let (file, path) = tokio::task::spawn_blocking(|| {
        let dir = std::env::temp_dir();
        std::fs::create_dir_all(&dir)?;
        Ok(NamedTempFile::new_in(dir)?.into_parts())
    })
    .await
    .map_err(|e| ActionError::Storage(e.to_string()))?
    .map_err(file_error)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut len = 0;
    while let Some(bytes) = response.chunk().await.map_err(http_error)? {
        if bytes.len() > limit - len {
            return Err(too_large());
        }
        len += bytes.len();
        file.write_all(&bytes).await.map_err(file_error)?;
    }
    file.flush().await.map_err(file_error)?;
    let file = file.into_std().await;
    tokio::task::spawn_blocking(move || inspect(file, path))
        .await
        .map_err(|e| ActionError::Storage(e.to_string()))?
}

fn inspect(file: std::fs::File, path: TempPath) -> Result<RemoteImage, ActionError> {
    use imagesize::ImageType;
    let invalid =
        |e| ActionError::BadParam(format!("cannot read downloaded image dimensions: {e}"));
    let mut reader = BufReader::new(file);
    reader.rewind().map_err(file_error)?;
    let kind = imagesize::image_type(reader.fill_buf().map_err(file_error)?).map_err(invalid)?;
    let size = kind.reader_size(&mut reader).map_err(invalid)?;
    let (Ok(width), Ok(height)) = (u32::try_from(size.width), u32::try_from(size.height)) else {
        return Err(ActionError::BadParam(
            "image dimensions exceed the supported range".into(),
        ));
    };
    if width == 0 || height == 0 {
        return Err(ActionError::BadParam(
            "image has zero width or height".into(),
        ));
    }
    let file_name = match kind {
        ImageType::Png => "image.png",
        ImageType::Jpeg => "image.jpg",
        ImageType::Gif => "image.gif",
        ImageType::Webp => "image.webp",
        ImageType::Bmp => "image.bmp",
        ImageType::Ico => "image.ico",
        ImageType::Tiff => "image.tiff",
        ImageType::Jxl => "image.jxl",
        ImageType::Heif(imagesize::Compression::Av1) => "image.avif",
        ImageType::Heif(_) => "image.heif",
        _ => "image.bin",
    };
    Ok(RemoteImage {
        path,
        file_name,
        dimensions: (width, height),
    })
}

impl RemoteImage {
    pub(super) async fn upload(
        &self,
        bridge: &super::Bridge,
        name: Option<&str>,
    ) -> Result<qbridge_qq::UploadedMediaImage, ActionError> {
        let data = tokio::fs::read(&self.path).await.map_err(file_error)?;
        Ok(bridge
            .qq
            .upload_media_image(
                &data,
                name.unwrap_or(self.file_name),
                super::markdown_image::content_type(self.file_name),
            )
            .await?)
    }
}

#[cfg(test)]
mod tests;
