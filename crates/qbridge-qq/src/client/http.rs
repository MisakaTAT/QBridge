use super::Client;
use crate::{error::Error, redact};
use reqwest::{Method, Response, header::InvalidHeaderValue};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::time::Instant;
use tracing::Instrument;
use url::Url;

const BODY_LIMIT: usize = 1024 * 1024;

impl Client {
    /// 所有 HTTP 接口的唯一入口（`Value` 请求体）。
    pub(super) async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &'static str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<T, Error> {
        self.request_json(method, route, path_args, query, body)
            .await
    }

    /// 泛型 `Serialize` 请求入口，避免大载荷额外构造中间 `serde_json::Value`。
    pub(super) async fn request_json<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        route: &'static str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
    ) -> Result<T, Error> {
        let span = tracing::info_span!(
            "qq_api",
            method = method.as_str(),
            route = route,
            http_status = tracing::field::Empty
        );
        let started = Instant::now();
        async {
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(body) = body
                && let Ok(value) = serde_json::to_value(body)
            {
                tracing::debug!(body = %redact::value(&value), "QQ API request body");
            }
            let result = self
                .execute_request::<T, B>(method, route, path_args, query, body)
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

    /// 发起 GET 请求；若使用的是缓存令牌且触发认证失败，自动刷新令牌后重试一次。
    pub(super) async fn request_retry_cached_auth<T: DeserializeOwned>(
        &self,
        method: Method,
        route: &str,
    ) -> Result<T, Error> {
        let started = Instant::now();
        let span = tracing::debug_span!(
            "qq_api",
            method = %method,
            route,
            http_status = tracing::field::Empty
        );
        async move {
            let (token, from_cache) = self.access_token_with_cache_status().await?;
            let result = match self
                .execute_with_token::<T, ()>(method.clone(), route, &[], &[], None, &token)
                .await
            {
                Err(Error::Auth(_)) if from_cache => {
                    let fresh = self.access_token().await?;
                    self.execute_with_token::<T, ()>(method, route, &[], &[], None, &fresh)
                        .await
                }
                other => other,
            };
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

    async fn execute_request<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        route: &str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
    ) -> Result<T, Error> {
        let token = self.access_token().await?;
        self.execute_with_token(method, route, path_args, query, body, &token)
            .await
    }

    async fn execute_with_token<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: Method,
        route: &str,
        path_args: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
        token: &str,
    ) -> Result<T, Error> {
        let path = fill_route(route, path_args)?;
        let url = self
            .base
            .join(&path)
            .map_err(|error| Error::invalid_input(format!("cannot build API URL: {error}")))?;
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
            self.invalidate_token(token).await;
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
            self.invalidate_token(token).await;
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
                self.invalidate_token(token).await;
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
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(body = %redact::value(&value), "QQ API response body");
        }
        serde_json::from_value(value).map_err(|error| Error::decode(error.to_string()))
    }
}

pub(super) fn pagination_query(
    cursor: Option<&str>,
    limit: Option<u32>,
) -> Vec<(&'static str, String)> {
    let mut query = Vec::new();
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        query.push(("cursor", cursor.to_owned()));
    }
    if let Some(limit) = limit {
        query.push(("limit", limit.to_string()));
    }
    query
}

pub(super) fn endpoint(raw: &str) -> Result<Url, Error> {
    let url = Url::parse(raw)
        .map_err(|error| Error::invalid_input(format!("invalid endpoint: {error}")))?;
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
        return Err(Error::invalid_input(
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
            return Err(Error::invalid_input("malformed route template"));
        };
        let name = &after[..end];
        if name.is_empty() {
            return Err(Error::invalid_input("malformed route template"));
        }
        let Some(argument) = path_args.get(index) else {
            return Err(Error::invalid_input("route argument missing"));
        };
        path.push_str(&encode_path_segment(argument));
        index += 1;
        rest = &after[end + 1..];
    }
    path.push_str(rest);
    if index != path_args.len() {
        return Err(Error::invalid_input("unused route argument"));
    }
    Ok(path)
}

pub(super) fn path_segment<'a>(value: &'a str, label: &str) -> Result<&'a str, Error> {
    if value.is_empty() {
        return Err(Error::invalid_input(format!("invalid {label}")));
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

pub(super) async fn read_limited(response: Response) -> Result<Vec<u8>, Error> {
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

pub(super) fn network_error(error: reqwest::Error) -> Error {
    Error::network(crate::diagnostics::http(error))
}

pub(super) fn log_media_put(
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

pub(super) async fn upload_put_error(response: Response, fallback: &str) -> Error {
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

pub(super) fn parse_response_body(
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

pub(super) fn error_body(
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

pub(super) fn response_trace_id(response: &Response) -> Option<String> {
    response
        .headers()
        .get("x-tps-trace-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(super) fn body_trace_id(value: &Value) -> Option<String> {
    value
        .get("trace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

pub(super) fn format_auth_detail(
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

pub(super) fn business_code(value: &Value) -> Option<i64> {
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

pub(super) fn platform_message(value: &Value) -> String {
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
