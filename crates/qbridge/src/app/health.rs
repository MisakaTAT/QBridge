//! 本地进程健康检查端点与探测逻辑，供容器 `HEALTHCHECK` 使用。
//!
//! Linux 下主进程自动监听基于配置文件路径哈希命名的抽象命名空间 Unix Socket，
//! 不占用 TCP 端口、不写文件系统、不依赖 `[web]`/`[http]` 等本地监听；
//! `--healthcheck` 优先探测该 socket，连不上或非 Linux 平台时回退到已启用的本地监听探测。

use super::{AppError, load_resolved};
use crate::config::ResolvedConfig;
use serde_json::Value;
#[cfg(any(target_os = "linux", test))]
use sha1::{Digest, Sha1};
#[cfg(any(target_os = "linux", test))]
use std::{
    fmt::Write as _,
    path::{Component, PathBuf},
};
use std::{net::SocketAddr, path::Path, time::Duration};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(any(target_os = "linux", all(unix, test)))]
const HEALTH_RESPONSE: &[u8] = b"ok\n";

/// 主进程运行期间持有的本地健康检查监听句柄。
pub(super) struct HealthProbeServer {
    #[cfg(target_os = "linux")]
    shutdown: tokio_util::sync::CancellationToken,
    #[cfg(target_os = "linux")]
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HealthProbeServer {
    pub(super) fn start(config_path: &Path) -> Self {
        #[cfg(target_os = "linux")]
        {
            match bind_abstract_listener(config_path) {
                Ok(listener) => {
                    let shutdown = tokio_util::sync::CancellationToken::new();
                    let task = tokio::spawn(serve_unix_listener(listener, shutdown.clone()));
                    return Self {
                        shutdown,
                        task: Some(task),
                    };
                }
                Err(error) => {
                    tracing::warn!(
                        reason = %error,
                        "could not bind Linux abstract healthcheck socket; falling back to configured listeners"
                    );
                }
            }
            Self {
                shutdown: tokio_util::sync::CancellationToken::new(),
                task: None,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = config_path;
            Self {}
        }
    }

    pub(super) async fn stop(self) {
        #[cfg(target_os = "linux")]
        {
            let mut this = self;
            this.shutdown.cancel();
            if let Some(task) = this.task.take() {
                let _ = task.await;
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for HealthProbeServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(any(target_os = "linux", all(unix, test)))]
async fn serve_unix_listener(
    listener: tokio::net::UnixListener,
    shutdown: tokio_util::sync::CancellationToken,
) {
    use tokio::io::AsyncWriteExt;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((mut stream, _)) => {
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(
                                PROBE_TIMEOUT,
                                stream.write_all(HEALTH_RESPONSE),
                            )
                            .await;
                        });
                    }
                    Err(error) => {
                        tracing::debug!(reason = %error, "local healthcheck socket accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn read_health_response(stream: &mut impl std::io::Read) -> std::io::Result<()> {
    let mut buf = [0u8; 16];
    let mut total = 0;
    while total < buf.len() {
        let read = stream.read(&mut buf[total..])?;
        if read == 0 {
            break;
        }
        total += read;
        if buf[..total] == *HEALTH_RESPONSE {
            return Ok(());
        }
    }
    Err(std::io::Error::other(
        "local healthcheck socket returned an unexpected response",
    ))
}

#[cfg(target_os = "linux")]
fn bind_abstract_listener(config_path: &Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as StdUnixAddr, UnixListener as StdUnixListener};

    let name = abstract_socket_name(config_path);
    let addr = StdUnixAddr::from_abstract_name(name.as_bytes())?;
    let listener = StdUnixListener::bind_addr(&addr)?;
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener)
}

#[cfg(target_os = "linux")]
async fn probe_abstract_socket(config_path: &Path) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as StdUnixAddr, UnixStream as StdUnixStream};

    let name = abstract_socket_name(config_path);
    let task = tokio::task::spawn_blocking(move || {
        let addr = StdUnixAddr::from_abstract_name(name.as_bytes())?;
        let mut stream = StdUnixStream::connect_addr(&addr)?;
        stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
        read_health_response(&mut stream)
    });
    tokio::time::timeout(PROBE_TIMEOUT, task)
        .await
        .map_err(|_| std::io::Error::other("timed out probing local healthcheck socket"))?
        .map_err(|error| std::io::Error::other(format!("healthcheck task failed: {error}")))?
}

#[cfg(any(target_os = "linux", test))]
fn abstract_socket_name(config_path: &Path) -> String {
    let normalized = normalize_config_path(config_path);
    let digest = Sha1::digest(normalized.as_os_str().as_encoded_bytes());
    let mut name = String::with_capacity("qbridge-health-".len() + digest.len() * 2);
    name.push_str("qbridge-health-");
    for byte in digest {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

#[cfg(any(target_os = "linux", test))]
fn normalize_config_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let base = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canonical_parent) = std::fs::canonicalize(base) {
            return canonical_parent.join(name);
        }
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    lexical_normalize(&absolute)
}

#[cfg(any(target_os = "linux", test))]
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthcheckTarget {
    Web(SocketAddr),
    Tcp(SocketAddr),
}

pub(super) fn loopback_addr(bind: SocketAddr) -> SocketAddr {
    if bind.ip().is_unspecified() {
        match bind {
            SocketAddr::V4(v4) => SocketAddr::from(([127, 0, 0, 1], v4.port())),
            SocketAddr::V6(v6) => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port())),
        }
    } else {
        bind
    }
}

fn resolve_healthcheck_target(
    resolved: Option<&ResolvedConfig>,
    default_web_bind: SocketAddr,
) -> Option<HealthcheckTarget> {
    let Some(config) = resolved else {
        return Some(HealthcheckTarget::Web(loopback_addr(default_web_bind)));
    };
    if config.web.enabled {
        return Some(HealthcheckTarget::Web(loopback_addr(config.web.bind)));
    }
    let tcp = config
        .http_bind
        .or(config.forward_ws_bind)
        .or(match &config.qq.source {
            crate::config::ResolvedQqSource::Webhook(webhook) => Some(webhook.bind),
            crate::config::ResolvedQqSource::Gateway { .. } => None,
        });
    tcp.map(|bind| HealthcheckTarget::Tcp(loopback_addr(bind)))
}

/// 探测本地运行中的 QBridge 实例健康状态，供容器 `HEALTHCHECK` 使用。
pub async fn healthcheck(config_path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "linux")]
    let abstract_error = match probe_abstract_socket(config_path).await {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };

    let resolved = load_resolved(config_path).ok();
    let target = match resolve_healthcheck_target(
        resolved.as_ref(),
        crate::config::default_web_bind(),
    ) {
        Some(target) => target,
        None => {
            #[cfg(target_os = "linux")]
            {
                return Err(std::io::Error::other(format!(
                    "local healthcheck socket unreachable: {abstract_error}"
                ))
                .into());
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err(std::io::Error::other(
                    "no local healthcheck endpoint is enabled (enable [web], [http], [forward_ws], or [qq.webhook])",
                )
                .into());
            }
        }
    };
    probe_target(target).await
}

async fn probe_target(target: HealthcheckTarget) -> Result<(), AppError> {
    match target {
        HealthcheckTarget::Web(addr) => {
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PROBE_TIMEOUT)
                .build()?;
            let url = format!("http://{addr}/api/health");
            let response = client.get(&url).send().await?;
            if !response.status().is_success() {
                return Err(std::io::Error::other(format!(
                    "{url} returned HTTP {}",
                    response.status().as_u16()
                ))
                .into());
            }
            let body: Value = response.json().await?;
            if body.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(std::io::Error::other(format!("{url} did not report ok=true")).into());
            }
            Ok(())
        }
        HealthcheckTarget::Tcp(addr) => {
            tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(addr))
                .await
                .map_err(|_| std::io::Error::other(format!("timed out connecting to {addr}")))??;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn loopback_addr_maps_unspecified_ips_to_loopback() {
        assert_eq!(
            loopback_addr("0.0.0.0:5780".parse().unwrap()),
            "127.0.0.1:5780".parse().unwrap()
        );
        assert_eq!(
            loopback_addr("[::]:5780".parse().unwrap()),
            "[::1]:5780".parse().unwrap()
        );
        assert_eq!(
            loopback_addr("127.0.0.2:5780".parse().unwrap()),
            "127.0.0.2:5780".parse().unwrap()
        );
    }

    #[test]
    fn abstract_socket_name_normalizes_equivalent_paths_and_separates_distinct_ones() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("qbridge.toml");
        let via_dot = dir.path().join(".").join("qbridge.toml");
        let name_before_create = abstract_socket_name(&file);
        assert_eq!(name_before_create, abstract_socket_name(&via_dot));
        assert!(name_before_create.starts_with("qbridge-health-"));
        assert_eq!(name_before_create.len(), "qbridge-health-".len() + 40);

        std::fs::write(&file, "").unwrap();
        assert_eq!(name_before_create, abstract_socket_name(&file));

        let other = dir.path().join("other.toml");
        assert_ne!(name_before_create, abstract_socket_name(&other));
    }

    #[test]
    fn healthcheck_target_prefers_web_and_falls_back_to_local_listeners() {
        let default_bind: SocketAddr = "0.0.0.0:5780".parse().unwrap();
        assert_eq!(
            resolve_healthcheck_target(None, default_bind),
            Some(HealthcheckTarget::Web("127.0.0.1:5780".parse().unwrap()))
        );

        let web_disabled_with_http = Config::parse(
            r#"
self_id = 10000

[http]
bind = "0.0.0.0:5700"

[qq]
app_id = "1234"
secret = "secret"

[web]
enabled = false
"#,
        )
        .unwrap()
        .resolve()
        .unwrap();
        assert_eq!(
            resolve_healthcheck_target(Some(&web_disabled_with_http), default_bind),
            Some(HealthcheckTarget::Tcp("127.0.0.1:5700".parse().unwrap()))
        );

        let web_enabled = Config::parse(
            r#"
self_id = 10000

[http]
bind = "0.0.0.0:5700"

[qq]
app_id = "1234"
secret = "secret"

[web]
enabled = true
bind = "0.0.0.0:5788"
"#,
        )
        .unwrap()
        .resolve()
        .unwrap();
        assert_eq!(
            resolve_healthcheck_target(Some(&web_enabled), default_bind),
            Some(HealthcheckTarget::Web("127.0.0.1:5788".parse().unwrap()))
        );

        let reverse_only = Config::parse(
            r#"
self_id = 10000

[[reverse_ws]]
url = "ws://127.0.0.1:6700/ws"

[qq]
app_id = "1234"
secret = "secret"

[web]
enabled = false
"#,
        )
        .unwrap()
        .resolve()
        .unwrap();
        assert_eq!(
            resolve_healthcheck_target(Some(&reverse_only), default_bind),
            None
        );

        let webhook_only = Config::parse(
            r#"
self_id = 10000

[qq]
app_id = "1234"
secret = "secret"
source = "webhook"

[qq.webhook]
bind = "0.0.0.0:8081"
path = "/qq/webhook"

[web]
enabled = false
"#,
        )
        .unwrap()
        .resolve()
        .unwrap();
        assert_eq!(
            resolve_healthcheck_target(Some(&webhook_only), default_bind),
            Some(HealthcheckTarget::Tcp("127.0.0.1:8081".parse().unwrap()))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_health_listener_answers_ok_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("health.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(serve_unix_listener(listener, shutdown.clone()));

        let path = sock_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
            stream.set_read_timeout(Some(PROBE_TIMEOUT)).unwrap();
            read_health_response(&mut stream).unwrap();
        })
        .await
        .unwrap();

        shutdown.cancel();
        task.await.unwrap();

        let err = std::os::unix::net::UnixStream::connect(&sock_path).unwrap_err();
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_abstract_socket_supports_reverse_only_healthcheck() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("qbridge.toml");
        std::fs::write(
            &config_path,
            r#"
self_id = 10000

[[reverse_ws]]
url = "ws://127.0.0.1:6700/ws"

[qq]
app_id = "1234"
secret = "secret"

[web]
enabled = false
"#,
        )
        .unwrap();

        assert!(healthcheck(&config_path).await.is_err());
        let server = HealthProbeServer::start(&config_path);
        healthcheck(&config_path).await.unwrap();
        server.stop().await;
        assert!(healthcheck(&config_path).await.is_err());
    }
}
