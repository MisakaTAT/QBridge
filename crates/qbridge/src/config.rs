//! 配置读取、环境变量解析与校验。

use crate::{
    bridge::{
        DEFAULT_INBOUND_CACHE_TTL, DEFAULT_PROFILE_CACHE_TTL, DEFAULT_STREAM_SESSION_TTL,
        IdentityCommandOptions,
    },
    server::session::Role,
    store::SENT_CACHE_TTL,
};
use qbridge_ob11::MessageFormat;
use qbridge_qq::{Intents, ShardConfig};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;

mod controller;
pub(crate) use controller::ConfigController;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot read configuration: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid configuration: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("cannot serialize configuration: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("environment variable {0} is not set")]
    MissingEnv(String),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// OB11 通用设置，不属于任何一种传输。
    pub self_id: i64,
    #[serde(default)]
    pub message_format: MessageFormatConfig,
    #[serde(default = "default_heartbeat_ms")]
    pub heartbeat_ms: u64,
    /// `Secret::Env` 会序列化为 TOML 表，放在标量字段之后避免 ValueAfterTable。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<Secret>,
    /// 下游 HTTP API；省略该段表示不启用 HTTP API。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpConfig>,
    /// 正向 WebSocket；省略整段表示不启用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_ws: Option<ForwardWsConfig>,
    /// 反向 WebSocket，可以配置多条。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverse_ws: Vec<ReverseWsConfig>,
    /// HTTP POST 上报，可以配置多条。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_post: Vec<HttpPostConfig>,
    pub qq: QqConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_download: Option<ImageDownloadConfig>,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default, skip_serializing_if = "LoggingConfig::is_default")]
    pub logging: LoggingConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: LogLevel,
    pub file: LogFileConfig,
}

impl LoggingConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogFileConfig {
    pub enabled: bool,
    pub directory: PathBuf,
    pub rotation: LogRotation,
    pub max_files: std::num::NonZeroUsize,
}

impl Default for LogFileConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: PathBuf::from("data/logs"),
            rotation: LogRotation::Daily,
            max_files: std::num::NonZeroUsize::new(7).unwrap(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogRotation {
    Hourly,
    Daily,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageDownloadConfig {
    pub force_upload_domains: Vec<String>,
    pub memory_budget_mib: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Secret>,
}

impl Default for ImageDownloadConfig {
    fn default() -> Self {
        Self {
            force_upload_domains: Vec::new(),
            memory_budget_mib: crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB,
            proxy: None,
        }
    }
}

impl ImageDownloadConfig {
    fn resolve_domains(&self) -> Result<Vec<String>, Error> {
        self.force_upload_domains
            .iter()
            .map(|entry| {
                let entry = entry.trim().trim_end_matches('.');
                let (prefix, domain) = entry
                    .strip_prefix("*.")
                    .map_or(("", entry), |rest| ("*.", rest));
                if !domain.contains('*')
                    && let Ok(url::Host::Domain(domain)) = url::Host::parse(domain)
                    && domain.split('.').all(|part| !part.is_empty())
                {
                    return Ok(format!("{prefix}{domain}"));
                }
                Err(Error::Invalid(
                    "image_download.force_upload_domains entries must be hostnames or *.hostname"
                        .into(),
                ))
            })
            .collect()
    }

    fn resolve_memory_budget(&self) -> Result<usize, Error> {
        self.memory_budget_mib
            .checked_mul(1024 * 1024)
            .filter(|bytes| *bytes > 0 && bytes / 1024 <= tokio::sync::Semaphore::MAX_PERMITS)
            .ok_or_else(|| {
                Error::Invalid(
                    "image_download.memory_budget_mib must be a positive supported size".into(),
                )
            })
    }

    fn resolve_proxy(&self) -> Result<Option<reqwest::Proxy>, Error> {
        let Some(value) = resolve_optional_secret(self.proxy.as_ref())? else {
            return Ok(None);
        };
        let url = parse_url(
            value.trim(),
            "image_download.proxy",
            &["http", "https", "socks5", "socks5h"],
            "an HTTP, HTTPS, SOCKS5 or SOCKS5H URL",
        )?;
        reqwest::Proxy::all(url).map(Some).map_err(|error| {
            Error::Invalid(format!(
                "image_download.proxy is invalid: {}",
                qbridge_qq::diagnostics::http(error)
            ))
        })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QqConfig {
    pub app_id: String,
    /// 是否允许通过 OB11 `at` 段提及指定群成员。
    #[serde(default = "default_true")]
    pub group_member_mentions: bool,
    #[serde(default)]
    pub prepend_self_mention_on_group_at: bool,
    #[serde(default)]
    pub source: QqSource,
    #[serde(default = "default_intents")]
    pub intents: Vec<IntentName>,
    #[serde(default)]
    pub shards: ShardSetting,
    pub secret: Secret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<WebhookConfig>,
}

/// Gateway 分片配置：`"auto"`、总分片数 `N` 或单分片 `[id, count]`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ShardSetting {
    Mode(ShardMode),
    Count(u32),
    Single([u32; 2]),
}

impl Default for ShardSetting {
    fn default() -> Self {
        Self::Mode(ShardMode::Auto)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShardMode {
    #[default]
    Auto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QqSource {
    #[default]
    Gateway,
    Webhook,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentName {
    GroupAndC2c,
    GroupMember,
    Interaction,
}

fn default_intents() -> Vec<IntentName> {
    vec![
        IntentName::GroupAndC2c,
        IntentName::GroupMember,
        IntentName::Interaction,
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub bind: SocketAddr,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityConfig {
    pub mode: IdentityMode,
    pub salt: String,
    pub bits: u8,
    pub mapping_file: PathBuf,
    pub commands: IdentityCommandsConfig,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            mode: IdentityMode::Hash,
            salt: "qbridge".into(),
            bits: 52,
            mapping_file: PathBuf::from("data/mappings.toml"),
            commands: IdentityCommandsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityCommandsConfig {
    pub get_openid: bool,
    pub get_openid_command: String,
    pub register_mapping: bool,
    pub register_mapping_command: String,
    pub allow_self_mapping: bool,
    pub admin_openids: Vec<String>,
}

impl Default for IdentityCommandsConfig {
    fn default() -> Self {
        Self {
            get_openid: false,
            get_openid_command: "/getopenid".into(),
            register_mapping: false,
            register_mapping_command: "/registermapping".into(),
            allow_self_mapping: false,
            admin_openids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityMode {
    Sequence,
    #[default]
    Hash,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub path: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("data/qbridge.sqlite"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageFormatConfig {
    #[default]
    Array,
    String,
}

fn default_heartbeat_ms() -> u64 {
    15_000
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    pub bind: SocketAddr,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 5700)),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardWsConfig {
    /// 可选独立监听地址；省略时与 HTTP API 共用地址，没有 HTTP API 时默认 127.0.0.1:5700。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<SocketAddr>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReverseWsConfig {
    pub url: String,
    #[serde(default)]
    pub role: ReverseRole,
    #[serde(default = "default_reconnect_ms")]
    pub reconnect_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReverseRole {
    #[default]
    Universal,
    Api,
    Event,
}

fn default_reconnect_ms() -> u64 {
    3000
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpPostConfig {
    pub url: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<Secret>,
}

fn default_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_body_bytes: usize,
    pub max_ws_bytes: usize,
    pub queue_capacity: usize,
    pub rate_limit_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: 64 * 1024 * 1024,
            max_ws_bytes: 64 * 1024 * 1024,
            queue_capacity: 256,
            rate_limit_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub inbound_ttl_secs: i64,
    pub sent_ttl_secs: i64,
    pub profile_ttl_secs: i64,
    pub stream_ttl_secs: i64,
    pub cleanup_interval_secs: u64,
    pub image_url_ttl_secs: i64,
    pub media_image_sync_interval_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            inbound_ttl_secs: DEFAULT_INBOUND_CACHE_TTL,
            sent_ttl_secs: SENT_CACHE_TTL,
            profile_ttl_secs: DEFAULT_PROFILE_CACHE_TTL,
            stream_ttl_secs: DEFAULT_STREAM_SESSION_TTL,
            cleanup_interval_secs: 60,
            image_url_ttl_secs: crate::bridge::DEFAULT_IMAGE_URL_TTL,
            media_image_sync_interval_secs: 12 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Secret>,
}

fn default_true() -> bool {
    true
}

pub fn env_web_bind() -> Option<SocketAddr> {
    std::env::var("QBRIDGE_WEB_BIND")
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

pub fn default_web_bind() -> SocketAddr {
    env_web_bind().unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 5780)))
}

pub fn env_web_enabled() -> Option<bool> {
    let raw = std::env::var("QBRIDGE_WEB_ENABLED").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn env_web_token() -> Option<String> {
    std::env::var("QBRIDGE_WEB_TOKEN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 字符串或 `{ env = "NAME" }`。
#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Secret {
    Literal(String),
    Env(EnvRef),
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Secret([REDACTED])")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnvRef {
    pub env: String,
}

impl Secret {
    pub fn resolve(&self, field: &str) -> Result<String, Error> {
        self.resolve_optional()?
            .ok_or_else(|| Error::Invalid(format!("{field} is empty")))
    }

    pub fn resolve_optional(&self) -> Result<Option<String>, Error> {
        self.resolve_optional_with(|name| std::env::var(name))
    }

    fn resolve_optional_with(
        &self,
        lookup: impl FnOnce(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Option<String>, Error> {
        let value = match self {
            Self::Literal(value) => value.clone(),
            Self::Env(reference) => {
                lookup(&reference.env).map_err(|_| Error::MissingEnv(reference.env.clone()))?
            }
        };
        if value.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(value))
    }
}

pub struct ResolvedConfig {
    pub qq: ResolvedQq,
    pub image_download_proxy: Option<reqwest::Proxy>,
    pub image_force_upload_domains: Vec<String>,
    pub image_memory_budget_bytes: usize,
    pub storage_path: PathBuf,
    pub identity: crate::store::IdentityOptions,
    pub mapping_file: PathBuf,
    pub identity_commands: IdentityCommandOptions,
    pub self_id: i64,
    pub access_token: Option<String>,
    pub message_format: MessageFormat,
    pub heartbeat_ms: u64,
    pub http_bind: Option<SocketAddr>,
    pub forward_ws_bind: Option<SocketAddr>,
    pub reverse_ws: Vec<ResolvedReverseWs>,
    pub http_post: Vec<ResolvedHttpPost>,
    pub limits: ResolvedLimits,
    pub cache: ResolvedCache,
    pub logging: LoggingConfig,
    pub web: ResolvedWeb,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWeb {
    pub enabled: bool,
    pub bind: SocketAddr,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedQqSource {
    Gateway {
        intents: Intents,
        shards: ShardConfig,
    },
    Webhook(WebhookConfig),
}

pub struct ResolvedQq {
    pub app_id: String,
    pub group_member_mentions: bool,
    pub prepend_self_mention_on_group_at: bool,
    pub secret: String,
    pub source: ResolvedQqSource,
}

pub struct ResolvedReverseWs {
    pub url: Url,
    pub role: Role,
    pub reconnect: Duration,
}

pub struct ResolvedHttpPost {
    pub url: Url,
    pub secret: Option<String>,
    pub timeout: Duration,
}

pub struct ResolvedLimits {
    pub max_body_bytes: usize,
    pub max_ws_bytes: usize,
    pub queue_capacity: usize,
    pub rate_limit: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedCache {
    pub inbound_ttl_secs: i64,
    pub sent_ttl_secs: i64,
    pub profile_ttl_secs: i64,
    pub stream_ttl_secs: i64,
    pub cleanup_interval: Duration,
    pub image_url_ttl_secs: i64,
    pub media_image_sync_interval: Duration,
}

fn forward_ws_bind(
    forward: Option<&ForwardWsConfig>,
    http: Option<&HttpConfig>,
) -> Option<SocketAddr> {
    forward.map(|forward| {
        forward
            .bind
            .or_else(|| http.map(|http| http.bind))
            .unwrap_or_else(|| HttpConfig::default().bind)
    })
}

fn validate_command_name(field: &str, value: &str) -> Result<String, Error> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(Error::Invalid(format!(
            "{field} must be a non-empty command without whitespace"
        )));
    }
    Ok(trimmed.to_owned())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        Ok(crate::infra::parse_toml(text)?)
    }

    /// 供无配置文件首次初始化使用的默认模板（OB11 四种传输方式默认全部禁用）。
    pub fn starter_template(web_bind: SocketAddr) -> Self {
        let webhook_ip = if web_bind.ip().is_unspecified() {
            [0, 0, 0, 0]
        } else {
            [127, 0, 0, 1]
        };
        Self {
            self_id: 10_000,
            message_format: MessageFormatConfig::Array,
            heartbeat_ms: default_heartbeat_ms(),
            access_token: None,
            http: None,
            forward_ws: None,
            reverse_ws: Vec::new(),
            http_post: Vec::new(),
            qq: QqConfig {
                app_id: String::new(),
                group_member_mentions: true,
                prepend_self_mention_on_group_at: false,
                source: QqSource::Gateway,
                intents: default_intents(),
                shards: ShardSetting::default(),
                secret: Secret::Literal(String::new()),
                webhook: Some(WebhookConfig {
                    bind: SocketAddr::from((webhook_ip, 8080)),
                    path: "/qq/webhook".into(),
                }),
            },
            image_download: None,
            storage: StorageConfig::default(),
            identity: IdentityConfig::default(),
            limits: Limits::default(),
            cache: CacheConfig::default(),
            logging: LoggingConfig::default(),
            web: Some(WebConfig {
                enabled: true,
                bind: Some(web_bind),
                token: None,
            }),
        }
    }

    pub fn to_toml_string(&self) -> Result<String, Error> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 原子写入配置文件（同目录临时文件 + rename）。
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        let content = self.to_toml_string()?;
        crate::infra::atomic_write(path, "qbridge.toml", true, content)?;
        Ok(())
    }

    /// 解析配置并连同自定义映射文件一起校验，供 `--check` 与 `/api/config/validate` 共用。
    pub fn validate_with_mappings(&self) -> Result<ResolvedConfig, Error> {
        let resolved = self.resolve()?;
        crate::store::CustomMappings::load(&resolved.mapping_file, resolved.self_id)
            .map_err(|error| Error::Invalid(error.to_string()))?;
        Ok(resolved)
    }

    pub fn resolve(&self) -> Result<ResolvedConfig, Error> {
        if self.logging.file.enabled && self.logging.file.directory.as_os_str().is_empty() {
            return Err(Error::Invalid("logging.file.directory is empty".into()));
        }
        if self.storage.path.as_os_str().is_empty()
            || self
                .storage
                .path
                .to_str()
                .is_some_and(|path| path.trim().is_empty())
        {
            return Err(Error::Invalid("storage.path is empty".into()));
        }
        let qq = self.qq.resolve()?;
        if self.self_id <= 0 {
            return Err(Error::Invalid("self_id must be positive".into()));
        }
        let (identity, mapping_file, identity_commands) = self.identity.resolve()?;
        let access_token = resolve_optional_secret(self.access_token.as_ref())?;
        let limits = self.limits.resolve()?;
        let cache = self.cache.resolve()?;
        let reverse_ws = self
            .reverse_ws
            .iter()
            .map(ReverseWsConfig::resolve)
            .collect::<Result<Vec<_>, _>>()?;
        let http_post = self
            .http_post
            .iter()
            .map(HttpPostConfig::resolve)
            .collect::<Result<Vec<_>, _>>()?;
        let web = resolve_web(self.web.as_ref())?;
        let default_image_download = ImageDownloadConfig::default();
        let image_download = self
            .image_download
            .as_ref()
            .unwrap_or(&default_image_download);
        Ok(ResolvedConfig {
            logging: self.logging.clone(),
            qq,
            image_download_proxy: image_download.resolve_proxy()?,
            image_force_upload_domains: image_download.resolve_domains()?,
            image_memory_budget_bytes: image_download.resolve_memory_budget()?,
            storage_path: self.storage.path.clone(),
            identity,
            mapping_file,
            identity_commands,
            self_id: self.self_id,
            access_token,
            message_format: match self.message_format {
                MessageFormatConfig::Array => MessageFormat::Array,
                MessageFormatConfig::String => MessageFormat::String,
            },
            heartbeat_ms: self.heartbeat_ms,
            http_bind: self.http.as_ref().map(|http| http.bind),
            forward_ws_bind: forward_ws_bind(self.forward_ws.as_ref(), self.http.as_ref()),
            reverse_ws,
            http_post,
            limits,
            cache,
            web,
        })
    }
}

fn parse_url(raw: &str, field: &str, schemes: &[&str], scheme_hint: &str) -> Result<Url, Error> {
    let url =
        Url::parse(raw).map_err(|error| Error::Invalid(format!("{field} is invalid: {error}")))?;
    if !schemes.contains(&url.scheme()) || url.host_str().is_none() {
        return Err(Error::Invalid(format!("{field} must be {scheme_hint}")));
    }
    Ok(url)
}

fn resolve_optional_secret(secret: Option<&Secret>) -> Result<Option<String>, Error> {
    Ok(secret.map(Secret::resolve_optional).transpose()?.flatten())
}

impl QqConfig {
    fn resolve(&self) -> Result<ResolvedQq, Error> {
        let app_id = self.app_id.trim();
        if app_id.is_empty() {
            return Err(Error::Invalid("qq.app_id is empty".into()));
        }
        let secret = self.secret.resolve("qq.secret")?;
        if self.intents.is_empty() {
            return Err(Error::Invalid("qq.intents is empty".into()));
        }
        let mut intents = Intents::empty();
        for intent in &self.intents {
            intents = intents.union(match intent {
                IntentName::GroupAndC2c => Intents::GROUP_AND_C2C,
                IntentName::GroupMember => Intents::GROUP_MEMBER,
                IntentName::Interaction => Intents::INTERACTION,
            });
        }
        if let Some(webhook) = &self.webhook
            && !qbridge_qq::webhook::is_valid_path(&webhook.path)
        {
            return Err(Error::Invalid(
                "qq.webhook.path must start with '/' and contain no query, fragment, braces, ':'/'*' segments, or whitespace".into(),
            ));
        }
        let shards = match self.shards {
            ShardSetting::Mode(ShardMode::Auto) => ShardConfig::Auto,
            ShardSetting::Count(0) => {
                return Err(Error::Invalid("qq.shards must be positive".into()));
            }
            ShardSetting::Count(count) => ShardConfig::Count(count),
            ShardSetting::Single([id, count]) => {
                if count == 0 || id >= count {
                    return Err(Error::Invalid(
                        "qq.shards must be [shard_id, shard_count] with shard_id < shard_count and shard_count > 0"
                            .into(),
                    ));
                }
                ShardConfig::Single { id, count }
            }
        };
        let source = match self.source {
            QqSource::Gateway => ResolvedQqSource::Gateway { intents, shards },
            QqSource::Webhook => {
                ResolvedQqSource::Webhook(self.webhook.clone().ok_or_else(|| {
                    Error::Invalid("qq.webhook is required when source is webhook".into())
                })?)
            }
        };
        Ok(ResolvedQq {
            app_id: app_id.to_owned(),
            group_member_mentions: self.group_member_mentions,
            prepend_self_mention_on_group_at: self.prepend_self_mention_on_group_at,
            secret,
            source,
        })
    }
}

impl IdentityConfig {
    fn resolve(
        &self,
    ) -> Result<
        (
            crate::store::IdentityOptions,
            PathBuf,
            IdentityCommandOptions,
        ),
        Error,
    > {
        if self.bits == 0 || self.bits > 63 {
            return Err(Error::Invalid(
                "identity.bits must be between 1 and 63".into(),
            ));
        }
        if self.salt.is_empty() {
            return Err(Error::Invalid("identity.salt is empty".into()));
        }
        if self.mapping_file.as_os_str().is_empty() {
            return Err(Error::Invalid("identity.mapping_file is empty".into()));
        }
        let get_openid_command = validate_command_name(
            "identity.commands.get_openid_command",
            &self.commands.get_openid_command,
        )?;
        let register_mapping_command = validate_command_name(
            "identity.commands.register_mapping_command",
            &self.commands.register_mapping_command,
        )?;
        if get_openid_command == register_mapping_command {
            return Err(Error::Invalid(
                "identity.commands.get_openid_command and register_mapping_command must differ"
                    .into(),
            ));
        }
        let mut admin_openids = Vec::with_capacity(self.commands.admin_openids.len());
        for openid in &self.commands.admin_openids {
            if qbridge_qq::UserOpenId::new(openid).is_err() {
                return Err(Error::Invalid(
                    "identity.commands.admin_openids contains an invalid openid".into(),
                ));
            }
            admin_openids.push(openid.clone());
        }
        Ok((
            crate::store::IdentityOptions {
                mode: match self.mode {
                    IdentityMode::Sequence => crate::store::IdentityIdMode::Sequence,
                    IdentityMode::Hash => crate::store::IdentityIdMode::Hash,
                },
                salt: self.salt.clone(),
                bits: self.bits,
            },
            self.mapping_file.clone(),
            IdentityCommandOptions {
                get_openid: self.commands.get_openid,
                get_openid_command,
                register_mapping: self.commands.register_mapping,
                register_mapping_command,
                allow_self_mapping: self.commands.allow_self_mapping,
                admin_openids,
            },
        ))
    }
}

impl Limits {
    fn resolve(&self) -> Result<ResolvedLimits, Error> {
        if self.max_body_bytes == 0 || self.max_ws_bytes == 0 || self.queue_capacity == 0 {
            return Err(Error::Invalid(
                "limits must have positive sizes and queue capacity".into(),
            ));
        }
        Ok(ResolvedLimits {
            max_body_bytes: self.max_body_bytes,
            max_ws_bytes: self.max_ws_bytes,
            queue_capacity: self.queue_capacity,
            rate_limit: Duration::from_millis(self.rate_limit_ms),
        })
    }
}

impl CacheConfig {
    fn resolve(&self) -> Result<ResolvedCache, Error> {
        if self.inbound_ttl_secs <= 0
            || self.sent_ttl_secs <= 0
            || self.profile_ttl_secs <= 0
            || self.stream_ttl_secs <= 0
            || self.cleanup_interval_secs == 0
            || self.image_url_ttl_secs <= 0
            || self.media_image_sync_interval_secs == 0
        {
            return Err(Error::Invalid(
                "cache TTLs and intervals must be positive".into(),
            ));
        }
        Ok(ResolvedCache {
            inbound_ttl_secs: self.inbound_ttl_secs,
            sent_ttl_secs: self.sent_ttl_secs,
            profile_ttl_secs: self.profile_ttl_secs,
            stream_ttl_secs: self.stream_ttl_secs,
            cleanup_interval: Duration::from_secs(self.cleanup_interval_secs),
            image_url_ttl_secs: self.image_url_ttl_secs,
            media_image_sync_interval: Duration::from_secs(self.media_image_sync_interval_secs),
        })
    }
}

impl ReverseWsConfig {
    fn resolve(&self) -> Result<ResolvedReverseWs, Error> {
        let url = parse_url(
            &self.url,
            "reverse_ws.url",
            &["ws", "wss"],
            "a ws:// or wss:// URL",
        )?;
        if self.reconnect_ms == 0 {
            return Err(Error::Invalid(
                "reverse_ws.reconnect_ms must be positive".into(),
            ));
        }
        Ok(ResolvedReverseWs {
            url,
            role: match self.role {
                ReverseRole::Universal => Role::Universal,
                ReverseRole::Api => Role::Api,
                ReverseRole::Event => Role::Event,
            },
            reconnect: Duration::from_millis(self.reconnect_ms),
        })
    }
}

impl HttpPostConfig {
    fn resolve(&self) -> Result<ResolvedHttpPost, Error> {
        let url = parse_url(
            &self.url,
            "http_post.url",
            &["http", "https"],
            "an http:// or https:// URL",
        )?;
        if self.timeout_ms == 0 {
            return Err(Error::Invalid(
                "http_post.timeout_ms must be positive".into(),
            ));
        }
        Ok(ResolvedHttpPost {
            url,
            secret: resolve_optional_secret(self.secret.as_ref())?,
            timeout: Duration::from_millis(self.timeout_ms),
        })
    }
}

fn resolve_web(web: Option<&WebConfig>) -> Result<ResolvedWeb, Error> {
    Ok(match web {
        Some(web) => ResolvedWeb {
            enabled: web.enabled,
            bind: web.bind.unwrap_or_else(default_web_bind),
            token: resolve_optional_secret(web.token.as_ref())?,
        },
        None => ResolvedWeb {
            enabled: env_web_enabled().unwrap_or(false),
            bind: default_web_bind(),
            token: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_optional_treats_empty_literal_and_empty_env_as_none_but_rejects_missing_env() {
        for empty in ["", "   "] {
            assert_eq!(
                Secret::Literal(empty.into())
                    .resolve_optional_with(|_| unreachable!())
                    .unwrap(),
                None
            );
            assert_eq!(
                Secret::Env(EnvRef {
                    env: "TOKEN".into()
                })
                .resolve_optional_with(|_| Ok(empty.into()))
                .unwrap(),
                None
            );
        }
        assert_eq!(
            Secret::Literal("tok".into())
                .resolve_optional_with(|_| unreachable!())
                .unwrap()
                .as_deref(),
            Some("tok")
        );
        assert_eq!(
            Secret::Env(EnvRef {
                env: "TOKEN".into()
            })
            .resolve_optional_with(|_| Ok("tok".into()))
            .unwrap()
            .as_deref(),
            Some("tok")
        );
        assert!(matches!(
            Secret::Env(EnvRef { env: "MISSING".into() })
                .resolve_optional_with(|_| Err(std::env::VarError::NotPresent)),
            Err(Error::MissingEnv(name)) if name == "MISSING"
        ));
    }

    #[test]
    fn partial_sections_inherit_struct_defaults_and_parse_url_checks_scheme_and_host() {
        let cfg = Config::parse(
            r#"
self_id = 1
[qq]
app_id = "1"
secret = "s"
[http]
[storage]
[identity]
bits = 48
[identity.commands]
get_openid = true
[limits]
queue_capacity = 64
[cache]
cleanup_interval_secs = 30
[image_download]
force_upload_domains = ["example.com"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.http.as_ref().unwrap().bind, HttpConfig::default().bind);
        assert_eq!(cfg.storage.path, StorageConfig::default().path);
        assert_eq!(cfg.identity.bits, 48);
        assert_eq!(cfg.identity.salt, "qbridge");
        assert!(cfg.identity.commands.get_openid);
        assert_eq!(cfg.identity.commands.get_openid_command, "/getopenid");
        assert_eq!(cfg.limits.queue_capacity, 64);
        assert_eq!(cfg.limits.max_body_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.cache.cleanup_interval_secs, 30);
        assert_eq!(cfg.cache.inbound_ttl_secs, DEFAULT_INBOUND_CACHE_TTL);
        assert_eq!(
            cfg.image_download.as_ref().unwrap().memory_budget_mib,
            crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB
        );

        assert!(parse_url("https://example.com/a", "f", &["http", "https"], "hint").is_ok());
        assert!(matches!(
            parse_url("ftp://example.com", "f", &["http", "https"], "hint"),
            Err(Error::Invalid(msg)) if msg == "f must be hint"
        ));
        assert!(matches!(
            parse_url("socks5:no-host", "f", &["socks5"], "hint"),
            Err(Error::Invalid(msg)) if msg == "f must be hint"
        ));
        assert!(matches!(
            parse_url("not a url", "f", &["http"], "hint"),
            Err(Error::Invalid(msg)) if msg.starts_with("f is invalid:")
        ));
    }
}
