//! 配置读取、环境变量解析与校验。

use crate::{
    bridge::{
        CachePolicy, DEFAULT_INBOUND_CACHE_TTL, DEFAULT_PROFILE_CACHE_TTL,
        DEFAULT_STREAM_SESSION_TTL, IdentityCommandOptions,
    },
    server::{PostTargetConfig, session::Role},
    store::SENT_CACHE_TTL,
};
use qbridge_ob11::MessageFormat;
use qbridge_qq::{Intents, ShardConfig};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use url::Url;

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
#[serde(deny_unknown_fields)]
pub struct ImageDownloadConfig {
    #[serde(default)]
    pub force_upload_domains: Vec<String>,
    #[serde(default = "default_image_memory_budget_mib")]
    pub memory_budget_mib: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Secret>,
}

impl Default for ImageDownloadConfig {
    fn default() -> Self {
        Self {
            force_upload_domains: Vec::new(),
            memory_budget_mib: default_image_memory_budget_mib(),
            proxy: None,
        }
    }
}

fn default_image_memory_budget_mib() -> usize {
    crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB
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
        let Some(proxy) = &self.proxy else {
            return Ok(None);
        };
        let Some(value) = proxy.resolve_optional()? else {
            return Ok(None);
        };
        let url = Url::parse(value.trim())
            .map_err(|error| Error::Invalid(format!("image_download.proxy is invalid: {error}")))?;
        if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
            || url.host_str().is_none()
        {
            return Err(Error::Invalid(
                "image_download.proxy must be an HTTP, HTTPS, SOCKS5 or SOCKS5H URL".into(),
            ));
        }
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

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub bind: SocketAddr,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    #[serde(default)]
    pub mode: IdentityMode,
    #[serde(default = "default_identity_salt")]
    pub salt: String,
    #[serde(default = "default_identity_bits")]
    pub bits: u8,
    #[serde(default = "default_mapping_file")]
    pub mapping_file: PathBuf,
    #[serde(default)]
    pub commands: IdentityCommandsConfig,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            mode: IdentityMode::Hash,
            salt: default_identity_salt(),
            bits: default_identity_bits(),
            mapping_file: default_mapping_file(),
            commands: IdentityCommandsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityCommandsConfig {
    #[serde(default)]
    pub get_openid: bool,
    #[serde(default = "default_get_openid_command")]
    pub get_openid_command: String,
    #[serde(default)]
    pub register_mapping: bool,
    #[serde(default = "default_register_mapping_command")]
    pub register_mapping_command: String,
    #[serde(default)]
    pub allow_self_mapping: bool,
    #[serde(default)]
    pub admin_openids: Vec<String>,
}

impl Default for IdentityCommandsConfig {
    fn default() -> Self {
        Self {
            get_openid: false,
            get_openid_command: default_get_openid_command(),
            register_mapping: false,
            register_mapping_command: default_register_mapping_command(),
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

fn default_identity_salt() -> String {
    "qbridge".into()
}

fn default_identity_bits() -> u8 {
    52
}

fn default_mapping_file() -> PathBuf {
    PathBuf::from("data/mappings.toml")
}

fn default_get_openid_command() -> String {
    "/getopenid".into()
}

fn default_register_mapping_command() -> String {
    "/registermapping".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(default = "default_storage_path")]
    pub path: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: default_storage_path(),
        }
    }
}

fn default_storage_path() -> PathBuf {
    PathBuf::from("data/qbridge.sqlite")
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
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "default_http_bind")]
    pub bind: SocketAddr,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: default_http_bind(),
        }
    }
}

fn default_http_bind() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 5700))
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
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default = "default_body_limit")]
    pub max_body_bytes: usize,
    #[serde(default = "default_body_limit")]
    pub max_ws_bytes: usize,
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_rate_limit_ms")]
    pub rate_limit_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body_bytes: default_body_limit(),
            max_ws_bytes: default_body_limit(),
            queue_capacity: default_queue_capacity(),
            rate_limit_ms: default_rate_limit_ms(),
        }
    }
}

fn default_body_limit() -> usize {
    64 * 1024 * 1024
}

fn default_queue_capacity() -> usize {
    256
}

fn default_rate_limit_ms() -> u64 {
    500
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    #[serde(default = "default_inbound_ttl_secs")]
    pub inbound_ttl_secs: i64,
    #[serde(default = "default_sent_ttl_secs")]
    pub sent_ttl_secs: i64,
    #[serde(default = "default_profile_ttl_secs")]
    pub profile_ttl_secs: i64,
    #[serde(default = "default_stream_ttl_secs")]
    pub stream_ttl_secs: i64,
    #[serde(default = "default_cleanup_interval_secs")]
    pub cleanup_interval_secs: u64,
    #[serde(default = "default_image_url_ttl_secs")]
    pub image_url_ttl_secs: i64,
    #[serde(default = "default_media_image_sync_interval_secs")]
    pub media_image_sync_interval_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            inbound_ttl_secs: default_inbound_ttl_secs(),
            sent_ttl_secs: default_sent_ttl_secs(),
            profile_ttl_secs: default_profile_ttl_secs(),
            stream_ttl_secs: default_stream_ttl_secs(),
            cleanup_interval_secs: default_cleanup_interval_secs(),
            image_url_ttl_secs: default_image_url_ttl_secs(),
            media_image_sync_interval_secs: default_media_image_sync_interval_secs(),
        }
    }
}

fn default_inbound_ttl_secs() -> i64 {
    DEFAULT_INBOUND_CACHE_TTL
}

fn default_sent_ttl_secs() -> i64 {
    SENT_CACHE_TTL
}

fn default_profile_ttl_secs() -> i64 {
    DEFAULT_PROFILE_CACHE_TTL
}

fn default_stream_ttl_secs() -> i64 {
    DEFAULT_STREAM_SESSION_TTL
}

fn default_image_url_ttl_secs() -> i64 {
    crate::bridge::DEFAULT_IMAGE_URL_TTL
}

fn default_media_image_sync_interval_secs() -> u64 {
    12 * 60 * 60
}

fn default_cleanup_interval_secs() -> u64 {
    60
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_web_bind")]
    pub bind: SocketAddr,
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

pub struct ResolvedQq {
    pub app_id: String,
    pub group_member_mentions: bool,
    pub prepend_self_mention_on_group_at: bool,
    pub secret: String,
    pub source: QqSource,
    pub intents: Intents,
    pub shards: ShardConfig,
    pub webhook: Option<WebhookConfig>,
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

impl ResolvedCache {
    pub fn policy(&self) -> CachePolicy {
        CachePolicy {
            inbound_ttl_secs: self.inbound_ttl_secs,
            sent_ttl_secs: self.sent_ttl_secs,
            profile_ttl_secs: self.profile_ttl_secs,
            stream_ttl_secs: self.stream_ttl_secs,
        }
    }
}

impl ResolvedHttpPost {
    pub fn target(&self) -> PostTargetConfig {
        PostTargetConfig {
            url: self.url.clone(),
            secret: self.secret.clone(),
            timeout: self.timeout,
        }
    }
}

fn forward_ws_bind(
    forward: Option<&ForwardWsConfig>,
    http: Option<&HttpConfig>,
) -> Option<SocketAddr> {
    forward.map(|forward| {
        forward
            .bind
            .or_else(|| http.map(|http| http.bind))
            .unwrap_or_else(default_http_bind)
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

/// Keep TOML's location and reason without its excerpt, which may contain credentials.
pub(crate) fn parse_toml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, toml::de::Error> {
    toml::from_str(text).map_err(|error: toml::de::Error| {
        let formatted = error.to_string();
        let location = formatted
            .lines()
            .next()
            .filter(|line| line.starts_with("TOML parse error at line "))
            .unwrap_or("TOML parse error");
        let message = error.message();
        let reason = if let Some((prefix, variant)) = message.split_once("unknown variant `") {
            let suffix = variant
                .rsplit_once("`, expected ")
                .map_or("", |(_, expected)| expected);
            format!("{prefix}unknown variant [REDACTED], expected {suffix}")
        } else if let Some((prefix, quoted)) = message.split_once('"') {
            let suffix = quoted.rsplit_once('"').map_or("", |(_, suffix)| suffix);
            format!("{prefix}[REDACTED]{suffix}")
        } else {
            message.to_owned()
        };
        serde::de::Error::custom(format!("{location}: {reason}"))
    })
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        Ok(parse_toml(text)?)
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
                bind: web_bind,
                token: None,
            }),
        }
    }

    pub fn to_toml_string(&self) -> Result<String, Error> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// 原子写入配置文件（同目录临时文件 + rename）。
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let content = self.to_toml_string()?;
        static NEXT_TMP: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("qbridge.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.{}.{id}.tmp", std::process::id()));
        std::fs::write(&tmp_path, content)?;
        if let Err(error) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(Error::Io(error));
        }
        Ok(())
    }

    pub fn resolve(&self) -> Result<ResolvedConfig, Error> {
        if self.logging.file.enabled && self.logging.file.directory.as_os_str().is_empty() {
            return Err(Error::Invalid("logging.file.directory is empty".into()));
        }
        let app_id = self.qq.app_id.trim();
        if app_id.is_empty() {
            return Err(Error::Invalid("qq.app_id is empty".into()));
        }
        let secret = self.qq.secret.resolve("qq.secret")?;
        if self.qq.intents.is_empty() {
            return Err(Error::Invalid("qq.intents is empty".into()));
        }
        let mut intents = Intents::empty();
        for intent in &self.qq.intents {
            intents = intents.union(match intent {
                IntentName::GroupAndC2c => Intents::GROUP_AND_C2C,
                IntentName::GroupMember => Intents::GROUP_MEMBER,
                IntentName::Interaction => Intents::INTERACTION,
            });
        }
        if self.qq.source == QqSource::Webhook && self.qq.webhook.is_none() {
            return Err(Error::Invalid(
                "qq.webhook is required when source is webhook".into(),
            ));
        }
        if let Some(webhook) = &self.qq.webhook
            && (!webhook.path.starts_with('/') || webhook.path.len() > 128)
        {
            return Err(Error::Invalid(
                "qq.webhook.path must start with '/' and be at most 128 bytes".into(),
            ));
        }
        if self.self_id <= 0 {
            return Err(Error::Invalid("self_id must be positive".into()));
        }
        if self.identity.bits == 0 || self.identity.bits > 63 {
            return Err(Error::Invalid(
                "identity.bits must be between 1 and 63".into(),
            ));
        }
        if self.identity.salt.is_empty() {
            return Err(Error::Invalid("identity.salt is empty".into()));
        }
        if self.identity.mapping_file.as_os_str().is_empty() {
            return Err(Error::Invalid("identity.mapping_file is empty".into()));
        }
        let get_openid_command = validate_command_name(
            "identity.commands.get_openid_command",
            &self.identity.commands.get_openid_command,
        )?;
        let register_mapping_command = validate_command_name(
            "identity.commands.register_mapping_command",
            &self.identity.commands.register_mapping_command,
        )?;
        if get_openid_command == register_mapping_command {
            return Err(Error::Invalid(
                "identity.commands.get_openid_command and register_mapping_command must differ"
                    .into(),
            ));
        }
        let mut admin_openids = Vec::with_capacity(self.identity.commands.admin_openids.len());
        for openid in &self.identity.commands.admin_openids {
            if qbridge_qq::UserOpenId::new(openid).is_err() {
                return Err(Error::Invalid(
                    "identity.commands.admin_openids contains an invalid openid".into(),
                ));
            }
            admin_openids.push(openid.clone());
        }
        let access_token = self
            .access_token
            .as_ref()
            .map(Secret::resolve_optional)
            .transpose()?
            .flatten();
        if self.limits.max_body_bytes == 0
            || self.limits.max_ws_bytes == 0
            || self.limits.queue_capacity == 0
        {
            return Err(Error::Invalid(
                "limits must have positive sizes and queue capacity".into(),
            ));
        }
        let shards = match self.qq.shards {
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
        if self.cache.inbound_ttl_secs <= 0
            || self.cache.sent_ttl_secs <= 0
            || self.cache.profile_ttl_secs <= 0
            || self.cache.stream_ttl_secs <= 0
            || self.cache.cleanup_interval_secs == 0
            || self.cache.image_url_ttl_secs <= 0
            || self.cache.media_image_sync_interval_secs == 0
        {
            return Err(Error::Invalid(
                "cache TTLs and intervals must be positive".into(),
            ));
        }
        let mut reverse_ws = Vec::new();
        for target in &self.reverse_ws {
            let url = Url::parse(&target.url)
                .map_err(|error| Error::Invalid(format!("reverse_ws.url is invalid: {error}")))?;
            if !matches!(url.scheme(), "ws" | "wss") || url.host_str().is_none() {
                return Err(Error::Invalid(
                    "reverse_ws.url must be a ws:// or wss:// URL".into(),
                ));
            }
            if target.reconnect_ms == 0 {
                return Err(Error::Invalid(
                    "reverse_ws.reconnect_ms must be positive".into(),
                ));
            }
            reverse_ws.push(ResolvedReverseWs {
                url,
                role: match target.role {
                    ReverseRole::Universal => Role::Universal,
                    ReverseRole::Api => Role::Api,
                    ReverseRole::Event => Role::Event,
                },
                reconnect: Duration::from_millis(target.reconnect_ms),
            });
        }
        let mut http_post = Vec::new();
        for target in &self.http_post {
            let url = Url::parse(&target.url)
                .map_err(|error| Error::Invalid(format!("http_post.url is invalid: {error}")))?;
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err(Error::Invalid(
                    "http_post.url must be an http:// or https:// URL".into(),
                ));
            }
            if target.timeout_ms == 0 {
                return Err(Error::Invalid(
                    "http_post.timeout_ms must be positive".into(),
                ));
            }
            http_post.push(ResolvedHttpPost {
                url,
                secret: target
                    .secret
                    .as_ref()
                    .map(Secret::resolve_optional)
                    .transpose()?
                    .flatten(),
                timeout: Duration::from_millis(target.timeout_ms),
            });
        }
        let web = match &self.web {
            Some(web) => ResolvedWeb {
                enabled: web.enabled,
                bind: web.bind,
                token: match &web.token {
                    Some(secret) => secret.resolve_optional()?.or_else(env_web_token),
                    None => env_web_token(),
                },
            },
            None => ResolvedWeb {
                enabled: env_web_enabled().unwrap_or(false),
                bind: default_web_bind(),
                token: env_web_token(),
            },
        };
        let image_download = self.image_download.clone().unwrap_or_default();
        Ok(ResolvedConfig {
            logging: self.logging.clone(),
            qq: ResolvedQq {
                app_id: app_id.to_owned(),
                group_member_mentions: self.qq.group_member_mentions,
                prepend_self_mention_on_group_at: self.qq.prepend_self_mention_on_group_at,
                secret,
                source: self.qq.source,
                intents,
                shards,
                webhook: self.qq.webhook.clone(),
            },
            image_download_proxy: image_download.resolve_proxy()?,
            image_force_upload_domains: image_download.resolve_domains()?,
            image_memory_budget_bytes: image_download.resolve_memory_budget()?,
            storage_path: self.storage.path.clone(),
            identity: crate::store::IdentityOptions {
                mode: match self.identity.mode {
                    IdentityMode::Sequence => crate::store::IdentityIdMode::Sequence,
                    IdentityMode::Hash => crate::store::IdentityIdMode::Hash,
                },
                salt: self.identity.salt.clone(),
                bits: self.identity.bits,
            },
            mapping_file: self.identity.mapping_file.clone(),
            identity_commands: IdentityCommandOptions {
                get_openid: self.identity.commands.get_openid,
                get_openid_command,
                register_mapping: self.identity.commands.register_mapping,
                register_mapping_command,
                allow_self_mapping: self.identity.commands.allow_self_mapping,
                admin_openids,
            },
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
            limits: ResolvedLimits {
                max_body_bytes: self.limits.max_body_bytes,
                max_ws_bytes: self.limits.max_ws_bytes,
                queue_capacity: self.limits.queue_capacity,
                rate_limit: Duration::from_millis(self.limits.rate_limit_ms),
            },
            cache: ResolvedCache {
                inbound_ttl_secs: self.cache.inbound_ttl_secs,
                sent_ttl_secs: self.cache.sent_ttl_secs,
                profile_ttl_secs: self.cache.profile_ttl_secs,
                stream_ttl_secs: self.cache.stream_ttl_secs,
                cleanup_interval: Duration::from_secs(self.cache.cleanup_interval_secs),
                image_url_ttl_secs: self.cache.image_url_ttl_secs,
                media_image_sync_interval: Duration::from_secs(
                    self.cache.media_image_sync_interval_secs,
                ),
            },
            web,
        })
    }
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
                Secret::Env(EnvRef { env: "TOKEN".into() })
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
            Secret::Env(EnvRef { env: "TOKEN".into() })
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
}
