use crate::store::{
    self, CustomMappings, IdentityError, IdentityKind, KnownIdentity, MappingChange, MappingError,
    Store, UnregisterOutcome,
};
use std::path::{Path, PathBuf};
use tokio::task::{JoinError, spawn_blocking};

#[derive(Debug, thiserror::Error)]
pub(crate) enum EditError {
    #[error("ID 必须是正整数且不能等于 self_id ({self_id})")]
    InvalidTarget { self_id: i64 },
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error(transparent)]
    File(#[from] MappingError),
    #[error(transparent)]
    Storage(#[from] store::Error),
    #[error(transparent)]
    Task(#[from] JoinError),
}

fn validate_target(id: i64, self_id: i64) -> Result<(), EditError> {
    if id > 0 && id != self_id {
        Ok(())
    } else {
        Err(EditError::InvalidTarget { self_id })
    }
}

pub(crate) struct LiveMappings<'a> {
    store: &'a Store,
    path: Option<&'a Path>,
    self_id: i64,
}

impl<'a> LiveMappings<'a> {
    pub(crate) fn new(store: &'a Store, path: Option<&'a Path>, self_id: i64) -> Self {
        Self {
            store,
            path,
            self_id,
        }
    }

    pub(crate) async fn apply_file(&self) -> Result<(), EditError> {
        let mappings = match self.path {
            Some(path) => CustomMappings::load(path, self.self_id)?,
            None => CustomMappings::default(),
        };
        self.store
            .identities()
            .apply_custom_mappings(&mappings, self.self_id)
            .await?;
        Ok(())
    }

    pub(crate) async fn custom_number(
        &self,
        kind: IdentityKind,
        openid: &str,
    ) -> Result<Option<i64>, store::Error> {
        self.store.identities().custom_number(kind, openid).await
    }

    pub(crate) async fn known_identities(
        &self,
        query: String,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<KnownIdentity>, store::Error> {
        self.store
            .identities()
            .known_identities(query, offset, limit)
            .await
    }

    pub(crate) async fn bind(
        &self,
        kind: IdentityKind,
        openid: &str,
        id: i64,
    ) -> Result<MappingChange, EditError> {
        validate_target(id, self.self_id)?;
        Ok(self
            .store
            .identities()
            .register_custom_mapping(kind, openid, id, self.path, self.self_id)
            .await?)
    }

    pub(crate) async fn unbind(
        &self,
        kind: IdentityKind,
        openid: &str,
    ) -> Result<UnregisterOutcome, EditError> {
        Ok(self
            .store
            .identities()
            .unregister_custom_mapping(kind, openid, self.path, self.self_id)
            .await?)
    }
}

pub(crate) enum Mappings<'a> {
    Setup { path: PathBuf, self_id: i64 },
    Running(LiveMappings<'a>),
}

pub(crate) struct MappingSummary {
    pub(crate) path: PathBuf,
    pub(crate) mappings: CustomMappings,
    pub(crate) known_identities: Vec<KnownIdentity>,
}

pub(crate) enum Binding {
    Staged,
    Applied(MappingChange),
}

pub(crate) enum Removal {
    NotMapped,
    Staged { previous_id: i64 },
    Applied { previous_id: i64, new_id: i64 },
}

impl Mappings<'_> {
    pub(crate) async fn summary(self, include_known: bool) -> Result<MappingSummary, EditError> {
        match self {
            Self::Running(live) => Ok(MappingSummary {
                path: live.path.map(Path::to_path_buf).unwrap_or_default(),
                mappings: live.store.identities().custom_mappings().await?,
                known_identities: if include_known {
                    live.known_identities(String::new(), 0, -1).await?
                } else {
                    Vec::new()
                },
            }),
            Self::Setup { path, self_id } => Ok(spawn_blocking(move || {
                let mappings = CustomMappings::load(&path, self_id)?;
                Ok::<_, MappingError>(MappingSummary {
                    path,
                    mappings,
                    known_identities: Vec::new(),
                })
            })
            .await??),
        }
    }

    pub(crate) async fn bind(
        self,
        kind: IdentityKind,
        openid: String,
        id: i64,
    ) -> Result<Binding, EditError> {
        match self {
            Self::Running(live) => Ok(Binding::Applied(live.bind(kind, &openid, id).await?)),
            Self::Setup { path, self_id } => {
                validate_target(id, self_id)?;
                spawn_blocking(move || {
                    let mut mappings = CustomMappings::load(&path, self_id)?;
                    mappings.entries_mut(kind).insert(openid, id);
                    mappings.validate(self_id)?;
                    mappings.save(&path)
                })
                .await??;
                Ok(Binding::Staged)
            }
        }
    }

    pub(crate) async fn unbind(
        self,
        kind: IdentityKind,
        openid: String,
    ) -> Result<Removal, EditError> {
        match self {
            Self::Running(live) => Ok(match live.unbind(kind, &openid).await? {
                UnregisterOutcome::NotMapped => Removal::NotMapped,
                UnregisterOutcome::Unbound {
                    previous_id,
                    new_id,
                } => Removal::Applied {
                    previous_id,
                    new_id,
                },
            }),
            Self::Setup { path, self_id } => Ok(spawn_blocking(move || {
                let mut mappings = CustomMappings::load(&path, self_id)?;
                kind.validate_openid(&openid)?;
                let Some(previous_id) = mappings.entries_mut(kind).remove(&openid) else {
                    return Ok::<_, MappingError>(Removal::NotMapped);
                };
                mappings.save(&path)?;
                Ok(Removal::Staged { previous_id })
            })
            .await??),
        }
    }
}
