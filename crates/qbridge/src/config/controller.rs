use super::{Config, Error, ResolvedConfig};
use crate::store::CustomMappings;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard, mpsc};

#[derive(Clone)]
pub(crate) struct ConfigController {
    path: Arc<PathBuf>,
    reload: mpsc::Sender<u64>,
    write: Arc<Mutex<()>>,
}

impl ConfigController {
    pub(crate) fn new(path: PathBuf, reload: mpsc::Sender<u64>) -> Self {
        Self {
            path: Arc::new(path),
            reload,
            write: Arc::default(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) async fn lock(&self) -> MutexGuard<'_, ()> {
        self.write.lock().await
    }

    pub(crate) async fn lock_owned(&self) -> OwnedMutexGuard<()> {
        self.write.clone().lock_owned().await
    }

    pub(crate) fn load(&self) -> Result<Option<Config>, Error> {
        Self::load_at(self.path())
    }

    pub(crate) fn load_at(path: &Path) -> Result<Option<Config>, Error> {
        match Config::load(path) {
            Ok(config) => Ok(Some(config)),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn save(&self, config: &Config) -> Result<(), Error> {
        config.save(self.path())
    }

    pub(crate) fn validate(config: &Config) -> Result<ResolvedConfig, Error> {
        let resolved = config.resolve()?;
        CustomMappings::load(&resolved.mapping_file, resolved.self_id)
            .map_err(|error| Error::Invalid(error.to_string()))?;
        Ok(resolved)
    }

    pub(crate) fn request_reload(&self) -> bool {
        matches!(
            self.reload.try_send(100),
            Ok(()) | Err(mpsc::error::TrySendError::Full(_))
        )
    }
}
