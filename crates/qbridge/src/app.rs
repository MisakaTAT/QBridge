//! 应用组装、事件泵、Web 初始化模式与进程内重启。

use crate::{
    bridge::Bridge,
    config::{Config, ResolvedConfig, ResolvedWeb},
    error::ActionError,
    logging::Logging,
    server::{self, ActionOutcome, CallContext, Handler, Hub, HubOptions, reverse::ReverseConfig},
    store::{CustomMappings, Store},
    web::{self, RuntimeState, WebState},
};
use async_trait::async_trait;
use futures_util::StreamExt;
use qbridge_ob11::event::LifecycleType;
use qbridge_ob11::{Action, Call};
use qbridge_qq::{
    Client, GatewayConfig, SessionStore, Webhook, WebhookConfig, gateway::GatewayStream,
    webhook::WebhookStream,
};
use serde_json::Value;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc},
};
use tokio_util::sync::CancellationToken;

mod gateway;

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
    let (reload_tx, mut reload_rx) = mpsc::channel::<u64>(4);
    let mut web_manager = WebManager::new(
        config_path.clone(),
        options.web_bind_override,
        options.web_token_override,
        reload_tx,
        logging.clone(),
    );
    let mut last_error: Option<String> = None;

    let result = loop {
        if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
            break Ok(());
        }
        while reload_rx.try_recv().is_ok() {}

        let resolved = {
            let _guard = web_manager.config_write.lock().await;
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
                    if let Some(bind) = web_manager.bind_override {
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
                                    if sleep_or_stop(Duration::from_millis(delay), stop.as_ref())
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

                match run_once(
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
                        if sleep_or_stop(Duration::from_millis(delay), stop.as_ref()).await {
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
                                    if sleep_or_stop(Duration::from_millis(delay), stop.as_ref())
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
                    .bind_override
                    .unwrap_or_else(crate::config::default_web_bind);
                let setup_web = ResolvedWeb {
                    enabled: true,
                    bind,
                    token: crate::config::env_web_token(),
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
                        if sleep_or_stop(Duration::from_millis(delay), stop.as_ref()).await {
                            break Ok(());
                        }
                    }
                }
            }
        }
    };

    web_manager.stop().await;
    result
}

enum ConfigLoadError {
    Missing,
    Other(String),
}

fn load_resolved(config_path: &Path) -> Result<ResolvedConfig, ConfigLoadError> {
    let config = match Config::load(config_path) {
        Ok(config) => config,
        Err(crate::config::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigLoadError::Missing);
        }
        Err(error) => return Err(ConfigLoadError::Other(error.to_string())),
    };
    let resolved = config
        .resolve()
        .map_err(|error| ConfigLoadError::Other(error.to_string()))?;
    CustomMappings::load(&resolved.mapping_file, resolved.self_id)
        .map_err(|error| ConfigLoadError::Other(error.to_string()))?;
    Ok(resolved)
}

struct ActiveWeb {
    bind: SocketAddr,
    actual_bind: SocketAddr,
    state: WebState,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct WebManager {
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
    fn new(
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

    async fn ensure(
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

    fn is_active(&self) -> bool {
        self.active.is_some()
    }

    async fn set_runtime(&self, runtime: RuntimeState) {
        let _guard = self.config_write.lock().await;
        if let Some(active) = &self.active {
            active.state.set_runtime(runtime).await;
        }
    }

    async fn stop(&mut self) {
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

async fn wait_for_setup_reload(
    reload_rx: &mut mpsc::Receiver<u64>,
    stop: Option<&CancellationToken>,
) -> Outcome {
    tokio::select! {
        _ = shutdown_signal() => Outcome::Stop,
        _ = wait_for_stop(stop) => Outcome::Stop,
        delay = reload_rx.recv() => Outcome::Restart(delay.unwrap_or(0)),
    }
}

async fn sleep_or_stop(duration: Duration, stop: Option<&CancellationToken>) -> bool {
    if duration.is_zero() {
        return stop.is_some_and(CancellationToken::is_cancelled);
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = shutdown_signal() => true,
        _ = wait_for_stop(stop) => true,
    }
}

enum Outcome {
    Stop,
    Restart(u64),
}

struct AppHandler {
    bridge: Arc<Bridge>,
    restart: mpsc::Sender<u64>,
}

#[async_trait]
impl Handler for AppHandler {
    fn self_id(&self) -> i64 {
        self.bridge.self_id()
    }

    async fn post_message_operation(
        &self,
        context: &serde_json::Map<String, Value>,
        operation: &serde_json::Map<String, Value>,
    ) -> Option<Result<(), ActionError>> {
        Some(self.bridge.post_message_operation(context, operation).await)
    }

    async fn call(&self, call: Call, context: CallContext) -> Result<ActionOutcome, ActionError> {
        match call.action {
            Action::SetRestart(request) => {
                self.restart
                    .try_send(request.delay)
                    .map_err(|_| ActionError::ShuttingDown)?;
                Ok(ActionOutcome::Accepted)
            }
            Action::GetStatus => {
                let mut data = self.bridge.execute(Action::GetStatus).await?;
                if let Value::Object(object) = &mut data {
                    object.insert(
                        "event_delivery".into(),
                        serde_json::to_value(context.event_delivery()).unwrap_or(Value::Null),
                    );
                }
                Ok(ActionOutcome::Ok(data))
            }
            action => self.bridge.execute(action).await.map(ActionOutcome::Ok),
        }
    }
}

enum Source {
    Gateway(GatewayStream),
    Webhook(WebhookStream),
}

impl Source {
    fn online(&self) -> Arc<AtomicBool> {
        match self {
            Self::Gateway(stream) => stream.online(),
            Self::Webhook(stream) => stream.online(),
        }
    }
}

async fn run_once(
    config: &ResolvedConfig,
    endpoints: &Endpoints,
    stop: Option<&CancellationToken>,
    web_manager: &WebManager,
    web_reload_rx: &mut mpsc::Receiver<u64>,
) -> Result<Outcome, AppError> {
    let config_guard = web_manager.config_write.lock().await;
    let store = Store::open_with_identity(
        &config.storage_path,
        &config.qq.app_id,
        config.identity.clone(),
    )
    .inspect_err(|error| tracing::error!(path = %config.storage_path.display(), reason = %error, "could not open bridge database"))?;
    let custom_mappings = CustomMappings::load(&config.mapping_file, config.self_id)?;
    store
        .apply_custom_mappings(&custom_mappings, config.self_id)
        .await?;
    let qq = Arc::new(match (&endpoints.api_base, &endpoints.token_url) {
        (Some(api_base), Some(token_url)) => {
            Client::with_endpoints(&config.qq.app_id, &config.qq.secret, api_base, token_url)?
        }
        (None, None) => Client::new(&config.qq.app_id, &config.qq.secret)?,
        _ => return Err(std::io::Error::other("both endpoint overrides are required").into()),
    });
    let source = create_source(&config.qq, &config.limits, qq.clone(), &store).await?;
    let online = source.online();
    let bridge = Arc::new(
        Bridge::with_cache(
            qq.clone(),
            store.clone(),
            config.self_id,
            online.clone(),
            config.cache.policy(),
        )
        .with_group_member_mentions(config.qq.group_member_mentions)
        .with_prepend_self_mention_on_group_at(config.qq.prepend_self_mention_on_group_at)
        .with_image_download(
            config.image_download_proxy.clone(),
            config.image_force_upload_domains.clone(),
            config.image_memory_budget_bytes,
            config.cache.image_url_ttl_secs,
        )
        .with_identity_commands(
            config.identity_commands.clone(),
            Some(config.mapping_file.clone()),
        ),
    );
    let (restart_tx, mut restart_rx) = mpsc::channel::<u64>(1);
    let handler = Arc::new(AppHandler {
        bridge: bridge.clone(),
        restart: restart_tx,
    });
    let hub = Hub::with_store(
        handler,
        HubOptions {
            message_format: config.message_format,
            access_token: config.access_token.clone(),
            max_body_bytes: config.limits.max_body_bytes,
            max_ws_bytes: config.limits.max_ws_bytes,
            queue_capacity: config.limits.queue_capacity,
            rate_limit: config.limits.rate_limit,
            heartbeat_ms: config.heartbeat_ms,
            online: online.clone(),
            http_posts: config
                .http_post
                .iter()
                .map(|target| target.target())
                .collect(),
        },
        store.clone(),
        config.forward_ws_bind.is_some()
            || config
                .reverse_ws
                .iter()
                .any(|target| target.role.accepts_events()),
    );
    let cancel = CancellationToken::new();
    let mut listener_configs = Vec::new();
    match (config.http_bind, config.forward_ws_bind) {
        (Some(http), Some(forward)) if http == forward => {
            listener_configs.push((http, server::http::Routes::BOTH));
        }
        (Some(http), Some(forward)) => {
            listener_configs.push((http, server::http::Routes::HTTP));
            listener_configs.push((forward, server::http::Routes::FORWARD_WS));
        }
        (Some(http), None) => listener_configs.push((http, server::http::Routes::HTTP)),
        (None, Some(forward)) => {
            listener_configs.push((forward, server::http::Routes::FORWARD_WS));
        }
        (None, None) => {}
    }
    let mut listeners = Vec::new();
    for (bind, routes) in listener_configs {
        listeners.push((TcpListener::bind(bind).await?, routes));
    }
    let (http_failure_tx, mut http_failure_rx) = mpsc::channel::<String>(1);
    let mut http_tasks = Vec::new();
    for (listener, routes) in listeners {
        let hub = hub.clone();
        let cancel = cancel.clone();
        let failure = http_failure_tx.clone();
        http_tasks.push(tokio::spawn(async move {
            if let Err(error) = server::http::serve_listener(hub, listener, cancel, routes).await {
                let _ = failure.send(format!("OB11 listener failed: {error}")).await;
            }
        }));
    }
    drop(http_failure_tx);
    let mut reverse_tasks = Vec::new();
    for target in &config.reverse_ws {
        reverse_tasks.push(server::reverse::spawn(
            hub.clone(),
            ReverseConfig {
                url: target.url.clone(),
                role: target.role,
                reconnect: target.reconnect,
            },
        ));
    }
    let (source_end_tx, mut source_end_rx) = mpsc::channel::<()>(1);
    let pump_hub = hub.clone();
    let pump_bridge = bridge.clone();
    let pump_cancel = cancel.clone();
    let capacity = config.limits.queue_capacity;
    let source_task = tokio::spawn(async move {
        let hub_cancel = pump_hub.cancellation();
        let pump = async {
            match source {
                Source::Gateway(stream) => {
                    gateway::pump(stream, pump_bridge, &pump_hub, capacity).await
                }
                Source::Webhook(mut stream) => {
                    while let Some(envelope) = stream.next().await {
                        if let Some(event) = crate::bridge::events::translate_with_outbox(
                            &pump_bridge,
                            envelope,
                            pump_hub.outbox(),
                        )
                        .await
                        {
                            pump_hub.publish_inbound(event);
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = pump_cancel.cancelled() => {},
            _ = hub_cancel.cancelled() => {},
            () = pump => { let _ = source_end_tx.try_send(()); },
        }
    });
    let cleanup_store = store.clone();
    let cleanup_bridge = bridge.clone();
    let cleanup_cancel = cancel.clone();
    let cleanup_hub = hub.clone();
    let cleanup_interval = config.cache.cleanup_interval;
    let cleanup_task = tokio::spawn(async move {
        let hub_cancel = cleanup_hub.cancellation();
        let mut ticker = tokio::time::interval(cleanup_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cleanup_cancel.cancelled() => break,
                _ = hub_cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let now = crate::bridge::unix_now();
                    if let Err(error) = cleanup_store.clean_expired(now).await {
                        tracing::warn!(reason = %error, "expired message cleanup failed");
                    }
                    cleanup_bridge.clean_expired_streams(now).await;
                }
            }
        }
    });
    let material_bridge = bridge.clone();
    let material_cancel = cancel.clone();
    let material_interval = config.cache.media_image_sync_interval;
    let material_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(material_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = material_cancel.cancelled() => break,
                _ = ticker.tick() => { let _ = material_bridge.sync_image_materials().await; }
            }
        }
    });
    if let Some(active) = &web_manager.active {
        active
            .state
            .set_runtime(RuntimeState::Running {
                bridge: bridge.clone(),
                hub: hub.clone(),
                mapping_file: config.mapping_file.clone(),
            })
            .await;
    }
    drop(config_guard);
    hub.publish_lifecycle(LifecycleType::Enable);

    let outcome = tokio::select! {
        _ = shutdown_signal() => Ok(Outcome::Stop),
        _ = wait_for_stop(stop) => Ok(Outcome::Stop),
        delay = restart_rx.recv() => Ok(Outcome::Restart(delay.unwrap_or(0))),
        delay = web_reload_rx.recv() => Ok(Outcome::Restart(delay.unwrap_or(0))),
        _ = source_end_rx.recv() => Err("QQ event source terminated unexpectedly".to_string()),
        failure = http_failure_rx.recv(), if !http_tasks.is_empty() => Err(failure
            .unwrap_or_else(|| "OB11 HTTP server stopped unexpectedly".to_string())),
    };

    web_manager
        .set_runtime(RuntimeState::Setup { last_error: None })
        .await;
    hub.publish_lifecycle(LifecycleType::Disable);
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    hub.shutdown();
    let mut managed_tasks = Vec::with_capacity(http_tasks.len() + reverse_tasks.len() + 3);
    managed_tasks.extend(http_tasks);
    managed_tasks.extend(reverse_tasks);
    managed_tasks.push(source_task);
    managed_tasks.push(cleanup_task);
    managed_tasks.push(material_task);
    let shutdown = async {
        bridge.stop_image_tasks().await;
        hub.wait_stopped().await;
        drain_tasks(&mut managed_tasks).await;
    };
    if tokio::time::timeout(Duration::from_secs(10), shutdown)
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for tasks to stop; aborting remaining tasks");
        for task in &managed_tasks {
            task.abort();
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), drain_tasks(&mut managed_tasks)).await;
    }
    drop(hub);
    drop(bridge);
    drop(store);
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(std::io::Error::other(error).into()),
    }
}

async fn create_source(
    qq_config: &crate::config::ResolvedQq,
    limits: &crate::config::ResolvedLimits,
    qq: Arc<Client>,
    store: &Store,
) -> Result<Source, AppError> {
    match qq_config.source {
        crate::config::QqSource::Gateway => {
            let session_store: Arc<dyn SessionStore> = Arc::new(store.clone());
            let stream = qbridge_qq::gateway::connect(
                qq,
                GatewayConfig {
                    intents: qq_config.intents,
                    shard: qq_config.shards,
                    event_capacity: limits.queue_capacity,
                    ..GatewayConfig::default()
                },
                session_store,
            );
            Ok(Source::Gateway(stream))
        }
        crate::config::QqSource::Webhook => {
            let webhook = qq_config
                .webhook
                .as_ref()
                .ok_or_else(|| std::io::Error::other("webhook source requires qq.webhook"))?;
            let stream = Webhook::new(&qq_config.secret)?
                .serve(
                    WebhookConfig {
                        bind: webhook.bind,
                        path: webhook.path.clone(),
                    },
                    limits.queue_capacity,
                )
                .await?;
            Ok(Source::Webhook(stream))
        }
    }
}

async fn drain_tasks(tasks: &mut Vec<tokio::task::JoinHandle<()>>) {
    while let Some(task) = tasks.last_mut() {
        let _ = task.await;
        tasks.pop();
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HealthcheckTarget {
    Web(SocketAddr),
    Tcp(SocketAddr),
}

fn probe_addr(bind: SocketAddr) -> SocketAddr {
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
        return Some(HealthcheckTarget::Web(probe_addr(default_web_bind)));
    };
    if config.web.enabled {
        return Some(HealthcheckTarget::Web(probe_addr(config.web.bind)));
    }
    let tcp = config.http_bind.or(config.forward_ws_bind).or_else(|| {
        (config.qq.source == crate::config::QqSource::Webhook)
            .then(|| config.qq.webhook.as_ref().map(|webhook| webhook.bind))
            .flatten()
    });
    tcp.map(|bind| HealthcheckTarget::Tcp(probe_addr(bind)))
}

/// 探测本地运行中的 QBridge 实例健康状态，供容器 `HEALTHCHECK` 使用。
pub async fn healthcheck(config_path: &Path) -> Result<(), AppError> {
    let resolved = load_resolved(config_path).ok();
    let target = resolve_healthcheck_target(resolved.as_ref(), crate::config::default_web_bind())
        .ok_or_else(|| {
            std::io::Error::other(
                "no local healthcheck endpoint is enabled (enable [web], [http], [forward_ws], or [qq.webhook])",
            )
        })?;
    match target {
        HealthcheckTarget::Web(addr) => {
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3))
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
            tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr))
                .await
                .map_err(|_| std::io::Error::other(format!("timed out connecting to {addr}")))??;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn probe_addr_maps_unspecified_ips_to_loopback() {
        assert_eq!(
            probe_addr("0.0.0.0:5780".parse().unwrap()),
            "127.0.0.1:5780".parse().unwrap()
        );
        assert_eq!(
            probe_addr("[::]:5780".parse().unwrap()),
            "[::1]:5780".parse().unwrap()
        );
        assert_eq!(
            probe_addr("127.0.0.2:5780".parse().unwrap()),
            "127.0.0.2:5780".parse().unwrap()
        );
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
    }
}
