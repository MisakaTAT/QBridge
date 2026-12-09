//! 桥接服务的启动、任务管理与停机。

use super::{
    AppError, Endpoints, Outcome, pump, pump::EventSource, shutdown_signal, wait_for_stop,
    web_manager::WebManager,
};
use crate::{
    bridge::{Bridge, CachePolicy},
    config::{
        QqSource, ResolvedCache, ResolvedConfig, ResolvedHttpPost, ResolvedLimits, ResolvedQq,
    },
    error::ActionError,
    management::RuntimeState,
    server::{
        self, ActionOutcome, CallContext, Handler, Hub, HubOptions, PostTargetConfig, http::Routes,
        reverse::ReverseConfig,
    },
    store::{Outbox, Store},
};
use async_trait::async_trait;
use qbridge_ob11::{Action, Call, event::LifecycleType};
use qbridge_qq::{Client, GatewayConfig, SessionStore, Webhook, WebhookConfig};
use serde_json::Value;
use std::{io, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

pub(super) async fn run(
    config: &ResolvedConfig,
    endpoints: &Endpoints,
    stop: Option<&CancellationToken>,
    web_manager: &WebManager,
    web_reload_rx: &mut mpsc::Receiver<u64>,
) -> Result<Outcome, AppError> {
    let mut runtime = Runtime::start(config, endpoints, web_manager).await?;
    let outcome = runtime.wait(stop, web_reload_rx).await;
    web_manager
        .set_runtime(RuntimeState::Setup { last_error: None })
        .await;
    runtime.hub.publish_lifecycle(LifecycleType::Disable);
    tokio::time::sleep(Duration::from_millis(100)).await;
    runtime.stop().await;
    outcome
}

struct Runtime {
    bridge: Arc<Bridge>,
    hub: Arc<Hub>,
    cancel: CancellationToken,
    tasks: JoinSet<io::Result<()>>,
    restart_rx: mpsc::Receiver<u64>,
}

impl Runtime {
    async fn start(
        config: &ResolvedConfig,
        endpoints: &Endpoints,
        web_manager: &WebManager,
    ) -> Result<Self, AppError> {
        let store = Store::open_with_identity(
            &config.storage_path,
            &config.qq.app_id,
            config.identity.clone(),
        )
        .inspect_err(|error| tracing::error!(path = %config.storage_path.display(), reason = %error, "could not open bridge database"))?;
        let qq = Arc::new(match (&endpoints.api_base, &endpoints.token_url) {
            (Some(api_base), Some(token_url)) => {
                Client::with_endpoints(&config.qq.app_id, &config.qq.secret, api_base, token_url)?
            }
            (None, None) => Client::new(&config.qq.app_id, &config.qq.secret)?,
            _ => return Err(io::Error::other("both endpoint overrides are required").into()),
        });
        let listeners = bind_listeners(config).await?;
        let source = create_source(&config.qq, &config.limits, qq.clone(), &store).await?;
        let online = source.online();
        let bridge = Arc::new(
            Bridge::with_cache(
                qq,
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
        let (restart, restart_rx) = mpsc::channel(1);
        let handler = Arc::new(AppHandler {
            bridge: bridge.clone(),
            restart,
        });
        let options = HubOptions {
            message_format: config.message_format,
            access_token: config.access_token.clone(),
            max_body_bytes: config.limits.max_body_bytes,
            max_ws_bytes: config.limits.max_ws_bytes,
            queue_capacity: config.limits.queue_capacity,
            rate_limit: config.limits.rate_limit,
            heartbeat_ms: config.heartbeat_ms,
            online,
            http_posts: config
                .http_post
                .iter()
                .map(ResolvedHttpPost::target)
                .collect(),
        };
        let websocket = config.forward_ws_bind.is_some()
            || config
                .reverse_ws
                .iter()
                .any(|target| target.role.accepts_events());
        let outbox = Outbox::for_delivery(
            store.clone(),
            options.message_format,
            options.http_posts.iter().map(|target| &target.url),
            websocket,
        )
        .map(Arc::new);
        let hub = Hub::with_outbox(
            handler,
            options,
            outbox
                .clone()
                .map(|outbox| outbox as Arc<dyn crate::infra::OutboxStore>),
            websocket,
        );
        let mut runtime = Self {
            bridge,
            hub,
            cancel: CancellationToken::new(),
            tasks: JoinSet::new(),
            restart_rx,
        };
        if let Err(error) = runtime.activate_management(web_manager, config).await {
            drop(listeners);
            tokio::join!(source.stop(), runtime.stop());
            return Err(error);
        }
        runtime.start_tasks(config, listeners, source, outbox, store);
        runtime.hub.publish_lifecycle(LifecycleType::Enable);
        Ok(runtime)
    }

    async fn activate_management(
        &self,
        web_manager: &WebManager,
        config: &ResolvedConfig,
    ) -> Result<(), AppError> {
        // 持有配置写锁，防止 Web 管理接口在应用映射后、切换运行状态前写入映射文件。
        let _guard = web_manager.lock_config_write().await;
        self.bridge.mappings().apply_file().await?;
        web_manager
            .set_runtime_locked(RuntimeState::running(
                self.bridge.clone(),
                self.hub.clone(),
                config.mapping_file.clone(),
            ))
            .await;
        Ok(())
    }

    fn start_tasks(
        &mut self,
        config: &ResolvedConfig,
        listeners: Vec<(TcpListener, Routes)>,
        mut source: EventSource,
        outbox: Option<Arc<Outbox>>,
        store: Store,
    ) {
        for (listener, routes) in listeners {
            let hub = self.hub.clone();
            let cancel = self.cancel.clone();
            self.tasks.spawn(async move {
                server::http::serve_listener(hub, listener, cancel.clone(), routes)
                    .await
                    .map_err(|error| io::Error::other(format!("OB11 listener failed: {error}")))?;
                if cancel.is_cancelled() {
                    Ok(())
                } else {
                    Err(io::Error::other("OB11 HTTP server stopped unexpectedly"))
                }
            });
        }
        for target in &config.reverse_ws {
            let hub = self.hub.clone();
            let config = ReverseConfig {
                url: target.url.clone(),
                role: target.role,
                reconnect: target.reconnect,
            };
            self.tasks.spawn(async move {
                server::reverse::run(hub, config).await;
                Ok(())
            });
        }
        if matches!(&source, EventSource::Webhook(_)) {
            let bridge = self.bridge.clone();
            let cancel = self.cancel.clone();
            self.tasks.spawn(async move {
                sync_webhook_profile(bridge, cancel).await;
                Ok(())
            });
        }
        let hub = self.hub.clone();
        let bridge = self.bridge.clone();
        let cancel = self.cancel.clone();
        let capacity = config.limits.queue_capacity;
        self.tasks.spawn(async move {
            let hub_cancel = hub.cancellation();
            let result = tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                _ = hub_cancel.cancelled() => Ok(()),
                () = pump::pump(&mut source, bridge, &hub, outbox.as_deref(), capacity) => {
                    Err(io::Error::other("QQ event source terminated unexpectedly"))
                }
            };
            source.stop().await;
            result
        });
        let bridge = self.bridge.clone();
        let cancel = self.cancel.clone();
        let hub_cancel = self.hub.cancellation();
        let cleanup_interval = config.cache.cleanup_interval;
        self.tasks.spawn(async move {
            let mut ticker = tokio::time::interval(cleanup_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = hub_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let now = store.now();
                        if let Err(error) = store.clean_expired(now).await {
                            tracing::warn!(reason = %error, "expired message cleanup failed");
                        }
                        bridge.clean_expired_streams(now).await;
                    }
                }
            }
            Ok(())
        });
        let bridge = self.bridge.clone();
        let cancel = self.cancel.clone();
        let material_interval = config.cache.media_image_sync_interval;
        self.tasks.spawn(async move {
            let mut ticker = tokio::time::interval(material_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => { let _ = bridge.sync_image_materials().await; }
                }
            }
            Ok(())
        });
    }

    async fn wait(
        &mut self,
        stop: Option<&CancellationToken>,
        web_reload_rx: &mut mpsc::Receiver<u64>,
    ) -> Result<Outcome, AppError> {
        tokio::select! {
            _ = shutdown_signal() => Ok(Outcome::Stop),
            _ = wait_for_stop(stop) => Ok(Outcome::Stop),
            delay = self.restart_rx.recv() => Ok(Outcome::Restart(delay.unwrap_or(0))),
            delay = web_reload_rx.recv() => Ok(Outcome::Restart(delay.unwrap_or(0))),
            result = wait_for_task_failure(&mut self.tasks) => Err(result),
        }
    }

    async fn stop(mut self) {
        self.cancel();
        let shutdown = async {
            self.bridge.stop_image_tasks().await;
            self.hub.wait_stopped().await;
            while let Some(result) = self.tasks.join_next().await {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(reason = %error, "runtime task failed during shutdown")
                    }
                    Err(error) => tracing::warn!(reason = %error, "runtime task stopped"),
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(10), shutdown)
            .await
            .is_err()
        {
            tracing::warn!("timed out waiting for tasks to stop; aborting remaining tasks");
            let _ = tokio::time::timeout(Duration::from_secs(1), self.tasks.shutdown()).await;
        }
    }

    fn cancel(&self) {
        self.cancel.cancel();
        self.hub.shutdown();
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn wait_for_task_failure(tasks: &mut JoinSet<io::Result<()>>) -> AppError {
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return error.into(),
            Err(error) => return io::Error::other(format!("runtime task stopped: {error}")).into(),
        }
    }
    io::Error::other("all runtime tasks stopped unexpectedly").into()
}

async fn bind_listeners(config: &ResolvedConfig) -> io::Result<Vec<(TcpListener, Routes)>> {
    let bindings = match (config.http_bind, config.forward_ws_bind) {
        (Some(http), Some(forward)) if http == forward => vec![(http, Routes::BOTH)],
        (Some(http), Some(forward)) => vec![(http, Routes::HTTP), (forward, Routes::FORWARD_WS)],
        (Some(http), None) => vec![(http, Routes::HTTP)],
        (None, Some(forward)) => vec![(forward, Routes::FORWARD_WS)],
        (None, None) => Vec::new(),
    };
    let mut listeners = Vec::with_capacity(bindings.len());
    for (bind, routes) in bindings {
        listeners.push((TcpListener::bind(bind).await?, routes));
    }
    Ok(listeners)
}

async fn create_source(
    qq_config: &ResolvedQq,
    limits: &ResolvedLimits,
    qq: Arc<Client>,
    store: &Store,
) -> Result<EventSource, AppError> {
    match qq_config.source {
        QqSource::Gateway => {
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
            Ok(EventSource::Gateway(stream))
        }
        QqSource::Webhook => {
            let webhook = qq_config
                .webhook
                .as_ref()
                .ok_or_else(|| io::Error::other("webhook source requires qq.webhook"))?;
            let stream = Webhook::new(&qq_config.secret)?
                .serve(
                    WebhookConfig {
                        bind: webhook.bind,
                        path: webhook.path.clone(),
                    },
                    limits.queue_capacity,
                )
                .await?;
            Ok(EventSource::Webhook(stream))
        }
    }
}

async fn sync_webhook_profile(bridge: Arc<Bridge>, cancel: CancellationToken) {
    let mut delay = Duration::from_secs(1);
    loop {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            result = bridge.sync_bot_profile() => result,
        };
        match result {
            Ok(_) => return,
            Err(error) => {
                tracing::debug!(reason = %error.log_detail(), "could not sync Webhook bot profile")
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (2 * delay).min(Duration::from_secs(60));
    }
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

struct AppHandler {
    bridge: Arc<Bridge>,
    restart: mpsc::Sender<u64>,
}

#[async_trait]
impl Handler for AppHandler {
    fn self_id(&self) -> i64 {
        self.bridge.self_id()
    }

    fn expand_quick_operation(
        &self,
        context: &serde_json::Map<String, Value>,
        operation: &serde_json::Map<String, Value>,
    ) -> Result<Vec<qbridge_ob11::quick_operation::ExpandedAction>, qbridge_ob11::action::ParseError>
    {
        self.bridge.expand_quick_operation(context, operation)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, store::MappingError};

    #[tokio::test]
    async fn startup_failure_and_stop_release_both_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite");
        let mappings = dir.path().join("mappings.toml");
        let http_reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook_reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = http_reservation.local_addr().unwrap();
        let webhook = webhook_reservation.local_addr().unwrap();
        let config = toml::from_str::<Config>(&format!(
            r#"
self_id = 10000
[qq]
app_id = "1234"
secret = "test-secret"
source = "webhook"
[qq.webhook]
bind = "{webhook}"
path = "/qq/webhook"
[storage]
path = {db:?}
[identity]
mapping_file = {mappings:?}
[http]
bind = "{http}"
"#,
        ))
        .unwrap()
        .resolve()
        .unwrap();
        let endpoints = Endpoints {
            api_base: Some("http://127.0.0.1:9".into()),
            token_url: Some("http://127.0.0.1:9/token".into()),
        };
        let (reload_tx, _reload_rx) = mpsc::channel(1);
        let web_manager =
            WebManager::new(dir.path().join("qbridge.toml"), None, None, reload_tx, None).unwrap();
        std::fs::write(&mappings, "[invalid TOML").unwrap();
        drop((http_reservation, webhook_reservation));

        let error = Runtime::start(&config, &endpoints, &web_manager)
            .await
            .err()
            .expect("invalid mappings should prevent startup");
        assert!(matches!(
            error.downcast_ref::<crate::mappings::EditError>(),
            Some(crate::mappings::EditError::File(MappingError::Toml(_)))
        ));
        std::fs::remove_file(mappings).unwrap();

        let runtime = Runtime::start(&config, &endpoints, &web_manager)
            .await
            .unwrap();
        runtime.stop().await;

        let _http = TcpListener::bind(http).await.unwrap();
        let _webhook = TcpListener::bind(webhook).await.unwrap();
    }
}
