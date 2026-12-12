use crate::{
    bridge::Bridge,
    config::{self, Config, ConfigController},
    mappings::{LiveMappings, Mappings},
    server::{EventDeliveryStats, Hub},
    store::{self, IdentityStats, KnownIdentity},
};
use serde::Serialize;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(Clone)]
pub enum RuntimeState {
    Setup { last_error: Option<String> },
    Running(RunningManagement),
}

#[derive(Clone)]
pub struct RunningManagement {
    bridge: Arc<Bridge>,
    hub: Arc<Hub>,
    mapping_file: PathBuf,
}

#[derive(Serialize)]
pub(crate) struct RuntimeStatus {
    mode: &'static str,
    last_error: Option<String>,
    qq_online: bool,
    self_id: Option<String>,
    bot_nickname: Option<String>,
    identity_stats: Option<IdentityStats>,
    event_delivery: Option<EventDeliveryStats>,
}

impl RuntimeState {
    pub fn running(bridge: Arc<Bridge>, hub: Arc<Hub>, mapping_file: PathBuf) -> Self {
        Self::Running(RunningManagement {
            bridge,
            hub,
            mapping_file,
        })
    }

    pub(crate) fn mode(&self) -> &'static str {
        match self {
            Self::Setup { .. } => "setup",
            Self::Running(_) => "running",
        }
    }

    pub(crate) async fn status(&self) -> RuntimeStatus {
        match self {
            Self::Setup { last_error } => RuntimeStatus {
                mode: self.mode(),
                last_error: last_error.clone(),
                qq_online: false,
                self_id: None,
                bot_nickname: None,
                identity_stats: None,
                event_delivery: None,
            },
            Self::Running(running) => {
                let nickname = running.bridge.state().nickname().await;
                RuntimeStatus {
                    mode: self.mode(),
                    last_error: None,
                    qq_online: running.bridge.state().online(),
                    self_id: Some(running.bridge.self_id().to_string()),
                    bot_nickname: Some(nickname),
                    identity_stats: Some(running.bridge.store().identity_stats()),
                    event_delivery: Some(running.hub.delivery_snapshot().await),
                }
            }
        }
    }

    pub(crate) fn mappings(
        &self,
        config: &ConfigController,
        web_bind: SocketAddr,
    ) -> Result<Mappings<'_>, config::Error> {
        match self {
            Self::Running(running) => Ok(Mappings::Running(running.mappings())),
            Self::Setup { .. } => {
                let config = config
                    .load()?
                    .unwrap_or_else(|| Config::starter_template(web_bind));
                Ok(Mappings::Setup {
                    path: config.identity.mapping_file,
                    self_id: config.self_id,
                })
            }
        }
    }

    pub(crate) async fn known_identities(
        &self,
        query: String,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<KnownIdentity>, store::Error> {
        match self {
            Self::Running(running) => {
                running
                    .mappings()
                    .known_identities(query, offset, limit)
                    .await
            }
            Self::Setup { .. } => Ok(Vec::new()),
        }
    }
}

impl RunningManagement {
    fn mappings(&self) -> LiveMappings<'_> {
        LiveMappings::new(
            self.bridge.store(),
            Some(&self.mapping_file),
            self.bridge.self_id(),
        )
    }
}
