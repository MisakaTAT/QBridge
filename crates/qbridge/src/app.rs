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
#[derive(Debug, Clone, Default)]
pub struct Endpoints {
    pub api_base: Option<String>,
    pub token_url: Option<String>,
}

/// 启动选项（测试可覆盖 Web 监听地址与初始密码，避免污染进程环境变量）。
#[derive(Debug, Clone, Default)]
pub struct StartupOptions {
    pub endpoints: Endpoints,
    pub web_bind_override: Option<SocketAddr>,
    pub web_token_override: Option<String>,
}

/// 加载配置并运行，直到收到退出信号。配置文件缺失或无效时自动进入 Web 初始化模式。
pub async fn run(config_path: PathBuf) -> Result<(), AppError> {
    run_with_endpoints(config_path, Endpoints::default()).await
}

pub async fn run_with_endpoints(
    config_path: PathBuf,
    endpoints: Endpoints,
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
    endpoints: Endpoints,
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
            let result = load_resolved(&config_path);
            if let (Ok(config), Some(logging)) = (&result, &logging)
                && let Err(error) = logging.configure(&config.logging)
            {
                eprintln!("cannot configure QBridge logging: {error}");
            }
            result
        };
        match resolved {
            Ok(config) => {
                let web_enabled = config.web.enabled;
                if web_enabled {
                    let mut web_cfg = config.web.clone();
                    if let Some(bind) = web_manager.bind_override() {
                        web_cfg.bind = bind;
                    }
                    if let Err(error) = web_manager
                        .ensure(
                            Some(web_cfg.clone()),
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
                            match wait_for_setup_reload(&mut reload_rx, stop.as_ref()).await {
                                Outcome::Stop => break Ok(()),
                                Outcome::Restart(delay) => {
                                    if sleep_or_stop(
                                        Duration::from_millis(delay),
                                        stop.as_ref(),
                                        &mut reload_rx,
                                    )
                                    .await
                                    {
                                        break Ok(());
                                    }
                                    continue;
                                }
                            }
                        }
                        break Err(error);
                    }
                } else {
                    web_manager.stop().await;
                }

                match runtime::run(
                    &config,
                    &options.endpoints,
                    stop.as_ref(),
                    &web_manager,
                    &mut reload_rx,
                )
                .await
                {
                    Ok(Outcome::Stop) => break Ok(()),
                    Ok(Outcome::Restart(delay)) => {
                        last_error = None;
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
                            match wait_for_setup_reload(&mut reload_rx, stop.as_ref()).await {
                                Outcome::Stop => break Ok(()),
                                Outcome::Restart(delay) => {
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
                let bind = web_manager
                    .bind_override()
                    .unwrap_or_else(crate::config::default_web_bind);
                let setup_web = ResolvedWeb {
                    enabled: true,
                    bind,
                    token: None,
                };
                if let Err(error) = web_manager
                    .ensure(
                        Some(setup_web),
                        init_mode,
                        RuntimeState::Setup {
                            last_error: setup_error.or(last_error.take()),
                        },
                    )
                    .await
                {
                    break Err(error);
                }
                match wait_for_setup_reload(&mut reload_rx, stop.as_ref()).await {
                    Outcome::Stop => break Ok(()),
                    Outcome::Restart(delay) => {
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
    ConfigController::validate(&config).map_err(|error| ConfigLoadError::Other(error.to_string()))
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
}
