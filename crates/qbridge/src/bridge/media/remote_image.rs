//! 图片图源选路、按 URL 合并的尺寸探测和内存下载

use super::flight::{FlightValue, Flights, ImageTasks};
use crate::{error::ActionError, store::Store};
use bytes::Bytes;
use md5::{Digest, Md5};
use qbridge_qq::limits::IMAGE_DOWNLOAD_MAX_BYTES;
use reqwest::{
    Client, Response, StatusCode,
    header::{LOCATION, RANGE},
    redirect,
};
use std::{
    net::IpAddr,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::{Host, Url};

const PREFIX_BYTES: usize = 64 * 1024;
const MEMORY_UNIT: usize = 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 10;

type Dimensions = (u32, u32);
pub(super) type DownloadedImage = Arc<FlightValue<String, ImageBytes>>;

pub(in crate::bridge) struct ImageBytes {
    pub(super) bytes: Bytes,
    pub(super) md5: String,
    pub(super) dimensions: Option<Dimensions>,
    pub(in crate::bridge) file_name: &'static str,
}

impl ImageBytes {
    pub(in crate::bridge) fn new(bytes: Bytes) -> Self {
        let file_name = image_file_name(&bytes);
        Self {
            md5: format!("{:x}", Md5::digest(&bytes)),
            dimensions: dimensions(&bytes),
            bytes,
            file_name,
        }
    }
}

pub(in crate::bridge) fn detect_image_file_name(bytes: &[u8]) -> Option<&'static str> {
    use imagesize::ImageType;
    match imagesize::image_type(bytes) {
        Ok(ImageType::Png) => Some("image.png"),
        Ok(ImageType::Jpeg) => Some("image.jpg"),
        Ok(ImageType::Gif) => Some("image.gif"),
        Ok(ImageType::Webp) => Some("image.webp"),
        Ok(ImageType::Bmp) => Some("image.bmp"),
        Ok(ImageType::Ico) => Some("image.ico"),
        Ok(ImageType::Tiff) => Some("image.tiff"),
        Ok(ImageType::Jxl) => Some("image.jxl"),
        Ok(ImageType::Heif(imagesize::Compression::Av1)) => Some("image.avif"),
        Ok(ImageType::Heif(_)) => Some("image.heif"),
        _ => None,
    }
}

pub(super) fn image_file_name(bytes: &[u8]) -> &'static str {
    detect_image_file_name(bytes).unwrap_or("image.bin")
}

fn dimensions(bytes: &[u8]) -> Option<Dimensions> {
    let size = imagesize::blob_size(bytes).ok()?;
    let width = u32::try_from(size.width).ok()?;
    let height = u32::try_from(size.height).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

pub(in crate::bridge) fn is_http_url(value: &str) -> bool {
    value.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn is_local_or_private_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || is_cgnat
}

fn direct_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => is_local_or_private_ipv4(ip),
        Some(Host::Ipv6(ip)) => match IpAddr::V6(ip).to_canonical() {
            IpAddr::V4(ip) => is_local_or_private_ipv4(ip),
            IpAddr::V6(ip) => {
                ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
            }
        },
        Some(Host::Domain(host)) => {
            let trimmed = host.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
                || trimmed.to_ascii_lowercase().ends_with(".localhost")
        }
        None => false,
    }
}

fn parse_url(url: &str) -> Result<Url, ActionError> {
    let url = Url::parse(url)
        .map_err(|error| ActionError::BadParam(format!("invalid image URL: {error}")))?;
    check_scheme(&url)?;
    Ok(url)
}

fn check_scheme(url: &Url) -> Result<(), ActionError> {
    if matches!(url.scheme(), "http" | "https") && url.host().is_some() {
        Ok(())
    } else {
        Err(ActionError::BadParam("image URL must use HTTP(S)".into()))
    }
}

pub(in crate::bridge) fn host_for_log(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

fn client_builder(proxy: Option<reqwest::Proxy>) -> reqwest::ClientBuilder {
    // 图片本身已是压缩格式；关闭 gzip 以保留 Content-Length，方便按实际大小预占内存预算。
    let builder = Client::builder()
        .no_proxy()
        .no_gzip()
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect::Policy::none());
    match proxy {
        Some(proxy) => builder.proxy(proxy),
        None => builder,
    }
}

fn http_error(error: reqwest::Error) -> ActionError {
    ActionError::BadParam(format!(
        "cannot download image: {}",
        qbridge_qq::diagnostics::http(error)
    ))
}

#[derive(Clone)]
pub(super) struct RemoteImages {
    store: Store,
    tasks: ImageTasks,
    ttl: i64,
    direct: Arc<OnceLock<Result<Client, ActionError>>>,
    proxy: Option<Result<Client, ActionError>>,
    force_domains: Arc<[String]>,
    budget_bytes: usize,
    budget: Arc<Semaphore>,
    prefix_slots: Arc<Semaphore>,
    downloads: Flights<String, ImageBytes>,
    probes: Flights<String, Option<Dimensions>>,
}

impl RemoteImages {
    pub(super) fn new(store: Store, tasks: ImageTasks) -> Self {
        let budget_bytes = crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB * 1024 * 1024;
        Self {
            store,
            tasks,
            ttl: crate::bridge::DEFAULT_IMAGE_URL_TTL,
            direct: Arc::default(),
            proxy: None,
            force_domains: Arc::default(),
            budget_bytes,
            budget: Arc::new(Semaphore::new(budget_bytes / MEMORY_UNIT)),
            prefix_slots: Arc::new(Semaphore::new(32)),
            downloads: Flights::default(),
            probes: Flights::default(),
        }
    }

    pub(super) fn configure(
        &mut self,
        proxy: Option<reqwest::Proxy>,
        domains: Vec<String>,
        budget_bytes: usize,
        ttl: i64,
    ) {
        self.ttl = ttl;
        self.proxy = proxy.map(|proxy| client_builder(Some(proxy)).build().map_err(http_error));
        self.force_domains = domains.into();
        self.budget_bytes = budget_bytes;
        self.budget = Arc::new(Semaphore::new(budget_bytes / MEMORY_UNIT));
    }

    pub(super) fn resolve_host(&mut self, host: &str, address: std::net::SocketAddr) {
        self.direct = Arc::new(OnceLock::from(
            client_builder(None)
                .resolve(host, address)
                .build()
                .map_err(http_error),
        ));
    }

    pub(super) fn uses_material(&self, url: &str) -> Result<bool, ActionError> {
        let url = parse_url(url)?;
        if direct_host(&url) {
            return Ok(true);
        }
        let Some(Host::Domain(host)) = url.host() else {
            return Ok(false);
        };
        let host = host.trim_end_matches('.');
        Ok(self
            .force_domains
            .iter()
            .any(|domain| match domain.strip_prefix("*.") {
                Some(suffix) => host
                    .strip_suffix(suffix)
                    .and_then(|prefix| prefix.strip_suffix('.'))
                    .is_some_and(|subdomain| !subdomain.is_empty()),
                None => host == domain,
            }))
    }

    async fn get(&self, mut url: Url, prefix: bool) -> Result<Response, ActionError> {
        let started = Instant::now();
        for hop in 0..=MAX_REDIRECTS {
            let proxy = self.proxy.as_ref().filter(|_| !direct_host(&url));
            let client = match proxy {
                Some(client) => client,
                None => self
                    .direct
                    .get_or_init(|| client_builder(None).build().map_err(http_error)),
            }
            .as_ref()
            .map_err(Clone::clone)?;
            let host = url.host_str().unwrap_or_default().to_owned();
            let mut request = client
                .get(url.clone())
                .timeout(REQUEST_TIMEOUT.saturating_sub(started.elapsed()));
            if prefix {
                request = request.header(RANGE, "bytes=0-65535");
            }
            let result = request.send().await;
            tracing::debug!(
                host,
                proxy_used = proxy.is_some(),
                prefix,
                hop,
                http_status = result
                    .as_ref()
                    .ok()
                    .map(|response| response.status().as_u16()),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "image source GET"
            );
            let response = result.map_err(http_error)?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            if hop == MAX_REDIRECTS {
                return Err(ActionError::BadParam("too many image redirects".into()));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    ActionError::BadParam("image redirect omitted a valid Location".into())
                })?;
            let previous_direct = direct_host(&url);
            url = url.join(location).map_err(|error| {
                ActionError::BadParam(format!("invalid image redirect: {error}"))
            })?;
            check_scheme(&url)?;
            if !previous_direct && direct_host(&url) {
                return Err(ActionError::BadParam(
                    "image redirect to local or private address is not allowed".into(),
                ));
            }
        }
        unreachable!()
    }

    pub(super) async fn download(&self, url: &str) -> Result<DownloadedImage, ActionError> {
        self.download_with_prefix(url, None).await
    }

    async fn download_with_prefix(
        &self,
        url: &str,
        prepared: Option<PreparedBody>,
    ) -> Result<DownloadedImage, ActionError> {
        let state = self.clone();
        let key = url.to_owned();
        self.downloads.run(&self.tasks, "download_image", key.clone(), true, move || async move {
            let host = host_for_log(&key);
            let started = Instant::now();
            let result = state.read_full(&key, prepared).await;
            let reason = result.as_ref().err().map(ActionError::message);
            tracing::debug!(host, bytes = result.as_ref().ok().map(Bytes::len),
                reason = reason.as_deref(),
                elapsed_ms = started.elapsed().as_millis() as u64, "image download finished");
            let body = result?;
            let image = ImageBytes::new(body);
            if let Err(error) = state.store.images().save_downloaded_image(
                key, image.md5.clone(), image.dimensions, state.store.now().saturating_add(state.ttl)
            ).await {
                tracing::warn!(host, reason = %error, "could not cache downloaded image metadata");
            }
            Ok(image)
        }).await
    }

    async fn read_full(
        &self,
        url: &str,
        prepared: Option<PreparedBody>,
    ) -> Result<Bytes, ActionError> {
        let (mut response, declared, prefix) = match prepared {
            Some(PreparedBody {
                response,
                declared,
                prefix,
                tail,
                slot,
            }) => {
                // 探测转完整下载时立即归还 prefix_slots，避免等待内存预算期间占住探测并发槽位。
                drop(slot);
                (response, declared, Some((prefix, tail)))
            }
            None => {
                let response = self.get(parse_url(url)?, false).await?;
                let declared = response.content_length();
                (response, declared, None)
            }
        };
        response = response.error_for_status().map_err(http_error)?;
        if !response.status().is_success() || response.status() == StatusCode::PARTIAL_CONTENT {
            return Err(ActionError::BadParam(
                "image source did not return a complete response".into(),
            ));
        }
        if let Some(bytes) = declared.filter(|len| *len > IMAGE_DOWNLOAD_MAX_BYTES as u64) {
            return Err(ActionError::ImageTooLarge {
                bytes,
                limit_bytes: IMAGE_DOWNLOAD_MAX_BYTES,
            });
        }
        let budget_ceiling = (self.budget_bytes / MEMORY_UNIT) * MEMORY_UNIT;
        let ceiling = budget_ceiling.min(IMAGE_DOWNLOAD_MAX_BYTES);
        let reserved = declared.map_or(ceiling, |len| len as usize);
        if reserved > ceiling {
            return Err(budget_exceeded());
        }
        let permits = reserved.div_ceil(MEMORY_UNIT);
        if self.budget.available_permits() < permits {
            tracing::debug!(
                host = host_for_log(url),
                bytes = reserved,
                "waiting for image memory budget"
            );
        }
        let mut permit = self
            .budget
            .clone()
            .acquire_many_owned(permits as u32)
            .await
            .map_err(|_| ActionError::ShuttingDown)?;
        let mut data = Vec::with_capacity(reserved.min(PREFIX_BYTES));
        if let Some((prefix, tail)) = prefix {
            append(&mut data, &prefix, reserved, declared.is_some())?;
            append(&mut data, &tail, reserved, declared.is_some())?;
        }
        while let Some(chunk) = response.chunk().await.map_err(http_error)? {
            append(&mut data, &chunk, reserved, declared.is_some())?;
        }
        if declared.is_some_and(|length| length != data.len() as u64) {
            return Err(incomplete_image());
        }
        if data.is_empty() {
            return Err(ActionError::BadParam("image response is empty".into()));
        }
        data.shrink_to_fit();
        let actual_permits = data.len().div_ceil(MEMORY_UNIT).min(permits);
        if actual_permits < permits
            && let Some(kept) = permit.split(actual_permits)
        {
            permit = kept;
        }
        Ok(Bytes::from_owner(BufferedImage {
            data,
            _permit: permit,
        }))
    }

    pub(super) async fn probe(&self, url: &str) -> Result<Option<Dimensions>, ActionError> {
        if let Some(dimensions) = self
            .store
            .images()
            .image_dimensions(url, self.store.now())
            .await?
        {
            tracing::debug!(
                host = host_for_log(url),
                cache_hit = true,
                "image dimensions"
            );
            return Ok(Some(dimensions));
        }
        let state = self.clone();
        let key = url.to_owned();
        let result = self
            .probes
            .run(
                &self.tasks,
                "probe_image",
                key.clone(),
                false,
                move || async move {
                    if let Some(dimensions) = state
                        .store
                        .images()
                        .image_dimensions(&key, state.store.now())
                        .await?
                    {
                        return Ok(Some(dimensions));
                    }
                    state.probe_uncached(&key).await
                },
            )
            .await?;
        Ok(**result)
    }

    async fn probe_uncached(&self, url: &str) -> Result<Option<Dimensions>, ActionError> {
        // 整图在途时先复用结果。超限的大图仍可能从前缀取得尺寸
        let mut download_limit_error = None;
        if let Some(existing) = self.downloads.existing(url) {
            match existing.await {
                Ok(image) => return Ok(image.dimensions),
                Err(error @ ActionError::ImageTooLarge { .. }) => {
                    download_limit_error = Some(error)
                }
                Err(error) => return Err(error),
            }
        }
        let slot = self
            .prefix_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ActionError::ShuttingDown)?;
        let mut response = self.get(parse_url(url)?, true).await?;
        let declared = response.content_length();
        match response.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {}
            // 有的源站拒绝 Range 请求，此时用普通 GET 回退
            StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::RANGE_NOT_SATISFIABLE
            | StatusCode::NOT_IMPLEMENTED => {
                drop(response);
                drop(slot);
                if let Some(error) = download_limit_error {
                    return Err(error);
                }
                return Ok(self.download(url).await?.dimensions);
            }
            _ => {
                return Err(response
                    .error_for_status()
                    .err()
                    .map(http_error)
                    .unwrap_or_else(incomplete_image));
            }
        }
        let mut prefix = Vec::new();
        let mut tail = Bytes::new();
        while prefix.len() < PREFIX_BYTES {
            let Some(chunk) = response.chunk().await.map_err(http_error)? else {
                break;
            };
            let take = (PREFIX_BYTES - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
            if let Some(size) = dimensions(&prefix) {
                drop(response);
                drop(slot);
                let now = self.store.now();
                if let Err(error) = self
                    .store
                    .images()
                    .save_probed_dimensions(url.to_owned(), size, now, now.saturating_add(self.ttl))
                    .await
                {
                    tracing::warn!(host = host_for_log(url), reason = %error, "could not cache image dimensions");
                }
                return Ok(Some(size));
            }
            if take < chunk.len() {
                tail = chunk.slice(take..);
            }
        }
        if let Some(error) = download_limit_error {
            return Err(error);
        }
        tracing::debug!(
            host = host_for_log(url),
            "image probe needs a complete download"
        );
        let prepared = (response.status() == StatusCode::OK).then_some(PreparedBody {
            response,
            declared,
            prefix,
            tail,
            slot,
        });
        Ok(self.download_with_prefix(url, prepared).await?.dimensions)
    }
}

struct PreparedBody {
    response: Response,
    declared: Option<u64>,
    prefix: Vec<u8>,
    tail: Bytes,
    slot: OwnedSemaphorePermit,
}

struct BufferedImage {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for BufferedImage {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

fn append(
    data: &mut Vec<u8>,
    chunk: &[u8],
    reserved: usize,
    declared: bool,
) -> Result<(), ActionError> {
    let bytes = data.len() + chunk.len();
    if bytes > IMAGE_DOWNLOAD_MAX_BYTES {
        return Err(ActionError::ImageTooLarge {
            bytes: bytes as u64,
            limit_bytes: IMAGE_DOWNLOAD_MAX_BYTES,
        });
    }
    if bytes > reserved {
        return Err(if declared {
            incomplete_image()
        } else {
            budget_exceeded()
        });
    }
    data.extend_from_slice(chunk);
    Ok(())
}

fn budget_exceeded() -> ActionError {
    ActionError::BadParam("image exceeds the configured download memory budget".into())
}

fn incomplete_image() -> ActionError {
    ActionError::BadParam("image response does not match the expected complete body".into())
}

#[cfg(test)]
mod tests;
