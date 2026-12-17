//! 应用入口、Web 配置恢复与进程内重启。

use crate::{
    config::{ConfigController, ResolvedConfig, ResolvedWeb},
    logging::Logging,
    management::RuntimeState,
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod health;
mod pump;
mod runtime;
mod web_manager;

use web_manager::WebManager;

pub use health::healthcheck;

pub type AppError = Box<dyn std::error::Error + Send + Sync>;

/// 测试与私有部署可覆盖 QQ API 地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEndpoints {
    pub api_base: String,
    pub token_url: String,
}

/// 启动选项（测试可覆盖 Web 监听地址与初始密码，避免污染进程环境变量）。
#[derive(Debug, Clone, Default)]
pub struct StartupOptions {
    pub endpoints: Option<CustomEndpoints>,
    pub web_bind_override: Option<SocketAddr>,
    pub web_token_override: Option<String>,
}

/// 加载配置并运行，直到收到退出信号。配置文件缺失或无效时自动进入 Web 初始化模式。
pub async fn run(config_path: PathBuf) -> Result<(), AppError> {
    run_with_endpoints(config_path, None).await
}

pub async fn run_with_endpoints(
    config_path: PathBuf,
    endpoints: Option<CustomEndpoints>,
) -> Result<(), AppError> {
    run_with_options(
        config_path,
        StartupOptions {
            endpoints,
            ..StartupOptions::default()
        },
        None,
    )
    .await
}

/// 可由调用方取消的运行入口，用于端到端测试或嵌入其它运行时。
pub async fn run_until(
    config_path: PathBuf,
    endpoints: Option<CustomEndpoints>,
    stop: CancellationToken,
) -> Result<(), AppError> {
    run_with_options(
        config_path,
        StartupOptions {
            endpoints,
            ..StartupOptions::default()
        },
        Some(stop),
    )
    .await
}

pub async fn run_with_options(
    config_path: PathBuf,
    options: StartupOptions,
    stop: Option<CancellationToken>,
) -> Result<(), AppError> {
    run_inner(config_path, options, stop, None).await
}

pub async fn run_with_logging(config_path: PathBuf, logging: Logging) -> Result<(), AppError> {
    run_inner(config_path, StartupOptions::default(), None, Some(logging)).await
}

async fn run_inner(
    config_path: PathBuf,
    options: StartupOptions,
    stop: Option<CancellationToken>,
    logging: Option<Logging>,
) -> Result<(), AppError> {
    let health_probe = health::HealthProbeServer::start(&config_path);
    let (reload_tx, mut reload_rx) = mpsc::channel::<u64>(1);
    let mut web_manager = WebManager::new(
        config_path.clone(),
        options.web_bind_override,
        options.web_token_override,
        reload_tx,
        logging.clone(),
    )?;
    let mut last_error: Option<String> = None;

    let result = loop {
        if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
            break Ok(());
        }
        let resolved = {
            let _guard = web_manager.lock_config_write().await;
            while reload_rx.try_recv().is_ok() {}
            load_resolved(&config_path)
        };
        if let (Ok(config), Some(logging)) = (&resolved, &logging) {
            let logging = logging.clone();
            let logging_config = config.logging.clone();
            match tokio::task::spawn_blocking(move || logging.configure(&logging_config)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("cannot configure QBridge logging: {error}"),
                Err(error) => eprintln!("cannot configure QBridge logging: {error}"),
            }
        }
        match resolved {
            Ok(config) => {
                let web_enabled = config.web.enabled;
                if web_enabled {
                    let web_cfg = config.web.clone();
                    if let Err(error) = web_manager
                        .ensure(
                            web_cfg.clone(),
                            false,
                            RuntimeState::Setup { last_error: None },
                        )
                        .await
                    {
                        if web_manager.is_active() {
                            let message =
                                format!("无法切换 Web 面板监听地址 {}：{error}", web_cfg.bind);
                            tracing::warn!(reason = %error, bind = %web_cfg.bind, "failed to rebind Web UI; keeping previous listener in recovery mode");
                            last_error = Some(message.clone());
                            web_manager
                                .set_runtime(RuntimeState::Setup {
                                    last_error: Some(message),
                                })
                                .await;
                            if wait_for_reload_or_stop(&mut reload_rx, stop.as_ref()).await {
                                break Ok(());
                            }
                            continue;
                        }
                        break Err(error);
                    }
                } else {
                    web_manager.stop().await;
                }

                match runtime::run(
                    &config,
                    options.endpoints.as_ref(),
                    stop.as_ref(),
                    &web_manager,
                    &mut reload_rx,
                )
                .await
                {
                    Ok(Outcome::Stop) => break Ok(()),
                    Ok(Outcome::Restart(delay)) => {
                        last_error = None;
                        web_manager
                            .set_runtime(RuntimeState::Setup { last_error: None })
                            .await;
                        tracing::info!(delay_ms = delay, "restarting QBridge in process");
                        if sleep_or_stop(
                            Duration::from_millis(delay),
                            stop.as_ref(),
                            &mut reload_rx,
                        )
                        .await
                        {
                            break Ok(());
                        }
                    }
                    Err(error) => {
                        if web_enabled {
                            tracing::warn!(
                                reason = %error,
                                "QBridge runtime failed; entering Web recovery mode"
                            );
                            last_error = Some(error.to_string());
                            web_manager
                                .set_runtime(RuntimeState::Setup {
                                    last_error: last_error.clone(),
                                })
                                .await;
                            if wait_for_reload_or_stop(&mut reload_rx, stop.as_ref()).await {
                                break Ok(());
                            }
                        } else {
                            break Err(error);
                        }
                    }
                }
            }
            Err(load_error) => {
                let (init_mode, setup_error) = match &load_error {
                    ConfigLoadError::Missing => (true, None),
                    ConfigLoadError::Other(message) => (false, Some(message.clone())),
                };
                if let Some(message) = &setup_error {
                    tracing::warn!(
                        reason = %message,
                        "configuration invalid; starting Web setup mode"
                    );
                } else {
                    tracing::info!(
                        config_path = %config_path.display(),
                        "configuration file not found; starting Web initialization mode"
                    );
                }
                let setup_web = ResolvedWeb {
                    enabled: true,
                    bind: web_manager
                        .active_bind()
                        .unwrap_or_else(crate::config::default_web_bind),
                    token: None,
                };
                let setup_state = RuntimeState::Setup {
                    last_error: setup_error.or(last_error.take()),
                };
                if let Err(error) = web_manager
                    .ensure(setup_web, init_mode, setup_state.clone())
                    .await
                {
                    if web_manager.is_active() {
                        tracing::warn!(
                            reason = %error,
                            "failed to rebind Web UI on config error; keeping previous listener in recovery mode"
                        );
                        web_manager.set_runtime(setup_state).await;
                    } else {
                        break Err(error);
                    }
                }
                if wait_for_reload_or_stop(&mut reload_rx, stop.as_ref()).await {
                    break Ok(());
                }
            }
        }
    };

    web_manager.stop().await;
    health_probe.stop().await;
    result
}

enum ConfigLoadError {
    Missing,
    Other(String),
}

fn load_resolved(config_path: &Path) -> Result<ResolvedConfig, ConfigLoadError> {
    let config = match ConfigController::load_at(config_path) {
        Ok(Some(config)) => config,
        Ok(None) => return Err(ConfigLoadError::Missing),
        Err(error) => return Err(ConfigLoadError::Other(error.to_string())),
    };
    config
        .resolve()
        .map_err(|error| ConfigLoadError::Other(error.to_string()))
}

async fn wait_for_reload_or_stop(
    reload_rx: &mut mpsc::Receiver<u64>,
    stop: Option<&CancellationToken>,
) -> bool {
    match wait_for_setup_reload(reload_rx, stop).await {
        Outcome::Stop => true,
        Outcome::Restart(delay) => {
            sleep_or_stop(Duration::from_millis(delay), stop, reload_rx).await
        }
    }
}

async fn wait_for_setup_reload(
    reload_rx: &mut mpsc::Receiver<u64>,
    stop: Option<&CancellationToken>,
) -> Outcome {
    tokio::select! {
        _ = shutdown_signal() => Outcome::Stop,
        _ = wait_for_stop(stop) => Outcome::Stop,
        Some(delay) = reload_rx.recv() => Outcome::Restart(delay),
    }
}

async fn sleep_or_stop(
    duration: Duration,
    stop: Option<&CancellationToken>,
    reload_rx: &mut mpsc::Receiver<u64>,
) -> bool {
    if duration.is_zero() {
        return stop.is_some_and(CancellationToken::is_cancelled);
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        Some(_) = reload_rx.recv() => false,
        _ = shutdown_signal() => true,
        _ = wait_for_stop(stop) => true,
    }
}

enum Outcome {
    Stop,
    Restart(u64),
}

async fn wait_for_stop(stop: Option<&CancellationToken>) {
    match stop {
        Some(stop) => stop.cancelled().await,
        None => std::future::pending().await,
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closed_reload_channel_does_not_trigger_zero_ms_restart() {
        let (reload_tx, mut reload_rx) = mpsc::channel::<u64>(1);
        drop(reload_tx);
        let stop = CancellationToken::new();
        let stopper = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            stopper.cancel();
        });
        assert!(matches!(
            wait_for_setup_reload(&mut reload_rx, Some(&stop)).await,
            Outcome::Stop
        ));

        let started = tokio::time::Instant::now();
        let stopped = sleep_or_stop(Duration::from_millis(40), None, &mut reload_rx).await;
        assert!(!stopped);
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    #[tokio::test]
    async fn wait_for_reload_or_stop_handles_reload_delay_and_cancellation() {
        let (reload_tx, mut reload_rx) = mpsc::channel::<u64>(1);
        let stop = CancellationToken::new();

        reload_tx.send(10).await.unwrap();
        assert!(!wait_for_reload_or_stop(&mut reload_rx, Some(&stop)).await);

        let stopper = stop.clone();
        reload_tx.send(5_000).await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stopper.cancel();
        });
        assert!(wait_for_reload_or_stop(&mut reload_rx, Some(&stop)).await);
    }

    #[test]
    fn load_resolved_defers_mapping_file_validation_to_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let mappings = dir.path().join("mappings.toml");
        std::fs::write(&mappings, "[invalid toml").unwrap();
        let config_path = dir.path().join("qbridge.toml");
        std::fs::write(
            &config_path,
            format!(
                "self_id = 10000\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity]\nmapping_file = {:?}\n[web]\nbind = \"127.0.0.1:5799\"\n",
                mappings
            ),
        )
        .unwrap();

        let resolved = load_resolved(&config_path).unwrap_or_else(|_| panic!("expected Ok"));
        assert_eq!(resolved.web.bind, "127.0.0.1:5799".parse().unwrap());
        let config = crate::config::Config::load(&config_path).unwrap();
        assert!(config.validate_with_mappings().is_err());
    }
}
