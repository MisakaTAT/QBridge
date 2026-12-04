//! QQ 官方 API v2 的 HTTP 客户端。
//!
//! 所有接口共用 [`Client::request`]：路径模板用于拼接 URL 和记录日志，
//! 日志中不会出现 OpenID。

use crate::{
    error::Error,
    limits::MD5_10M_BYTES,
    message::{
        BotProfile, GroupInfo, MediaUpload, Member, MemberPage, MuteOp, OutgoingMessage,
        SentMessage, UploadedMedia, UploadedMediaImage, UserInfo,
    },
    openid::{GroupOpenId, MemberOpenId, Peer, UserOpenId},
    redact,
};
use bytes::Bytes;
use futures_util::StreamExt;
use md5::{Digest, Md5};
use reqwest::{
    Client as HttpClient, Method, Response,
    header::{HeaderValue, InvalidHeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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
use tracing::Instrument;
use url::Url;

const API_BASE: &str = "https://api.bot.qq.com";
const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
const BODY_LIMIT: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TOKEN_MARGIN: Duration = Duration::from_secs(60);

const BOT_ME: &str = "/users/@me";
const USER_INFO: &str = "/v2/users/{user_openid}/info";
const USER_MESSAGES: &str = "/v2/users/{openid}/messages";
const USER_STREAM_MESSAGES: &str = "/v2/users/{openid}/stream_messages";
const GROUP_MESSAGES: &str = "/v2/groups/{openid}/messages";
const USER_FILES: &str = "/v2/users/{openid}/files";
const GROUP_FILES: &str = "/v2/groups/{openid}/files";
const USER_UPLOAD_PREPARE: &str = "/v2/users/{openid}/upload_prepare";
const GROUP_UPLOAD_PREPARE: &str = "/v2/groups/{openid}/upload_prepare";
const USER_UPLOAD_PART_FINISH: &str = "/v2/users/{openid}/upload_part_finish";
const GROUP_UPLOAD_PART_FINISH: &str = "/v2/groups/{openid}/upload_part_finish";
const USER_RECALL: &str = "/v2/users/{openid}/messages/{message_id}";
const GROUP_RECALL: &str = "/v2/groups/{openid}/messages/{message_id}";
const GROUP_INFO: &str = "/v2/groups/{group_openid}/info";
const GROUP_MEMBER: &str = "/v2/groups/{group_openid}/members/{member_openid}";
const GROUP_MEMBERS: &str = "/v2/groups/{group_openid}/members";
const GROUP_MUTE: &str = "/v2/groups/{group_openid}/restrict_chat_setting";
const GROUP_REMOVE_MEMBERS: &str = "/v2/groups/{group_openid}/batch_remove_members";
const GROUP_APPROVE_JOIN: &str = "/v2/groups/{group_openid}/approval_join_request/{member_openid}";
const GROUP_BOT_STATE: &str = "/v2/groups/{group_openid}/bot_state";
const GROUP_JOIN_REQUESTS: &str = "/v2/groups/{group_openid}/join_request_list";
const GROUP_BLACKLIST: &str = "/v2/groups/{group_openid}/member_blacklist";
const JOIN_STRATEGY: &str = "/v2/groups/join_approval_strategy";
const JOIN_STRATEGY_ITEM: &str = "/v2/groups/join_approval_strategy/{strategy_id}";
const JOIN_STRATEGY_EXECUTE: &str = "/v2/groups/join_approval_strategy/{strategy_id}/execute";
const JOIN_STRATEGY_WHITELIST: &str =
    "/v2/groups/join_approval_strategy/{strategy_id}/whitelist_users";
const GENERATE_URL_LINK: &str = "/v2/generate_url_link";
const MEDIA_IMAGES: &str = "/v2/media-images";
const MEDIA_IMAGE_PREPARE: &str = "/v2/media-images/prepare";
const MEDIA_IMAGE_COMPLETE: &str = "/v2/media-images/complete";
const MEDIA_IMAGE_DELETE: &str = "/v2/media-images/{image_id}/delete";
const CUSTOM_MENU: &str = "/v2/menu";
const PANELS: &str = "/v2/panels";
const PANEL: &str = "/v2/panels/{panel_id}";
const PANEL_TARGET: &str = "/v2/panels/{panel_id}/target";
const INTERACTION_ACK: &str = "/interactions/{interaction_id}";
const GATEWAY: &str = "/gateway";
const GATEWAY_BOT: &str = "/gateway/bot";

/// Gateway 订阅的 intents 位掩码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intents(u64);

impl Intents {
    /// 群聊与单聊消息事件（`GROUP_AND_C2C_EVENT`，1<<25）。
    pub const GROUP_AND_C2C: Self = Self(1 << 25);
    /// 群成员与入群申请事件（`GROUP_MEMBER_EVENT`，1<<24）。
    pub const GROUP_MEMBER: Self = Self(1 << 24);
    /// 按钮与菜单互动事件（`INTERACTION`，1<<26）。
    pub const INTERACTION: Self = Self(1 << 26);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for Intents {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl Default for Intents {
    fn default() -> Self {
        Self::GROUP_AND_C2C
            .union(Self::INTERACTION)
            .union(Self::GROUP_MEMBER)
    }
}

/// QQ 官方 API 客户端。
pub struct Client {
    http: HttpClient,
    base: Url,
    token_url: Url,
    app_id: String,
    secret: String,
    token: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: String,
    deadline: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(deserialize_with = "deserialize_seconds")]
    expires_in: u64,
}

fn deserialize_seconds<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("invalid expires_in")),
        Value::String(text) => text
            .parse()
            .map_err(|error| serde::de::Error::custom(format!("invalid expires_in: {error}"))),
        _ => Err(serde::de::Error::custom("invalid expires_in")),
    }
}

#[derive(Deserialize)]
struct GatewayUrl {
    url: String,
}

fn default_shards() -> u32 {
    1
}

fn default_max_concurrency() -> u32 {
    1
}

/// `/gateway/bot` 返回的会话启动限额信息。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionStartLimit {
    #[serde(default)]
    pub total: u32,
    #[serde(default)]
    pub remaining: u32,
    #[serde(default)]
    pub reset_after: u64,
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
}

/// `/gateway/bot` 返回的带分片建议的 Gateway 信息。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GatewayBot {
    pub url: String,
    #[serde(default = "default_shards")]
    pub shards: u32,
    #[serde(default)]
    pub session_start_limit: Option<SessionStartLimit>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_mode: Option<String>,
    pub input_state: u8,
    pub index: u32,
    pub content_type: String,
    pub content_raw: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_seq: Option<u32>,
}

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

#[derive(Debug, Deserialize)]
struct ShareLink {
    data: ShareLinkData,
}

#[derive(Debug, Deserialize)]
struct ShareLinkData {
    url: String,
}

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

/// 分片上传前按完整文件计算的大小与摘要
pub struct MediaHashes {
    pub size: u64,
    pub md5: String,
    sha1: String,
    md5_10m: String,
}

impl MediaHashes {
    /// 从打开的文件流式读取摘要
    pub async fn read(file: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Self, Error> {
        let mut md5 = Md5::new();
        let mut sha1 = Sha1::new();
        let mut md5_10m = Md5::new();
        let mut total = 0usize;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .await
                .map_err(|error| Error::decode(format!("cannot read local media file: {error}")))?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            md5.update(chunk);
            sha1.update(chunk);
            if total < MD5_10M_BYTES {
                let take = read.min(MD5_10M_BYTES - total);
                md5_10m.update(&chunk[..take]);
            }
            total = total.saturating_add(read);
        }
        Ok(Self {
            size: total as u64,
            md5: hex(md5.finalize().as_slice()),
            sha1: hex(sha1.finalize().as_slice()),
            md5_10m: hex(md5_10m.finalize().as_slice()),
        })
    }

    fn of_bytes(data: &[u8], md5: &str) -> Self {
        Self {
            size: data.len() as u64,
            md5: md5.to_owned(),
            sha1: sha1_hex(data),
            md5_10m: md5_hex(&data[..data.len().min(MD5_10M_BYTES)]),
        }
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
    /// 使用官方地址构造客户端。
    pub fn new(app_id: impl Into<String>, secret: impl Into<String>) -> Result<Self, Error> {
        Self::with_endpoints(app_id, secret, API_BASE, TOKEN_URL)
    }

    /// 使用指定地址构造客户端。用于本地测试或私有部署。
    pub fn with_endpoints(
        app_id: impl Into<String>,
        secret: impl Into<String>,
        api_base: &str,
        token_url: &str,
    ) -> Result<Self, Error> {
        let app_id = app_id.into();
        let secret = secret.into();
        if app_id.is_empty() || secret.is_empty() {
            return Err(Error::auth("app_id and secret are required"));
        }
        HeaderValue::from_str(&app_id)
            .map_err(|error| Error::auth(format!("invalid app_id header: {error}")))?;
        let base = endpoint(api_base)?;
        let token_url = endpoint(token_url)?;
        let http = HttpClient::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(network_error)?;
        Ok(Self {
            http,
            base,
            token_url,
            app_id,
            secret,
            token: Mutex::new(None),
        })
    }

    /// 发送消息。`to` 决定单聊或群聊。
    pub async fn send_message(
        &self,
        to: &Peer,
        body: &OutgoingMessage,
    ) -> Result<SentMessage, Error> {
        let route = match to {
            Peer::User(_) => USER_MESSAGES,
            Peer::Group(_) => GROUP_MESSAGES,
        };
        let body = serde_json::to_value(body)
            .map_err(|error| Error::decode(format!("cannot encode outgoing message: {error}")))?;
        self.request(Method::POST, route, &[to.openid()], &[], Some(&body))
            .await
    }

    /// 发送 C2C 流式消息分片。
    pub async fn send_stream(
        &self,
        user: &UserOpenId,
        body: &StreamRequest,
    ) -> Result<SentMessage, Error> {
        let body = serde_json::to_value(body)
            .map_err(|error| Error::decode(format!("cannot encode stream message: {error}")))?;
        self.request(
            Method::POST,
            USER_STREAM_MESSAGES,
            &[user.as_str()],
            &[],
            Some(&body),
        )
        .await
    }

    /// 上传富媒体，返回可复用的 `file_info`。
    pub async fn upload_media(
        &self,
        to: &Peer,
        body: &MediaUpload,
    ) -> Result<UploadedMedia, Error> {
        let route = match to {
            Peer::User(_) => USER_FILES,
            Peer::Group(_) => GROUP_FILES,
        };
        let body = serde_json::to_value(body)
            .map_err(|error| Error::decode(format!("cannot encode media upload: {error}")))?;
        self.request(Method::POST, route, &[to.openid()], &[], Some(&body))
            .await
    }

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
        self.upload_bytes_chunked(
            to,
            file_type,
            file_name,
            &Bytes::copy_from_slice(data),
            &md5_hex(data),
        )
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
        let hashes = MediaHashes::of_bytes(data, md5);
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
        chunk: &[u8],
        delay: Duration,
    ) -> Result<(), Error> {
        let route = match to {
            Peer::User(_) => USER_UPLOAD_PART_FINISH,
            Peer::Group(_) => GROUP_UPLOAD_PART_FINISH,
        };
        let body = json!({
            "upload_id": upload_id,
            "part_index": part.index,
            "block_size": chunk.len().to_string(),
            "md5": md5_hex(chunk),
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

    /// 撤回机器人自己发送的消息。
    pub async fn recall(&self, to: &Peer, message_id: &str) -> Result<(), Error> {
        let message_id = path_segment(message_id, "message_id")?;
        let route = match to {
            Peer::User(_) => USER_RECALL,
            Peer::Group(_) => GROUP_RECALL,
        };
        self.request::<serde::de::IgnoredAny>(
            Method::DELETE,
            route,
            &[to.openid(), message_id],
            &[],
            None,
        )
        .await
        .map(|_| ())
    }

    /// 撤回群消息，可选择隐藏撤回提示。
    pub async fn recall_group(
        &self,
        group: &GroupOpenId,
        message_id: &str,
        hide_tip: bool,
    ) -> Result<(), Error> {
        let message_id = path_segment(message_id, "message_id")?;
        let query = if hide_tip {
            vec![("hidetip", "true")]
        } else {
            Vec::new()
        };
        self.request::<serde::de::IgnoredAny>(
            Method::DELETE,
            GROUP_RECALL,
            &[group.as_str(), message_id],
            &query,
            None,
        )
        .await
        .map(|_| ())
    }

    /// 批量移除群成员，单次最多 20 个。
    pub async fn remove_group_members(
        &self,
        group: &GroupOpenId,
        members: &[MemberOpenId],
        add_to_blacklist: bool,
    ) -> Result<(), Error> {
        if members.is_empty() || members.len() > 20 {
            return Err(Error::decode(
                "remove_group_members requires 1 to 20 members",
            ));
        }
        let openids = members.iter().map(MemberOpenId::as_str).collect::<Vec<_>>();
        let body = json!({
            "member_openids": openids,
            "add_to_member_blacklist": add_to_blacklist,
        });
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_REMOVE_MEMBERS,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    pub async fn bot_group_state(&self, group: &GroupOpenId) -> Result<Value, Error> {
        self.request(Method::GET, GROUP_BOT_STATE, &[group.as_str()], &[], None)
            .await
    }

    pub async fn join_requests(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let query = query
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(
            Method::GET,
            GROUP_JOIN_REQUESTS,
            &[group.as_str()],
            &query,
            None,
        )
        .await
    }

    pub async fn group_blacklist(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let query = query
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(
            Method::GET,
            GROUP_BLACKLIST,
            &[group.as_str()],
            &query,
            None,
        )
        .await
    }

    pub async fn update_group_blacklist(
        &self,
        group: &GroupOpenId,
        op: &str,
        members: &[MemberOpenId],
    ) -> Result<Value, Error> {
        if !matches!(op, "add" | "del") || members.is_empty() || members.len() > 20 {
            return Err(Error::decode(
                "blacklist op must be add/del with 1 to 20 members",
            ));
        }
        let openids = members.iter().map(MemberOpenId::as_str).collect::<Vec<_>>();
        let body = json!({"op": op, "member_openids": openids});
        self.request(
            Method::POST,
            GROUP_BLACKLIST,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
    }

    pub async fn join_strategy_create(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::POST, JOIN_STRATEGY, &[], &[], Some(body))
            .await
    }

    pub async fn join_strategy_list(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let query = query
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(Method::GET, JOIN_STRATEGY, &[], &query, None)
            .await
    }

    pub async fn join_strategy_update(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(Method::PATCH, JOIN_STRATEGY_ITEM, &[id], &[], Some(body))
            .await
    }

    pub async fn join_strategy_execute(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            JOIN_STRATEGY_EXECUTE,
            &[id],
            &[],
            Some(&json!({})),
        )
        .await
        .map(|_| ())
    }

    pub async fn join_strategy_whitelist(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(
            Method::POST,
            JOIN_STRATEGY_WHITELIST,
            &[id],
            &[],
            Some(body),
        )
        .await
    }

    pub async fn join_strategy_delete(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::DELETE, JOIN_STRATEGY_ITEM, &[id], &[], None)
            .await
            .map(|_| ())
    }

    pub async fn generate_share_link(&self, callback_data: Option<&str>) -> Result<String, Error> {
        let body = json!({"callback_data": callback_data.unwrap_or_default()});
        let response: ShareLink = self
            .request(Method::POST, GENERATE_URL_LINK, &[], &[], Some(&body))
            .await?;
        Ok(response.data.url)
    }

    pub async fn custom_menu(&self) -> Result<Value, Error> {
        self.request(Method::GET, CUSTOM_MENU, &[], &[], None).await
    }

    pub async fn put_custom_menu(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::PUT, CUSTOM_MENU, &[], &[], Some(body))
            .await
    }

    pub async fn panels(
        &self,
        scope: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        if scope.is_empty() {
            return Err(Error::decode("panel scope is required"));
        }
        let mut query = vec![("scope", scope.to_owned())];
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        let query = query
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(Method::GET, PANELS, &[], &query, None).await
    }

    pub async fn create_panel(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::POST, PANELS, &[], &[], Some(body))
            .await
    }

    pub async fn panel(&self, id: &str) -> Result<Value, Error> {
        self.request(Method::GET, PANEL, &[id], &[], None).await
    }

    pub async fn update_panel(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(Method::PUT, PANEL, &[id], &[], Some(body))
            .await
    }

    pub async fn delete_panel(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::DELETE, PANEL, &[id], &[], None)
            .await
            .map(|_| ())
    }

    pub async fn set_panel_target(&self, id: &str, body: &Value) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::PUT, PANEL_TARGET, &[id], &[], Some(body))
            .await
            .map(|_| ())
    }

    /// 上传 Markdown 图片素材，返回素材信息（含 `image_id` 与 `qqbot-media://` URL）。
    pub async fn upload_media_image(
        &self,
        data: &[u8],
        file_name: &str,
        content_type: &str,
    ) -> Result<UploadedMediaImage, Error> {
        if data.is_empty() || data.len() > crate::limits::MARKDOWN_IMAGE_MAX_BYTES {
            return Err(Error::decode("markdown image must be 1 byte to 10 MB"));
        }
        self.upload_media_image_bytes(
            Bytes::copy_from_slice(data),
            file_name,
            content_type,
            &md5_hex(data),
        )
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
            return Err(MediaImageUploadError::Qq(Error::decode(
                "markdown image must be 1 byte to 10 MB",
            )));
        }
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
                    "sha1": sha1_hex(&data),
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

    /// QQ 官方头像直链（openid 不是 QQ 号，必须使用 qqapp 形式）。
    pub fn avatar_url(&self, openid: &str) -> String {
        format!("https://q.qlogo.cn/qqapp/{}/{openid}/640", self.app_id)
    }

    /// 审批入群申请。
    pub async fn approve_join_request(
        &self,
        group: &GroupOpenId,
        member: &MemberOpenId,
        join_request_id: &str,
        approve: bool,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        if join_request_id.is_empty() {
            return Err(Error::decode("join_request_id is empty"));
        }
        let mut body = json!({
            "op": if approve { "approve" } else { "decline" },
            "join_request_id": join_request_id,
        });
        if !approve && let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            body["reject_reason"] = Value::String(reason.to_owned());
        }
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_APPROVE_JOIN,
            &[group.as_str(), member.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    /// 查询当前机器人自身资料。
    pub async fn me(&self) -> Result<BotProfile, Error> {
        self.request(Method::GET, BOT_ME, &[], &[], None).await
    }

    /// 查询单聊用户基本信息。
    pub async fn user_info(&self, user: &UserOpenId) -> Result<UserInfo, Error> {
        self.request(Method::GET, USER_INFO, &[user.as_str()], &[], None)
            .await
    }

    pub async fn group_info(&self, group: &GroupOpenId) -> Result<GroupInfo, Error> {
        self.request(Method::GET, GROUP_INFO, &[group.as_str()], &[], None)
            .await
    }

    pub async fn group_member(
        &self,
        group: &GroupOpenId,
        member: &MemberOpenId,
    ) -> Result<Member, Error> {
        let info: Member = self
            .request(
                Method::GET,
                GROUP_MEMBER,
                &[group.as_str(), member.as_str()],
                &[],
                None,
            )
            .await?;
        if &info.member_openid != member {
            return Err(Error::decode("QQ returned a different group member"));
        }
        Ok(info)
    }

    /// 查询一页群成员。`cursor` 为空表示第一页。
    pub async fn group_members(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
    ) -> Result<MemberPage, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor));
        }
        let page: MemberPage = self
            .request(Method::GET, GROUP_MEMBERS, &[group.as_str()], &query, None)
            .await?;
        if page.members.len() > 30 {
            return Err(Error::decode(
                "QQ returned more than 30 group members in one page",
            ));
        }
        Ok(page)
    }

    /// 查询群禁言设置。
    pub async fn group_mute_setting(&self, group: &GroupOpenId) -> Result<Value, Error> {
        self.request(Method::GET, GROUP_MUTE, &[group.as_str()], &[], None)
            .await
    }

    /// 批量设置群成员禁言状态。
    pub async fn set_member_mute(&self, group: &GroupOpenId, ops: &[MuteOp]) -> Result<(), Error> {
        if ops.is_empty() {
            return Err(Error::decode("at least one mute operation is required"));
        }
        let members = serde_json::to_value(ops)
            .map_err(|error| Error::decode(format!("cannot encode mute operations: {error}")))?;
        let body = json!({ "members": members });
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_MUTE,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    /// 回应互动事件。
    pub async fn ack_interaction(&self, id: &str, code: u8) -> Result<(), Error> {
        let id = path_segment(id, "interaction_id")?;
        let body = json!({ "code": code });
        self.request::<serde::de::IgnoredAny>(Method::PUT, INTERACTION_ACK, &[id], &[], Some(&body))
            .await
            .map(|_| ())
    }

    /// 获取 Gateway WebSocket 地址。
    pub async fn gateway_url(&self) -> Result<String, Error> {
        let response: GatewayUrl = self.request(Method::GET, GATEWAY, &[], &[], None).await?;
        if response.url.is_empty() {
            return Err(Error::decode("gateway response omitted url"));
        }
        Ok(response.url)
    }

    /// 获取带分片建议与启动限额的 Gateway 信息。
    pub async fn gateway_bot(&self) -> Result<GatewayBot, Error> {
        let response: GatewayBot = self
            .request(Method::GET, GATEWAY_BOT, &[], &[], None)
            .await?;
        if response.url.is_empty() {
            return Err(Error::decode("gateway/bot response omitted url"));
        }
        if response.shards == 0 {
            return Err(Error::decode("gateway/bot response returned zero shards"));
        }
        Ok(response)
    }

    /// 获取 access token，临近过期时自动刷新。
    pub async fn access_token(&self) -> Result<String, Error> {
        let mut cached = self.token.lock().await;
        if let Some(token) = cached.as_ref()
            && token.deadline > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let (value, expires_in) = self.fetch_token().await.map_err(|error| match error {
            Error::Auth(detail) => Error::auth(format!("getAppAccessToken {detail}")),
            Error::Network(detail) => Error::network(format!("getAppAccessToken: {detail}")),
            Error::Decode(detail) => Error::decode(format!("getAppAccessToken: {detail}")),
            other => other,
        })?;
        let lifetime = Duration::from_secs(expires_in);
        let margin = (lifetime / 10).min(TOKEN_MARGIN);
        let deadline = Instant::now() + lifetime.saturating_sub(margin);
        *cached = Some(CachedToken {
            value: value.clone(),
            deadline,
        });
        Ok(value)
    }

    async fn fetch_token(&self) -> Result<(String, u64), Error> {
        let started = Instant::now();
        let response = self
            .http
            .post(self.token_url.clone())
            .json(&json!({
                "appId": self.app_id,
                "clientSecret": self.secret,
            }))
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let header_trace_id = response_trace_id(&response);
        let bytes = read_limited(response).await?;
        let parsed = parse_response_body(&bytes, status);
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let (code, message, trace_id) = error_body(parsed, header_trace_id);
            return Err(Error::network(format_auth_detail(
                status.as_u16(),
                code,
                &message,
                trace_id.as_deref(),
            )));
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let (code, message, trace_id) = error_body(parsed, header_trace_id);
            return Err(Error::auth(format_auth_detail(
                status.as_u16(),
                code,
                &message,
                trace_id.as_deref(),
            )));
        }
        let value = parsed.map_err(|error| Error::decode(error.to_string()))?;
        if let Some(code) = business_code(&value).filter(|code| *code != 0) {
            let message = platform_message(&value);
            let trace_id = body_trace_id(&value).or(header_trace_id);
            let detail =
                format_auth_detail(status.as_u16(), Some(code), &message, trace_id.as_deref());
            return Err(if code == crate::error::codes::TOKEN_RATE_LIMITED {
                Error::network(detail)
            } else {
                Error::auth(detail)
            });
        }
        if !status.is_success() {
            let message = platform_message(&value);
            let trace_id = body_trace_id(&value).or(header_trace_id);
            return Err(Error::auth(format_auth_detail(
                status.as_u16(),
                None,
                &message,
                trace_id.as_deref(),
            )));
        }
        let response: TokenResponse =
            serde_json::from_value(value).map_err(|error| Error::decode(error.to_string()))?;
        if response.access_token.is_empty() {
            return Err(Error::decode("token response omitted access_token"));
        }
        if response.expires_in == 0 {
            return Err(Error::decode("token response omitted expires_in"));
        }
        HeaderValue::from_str(&format!("QQBot {}", response.access_token))?;
        tracing::debug!(
            http_status = status.as_u16(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "QQ access token refreshed"
        );
        Ok((response.access_token, response.expires_in))
    }

    async fn invalidate_token(&self) {
        *self.token.lock().await = None;
    }

    /// 所有 HTTP 接口的唯一入口。
    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &'static str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<T, Error> {
        let span = tracing::info_span!(
            "qq_api",
            method = method.as_str(),
            route = route,
            http_status = tracing::field::Empty
        );
        let started = Instant::now();
        async {
            if let Some(body) = body {
                tracing::debug!(body = %redact::value(body), "QQ API request body");
            }
            let result = self
                .execute_request::<T>(method, route, path_args, query, body)
                .await;
            match &result {
                Ok(_) => tracing::debug!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "QQ API request completed"
                ),
                Err(error) => tracing::debug!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    reason = %error.log_detail(),
                    "QQ API request failed"
                ),
            }
            result
        }
        .instrument(span)
        .await
    }

    async fn execute_request<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<T, Error> {
        let path = fill_route(route, path_args)?;
        let url = self
            .base
            .join(&path)
            .map_err(|error| Error::decode(format!("cannot build API URL: {error}")))?;
        let token = self.access_token().await?;
        let mut request = self
            .http
            .request(method, url)
            .header("Authorization", format!("QQBot {token}"))
            .header("X-Union-Appid", &self.app_id);
        if let Some(body) = body {
            request = request.json(body);
        }
        if !query.is_empty() {
            request = request.query(query);
        }
        let response = request.send().await.map_err(network_error)?;
        let status = response.status();
        let header_trace_id = response_trace_id(&response);
        tracing::Span::current().record("http_status", status.as_u16());
        let bytes = read_limited(response).await?;
        let parsed = if bytes.is_empty() {
            Ok(Value::Null)
        } else {
            parse_response_body(&bytes, status)
        };
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.invalidate_token().await;
            let (code, message, trace_id) = error_body(parsed, header_trace_id);
            return Err(Error::auth(format_auth_detail(
                status.as_u16(),
                code,
                &message,
                trace_id.as_deref(),
            )));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            let (code, message, trace_id) = error_body(parsed, header_trace_id);
            if let Some(code) = code
                && !token_invalid(code)
            {
                return Err(Error::Api {
                    http_status: status.as_u16(),
                    code: Some(code),
                    message,
                    trace_id,
                });
            }
            self.invalidate_token().await;
            return Err(Error::auth(format_auth_detail(
                status.as_u16(),
                code,
                &message,
                trace_id.as_deref(),
            )));
        }
        let value = parsed.map_err(|error| {
            if status.is_success() {
                Error::decode(error.to_string())
            } else {
                Error::Api {
                    http_status: status.as_u16(),
                    code: None,
                    message: format!("response was not JSON: {error}"),
                    trace_id: header_trace_id.clone(),
                }
            }
        })?;
        let body_code = business_code(&value);
        let trace_id = body_trace_id(&value).or(header_trace_id);
        if let Some(code) = body_code
            && code != 0
        {
            if token_invalid(code) {
                self.invalidate_token().await;
            }
            return Err(Error::Api {
                http_status: status.as_u16(),
                code: Some(code),
                message: platform_message(&value),
                trace_id,
            });
        }
        if !status.is_success() {
            return Err(Error::Api {
                http_status: status.as_u16(),
                code: body_code,
                message: platform_message(&value),
                trace_id,
            });
        }
        tracing::debug!(body = %redact::value(&value), "QQ API response body");
        serde_json::from_value(value).map_err(|error| Error::decode(error.to_string()))
    }
}

fn endpoint(raw: &str) -> Result<Url, Error> {
    let url = Url::parse(raw).map_err(|error| Error::auth(format!("invalid endpoint: {error}")))?;
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(host)) => host.is_loopback(),
        Some(url::Host::Ipv6(host)) => host.is_loopback(),
        None => false,
    };
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !scheme_ok
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::auth(
            "endpoint must use HTTPS (or HTTP on loopback) without credentials, query or fragment",
        ));
    }
    Ok(url)
}

fn fill_route(route: &str, path_args: &[&str]) -> Result<String, Error> {
    let mut path = String::with_capacity(route.len() + 32);
    let mut rest = route;
    let mut index = 0;
    while let Some(start) = rest.find('{') {
        path.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            return Err(Error::decode("malformed route template"));
        };
        let name = &after[..end];
        if name.is_empty() {
            return Err(Error::decode("malformed route template"));
        }
        let Some(argument) = path_args.get(index) else {
            return Err(Error::decode("route argument missing"));
        };
        path.push_str(&encode_path_segment(argument));
        index += 1;
        rest = &after[end + 1..];
    }
    path.push_str(rest);
    if index != path_args.len() {
        return Err(Error::decode("unused route argument"));
    }
    Ok(path)
}

fn path_segment<'a>(value: &'a str, label: &str) -> Result<&'a str, Error> {
    if value.is_empty() {
        return Err(Error::decode(format!("invalid {label}")));
    }
    Ok(value)
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

async fn read_limited(response: Response) -> Result<Vec<u8>, Error> {
    if response
        .content_length()
        .is_some_and(|length| length > BODY_LIMIT as u64)
    {
        return Err(Error::decode("response too large"));
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if chunk.len() > BODY_LIMIT - body.len() {
            return Err(Error::decode("response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn network_error(error: reqwest::Error) -> Error {
    Error::network(crate::diagnostics::http(error))
}

fn log_media_put(
    operation: &str,
    attempt: u32,
    bytes: usize,
    started: Instant,
    response: &Result<Response, reqwest::Error>,
) {
    tracing::debug!(
        operation,
        attempt,
        bytes,
        http_status = response
            .as_ref()
            .ok()
            .map(|response| response.status().as_u16()),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "presigned media PUT"
    );
}

async fn upload_put_error(response: Response, fallback: &str) -> Error {
    let status = response.status();
    let header_trace_id = response_trace_id(&response);
    let parsed = read_limited(response).await.and_then(|bytes| {
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        parse_response_body(&bytes, status).map_err(|error| Error::decode(error.to_string()))
    });
    let (code, message, trace_id) = error_body(parsed, header_trace_id);
    Error::Api {
        http_status: status.as_u16(),
        code,
        message: if message.is_empty() {
            fallback.into()
        } else {
            message
        },
        trace_id,
    }
}

fn parse_response_body(
    bytes: &[u8],
    status: reqwest::StatusCode,
) -> Result<Value, serde_json::Error> {
    let parsed = serde_json::from_slice(bytes);
    if parsed.is_err()
        && !status.is_success()
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        return Ok(Value::String(text.to_owned()));
    }
    parsed
}

fn error_body(
    parsed: Result<Value, impl std::fmt::Display>,
    header_trace_id: Option<String>,
) -> (Option<i64>, String, Option<String>) {
    match parsed {
        Ok(value) => (
            business_code(&value).filter(|code| *code != 0),
            platform_message(&value),
            body_trace_id(&value).or(header_trace_id),
        ),
        Err(error) => (None, error.to_string(), header_trace_id),
    }
}

fn response_trace_id(response: &Response) -> Option<String> {
    response
        .headers()
        .get("x-tps-trace-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn body_trace_id(value: &Value) -> Option<String> {
    value
        .get("trace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn format_auth_detail(
    http_status: u16,
    code: Option<i64>,
    message: &str,
    trace_id: Option<&str>,
) -> String {
    let mut detail = format!("HTTP {http_status}");
    match (code, trace_id.filter(|id| !id.is_empty())) {
        (Some(code), Some(trace)) => detail.push_str(&format!(" (code {code}, trace_id {trace})")),
        (Some(code), None) => detail.push_str(&format!(" (code {code})")),
        (None, Some(trace)) => detail.push_str(&format!(" (trace_id {trace})")),
        (None, None) => {}
    }
    let resolved = if !message.is_empty() {
        message
    } else {
        code.and_then(crate::error::codes::reason)
            .or_else(|| crate::error::http_status::reason(http_status))
            .unwrap_or("")
    };
    if !resolved.is_empty() {
        detail.push_str(": ");
        detail.push_str(resolved);
    }
    detail
}

fn business_code(value: &Value) -> Option<i64> {
    let mut zero_seen = false;
    for key in ["err_code", "code"] {
        if let Some(parsed) = value.get(key).and_then(|raw| {
            raw.as_i64()
                .or_else(|| raw.as_str().and_then(|text| text.parse().ok()))
        }) {
            if parsed != 0 {
                return Some(parsed);
            }
            zero_seen = true;
        }
    }
    zero_seen.then_some(0)
}

fn platform_message(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    for key in ["message", "msg", "err_msg"] {
        if let Some(message) = value
            .get(key)
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
        {
            return message.to_owned();
        }
    }
    String::new()
}

fn token_invalid(code: i64) -> bool {
    Error::is_token_invalid_code(code)
}

impl From<InvalidHeaderValue> for Error {
    fn from(error: InvalidHeaderValue) -> Self {
        Self::auth(format!("invalid access token header: {error}"))
    }
}
