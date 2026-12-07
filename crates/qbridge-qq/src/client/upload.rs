use super::{
    Client, GROUP_FILES, USER_FILES,
    http::{log_media_put, network_error, upload_put_error},
};
use crate::{error::Error, limits::MD5_10M_BYTES, message::UploadedMedia, openid::Peer};
use bytes::Bytes;
use futures_util::StreamExt;
use md5::{Digest, Md5};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use std::{
    fmt::Write as _,
    io::SeekFrom,
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Mutex,
};

const USER_UPLOAD_PREPARE: &str = "/v2/users/{openid}/upload_prepare";
const GROUP_UPLOAD_PREPARE: &str = "/v2/groups/{openid}/upload_prepare";
const USER_UPLOAD_PART_FINISH: &str = "/v2/users/{openid}/upload_part_finish";
const GROUP_UPLOAD_PART_FINISH: &str = "/v2/groups/{openid}/upload_part_finish";

/// 大于此阈值的数据在 `spawn_blocking` 中计算哈希，避免阻塞 Tokio 异步工作线程。
const HASH_OFFLOAD_BYTES: usize = 64 * 1024;
const STREAM_HASH_BUFFER_BYTES: usize = 256 * 1024;

#[derive(Debug, Deserialize)]
struct UploadPrepare {
    upload_id: String,
    #[serde(default)]
    block_size: Option<Value>,
    #[serde(default)]
    parts: Vec<UploadPart>,
    #[serde(default)]
    upload_config: Option<UploadConfig>,
}

impl UploadPrepare {
    fn concurrency(&self) -> usize {
        self.upload_config
            .as_ref()
            .and_then(|config| config.concurrency.as_ref())
            .and_then(size_value)
            .unwrap_or(1)
            .clamp(1, 16)
    }

    fn retry_delay(&self) -> Duration {
        self.upload_config
            .as_ref()
            .and_then(|config| config.retry_delay.as_ref())
            .and_then(seconds_value)
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| Duration::from_secs_f64(seconds.min(30.0)))
            .unwrap_or(Duration::from_secs(1))
    }
}

#[derive(Debug, Deserialize)]
struct UploadConfig {
    #[serde(default)]
    concurrency: Option<Value>,
    #[serde(default)]
    retry_delay: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct UploadPart {
    index: u64,
    presigned_url: String,
    #[serde(default)]
    block_size: Option<Value>,
}

fn size_value(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number
            .as_u64()
            .and_then(|value| usize::try_from(value).ok()),
        _ => None,
    }
}

fn seconds_value(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn retryable(error: &Error) -> bool {
    error.is_chunk_retryable()
}

struct StreamHashers {
    md5: Md5,
    sha1: Sha1,
    md5_10m: Md5,
    total: usize,
}

impl StreamHashers {
    fn new() -> Self {
        Self {
            md5: Md5::new(),
            sha1: Sha1::new(),
            md5_10m: Md5::new(),
            total: 0,
        }
    }

    fn update(&mut self, chunk: &[u8]) {
        self.md5.update(chunk);
        self.sha1.update(chunk);
        if self.total < MD5_10M_BYTES {
            let take = chunk.len().min(MD5_10M_BYTES - self.total);
            self.md5_10m.update(&chunk[..take]);
        }
        self.total = self.total.saturating_add(chunk.len());
    }

    fn finalize(self) -> MediaHashes {
        MediaHashes {
            size: self.total as u64,
            md5: hex(self.md5.finalize().as_slice()),
            sha1: hex(self.sha1.finalize().as_slice()),
            md5_10m: hex(self.md5_10m.finalize().as_slice()),
        }
    }
}

/// 分片上传前按完整文件计算的大小与摘要
pub struct MediaHashes {
    pub size: u64,
    pub md5: String,
    sha1: String,
    md5_10m: String,
}

impl MediaHashes {
    /// 从打开的文件流式读取摘要，并将大块哈希计算卸载到阻塞线程池。
    pub async fn read(file: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Self, Error> {
        let mut hashers = StreamHashers::new();
        let mut buffer = vec![0u8; STREAM_HASH_BUFFER_BYTES];
        loop {
            let mut filled = 0;
            while filled < buffer.len() {
                let read = file.read(&mut buffer[filled..]).await.map_err(|error| {
                    Error::decode(format!("cannot read local media file: {error}"))
                })?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            if filled == 0 {
                break;
            }
            if filled >= HASH_OFFLOAD_BYTES {
                let (updated, reused) = tokio::task::spawn_blocking(move || {
                    hashers.update(&buffer[..filled]);
                    (hashers, buffer)
                })
                .await
                .map_err(|error| Error::decode(format!("media hashing task failed: {error}")))?;
                hashers = updated;
                buffer = reused;
            } else {
                hashers.update(&buffer[..filled]);
            }
        }
        Ok(hashers.finalize())
    }

    async fn of_bytes(data: Bytes, md5: String) -> Result<Self, Error> {
        if data.len() < HASH_OFFLOAD_BYTES {
            return Ok(Self {
                size: data.len() as u64,
                md5,
                sha1: sha1_hex(&data),
                md5_10m: md5_hex(&data[..data.len().min(MD5_10M_BYTES)]),
            });
        }
        tokio::task::spawn_blocking(move || Self {
            size: data.len() as u64,
            md5,
            sha1: sha1_hex(&data),
            md5_10m: md5_hex(&data[..data.len().min(MD5_10M_BYTES)]),
        })
        .await
        .map_err(|error| Error::decode(format!("media hashing task failed: {error}")))
    }
}

#[derive(Clone, Copy)]
enum ChunkSource<'a> {
    Memory(&'a Bytes),
    File(&'a Mutex<tokio::fs::File>),
}

impl ChunkSource<'_> {
    async fn read_part(self, offset: u64, size: usize) -> Result<Bytes, Error> {
        let file = match self {
            Self::Memory(data) => {
                let offset = offset as usize;
                return Ok(data.slice(offset..offset + size));
            }
            Self::File(file) => file,
        };
        // 同一个打开文件的游标由锁保护，PUT 和确认在锁外并发
        let mut file = file.lock().await;
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|error| Error::decode(format!("cannot seek local media file: {error}")))?;
        let mut chunk = vec![0u8; size];
        file.read_exact(&mut chunk)
            .await
            .map_err(|error| Error::decode(format!("cannot read local media part: {error}")))?;
        Ok(chunk.into())
    }
}

pub(super) async fn md5_hex_async(data: Bytes) -> Result<String, Error> {
    if data.len() < HASH_OFFLOAD_BYTES {
        return Ok(md5_hex(&data));
    }
    tokio::task::spawn_blocking(move || md5_hex(&data))
        .await
        .map_err(|error| Error::decode(format!("media hashing task failed: {error}")))
}

pub(super) async fn sha1_hex_async(data: Bytes) -> Result<String, Error> {
    if data.len() < HASH_OFFLOAD_BYTES {
        return Ok(sha1_hex(&data));
    }
    tokio::task::spawn_blocking(move || sha1_hex(&data))
        .await
        .map_err(|error| Error::decode(format!("media hashing task failed: {error}")))
}

fn md5_hex(data: &[u8]) -> String {
    hex(Md5::digest(data).as_slice())
}

fn sha1_hex(data: &[u8]) -> String {
    hex(Sha1::digest(data).as_slice())
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

impl Client {
    /// 分片上传完整媒体字节
    ///
    /// 流程：upload_prepare → PUT 到预签名 URL → upload_part_finish →
    /// 调用 /files 携带 upload_id 合并。文件只应传给同场景的接收方
    pub async fn upload_media_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        data: &[u8],
    ) -> Result<UploadedMedia, Error> {
        let bytes = Bytes::copy_from_slice(data);
        let md5 = md5_hex_async(bytes.clone()).await?;
        self.upload_bytes_chunked(to, file_type, file_name, &bytes, &md5)
            .await
    }

    /// 从共享缓冲区分片上传，md5 必须来自同一份完整字节
    pub async fn upload_bytes_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        data: &Bytes,
        md5: &str,
    ) -> Result<UploadedMedia, Error> {
        let hashes = MediaHashes::of_bytes(data.clone(), md5.to_owned()).await?;
        self.upload_chunked(to, file_type, file_name, ChunkSource::Memory(data), &hashes)
            .await
    }

    /// 从本地文件分片上传，流式计算哈希，不把整个文件读入内存。
    pub async fn upload_file_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        path: &Path,
    ) -> Result<UploadedMedia, Error> {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|error| Error::decode(format!("cannot open local media file: {error}")))?;
        let hashes = MediaHashes::read(&mut file).await?;
        self.upload_open_file_chunked(to, file_type, file_name, &Mutex::new(file), &hashes)
            .await
    }

    /// 复用桥接层已经读取并校验过的文件与摘要
    pub async fn upload_open_file_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        file: &Mutex<tokio::fs::File>,
        hashes: &MediaHashes,
    ) -> Result<UploadedMedia, Error> {
        self.upload_chunked(to, file_type, file_name, ChunkSource::File(file), hashes)
            .await
    }

    async fn upload_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        source: ChunkSource<'_>,
        hashes: &MediaHashes,
    ) -> Result<UploadedMedia, Error> {
        let size = hashes.size;
        if size == 0 {
            return Err(Error::decode("cannot upload empty media"));
        }
        let prepare = self
            .prepare_chunked(to, file_type, file_name, hashes)
            .await?;
        if prepare.upload_id.is_empty() {
            return Err(Error::decode("upload_prepare omitted upload_id"));
        }
        if prepare.parts.is_empty() {
            return Err(Error::decode("upload_prepare omitted parts"));
        }
        let default_size = prepare.block_size.as_ref().and_then(size_value);
        let delay = prepare.retry_delay();
        let concurrency = prepare.concurrency();
        let mut parts = Vec::with_capacity(prepare.parts.len());
        let mut offset = 0u64;
        for part in &prepare.parts {
            if part.presigned_url.is_empty() {
                return Err(Error::decode("upload part omitted presigned_url"));
            }
            let part_size = part
                .block_size
                .as_ref()
                .and_then(size_value)
                .or(default_size)
                .filter(|size| *size > 0)
                .ok_or_else(|| Error::decode("upload part omitted a valid block_size"))?;
            let end = offset
                .checked_add(part_size as u64)
                .filter(|end| *end <= size)
                .ok_or_else(|| Error::decode("upload part size exceeds file"))?;
            parts.push((part.clone(), offset, part_size));
            offset = end;
        }
        if offset != size {
            return Err(Error::decode("upload parts do not cover the file"));
        }
        let upload_id = &prepare.upload_id;
        let mut stream =
            futures_util::stream::iter(parts.into_iter().map(|(part, offset, size)| async move {
                let chunk = source.read_part(offset, size).await?;
                self.put_chunk_retry(&part.presigned_url, &chunk, delay)
                    .await?;
                self.finish_part(to, upload_id, &part, &chunk, delay).await
            }))
            .buffer_unordered(concurrency);
        while let Some(result) = stream.next().await {
            result?;
        }
        self.complete_chunked(to, file_type, file_name, size, upload_id)
            .await
    }

    async fn prepare_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        hashes: &MediaHashes,
    ) -> Result<UploadPrepare, Error> {
        let route = match to {
            Peer::User(_) => USER_UPLOAD_PREPARE,
            Peer::Group(_) => GROUP_UPLOAD_PREPARE,
        };
        let body = json!({
            "file_type": file_type,
            "file_size": hashes.size.to_string(),
            "file_name": file_name,
            "md5": hashes.md5,
            "sha1": hashes.sha1,
            "md5_10m": hashes.md5_10m,
        });
        self.request(Method::POST, route, &[to.openid()], &[], Some(&body))
            .await
    }

    async fn finish_part(
        &self,
        to: &Peer,
        upload_id: &str,
        part: &UploadPart,
        chunk: &Bytes,
        delay: Duration,
    ) -> Result<(), Error> {
        let route = match to {
            Peer::User(_) => USER_UPLOAD_PART_FINISH,
            Peer::Group(_) => GROUP_UPLOAD_PART_FINISH,
        };
        let md5 = md5_hex_async(chunk.clone()).await?;
        let body = json!({
            "upload_id": upload_id,
            "part_index": part.index,
            "block_size": chunk.len().to_string(),
            "md5": md5,
        });
        let mut attempt = 0u32;
        loop {
            match self
                .request::<serde::de::IgnoredAny>(
                    Method::POST,
                    route,
                    &[to.openid()],
                    &[],
                    Some(&body),
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) if attempt < 2 && retryable(&error) => {
                    tokio::time::sleep(delay * (1 << attempt)).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn complete_chunked(
        &self,
        to: &Peer,
        file_type: u8,
        file_name: &str,
        size: u64,
        upload_id: &str,
    ) -> Result<UploadedMedia, Error> {
        let route = match to {
            Peer::User(_) => USER_FILES,
            Peer::Group(_) => GROUP_FILES,
        };
        let body = json!({
            "file_type": file_type,
            "file_name": file_name,
            "file_size": size.to_string(),
            "upload_id": upload_id,
            "srv_send_msg": false,
        });
        self.request(Method::POST, route, &[to.openid()], &[], Some(&body))
            .await
    }

    async fn put_chunk_retry(
        &self,
        url: &str,
        chunk: &Bytes,
        delay: Duration,
    ) -> Result<(), Error> {
        let mut attempt = 0u32;
        loop {
            match self.put_chunk(url, chunk, attempt + 1).await {
                Ok(()) => return Ok(()),
                Err(error) if attempt < 2 && retryable(&error) => {
                    tokio::time::sleep(delay * (1 << attempt)).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn put_chunk(&self, url: &str, chunk: &Bytes, attempt: u32) -> Result<(), Error> {
        let started = Instant::now();
        let response = self
            .http
            .put(url)
            .header("Content-Length", chunk.len())
            .body(chunk.clone())
            .send()
            .await;
        log_media_put("media_part", attempt, chunk.len(), started, &response);
        let response = response.map_err(network_error)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(upload_put_error(response, "chunk upload failed").await)
        }
    }
}
