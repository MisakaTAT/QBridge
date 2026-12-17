//! Web 管理面板生命周期管理：安全切换监听地址、保留旧监听恢复能力与配置写锁协调。

use super::{AppError, health::loopback_addr};
use crate::{
    config::{ConfigController, ResolvedWeb},
    logging::Logging,
    management::RuntimeState,
    web::{self, WebState},
};
use std::{
    io::{self, IsTerminal},
    net::SocketAddr,
    path::PathBuf,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{MutexGuard, mpsc},
};
use tokio_util::sync::CancellationToken;

struct ActiveWeb {
    bind: SocketAddr,
    actual_bind: SocketAddr,
    state: WebState,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ActiveWeb {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

pub(super) struct WebManager {
    config: ConfigController,
    fallback_token: String,
    bind_override: Option<SocketAddr>,
    token_override: Option<String>,
    active: Option<ActiveWeb>,
    logging: Option<Logging>,
}

impl WebManager {
    pub(super) fn new(
        config_path: PathBuf,
        bind_override: Option<SocketAddr>,
        token_override: Option<String>,
        reload_tx: mpsc::Sender<u64>,
        logging: Option<Logging>,
    ) -> Result<Self, AppError> {
        Ok(Self {
            config: ConfigController::new(config_path, reload_tx),
            fallback_token: web::try_generate_token()?,
            bind_override,
            token_override,
            active: None,
            logging,
        })
    }

    pub(super) async fn lock_config_write(&self) -> MutexGuard<'_, ()> {
        self.config.lock().await
    }

    pub(super) async fn ensure(
        &mut self,
        mut web_cfg: ResolvedWeb,
        init_mode: bool,
        runtime: RuntimeState,
    ) -> Result<(), AppError> {
        if let Some(bind) = self.bind_override {
            web_cfg.bind = bind;
        }
        let (configured_token, auto_generated) = if let Some(token) = web_cfg.token {
            (Some(token), false)
        } else if let Some(token) = &self.token_override {
            (Some(token.clone()), false)
        } else if let Some(token) = crate::config::env_web_token() {
            (Some(token), false)
        } else {
            (None, true)
        };

        if let Some(active) = &self.active
            && active.bind == web_cfg.bind
            && !active.task.is_finished()
        {
            let _guard = self.config.lock().await;
            if !init_mode && let Some(token) = configured_token {
                active.state.set_token(token).await;
                active.state.set_must_change_password(false);
                active.state.set_persist_session_token(false);
            }
            active.state.set_runtime(runtime).await;
            return Ok(());
        }

        let prev = self
            .active
            .as_ref()
            .map(|active| (active.bind, active.actual_bind, active.state.clone()));

        // 先尝试绑定新监听地址再停掉旧监听，避免端口冲突或非法地址把正在工作的 Web 面板一起停掉。
        // 若同端口不同 IP（例如 127.0.0.1:8080 ↔ 0.0.0.0:8080）触发 AddrInUse，先停旧监听再重试；
        // 仍失败时尽力恢复旧监听，确保 Web 恢复模式可用。
        let listener = match TcpListener::bind(web_cfg.bind).await {
            Ok(listener) => {
                self.stop().await;
                listener
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse
                    && prev.as_ref().is_some_and(|(_, actual_bind, _)| {
                        actual_bind.port() == web_cfg.bind.port()
                    }) =>
            {
                self.stop().await;
                match TcpListener::bind(web_cfg.bind).await {
                    Ok(listener) => listener,
                    Err(retry_err) => {
                        if let Some((prev_bind, prev_actual, prev_state)) = prev
                            && let Ok(restored) = TcpListener::bind(prev_actual).await
                        {
                            self.spawn_active(prev_bind, prev_actual, prev_state, restored);
                        }
                        return Err(retry_err.into());
                    }
                }
            }
            Err(error) => return Err(error.into()),
        };
        let actual_bind = listener.local_addr()?;

        let (prev_token, prev_must_change, prev_persist) = match prev {
            Some((_, _, prev_state)) => (
                Some(prev_state.token().await),
                Some(prev_state.must_change_password()),
                Some(prev_state.persist_session_token()),
            ),
            None => (None, None, None),
        };
        let has_configured_token = configured_token.is_some();
        let token = if init_mode {
            prev_token
                .or(configured_token)
                .unwrap_or_else(|| self.fallback_token.clone())
        } else {
            configured_token
                .or(prev_token)
                .unwrap_or_else(|| self.fallback_token.clone())
        };
        let using_generated = auto_generated && token == self.fallback_token;
        let must_change_password = if !init_mode && has_configured_token {
            false
        } else if using_generated {
            true
        } else {
            prev_must_change.unwrap_or(init_mode)
        };
        let persist_session_token = if !init_mode && has_configured_token {
            false
        } else {
            prev_persist.unwrap_or(init_mode)
        };
        let mode = if init_mode {
            BannerMode::FirstRunSetup
        } else if matches!(
            &runtime,
            RuntimeState::Setup {
                last_error: Some(_)
            }
        ) {
            BannerMode::Recovery
        } else {
            BannerMode::Management
        };
        let generated_password = using_generated.then_some(token.as_str());
        let styled = io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb"));
        println!(
            "{}",
            web_banner(
                actual_bind,
                mode,
                generated_password,
                must_change_password,
                styled,
            )
        );
        let mut state = WebState::with_controller(
            self.config.clone(),
            actual_bind,
            token,
            must_change_password,
            persist_session_token,
            runtime,
        );
        if let Some(logging) = &self.logging {
            state = state.with_logging(logging.clone());
        }
        self.spawn_active(web_cfg.bind, actual_bind, state, listener);
        Ok(())
    }

    fn spawn_active(
        &mut self,
        bind: SocketAddr,
        actual_bind: SocketAddr,
        state: WebState,
        listener: TcpListener,
    ) {
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let state = state.clone();
            let cancel = cancel.clone();
            async move {
                if let Err(error) = web::serve_listener(state, listener, cancel).await {
                    tracing::warn!(reason = %error, "QBridge Web UI server stopped with error");
                }
            }
        });
        self.active = Some(ActiveWeb {
            bind,
            actual_bind,
            state,
            cancel,
            task,
        });
    }

    pub(super) fn is_active(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| !active.task.is_finished())
    }

    pub(super) fn active_bind(&self) -> Option<SocketAddr> {
        self.active
            .as_ref()
            .filter(|active| !active.task.is_finished())
            .map(|active| active.bind)
    }

    pub(super) async fn set_runtime(&self, runtime: RuntimeState) {
        let _guard = self.config.lock().await;
        self.set_runtime_locked(runtime).await;
    }

    pub(super) async fn set_runtime_locked(&self, runtime: RuntimeState) {
        if let Some(active) = &self.active {
            active.state.set_runtime(runtime).await;
        }
    }

    pub(super) async fn stop(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(5), &mut active.task)
                .await
                .is_err()
            {
                active.task.abort();
                let _ = (&mut active.task).await;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BannerMode {
    FirstRunSetup,
    Recovery,
    Management,
}

impl BannerMode {
    fn label(self) -> &'static str {
        match self {
            Self::FirstRunSetup => "FIRST-RUN SETUP",
            Self::Recovery => "RECOVERY",
            Self::Management => "MANAGEMENT",
        }
    }
}

fn web_banner(
    bind: SocketAddr,
    mode: BannerMode,
    generated_password: Option<&str>,
    must_change_password: bool,
    styled: bool,
) -> String {
    const WORDMARK: &str = r"  ____    ___      _    __
 / __ \  / _ )____(_)__/ /__ ____
/ /_/ / / _  / __/ / _  / _ `/ -_)
\___\_\/____/_/ /_/\_,_/\_, /\__/
                       /___/";

    let address = loopback_addr(bind);
    let ansi = |code: &'static str| if styled { code } else { "" };
    let dim = ansi("\x1b[2m");
    let accent = ansi("\x1b[1;36m");
    let highlight = ansi("\x1b[1;33m");
    let reset = ansi("\x1b[0m");
    let mode_color = match mode {
        BannerMode::Management => accent,
        BannerMode::FirstRunSetup | BannerMode::Recovery => highlight,
    };
    let mode_label = mode.label();
    let version = crate::VERSION;
    let width = 60_usize;
    let gap = width
        .saturating_sub(1 + version.len() + mode_label.len())
        .max(2);
    let divider = if styled { "─" } else { "-" }.repeat(width);
    let wordmark = WORDMARK.replace('\n', "\n  ");
    let mut banner = format!(
        "  {accent}{wordmark}{reset}\n\n  {dim}v{version}{reset}{:gap$}{mode_color}{mode_label}{reset}\n  {dim}{divider}{reset}",
        ""
    );
    let mut row = |label: &str, value: &str| {
        banner.push_str(&format!("\n  {dim}{label:<16}{reset}  {value}"));
    };
    row("Web UI", &format!("{accent}http://{address}{reset}"));
    if address != bind {
        row("Listening", &bind.to_string());
    }
    let password_label = if must_change_password {
        "Initial password"
    } else {
        "Password"
    };
    if let Some(password) = generated_password {
        row(password_label, &format!("{highlight}{password}{reset}"));
    } else {
        row(password_label, "Use your configured or existing password");
    }
    if must_change_password {
        row("Next", "Change the password on first login.");
    }
    banner
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn banner_shows_local_access_for_wildcard_listeners() {
        let ipv4 = web_banner(
            "0.0.0.0:5780".parse().unwrap(),
            BannerMode::FirstRunSetup,
            Some("generated-password"),
            true,
            false,
        );
        assert!(ipv4.contains("http://127.0.0.1:5780"));
        assert!(ipv4.contains("0.0.0.0:5780"));
        assert!(ipv4.contains("Initial password  generated-password"));
        assert!(ipv4.contains("Change the password on first login."));
        assert!(ipv4.starts_with("    ____    ___"));
        assert!(
            ipv4.lines()
                .any(|line| line.starts_with(&format!("  v{}", crate::VERSION))
                    && line.ends_with("FIRST-RUN SETUP"))
        );
        assert!(!ipv4.contains('\x1b'));

        let ipv6 = web_banner(
            "[::]:5780".parse().unwrap(),
            BannerMode::Recovery,
            None,
            false,
            true,
        );
        assert!(ipv6.contains("http://[::1]:5780"));
        assert!(ipv6.contains("[::]:5780"));
        assert!(ipv6.contains("Use your configured or existing password"));
        assert!(ipv6.starts_with("  \x1b[1;36m  ____    ___"));
        assert!(ipv6.contains("\x1b[1;33mRECOVERY\x1b[0m"));
    }

    #[tokio::test]
    async fn web_rebind_preserves_old_listener_on_conflict_and_reports_actual_address() {
        let directory = tempfile::tempdir().unwrap();
        let (reload, _receiver) = mpsc::channel(1);
        let mut manager =
            WebManager::new(directory.path().join("test.toml"), None, None, reload, None).unwrap();
        let unassigned = "127.0.0.1:0".parse().unwrap();
        let occupied = TcpListener::bind(unassigned).await.unwrap();
        let blocked_address = occupied.local_addr().unwrap();
        let config = |bind| ResolvedWeb {
            enabled: true,
            bind,
            token: Some("test-password".into()),
        };
        let setup = || RuntimeState::Setup { last_error: None };
        manager
            .ensure(config(unassigned), false, setup())
            .await
            .unwrap();
        let old_address = manager.active.as_ref().unwrap().actual_bind;
        let client = reqwest::Client::new();
        assert!(
            manager
                .ensure(config(blocked_address), false, setup())
                .await
                .is_err()
        );
        let health: Value = client
            .get(format!("http://{old_address}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["web_bind"], old_address.to_string());
        drop(occupied);
        manager
            .ensure(config(blocked_address), false, setup())
            .await
            .unwrap();
        let health: Value = client
            .get(format!("http://{blocked_address}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["web_bind"], blocked_address.to_string());
        manager.stop().await;
    }

    #[tokio::test]
    async fn token_override_is_used_when_config_token_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let (reload, _receiver) = mpsc::channel(1);
        let mut manager = WebManager::new(
            directory.path().join("test.toml"),
            None,
            Some("override-secret".into()),
            reload,
            None,
        )
        .unwrap();
        let unassigned = "127.0.0.1:0".parse().unwrap();
        manager
            .ensure(
                ResolvedWeb {
                    enabled: true,
                    bind: unassigned,
                    token: None,
                },
                true,
                RuntimeState::Setup { last_error: None },
            )
            .await
            .unwrap();
        let address = manager.active.as_ref().unwrap().actual_bind;
        let client = reqwest::Client::new();
        let ok = client
            .get(format!("http://{address}/api/status"))
            .bearer_auth("override-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        let denied = client
            .get(format!("http://{address}/api/status"))
            .bearer_auth("wrong-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 401);
        manager.stop().await;
    }
}
