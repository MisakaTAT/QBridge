//! 自定义群号与 QQ 号映射的独立 TOML 持久化文件。

use qbridge_qq::{GroupOpenId, UserOpenId};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const HEADER: &str = "# QBridge 自定义群号与 QQ 号映射，可手动编辑或通过映射命令自动维护。\n# 手动修改本文件后，需要重启 QBridge（或调用 set_restart）才会生效。\n";

#[derive(Debug, thiserror::Error)]
pub enum MappingError {
    #[error("cannot read or write mapping file: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid mapping file: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("cannot serialize mapping file: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("invalid mapping: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomMappings {
    #[serde(default)]
    pub groups: BTreeMap<String, i64>,
    #[serde(default)]
    pub users: BTreeMap<String, i64>,
}

impl CustomMappings {
    /// 读取并校验独立映射文件；文件不存在时视为空映射。
    pub fn load(path: &Path, self_id: i64) -> Result<Self, MappingError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(MappingError::Io(error)),
        };
        let mappings: Self = toml::from_str(&text)?;
        mappings.validate(self_id)?;
        Ok(mappings)
    }

    pub fn validate(&self, self_id: i64) -> Result<(), MappingError> {
        validate_group_entries(&self.groups, self_id)?;
        validate_user_entries(&self.users, self_id)?;
        Ok(())
    }

    /// 原子写入映射文件（同目录临时文件 + rename）。
    pub fn save(&self, path: &Path) -> Result<(), MappingError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)?;
        let content = format!("{HEADER}{body}");
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("mappings.toml");
        let temp_name = format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let temp_path = path.with_file_name(temp_name);
        if let Err(error) = std::fs::write(&temp_path, content) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(MappingError::Io(error));
        }
        if let Err(error) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(MappingError::Io(error));
        }
        Ok(())
    }
}

fn validate_group_entries(
    entries: &BTreeMap<String, i64>,
    self_id: i64,
) -> Result<(), MappingError> {
    let mut seen = HashSet::with_capacity(entries.len());
    for (openid, &id) in entries {
        if GroupOpenId::new(openid).is_err() {
            return Err(MappingError::Invalid("invalid group openid".into()));
        }
        validate_target_id("group", id, self_id)?;
        if !seen.insert(id) {
            return Err(MappingError::Invalid(format!(
                "duplicate group id mapping: {id}"
            )));
        }
    }
    Ok(())
}

fn validate_user_entries(
    entries: &BTreeMap<String, i64>,
    self_id: i64,
) -> Result<(), MappingError> {
    let mut seen = HashSet::with_capacity(entries.len());
    for (openid, &id) in entries {
        if UserOpenId::new(openid).is_err() {
            return Err(MappingError::Invalid("invalid user openid".into()));
        }
        validate_target_id("user", id, self_id)?;
        if !seen.insert(id) {
            return Err(MappingError::Invalid(format!(
                "duplicate user id mapping: {id}"
            )));
        }
    }
    Ok(())
}

fn validate_target_id(kind: &str, id: i64, self_id: i64) -> Result<(), MappingError> {
    if id <= 0 {
        return Err(MappingError::Invalid(format!(
            "{kind} id must be positive: {id}"
        )));
    }
    if id == self_id {
        return Err(MappingError::Invalid(format!(
            "{kind} id cannot equal self_id ({self_id})"
        )));
    }
    Ok(())
}
