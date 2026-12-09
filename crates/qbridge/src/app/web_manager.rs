//! Web 管理面板生命周期管理：安全切换监听地址、保留旧监听恢复能力与配置写锁协调。

use super::AppError;
use crate::{
    config::ResolvedWeb,
    logging::Logging,
    web::{self, RuntimeState, WebState},
};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Mutex, MutexGuard, mpsc},
};
use tokio_util::sync::CancellationToken;

struct ActiveWeb {
    bind: SocketAddr,
    actual_bind: SocketAddr,
    state: WebState,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub(super) struct WebManager {
    config_path: PathBuf,
    fallback_token: String,
    bind_override: Option<SocketAddr>,
    token_override: Option<String>,
    reload_tx: mpsc::Sender<u64>,
    active: Option<ActiveWeb>,
    logging: Option<Logging>,
    config_write: Arc<Mutex<()>>,
}

impl WebManager {
    pub(super) fn new(
        config_path: PathBuf,
        bind_override: Option<SocketAddr>,
        token_override: Option<String>,
        reload_tx: mpsc::Sender<u64>,
        logging: Option<Logging>,
    ) -> Self {
        Self {
            config_path,
            fallback_token: web::generate_token(),
            bind_override,
            token_override,
            reload_tx,
            active: None,
            logging,
            config_write: Default::default(),
        }
    }

    pub(super) fn bind_override(&self) -> Option<SocketAddr> {
        self.bind_override
    }

    pub(super) async fn lock_config_write(&self) -> MutexGuard<'_, ()> {
        self.config_write.lock().await
    }

    pub(super) async fn ensure(
        &mut self,
        desired: Option<ResolvedWeb>,
        init_mode: bool,
        runtime: RuntimeState,
    ) -> Result<(), AppError> {
        let Some(web_cfg) = desired else {
            self.stop().await;
            return Ok(());
        };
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
        {
            let _guard = self.config_write.lock().await;
            if !init_mode && let Some(token) = configured_token {
                active.state.set_token(token).await;
                active.state.set_must_change_password(false);
                active.state.set_persist_session_token(false);
            }
            active.state.set_runtime(runtime).await;
            return Ok(());
        }

        let prev = match &self.active {
            Some(active) => Some((
                active.bind,
                active.actual_bind,
                active.state.clone(),
                active.state.token().await,
                active.state.must_change_password(),
            )),
            None => None,
        };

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
                    && prev.as_ref().is_some_and(|(_, actual_bind, _, _, _)| {
                        actual_bind.port() == web_cfg.bind.port()
                    }) =>
            {
                self.stop().await;
                match TcpListener::bind(web_cfg.bind).await {
                    Ok(listener) => listener,
                    Err(retry_err) => {
                        if let Some((prev_bind, prev_actual, prev_state, _, _)) = prev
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

        let (prev_token, prev_must_change) = match prev {
            Some((_, _, _, token, must_change)) => (Some(token), Some(must_change)),
            None => (None, None),
        };
        let token = if init_mode {
            prev_token
                .or(configured_token)
                .unwrap_or_else(|| self.fallback_token.clone())
        } else {
            configured_token
                .or(prev_token)
                .unwrap_or_else(|| self.fallback_token.clone())
        };
        let must_change_password = prev_must_change.unwrap_or(init_mode);
        let persist_session_token = init_mode || auto_generated;
        print_web_banner(
            actual_bind,
            init_mode,
            auto_generated.then_some(token.as_str()),
        );
        let mut state = WebState::new(
            self.config_path.clone(),
            actual_bind,
            token,
            must_change_password,
            persist_session_token,
            runtime,
            self.reload_tx.clone(),
        )
        .with_config_write(self.config_write.clone());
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
        self.active.is_some()
    }

    pub(super) async fn set_runtime(&self, runtime: RuntimeState) {
        let _guard = self.config_write.lock().await;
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
                let _ = active.task.await;
            }
        }
    }
}

fn print_web_banner(bind: SocketAddr, init_mode: bool, auto_generated_token: Option<&str>) {
    println!("============================================================");
    println!("QBridge Web UI listening at http://{bind}");
    if init_mode {
        println!("  Mode:             initialization (no configuration file found)");
        if let Some(token) = auto_generated_token {
            println!("  Initial Password: {token}");
        } else {
            println!("  Initial Password: (configured via environment)");
        }
        println!("  Notice:           Change the password on first login to continue.");
    } else {
        println!("  Mode:  management");
        if let Some(token) = auto_generated_token {
            println!("  Token: {token}");
        } else {
            println!("  Token: (configured via config/environment)");
        }
    }
    println!("============================================================");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[tokio::test]
    async fn web_rebind_preserves_old_listener_on_conflict_and_reports_actual_address() {
        let directory = tempfile::tempdir().unwrap();
        let (reload, _receiver) = mpsc::channel(1);
        let mut manager =
            WebManager::new(directory.path().join("test.toml"), None, None, reload, None);
        let unassigned = "127.0.0.1:0".parse().unwrap();
        let occupied = TcpListener::bind(unassigned).await.unwrap();
        let blocked_address = occupied.local_addr().unwrap();
        let config = |bind| {
            Some(ResolvedWeb {
                enabled: true,
                bind,
                token: Some("test-password".into()),
            })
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
}
