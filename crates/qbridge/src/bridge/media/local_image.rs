//! 本地图片按规范路径和文件版本共享读取结果

use super::{
    flight::{FlightValue, Flights, ImageTasks},
    remote_image::ImageBytes,
};
use crate::error::ActionError;
use bytes::Bytes;
use qbridge_qq::{MediaHashes, limits::MARKDOWN_IMAGE_MAX_BYTES};
use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use tokio::{
    fs::{self, File},
    io::AsyncReadExt,
    sync::Mutex,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct FileKey {
    path: PathBuf,
    version: FileVersion,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileVersion {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity_and_change: (u64, u64, i64, i64),
}

impl FileVersion {
    fn new(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity_and_change: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }
}

pub(super) enum LocalImage {
    Memory(ImageBytes),
    File {
        key: FileKey,
        file: Box<Mutex<File>>,
        hashes: MediaHashes,
    },
}

impl LocalImage {
    pub(super) fn md5(&self) -> &str {
        match self {
            Self::Memory(image) => &image.md5,
            Self::File { hashes, .. } => &hashes.md5,
        }
    }

    pub(super) fn as_memory(&self) -> Result<&ImageBytes, ActionError> {
        match self {
            Self::Memory(image) => Ok(image),
            Self::File { .. } => Err(ActionError::BadParam(format!(
                "local image exceeds the {MARKDOWN_IMAGE_MAX_BYTES}-byte in-memory limit"
            ))),
        }
    }

    async fn read(key: FileKey) -> Result<Self, ActionError> {
        let mut file = File::open(&key.path).await.map_err(file_error)?;
        let metadata = file.metadata().await.map_err(file_error)?;
        if !metadata.is_file() || FileVersion::new(&metadata) != key.version {
            return Err(ActionError::LocalImageChanged);
        }
        let mut limited = (&mut file).take(key.version.len + 1);
        if key.version.len <= MARKDOWN_IMAGE_MAX_BYTES as u64 {
            let mut bytes = Vec::with_capacity(key.version.len as usize);
            limited.read_to_end(&mut bytes).await.map_err(file_error)?;
            key.check_fd(&file, bytes.len() as u64).await?;
            Ok(Self::Memory(ImageBytes::new(Bytes::from(bytes))))
        } else {
            let hashes = MediaHashes::read(&mut limited).await?;
            key.check_fd(&file, hashes.size).await?;
            Ok(Self::File {
                key,
                file: Box::new(Mutex::new(file)),
                hashes,
            })
        }
    }
}

impl FileKey {
    async fn check_fd(&self, file: &File, read: u64) -> Result<(), ActionError> {
        if read != self.version.len
            || FileVersion::new(&file.metadata().await.map_err(file_error)?) != self.version
        {
            return Err(ActionError::LocalImageChanged);
        }
        Ok(())
    }

    pub(super) async fn check_open_file(&self, file: &Mutex<File>) -> Result<(), ActionError> {
        let metadata = file
            .lock()
            .await
            .metadata()
            .await
            .map_err(|_| ActionError::LocalImageChanged)?;
        if FileVersion::new(&metadata) != self.version {
            return Err(ActionError::LocalImageChanged);
        }
        Ok(())
    }
}

pub(super) type LoadedImage = Arc<FlightValue<FileKey, LocalImage>>;

#[derive(Default)]
pub(super) struct LocalImages(Flights<FileKey, LocalImage>);

impl LocalImages {
    pub(super) async fn load(
        &self,
        tasks: &ImageTasks,
        path: &Path,
        limit: usize,
    ) -> Result<LoadedImage, ActionError> {
        for attempt in 1..=3 {
            let path = fs::canonicalize(path).await.map_err(file_error)?;
            let metadata = fs::metadata(&path).await.map_err(file_error)?;
            if !metadata.is_file() || metadata.len() == 0 || metadata.len() > limit as u64 {
                return Err(ActionError::BadParam(format!(
                    "local image must be a regular file of 1 to {limit} bytes"
                )));
            }
            let key = FileKey {
                path,
                version: FileVersion::new(&metadata),
            };
            let result = self
                .0
                .run(tasks, "read_local_image", key.clone(), true, move || {
                    LocalImage::read(key)
                })
                .await;
            match result {
                Err(ActionError::LocalImageChanged) if attempt < 3 => {
                    tracing::debug!(attempt, "local image changed during analysis");
                }
                other => return other,
            }
        }
        unreachable!()
    }
}

fn file_error(error: std::io::Error) -> ActionError {
    ActionError::BadParam(format!("cannot read local image: {error}"))
}
