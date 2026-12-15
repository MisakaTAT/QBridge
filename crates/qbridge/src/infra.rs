//! 内部公共基础设施：时间、脱敏 TOML 解析与原子文件写入。
//!
//! 本模块不依赖 `qbridge` 内任何业务模块，供 `store`、`server`、`bridge`、`config`、`app` 复用，
//! 避免下层模块反向依赖上层模块造成循环耦合。

use serde::de::DeserializeOwned;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// 返回当前 Unix 秒级时间戳。
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// 解析 TOML，并在报错时保留行列位置与原因，同时剥离可能包含凭据的原文片段。
pub(crate) fn parse_toml<T: DeserializeOwned>(text: &str) -> Result<T, toml::de::Error> {
    toml::from_str(text).map_err(|error: toml::de::Error| {
        let formatted = error.to_string();
        let location = formatted
            .lines()
            .next()
            .filter(|line| line.starts_with("TOML parse error at line "))
            .unwrap_or("TOML parse error");
        let message = error.message();
        let reason = if let Some((prefix, variant)) = message.split_once("unknown variant `") {
            let suffix = variant
                .rsplit_once("`, expected ")
                .map_or("", |(_, expected)| expected);
            format!("{prefix}unknown variant [REDACTED], expected {suffix}")
        } else if let Some((prefix, quoted)) = message.split_once('"') {
            let suffix = quoted.rsplit_once('"').map_or("", |(_, suffix)| suffix);
            format!("{prefix}[REDACTED]{suffix}")
        } else {
            message.to_owned()
        };
        serde::de::Error::custom(format!("{location}: {reason}"))
    })
}

/// 原子写入文件：确保父目录存在，写入同目录临时文件后再 `rename` 替换目标路径。
pub(crate) fn atomic_write(
    path: &Path,
    default_file_name: &str,
    content: impl AsRef<[u8]>,
) -> io::Result<()> {
    stage_write(path, default_file_name, content)?.commit()
}

/// 临时文件与目标文件位于同一目录。调用 `commit` 才会替换目标文件，
/// 未提交时则在释放此对象时尝试删除临时文件。
pub(crate) struct StagedWrite {
    temporary: Option<PathBuf>,
    target: PathBuf,
}

impl StagedWrite {
    pub(crate) fn commit(mut self) -> io::Result<()> {
        std::fs::rename(self.temporary.as_ref().expect("staged file"), &self.target)?;
        self.temporary = None;
        Ok(())
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if let Some(path) = self.temporary.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn stage_write(
    path: &Path,
    default_file_name: &str,
    content: impl AsRef<[u8]>,
) -> io::Result<StagedWrite> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    static NEXT_TMP: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(default_file_name);
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.{id}.tmp", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = std::fs::metadata(path) {
                let _ = file.set_permissions(metadata.permissions());
            } else if default_file_name == "qbridge.toml" {
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
        }
        file.write_all(content.as_ref())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    Ok(StagedWrite {
        temporary: Some(tmp_path),
        target: path.to_owned(),
    })
}
#[derive(Clone)]
pub(crate) struct PendingDelivery {
    pub id: i32,
    pub payload: String,
    pub expires: i64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Backlog {
    pub pending: u64,
    pub oldest_wait_secs: u64,
}

#[async_trait::async_trait]
pub(crate) trait OutboxStore: Send + Sync {
    fn now(&self) -> i64 {
        unix_now()
    }
    fn notify(&self);
    fn subscribe(&self) -> tokio::sync::watch::Receiver<()>;
    fn destination(&self, index: usize) -> Option<&str>;
    async fn pending(
        &self,
        destination: String,
        limit: usize,
    ) -> Result<Vec<PendingDelivery>, String>;
    async fn backlogs(&self) -> Result<HashMap<String, Backlog>, String>;
    async fn complete(&self, destination: String, ids: &[i32]) -> Result<(), String>;
}

pub(crate) const WEBSOCKET_OUTBOX: &str = "ws";
