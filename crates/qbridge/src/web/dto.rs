//! Web 管理面板的请求与响应 DTO，确保密钥绝不明文回传前端。

use crate::config::{
    CacheConfig, Config, EnvRef, ForwardWsConfig, HttpConfig, HttpPostConfig,
    IdentityCommandsConfig, IdentityConfig, IdentityMode, IntentName, Limits, MessageFormatConfig,
    QqConfig, QqSource, ReverseRole, ReverseWsConfig, Secret, ShardMode, ShardSetting,
    StorageConfig, WebConfig, WebhookConfig,
};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};

/// Web 管理接口以十进制字符串返回编号，避免 JavaScript 解析大整数时丢失精度。
/// 为兼容旧版客户端，仍接受以 JSON 整数提交的编号。
pub(super) mod decimal_id {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Id {
            Decimal(String),
            Legacy(i64),
        }
        match Id::deserialize(deserializer)? {
            Id::Decimal(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(D::Error::custom("ID must be a positive decimal integer"));
                }
                trimmed.parse().map_err(D::Error::custom)
            }
            Id::Legacy(id) => Ok(id),
        }
    }
}

/// 前端密钥字段：读取时仅返回 `configured` 标记或 `env` 名，绝不返回明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum SecretField {
    Unset,
    Literal {
        #[serde(default)]
        value: String,
        #[serde(default)]
        configured: bool,
    },
    Env {
        env: String,
    },
}

impl SecretField {
    pub fn from_secret(secret: Option<&Secret>) -> Self {
        match secret {
            None => Self::Unset,
            Some(Secret::Literal(value)) => Self::Literal {
                value: String::new(),
                configured: !value.trim().is_empty(),
            },
            Some(Secret::Env(reference)) => Self::Env {
                env: reference.env.clone(),
            },
        }
    }

    pub fn into_secret(
        self,
        existing: Option<&Secret>,
        field_name: &str,
    ) -> Result<Option<Secret>, String> {
        match self {
            Self::Unset => Ok(None),
            Self::Env { env } => {
                let env = env.trim().to_owned();
                if env.is_empty() {
                    return Err(format!("{field_name}: environment variable name is empty"));
                }
                Ok(Some(Secret::Env(EnvRef { env })))
            }
            Self::Literal { value, configured } => {
                if !value.trim().is_empty() {
                    Ok(Some(Secret::Literal(value)))
                } else if configured {
                    match existing {
                        Some(Secret::Literal(prev)) if !prev.trim().is_empty() => {
                            Ok(Some(Secret::Literal(prev.clone())))
                        }
                        _ => Err(format!(
                            "{field_name}: saved secret unavailable; enter it again"
                        )),
                    }
                } else {
                    Ok(None)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigDto {
    #[serde(with = "decimal_id")]
    pub self_id: i64,
    pub message_format: MessageFormatConfig,
    pub heartbeat_ms: u64,
    pub access_token: SecretField,
    pub http_enabled: bool,
    pub http_bind: String,
    pub forward_ws_enabled: bool,
    pub forward_ws_bind: String,
    pub reverse_ws: Vec<ReverseWsDto>,
    pub http_post: Vec<HttpPostDto>,
    pub qq: QqDto,
    pub image_download_proxy: Option<SecretField>,
    pub image_force_upload_domains: Option<Vec<String>>,
    pub image_memory_budget_mib: Option<usize>,
    pub storage_path: String,
    pub identity: IdentityDto,
    pub limits: Limits,
    pub cache: CacheConfig,
    pub web: WebDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReverseWsDto {
    pub url: String,
    pub role: ReverseRole,
    pub reconnect_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpPostDto {
    pub url: String,
    pub timeout_ms: u64,
    pub secret: SecretField,
    /// 记录原始列表位置，避免删除前项后错位丢失后项密钥。
    #[serde(default)]
    pub source_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqDto {
    pub app_id: String,
    pub group_member_mentions: Option<bool>,
    pub prepend_self_mention_on_group_at: Option<bool>,
    pub secret: SecretField,
    pub source: QqSource,
    pub intents: Vec<IntentName>,
    /// `"auto"`、`"count"` 或 `"single"`。
    pub shard_mode: String,
    pub shard_count: u32,
    pub shard_id: u32,
    pub webhook_bind: String,
    pub webhook_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityDto {
    pub mode: IdentityMode,
    pub salt: String,
    pub bits: u8,
    pub mapping_file: String,
    pub commands: IdentityCommandsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebDto {
    pub enabled: bool,
    pub bind: String,
    pub token: SecretField,
}

impl ConfigDto {
    pub fn from_config(config: &Config, fallback_web_bind: SocketAddr) -> Self {
        let (shard_mode, shard_id, shard_count) = match config.qq.shards {
            ShardSetting::Mode(ShardMode::Auto) => ("auto".to_owned(), 0, 1),
            ShardSetting::Count(count) => ("count".to_owned(), 0, count),
            ShardSetting::Single([id, count]) => ("single".to_owned(), id, count),
        };
        let (webhook_bind, webhook_path) = match &config.qq.webhook {
            Some(webhook) => (webhook.bind.to_string(), webhook.path.clone()),
            None => ("127.0.0.1:8080".to_owned(), "/qq/webhook".to_owned()),
        };
        let web = config.web.clone().unwrap_or(WebConfig {
            enabled: crate::config::env_web_enabled().unwrap_or(false),
            bind: Some(fallback_web_bind),
            token: None,
        });
        Self {
            self_id: config.self_id,
            message_format: config.message_format,
            heartbeat_ms: config.heartbeat_ms,
            access_token: SecretField::from_secret(config.access_token.as_ref()),
            http_enabled: config.http.is_some(),
            http_bind: config
                .http
                .as_ref()
                .map(|http| http.bind.to_string())
                .unwrap_or_else(|| "127.0.0.1:5700".to_owned()),
            forward_ws_enabled: config.forward_ws.is_some(),
            forward_ws_bind: config
                .forward_ws
                .as_ref()
                .and_then(|ws| ws.bind.map(|bind| bind.to_string()))
                .unwrap_or_default(),
            reverse_ws: config
                .reverse_ws
                .iter()
                .map(|target| ReverseWsDto {
                    url: target.url.clone(),
                    role: target.role,
                    reconnect_ms: target.reconnect_ms,
                })
                .collect(),
            http_post: config
                .http_post
                .iter()
                .enumerate()
                .map(|(index, target)| HttpPostDto {
                    url: target.url.clone(),
                    timeout_ms: target.timeout_ms,
                    secret: SecretField::from_secret(target.secret.as_ref()),
                    source_index: Some(index),
                })
                .collect(),
            qq: QqDto {
                app_id: config.qq.app_id.clone(),
                group_member_mentions: Some(config.qq.group_member_mentions),
                prepend_self_mention_on_group_at: Some(config.qq.prepend_self_mention_on_group_at),
                secret: SecretField::from_secret(Some(&config.qq.secret)),
                source: config.qq.source,
                intents: config.qq.intents.clone(),
                shard_mode,
                shard_count,
                shard_id,
                webhook_bind,
                webhook_path,
            },
            image_download_proxy: Some(SecretField::from_secret(
                config
                    .image_download
                    .as_ref()
                    .and_then(|settings| settings.proxy.as_ref()),
            )),
            image_force_upload_domains: Some(
                config
                    .image_download
                    .as_ref()
                    .map(|settings| settings.force_upload_domains.clone())
                    .unwrap_or_default(),
            ),
            image_memory_budget_mib: Some(
                config
                    .image_download
                    .as_ref()
                    .map_or(crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB, |settings| {
                        settings.memory_budget_mib
                    }),
            ),
            storage_path: config.storage.path.to_string_lossy().into_owned(),
            identity: IdentityDto {
                mode: config.identity.mode,
                salt: config.identity.salt.clone(),
                bits: config.identity.bits,
                mapping_file: config.identity.mapping_file.to_string_lossy().into_owned(),
                commands: config.identity.commands.clone(),
            },
            limits: config.limits.clone(),
            cache: config.cache.clone(),
            web: WebDto {
                enabled: web.enabled,
                bind: web.bind.unwrap_or(fallback_web_bind).to_string(),
                token: SecretField::from_secret(web.token.as_ref()),
            },
        }
    }

    pub fn into_config(
        self,
        existing: Option<&Config>,
        session_web_token: Option<&str>,
    ) -> Result<Config, String> {
        let access_token = self.access_token.into_secret(
            existing.and_then(|cfg| cfg.access_token.as_ref()),
            "access_token",
        )?;
        let http = if self.http_enabled {
            let bind = parse_socket_addr("http.bind", &self.http_bind)?;
            Some(HttpConfig { bind })
        } else {
            None
        };
        let forward_ws = if self.forward_ws_enabled {
            let trimmed = self.forward_ws_bind.trim();
            let bind = if trimmed.is_empty() {
                None
            } else {
                Some(parse_socket_addr("forward_ws.bind", trimmed)?)
            };
            Some(ForwardWsConfig { bind })
        } else {
            None
        };
        let reverse_ws = self
            .reverse_ws
            .into_iter()
            .map(|target| ReverseWsConfig {
                url: target.url.trim().to_owned(),
                role: target.role,
                reconnect_ms: target.reconnect_ms,
            })
            .collect();
        let mut http_post = Vec::with_capacity(self.http_post.len());
        for (index, target) in self.http_post.into_iter().enumerate() {
            let lookup_index = target.source_index.unwrap_or(index);
            let existing_secret = existing
                .and_then(|cfg| cfg.http_post.get(lookup_index))
                .and_then(|item| item.secret.as_ref());
            let secret = target
                .secret
                .into_secret(existing_secret, "http_post.secret")?;
            http_post.push(HttpPostConfig {
                url: target.url.trim().to_owned(),
                timeout_ms: target.timeout_ms,
                secret,
            });
        }

        let qq_secret = self
            .qq
            .secret
            .into_secret(existing.map(|cfg| &cfg.qq.secret), "qq.secret")?
            .ok_or_else(|| "qq.secret is required".to_owned())?;
        let existing_image_download = existing.and_then(|cfg| cfg.image_download.as_ref());
        let existing_proxy = existing_image_download.and_then(|settings| settings.proxy.as_ref());
        let image_download_proxy = match self.image_download_proxy {
            Some(field) => field.into_secret(existing_proxy, "image_download.proxy")?,
            None => existing_proxy.cloned(),
        };
        let mut image_download = existing_image_download.cloned().unwrap_or_default();
        image_download.proxy = image_download_proxy;
        if let Some(domains) = self.image_force_upload_domains {
            image_download.force_upload_domains = domains;
        }
        if let Some(budget) = self.image_memory_budget_mib {
            image_download.memory_budget_mib = budget;
        }
        let image_download = (image_download.proxy.is_some()
            || !image_download.force_upload_domains.is_empty()
            || image_download.memory_budget_mib != crate::bridge::DEFAULT_IMAGE_MEMORY_BUDGET_MIB)
            .then_some(image_download);
        let shards = match self.qq.shard_mode.as_str() {
            "auto" => ShardSetting::Mode(ShardMode::Auto),
            "count" => ShardSetting::Count(self.qq.shard_count),
            "single" => ShardSetting::Single([self.qq.shard_id, self.qq.shard_count]),
            other => return Err(format!("invalid qq.shard_mode: {other}")),
        };
        let webhook =
            if self.qq.source == QqSource::Webhook || !self.qq.webhook_bind.trim().is_empty() {
                if self.qq.webhook_bind.trim().is_empty() && self.qq.source != QqSource::Webhook {
                    None
                } else {
                    let bind = parse_socket_addr("qq.webhook.bind", &self.qq.webhook_bind)?;
                    Some(WebhookConfig {
                        bind,
                        path: self.qq.webhook_path.trim().to_owned(),
                    })
                }
            } else {
                None
            };

        let web_bind = parse_socket_addr("web.bind", &self.web.bind)?;
        let existing_web_token = existing
            .and_then(|cfg| cfg.web.as_ref())
            .and_then(|web| web.token.as_ref());
        let mut web_token = self
            .web
            .token
            .into_secret(existing_web_token, "web.token")?;
        if web_token.is_none()
            && self.web.enabled
            && let Some(token) = session_web_token
        {
            web_token = Some(Secret::Literal(token.to_owned()));
        }

        Ok(Config {
            self_id: self.self_id,
            message_format: self.message_format,
            heartbeat_ms: self.heartbeat_ms,
            access_token,
            http,
            forward_ws,
            reverse_ws,
            http_post,
            qq: QqConfig {
                app_id: self.qq.app_id.trim().to_owned(),
                group_member_mentions: self.qq.group_member_mentions.unwrap_or_else(|| {
                    existing.is_none_or(|config| config.qq.group_member_mentions)
                }),
                prepend_self_mention_on_group_at: self
                    .qq
                    .prepend_self_mention_on_group_at
                    .unwrap_or_else(|| {
                        existing.is_some_and(|config| config.qq.prepend_self_mention_on_group_at)
                    }),
                source: self.qq.source,
                intents: self.qq.intents,
                shards,
                secret: qq_secret,
                webhook,
            },
            image_download,
            storage: StorageConfig {
                path: PathBuf::from(self.storage_path.trim()),
            },
            identity: IdentityConfig {
                mode: self.identity.mode,
                salt: self.identity.salt,
                bits: self.identity.bits,
                mapping_file: PathBuf::from(self.identity.mapping_file.trim()),
                commands: self.identity.commands,
            },
            limits: self.limits,
            cache: self.cache,
            logging: existing
                .map(|config| config.logging.clone())
                .unwrap_or_default(),
            web: Some(WebConfig {
                enabled: self.web.enabled,
                bind: Some(web_bind),
                token: web_token,
            }),
        })
    }
}

fn parse_socket_addr(field: &str, value: &str) -> Result<SocketAddr, String> {
    value
        .trim()
        .parse()
        .map_err(|error| format!("{field} must be a valid IP:PORT address: {error}"))
}
