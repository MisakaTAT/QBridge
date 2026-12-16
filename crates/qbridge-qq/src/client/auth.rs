use super::{
    Client,
    http::{
        body_trace_id, business_code, error_body, format_auth_detail, network_error,
        parse_response_body, platform_message, read_limited, response_trace_id,
    },
};
use crate::error::Error;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const TOKEN_MARGIN: Duration = Duration::from_secs(60);

pub(super) struct CachedToken {
    pub(super) value: String,
    pub(super) header: HeaderValue,
    pub(super) deadline: Instant,
}

pub(super) struct AuthToken {
    pub(super) value: String,
    pub(super) header: HeaderValue,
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

impl Client {
    /// 获取 access token，临近过期时自动刷新。
    pub async fn access_token(&self) -> Result<String, Error> {
        Ok(self.auth_token().await?.value)
    }

    pub(super) async fn auth_token(&self) -> Result<AuthToken, Error> {
        Ok(self.auth_token_with_cache_status().await?.0)
    }

    /// 返回 `(token, from_cache)`，便于调用方在缓存令牌失效时精确重试一次。
    pub(super) async fn auth_token_with_cache_status(&self) -> Result<(AuthToken, bool), Error> {
        let mut cached = self.token.lock().await;
        if let Some(token) = cached.as_ref()
            && token.deadline > Instant::now()
        {
            return Ok((
                AuthToken {
                    value: token.value.clone(),
                    header: token.header.clone(),
                },
                true,
            ));
        }
        let (value, header, expires_in) =
            self.fetch_token().await.map_err(|error| match error {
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
            header: header.clone(),
            deadline,
        });
        Ok((AuthToken { value, header }, false))
    }

    async fn fetch_token(&self) -> Result<(String, HeaderValue, u64), Error> {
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
        let header = HeaderValue::from_str(&format!("QQBot {}", response.access_token))?;
        tracing::debug!(
            http_status = status.as_u16(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "QQ access token refreshed"
        );
        Ok((response.access_token, header, response.expires_in))
    }

    pub(super) async fn invalidate_token(&self, failed_token: &str) {
        let mut cached = self.token.lock().await;
        if cached
            .as_ref()
            .is_some_and(|token| token.value == failed_token)
        {
            *cached = None;
        }
    }
}
