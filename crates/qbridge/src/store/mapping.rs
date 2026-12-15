//! OpenID 号码分配、映射事务及自定义映射文件。

use super::{Error, Store, database};
use qbridge_qq::{GroupOpenId, Peer, UserOpenId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::Path,
    sync::atomic::Ordering,
};

const HEADER: &str = "# QBridge 自定义群号与 QQ 号映射，可手动编辑或通过映射命令自动维护。\n# 手动修改本文件后，需要重启 QBridge（或调用 set_restart）才会生效。\n";

#[derive(Debug, thiserror::Error)]
pub enum MappingError {
    #[error("mapping file I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid mapping file: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("cannot serialize mapping file: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("invalid mapping: {0}")]
    Invalid(String),
    #[error("invalid mapping: duplicate {0} id mapping: {1}")]
    Duplicate(&'static str, i64),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IdentityError {
    #[error("target id is already bound to another OpenID")]
    Conflict,
    #[error("invalid storage configuration")]
    InvalidMapping,
    #[error("mapping file error: {0}")]
    MappingFile(String),
    #[error(transparent)]
    Storage(Error),
}

impl From<Error> for IdentityError {
    fn from(error: Error) -> Self {
        match error {
            Error::MappingConflict | Error::SelfIdConflict(_) => Self::Conflict,
            Error::InvalidConfig => Self::InvalidMapping,
            Error::MappingFile(reason) => Self::MappingFile(reason),
            error => Self::Storage(error),
        }
    }
}

impl From<IdentityError> for Error {
    fn from(error: IdentityError) -> Self {
        match error {
            IdentityError::Conflict => Self::MappingConflict,
            IdentityError::InvalidMapping => Self::InvalidConfig,
            IdentityError::MappingFile(reason) => Self::MappingFile(reason),
            IdentityError::Storage(error) => error,
        }
    }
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
        let mappings: Self = crate::infra::parse_toml(&text)?;
        mappings.validate(self_id)?;
        Ok(mappings)
    }

    pub fn validate(&self, self_id: i64) -> Result<(), MappingError> {
        for kind in IdentityKind::ALL {
            let entries = match kind {
                IdentityKind::Group => &self.groups,
                IdentityKind::User => &self.users,
            };
            let mut seen = HashSet::with_capacity(entries.len());
            for (openid, &id) in entries {
                kind.validate_openid(openid)?;
                validate_target_id(kind.name(), id, self_id)?;
                if !seen.insert(id) {
                    return Err(MappingError::Duplicate(kind.name(), id));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn entries_mut(&mut self, kind: IdentityKind) -> &mut BTreeMap<String, i64> {
        match kind {
            IdentityKind::Group => &mut self.groups,
            IdentityKind::User => &mut self.users,
        }
    }

    /// 原子写入映射文件（同目录临时文件 + rename）。
    pub fn save(&self, path: &Path) -> Result<(), MappingError> {
        self.stage(path)?.commit()?;
        Ok(())
    }

    fn stage(&self, path: &Path) -> Result<crate::infra::StagedWrite, MappingError> {
        let body = toml::to_string_pretty(self)?;
        let content = format!("{HEADER}{body}");
        Ok(crate::infra::stage_write(path, "mappings.toml", content)?)
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    User,
    Group,
}

impl IdentityKind {
    const ALL: [Self; 2] = [Self::Group, Self::User];

    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::User => "user_mapping",
            Self::Group => "group_mapping",
        }
    }

    fn insert_auto_sql(self) -> &'static str {
        match self {
            Self::User => "INSERT INTO user_mapping(openid, auto_id) VALUES (?1, ?2)",
            Self::Group => "INSERT INTO group_mapping(openid, auto_id) VALUES (?1, ?2)",
        }
    }

    fn select_openid_sql(self) -> &'static str {
        match self {
            Self::User => "SELECT openid FROM user_mapping WHERE onebot_id=?1",
            Self::Group => "SELECT openid FROM group_mapping WHERE onebot_id=?1",
        }
    }

    fn select_id_sql(self) -> &'static str {
        match self {
            Self::User => "SELECT onebot_id FROM user_mapping WHERE openid=?1",
            Self::Group => "SELECT onebot_id FROM group_mapping WHERE openid=?1",
        }
    }

    fn select_custom_id_sql(self) -> &'static str {
        match self {
            Self::User => "SELECT custom_id FROM user_mapping WHERE openid=?1",
            Self::Group => "SELECT custom_id FROM group_mapping WHERE openid=?1",
        }
    }

    pub(crate) fn validate_openid(self, openid: &str) -> Result<(), MappingError> {
        match self {
            Self::User => UserOpenId::new(openid).map(|_| ()),
            Self::Group => GroupOpenId::new(openid).map(|_| ()),
        }
        .map_err(|_| MappingError::Invalid(format!("invalid {} openid", self.name())))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IdentityIdMode {
    Sequence,
    #[default]
    Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityOptions {
    pub mode: IdentityIdMode,
    pub salt: String,
    pub bits: u8,
}

impl Default for IdentityOptions {
    fn default() -> Self {
        Self {
            mode: IdentityIdMode::Hash,
            salt: "qbridge".into(),
            bits: 52,
        }
    }
}

impl IdentityOptions {
    /// 旧数据库未保存编号生成规则，无法从现有编号推断原配置。
    /// 首次打开时记录当前设置，此后只校验，不覆盖已记录的设置。
    pub(super) fn bind_policy(&self, connection: &Connection) -> Result<(), Error> {
        let mode = match self.mode {
            IdentityIdMode::Hash => "hash",
            IdentityIdMode::Sequence => "sequence",
        };
        connection.execute(
            "INSERT INTO identity_policy(id,mode,salt,bits) VALUES(1,?1,?2,?3) ON CONFLICT(id) DO NOTHING",
            params![mode, self.salt, self.bits],
        ).map_err(database)?;
        let matches: bool = connection
            .query_row(
                "SELECT mode=?1 AND salt=?2 AND bits=?3 FROM identity_policy WHERE id=1",
                params![mode, self.salt, self.bits],
                |row| row.get(0),
            )
            .map_err(database)?;
        if !matches {
            return Err(Error::IdentityPolicyMismatch);
        }
        Ok(())
    }

    fn deterministic_id(&self, app_id: &str, kind: IdentityKind, openid: &str) -> i64 {
        let mut hash = Sha1::new();
        for part in ["qbridge", self.salt.as_str(), app_id, kind.name(), openid] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        let digest = hash.finalize();
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&digest[..8]);
        let id = u64::from_be_bytes(raw) & ((1u64 << self.bits) - 1);
        id.max(1) as i64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingChange {
    pub previous_id: Option<i64>,
    pub(crate) previous_custom_id: Option<i64>,
    pub onebot_id: i64,
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnregisterOutcome {
    NotMapped,
    Unbound { previous_id: i64, new_id: i64 },
}

#[derive(Debug)]
pub(crate) struct KnownIdentity {
    pub(crate) onebot_id: i64,
    pub(crate) kind: String,
    pub(crate) openid: String,
}

const MAX_CACHED_NUMBERS: usize = 32_768;
const MAX_AUTO_ID: &str = "SELECT MAX(COALESCE((SELECT MAX(auto_id) FROM user_mapping), 0),
                                    COALESCE((SELECT MAX(auto_id) FROM group_mapping), 0))";

#[derive(Default)]
pub(super) struct IdentityCache {
    users_by_openid: HashMap<String, i64>,
    groups_by_openid: HashMap<String, i64>,
    by_id: HashMap<(IdentityKind, i64), String>,
    order: VecDeque<(IdentityKind, String)>,
    generation: u64,
}

impl IdentityCache {
    fn by_openid(&self, kind: IdentityKind) -> &HashMap<String, i64> {
        match kind {
            IdentityKind::User => &self.users_by_openid,
            IdentityKind::Group => &self.groups_by_openid,
        }
    }

    fn by_openid_mut(&mut self, kind: IdentityKind) -> &mut HashMap<String, i64> {
        match kind {
            IdentityKind::User => &mut self.users_by_openid,
            IdentityKind::Group => &mut self.groups_by_openid,
        }
    }

    fn len(&self) -> usize {
        self.users_by_openid.len() + self.groups_by_openid.len()
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn get_id(&self, kind: IdentityKind, openid: &str) -> Option<i64> {
        self.by_openid(kind).get(openid).copied()
    }

    fn get_openid(&self, kind: IdentityKind, id: i64) -> Option<String> {
        self.by_id.get(&(kind, id)).cloned()
    }

    fn insert(&mut self, kind: IdentityKind, openid: String, id: i64) {
        self.insert_with_limit(kind, openid, id, MAX_CACHED_NUMBERS);
    }

    fn insert_with_limit(&mut self, kind: IdentityKind, openid: String, id: i64, limit: usize) {
        if self.by_openid(kind).get(openid.as_str()) == Some(&id) {
            return;
        }
        if self.remove(kind, &openid) {
            self.order
                .retain(|entry| entry.0 != kind || entry.1 != openid);
        }
        if let Some(old_openid) = self.by_id.remove(&(kind, id)) {
            self.by_openid_mut(kind).remove(&old_openid);
            self.order
                .retain(|entry| entry.0 != kind || entry.1 != old_openid);
        }
        self.by_openid_mut(kind).insert(openid.clone(), id);
        self.by_id.insert((kind, id), openid.clone());
        self.order.push_back((kind, openid));
        while self.len() > limit {
            let Some((oldest_kind, oldest_openid)) = self.order.pop_front() else {
                break;
            };
            self.remove(oldest_kind, &oldest_openid);
        }
    }

    fn remove(&mut self, kind: IdentityKind, openid: &str) -> bool {
        let Some(id) = self.by_openid_mut(kind).remove(openid) else {
            return false;
        };
        self.by_id.remove(&(kind, id));
        true
    }

    fn invalidate(&mut self, changed: &[(IdentityKind, String)]) {
        if changed.is_empty() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let cached: HashSet<_> = changed
            .iter()
            .filter(|(kind, openid)| self.remove(*kind, openid))
            .map(|(kind, openid)| (*kind, openid.as_str()))
            .collect();
        if !cached.is_empty() {
            self.order
                .retain(|(kind, openid)| !cached.contains(&(*kind, openid.as_str())));
        }
    }

    fn insert_if_generation(
        &mut self,
        expected_generation: u64,
        kind: IdentityKind,
        openid: String,
        id: i64,
    ) {
        if self.generation == expected_generation {
            self.insert(kind, openid, id);
        }
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.users_by_openid.clear();
        self.groups_by_openid.clear();
        self.by_id.clear();
        self.order.clear();
        self.generation = self.generation.wrapping_add(1);
    }
}

pub(crate) struct Identities<'a>(pub(super) &'a Store);

impl Identities<'_> {
    /// 查询或分配号码。同一个用户 OpenID 在私聊和群聊中共用一行。
    pub async fn identity(&self, kind: IdentityKind, openid: &str) -> Result<i64, Error> {
        self.0.metrics.lookups.fetch_add(1, Ordering::Relaxed);
        {
            let cache = self.0.identity_cache.lock().unwrap();
            if let Some(id) = cache.get_id(kind, openid) {
                self.0.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(id);
            }
        }
        self.0.metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
        kind.validate_openid(openid)
            .map_err(|_| Error::InvalidConfig)?;
        let openid = openid.to_owned();
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let id = store.ensure_mapping(&transaction, kind, &openid)?;
                transaction.commit().map_err(database)?;
                store
                    .identity_cache
                    .lock()
                    .unwrap()
                    .insert(kind, openid, id);
                Ok(id)
            })
            .await
    }

    pub async fn openid(&self, kind: IdentityKind, id: i64) -> Result<Option<String>, Error> {
        self.0.metrics.lookups.fetch_add(1, Ordering::Relaxed);
        let generation = {
            let cache = self.0.identity_cache.lock().unwrap();
            if let Some(openid) = cache.get_openid(kind, id) {
                self.0.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(openid));
            }
            cache.generation()
        };
        self.0.metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
        let openid = self
            .0
            .read(move |connection| mapping_openid(connection, kind, id))
            .await?;
        if let Some(openid) = &openid {
            self.0.identity_cache.lock().unwrap().insert_if_generation(
                generation,
                kind,
                openid.clone(),
                id,
            );
        }
        Ok(openid)
    }

    pub(crate) async fn message_openids(
        &self,
        keys: HashSet<(IdentityKind, i64)>,
    ) -> Result<HashMap<(IdentityKind, i64), String>, Error> {
        let mut openids = HashMap::with_capacity(keys.len());
        let mut missing = Vec::new();
        let generation = {
            let cache = self.0.identity_cache.lock().unwrap();
            for (kind, id) in keys {
                self.0.metrics.lookups.fetch_add(1, Ordering::Relaxed);
                if let Some(openid) = cache.get_openid(kind, id) {
                    self.0.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
                    openids.insert((kind, id), openid);
                } else {
                    self.0.metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
                    missing.push((kind, id));
                }
            }
            cache.generation()
        };
        if missing.is_empty() {
            return Ok(openids);
        }
        let fetched = self
            .0
            .read(move |connection| {
                let mut found = Vec::with_capacity(missing.len());
                for (kind, id) in missing {
                    if let Some(openid) = mapping_openid(connection, kind, id)? {
                        found.push((kind, id, openid));
                    }
                }
                Ok(found)
            })
            .await?;
        if !fetched.is_empty() {
            let mut cache = self.0.identity_cache.lock().unwrap();
            for (kind, id, openid) in fetched {
                cache.insert_if_generation(generation, kind, openid.clone(), id);
                openids.insert((kind, id), openid);
            }
        }
        Ok(openids)
    }

    pub(crate) async fn number(&self, peer: &Peer) -> Result<i64, Error> {
        let kind = match peer {
            Peer::User(_) => IdentityKind::User,
            Peer::Group(_) => IdentityKind::Group,
        };
        self.0.metrics.lookups.fetch_add(1, Ordering::Relaxed);
        let generation = {
            let cache = self.0.identity_cache.lock().unwrap();
            if let Some(id) = cache.get_id(kind, peer.openid()) {
                self.0.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(id);
            }
            cache.generation()
        };
        self.0.metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
        let openid = peer.openid().to_owned();
        let openid_for_cache = openid.clone();
        let id = self
            .0
            .read(move |connection| {
                mapping_id(connection, kind, &openid).and_then(|id| id.ok_or(Error::UnknownTarget))
            })
            .await?;
        self.0.identity_cache.lock().unwrap().insert_if_generation(
            generation,
            kind,
            openid_for_cache,
            id,
        );
        Ok(id)
    }

    pub(crate) async fn group_openids(&self) -> Result<Vec<GroupOpenId>, Error> {
        self.0
            .read(move |connection| {
                let mut statement = connection
                    .prepare_cached("SELECT openid FROM group_mapping ORDER BY onebot_id")
                    .map_err(database)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(database)?;
                rows.map(|row| {
                    GroupOpenId::new(row.map_err(database)?).map_err(|_| Error::InvalidConfig)
                })
                .collect()
            })
            .await
    }

    pub(crate) async fn known_identities(
        &self,
        search: String,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<KnownIdentity>, Error> {
        self.0
            .read(move |connection| {
                let mut statement = connection
                    .prepare_cached(
                        "SELECT onebot_id, kind, openid FROM (
                    SELECT onebot_id, 'group' AS kind, openid FROM group_mapping
                    UNION ALL SELECT onebot_id, 'user', openid FROM user_mapping
                 ) WHERE ?1='' OR instr(lower(openid), lower(?1)) > 0
                              OR instr(CAST(onebot_id AS TEXT), ?1) > 0
                 ORDER BY kind, onebot_id LIMIT ?2 OFFSET ?3",
                    )
                    .map_err(database)?;
                let rows = statement
                    .query_map(params![search, limit, offset], |row| {
                        Ok(KnownIdentity {
                            onebot_id: row.get(0)?,
                            kind: row.get(1)?,
                            openid: row.get(2)?,
                        })
                    })
                    .map_err(database)?;
                rows.collect::<Result<_, _>>().map_err(database)
            })
            .await
    }

    pub(crate) async fn custom_mappings(&self) -> Result<CustomMappings, Error> {
        self.0.read(read_custom_mappings).await
    }

    pub(crate) async fn custom_number(
        &self,
        kind: IdentityKind,
        openid: &str,
    ) -> Result<Option<i64>, Error> {
        let openid = openid.to_owned();
        self.0
            .read(move |connection| custom_id(connection, kind, &openid))
            .await
    }

    pub async fn apply_custom_mappings(
        &self,
        mappings: &CustomMappings,
        self_id: i64,
    ) -> Result<(), Error> {
        let store = self.0.clone();
        let mappings = mappings.clone();
        let guard = store.mapping_edits.clone().lock_owned().await;
        self.0
            .call(move |connection| {
                let _guard = guard;
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let changed = store.reconcile_mappings(&transaction, &mappings, self_id)?;
                store.commit_mapping_change(transaction, &changed, self_id)
            })
            .await
    }

    pub async fn register_custom_mapping(
        &self,
        kind: IdentityKind,
        openid: &str,
        target_id: i64,
        mapping_file: Option<&Path>,
        self_id: i64,
    ) -> Result<MappingChange, IdentityError> {
        let change = self
            .edit_custom_mapping(kind, openid, Some(target_id), mapping_file, self_id)
            .await?
            .ok_or(Error::UnknownTarget)?;
        self.0.metrics.binds.fetch_add(1, Ordering::Relaxed);
        Ok(change)
    }

    pub async fn unregister_custom_mapping(
        &self,
        kind: IdentityKind,
        openid: &str,
        mapping_file: Option<&Path>,
        self_id: i64,
    ) -> Result<UnregisterOutcome, IdentityError> {
        let Some(change) = self
            .edit_custom_mapping(kind, openid, None, mapping_file, self_id)
            .await?
        else {
            return Ok(UnregisterOutcome::NotMapped);
        };
        self.0.metrics.unbinds.fetch_add(1, Ordering::Relaxed);
        Ok(UnregisterOutcome::Unbound {
            previous_id: change.previous_id.ok_or(Error::UnknownTarget)?,
            new_id: change.onebot_id,
        })
    }

    async fn edit_custom_mapping(
        &self,
        kind: IdentityKind,
        openid: &str,
        custom: Option<i64>,
        mapping_file: Option<&Path>,
        self_id: i64,
    ) -> Result<Option<MappingChange>, Error> {
        kind.validate_openid(openid)
            .map_err(|_| Error::InvalidConfig)?;
        if let Some(id) = custom {
            validate_target_id(kind.name(), id, self_id).map_err(|_| Error::InvalidConfig)?;
        }
        let store = self.0.clone();
        let openid = openid.to_owned();
        let guard = store.mapping_edits.clone().lock_owned().await;
        // 以磁盘上的文件为准，保留用户手动编辑的其他条目。本次只更新指定 OpenID 的数据库记录。
        let staged = if let Some(path) = mapping_file {
            if custom.is_none() && self.custom_number(kind, &openid).await?.is_none() {
                return Ok(None);
            }
            let path = path.to_owned();
            let openid = openid.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    let snapshot = match std::fs::read_to_string(&path) {
                        Ok(text) => Some(text),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => return Err(mapping_file_error(error.into())),
                    };
                    let mut file: CustomMappings = match &snapshot {
                        Some(text) => crate::infra::parse_toml(text)
                            .map_err(|error| mapping_file_error(error.into()))?,
                        None => CustomMappings::default(),
                    };
                    set_custom(file.entries_mut(kind), &openid, custom);
                    validate_mappings(&file, self_id)?;
                    let staged = file.stage(&path).map_err(mapping_file_error)?;
                    Ok::<_, Error>((staged, path, snapshot))
                })
                .await
                .map_err(|error| Error::MappingFile(error.to_string()))??,
            )
        } else {
            None
        };
        self.0
            .call(move |connection| {
                let _guard = guard;
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let table = kind.table();
                let old = transaction.query_row(
                    &format!("SELECT auto_id,custom_id FROM {table} WHERE openid=?1"),
                    [&openid], |row| Ok(MappingRow { auto_id: row.get(0)?, custom_id: row.get(1)? }),
                ).optional().map_err(database)?;
                let previous_custom_id = old.as_ref().and_then(|row| row.custom_id);
                if custom.is_none() && previous_custom_id.is_none() {
                    return Ok(None);
                }
                let previous_id = old.as_ref().map(MappingRow::effective_id);
                let auto_id = match (old.and_then(|row| row.auto_id), store.identity_options.mode) {
                    (Some(id), _) => Some(id),
                    (None, IdentityIdMode::Hash) => Some(store.identity_options.deterministic_id(&store.app_id, kind, &openid)),
                    (None, IdentityIdMode::Sequence) if custom.is_none() => Some(next_sequence_id(&transaction, self_id)?),
                    (None, IdentityIdMode::Sequence) => None,
                };
                let onebot_id = custom.or(auto_id).ok_or(Error::UnknownTarget)?;
                if onebot_id == self_id {
                    return Err(Error::SelfIdConflict(self_id));
                }
                if mapping_openid(&transaction, kind, onebot_id)?.is_some_and(|other| other != openid) {
                    return Err(Error::MappingConflict);
                }
                transaction.execute(
                    &format!("INSERT INTO {table}(openid,auto_id,custom_id) VALUES(?1,?2,?3)
                              ON CONFLICT(openid) DO UPDATE SET auto_id=excluded.auto_id,custom_id=excluded.custom_id"),
                    params![openid, auto_id, custom],
                ).map_err(database)?;
                // 先替换映射文件。若随后提交数据库事务失败，再尝试恢复原文件。
                let previous_file = if let Some((file, path, snapshot)) = staged {
                    file.commit().map_err(|error| mapping_file_error(error.into()))?;
                    Some((path, snapshot))
                } else {
                    None
                };
                let changed = (previous_id != Some(onebot_id)).then_some((kind, openid));
                if let Err(error) = store.commit_mapping_change(transaction, changed.as_slice(), self_id) {
                    if let Some((path, snapshot)) = previous_file {
                        let restored = match snapshot {
                            Some(bytes) => crate::infra::atomic_write(&path, "mappings.toml", bytes),
                            None => std::fs::remove_file(&path),
                        };
                        if let Err(reason) = restored {
                            tracing::error!(%reason, "could not restore mapping file after failed commit");
                        }
                    }
                    return Err(error);
                }
                Ok(Some(MappingChange {
                    previous_id,
                    previous_custom_id,
                    onebot_id,
                    changed: previous_id != Some(onebot_id),
                }))
            })
            .await
    }
}

impl Store {
    pub async fn identity(&self, kind: IdentityKind, openid: &str) -> Result<i64, Error> {
        self.identities().identity(kind, openid).await
    }

    pub async fn openid(&self, kind: IdentityKind, id: i64) -> Result<Option<String>, Error> {
        self.identities().openid(kind, id).await
    }

    pub async fn apply_custom_mappings(
        &self,
        mappings: &CustomMappings,
        self_id: i64,
    ) -> Result<(), Error> {
        self.identities()
            .apply_custom_mappings(mappings, self_id)
            .await
    }

    pub async fn register_custom_mapping(
        &self,
        kind: IdentityKind,
        openid: &str,
        target_id: i64,
        mapping_file: Option<&Path>,
        self_id: i64,
    ) -> Result<MappingChange, Error> {
        Ok(self
            .identities()
            .register_custom_mapping(kind, openid, target_id, mapping_file, self_id)
            .await?)
    }

    pub async fn unregister_custom_mapping(
        &self,
        kind: IdentityKind,
        openid: &str,
        mapping_file: Option<&Path>,
        self_id: i64,
    ) -> Result<UnregisterOutcome, Error> {
        Ok(self
            .identities()
            .unregister_custom_mapping(kind, openid, mapping_file, self_id)
            .await?)
    }

    pub(super) fn ensure_mapping(
        &self,
        transaction: &Transaction<'_>,
        kind: IdentityKind,
        openid: &str,
    ) -> Result<i64, Error> {
        if let Some(id) = mapping_id(transaction, kind, openid)? {
            return Ok(id);
        }
        let self_id = self.reserved_self_id.load(Ordering::Relaxed);
        let id = match self.identity_options.mode {
            IdentityIdMode::Hash => {
                let id = self
                    .identity_options
                    .deterministic_id(&self.app_id, kind, openid);
                if id == self_id {
                    return Err(Error::SelfIdConflict(self_id));
                }
                if mapping_openid(transaction, kind, id)?.is_some() {
                    return Err(Error::IdentityCollision);
                }
                id
            }
            IdentityIdMode::Sequence => next_sequence_id(transaction, self_id)?,
        };
        let mut insert = transaction
            .prepare_cached(kind.insert_auto_sql())
            .map_err(database)?;
        insert.execute(params![openid, id]).map_err(database)?;
        Ok(id)
    }

    fn commit_mapping_change(
        &self,
        transaction: Transaction<'_>,
        changed: &[(IdentityKind, String)],
        self_id: i64,
    ) -> Result<(), Error> {
        transaction.commit().map_err(database)?;
        self.reserved_self_id.store(self_id, Ordering::Relaxed);
        self.identity_cache.lock().unwrap().invalidate(changed);
        Ok(())
    }

    fn reconcile_mappings(
        &self,
        transaction: &Transaction<'_>,
        mappings: &CustomMappings,
        self_id: i64,
    ) -> Result<Vec<(IdentityKind, String)>, Error> {
        validate_mappings(mappings, self_id)?;
        let mut changed = Vec::new();
        let groups = mapping_rows(transaction, IdentityKind::Group)?;
        let users = mapping_rows(transaction, IdentityKind::User)?;
        let mut reserved: HashSet<_> = groups
            .values()
            .chain(users.values())
            .map(|row| row.effective_id())
            .collect();
        reserved.insert(self_id);
        reserved.extend(
            mappings
                .groups
                .values()
                .chain(mappings.users.values())
                .copied(),
        );
        let mut sequence: i64 = transaction
            .query_row(MAX_AUTO_ID, [], |row| row.get(0))
            .map_err(database)?;
        for (kind, rows, custom) in [
            (IdentityKind::Group, groups, &mappings.groups),
            (IdentityKind::User, users, &mappings.users),
        ] {
            let mut final_rows = BTreeMap::new();
            let mut final_ids = HashSet::new();
            for openid in rows
                .keys()
                .chain(custom.keys().filter(|openid| !rows.contains_key(*openid)))
            {
                let custom_id = custom.get(openid).copied();
                let mut auto_id = rows.get(openid).and_then(|row| row.auto_id);
                if auto_id.is_none() {
                    match self.identity_options.mode {
                        IdentityIdMode::Hash => {
                            auto_id = Some(self.identity_options.deterministic_id(
                                &self.app_id,
                                kind,
                                openid,
                            ))
                        }
                        IdentityIdMode::Sequence if custom_id.is_none() => loop {
                            sequence = sequence.checked_add(1).ok_or(Error::IdExhausted)?;
                            if reserved.insert(sequence) {
                                auto_id = Some(sequence);
                                break;
                            }
                        },
                        IdentityIdMode::Sequence => {}
                    }
                }
                let row = MappingRow { auto_id, custom_id };
                if row.effective_id() == self_id {
                    return Err(Error::SelfIdConflict(self_id));
                }
                if !final_ids.insert(row.effective_id()) {
                    return Err(Error::MappingConflict);
                }
                final_rows.insert(openid, row);
            }

            let table = kind.table();
            let mut temp = i64::MAX;
            let mut update_temp = transaction
                .prepare_cached(&format!("UPDATE {table} SET custom_id=?2 WHERE openid=?1"))
                .map_err(database)?;
            for (openid, old) in &rows {
                if old.effective_id() != final_rows[openid].effective_id() {
                    while reserved.contains(&temp) || final_ids.contains(&temp) {
                        temp -= 1;
                    }
                    update_temp
                        .execute(params![openid, temp])
                        .map_err(database)?;
                    temp -= 1;
                }
            }
            let mut write = transaction.prepare_cached(&format!(
                "INSERT INTO {table}(openid, auto_id, custom_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT(openid) DO UPDATE SET auto_id=excluded.auto_id, custom_id=excluded.custom_id",
            )).map_err(database)?;
            for (openid, row) in final_rows {
                if rows.get(openid).map(MappingRow::effective_id) != Some(row.effective_id()) {
                    changed.push((kind, openid.clone()));
                }
                if rows.get(openid) != Some(&row) {
                    write
                        .execute(params![openid, row.auto_id, row.custom_id])
                        .map_err(database)?;
                }
            }
        }
        Ok(changed)
    }
}

fn next_sequence_id(connection: &Connection, self_id: i64) -> Result<i64, Error> {
    let mut id: i64 = connection
        .query_row(MAX_AUTO_ID, [], |row| row.get(0))
        .map_err(database)?;
    let mut occupied = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM user_mapping WHERE onebot_id=?1
          UNION ALL SELECT 1 FROM group_mapping WHERE onebot_id=?1)",
        )
        .map_err(database)?;
    loop {
        id = id.checked_add(1).ok_or(Error::IdExhausted)?;
        if id != self_id
            && !occupied
                .query_row([id], |row| row.get::<_, bool>(0))
                .map_err(database)?
        {
            return Ok(id);
        }
    }
}

#[derive(PartialEq, Eq)]
struct MappingRow {
    auto_id: Option<i64>,
    custom_id: Option<i64>,
}

impl MappingRow {
    fn effective_id(&self) -> i64 {
        self.custom_id
            .or(self.auto_id)
            .expect("mapping row must have a number")
    }
}

fn mapping_rows(
    connection: &Connection,
    kind: IdentityKind,
) -> Result<BTreeMap<String, MappingRow>, Error> {
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT openid, auto_id, custom_id FROM {}",
            kind.table()
        ))
        .map_err(database)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                MappingRow {
                    auto_id: row.get(1)?,
                    custom_id: row.get(2)?,
                },
            ))
        })
        .map_err(database)?;
    rows.collect::<Result<_, _>>().map_err(database)
}

fn mapping_openid(
    connection: &Connection,
    kind: IdentityKind,
    id: i64,
) -> Result<Option<String>, Error> {
    let mut statement = connection
        .prepare_cached(kind.select_openid_sql())
        .map_err(database)?;
    statement
        .query_row([id], |row| row.get(0))
        .optional()
        .map_err(database)
}

pub(super) fn mapping_id(
    connection: &Connection,
    kind: IdentityKind,
    openid: &str,
) -> Result<Option<i64>, Error> {
    let mut statement = connection
        .prepare_cached(kind.select_id_sql())
        .map_err(database)?;
    statement
        .query_row([openid], |row| row.get(0))
        .optional()
        .map_err(database)
}

fn custom_id(
    connection: &Connection,
    kind: IdentityKind,
    openid: &str,
) -> Result<Option<i64>, Error> {
    let mut statement = connection
        .prepare_cached(kind.select_custom_id_sql())
        .map_err(database)?;
    statement
        .query_row([openid], |row| row.get(0))
        .optional()
        .map(Option::flatten)
        .map_err(database)
}

fn read_custom_mappings(connection: &Connection) -> Result<CustomMappings, Error> {
    let mut mappings = CustomMappings::default();
    for kind in IdentityKind::ALL {
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT openid, custom_id FROM {} WHERE custom_id IS NOT NULL",
                kind.table()
            ))
            .map_err(database)?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(database)?;
        *mappings.entries_mut(kind) = rows.collect::<Result<_, _>>().map_err(database)?;
    }
    Ok(mappings)
}

fn set_custom(entries: &mut BTreeMap<String, i64>, openid: &str, id: Option<i64>) {
    if let Some(id) = id {
        entries.insert(openid.to_owned(), id);
    } else {
        entries.remove(openid);
    }
}

fn validate_mappings(mappings: &CustomMappings, self_id: i64) -> Result<(), Error> {
    mappings.validate(self_id).map_err(|error| match error {
        MappingError::Duplicate(..) => Error::MappingConflict,
        _ => Error::InvalidConfig,
    })
}

fn mapping_file_error(error: MappingError) -> Error {
    Error::MappingFile(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_cache_supports_bidirectional_lookup_bounded_eviction_and_generation_guard() {
        let mut cache = IdentityCache::default();
        cache.insert_with_limit(IdentityKind::User, "U1".into(), 1, 2);
        cache.insert_with_limit(IdentityKind::User, "U2".into(), 2, 2);
        assert_eq!(cache.get_id(IdentityKind::User, "U1"), Some(1));
        assert_eq!(
            cache.get_openid(IdentityKind::User, 1).as_deref(),
            Some("U1")
        );
        assert_eq!(
            cache.get_openid(IdentityKind::User, 2).as_deref(),
            Some("U2")
        );

        // 超出上限只淘汰最旧项，保留较新项，避免全量清空。
        cache.insert_with_limit(IdentityKind::Group, "G3".into(), 3, 2);
        assert_eq!(cache.get_id(IdentityKind::User, "U1"), None);
        assert_eq!(cache.get_openid(IdentityKind::User, 1), None);
        assert_eq!(cache.get_id(IdentityKind::User, "U2"), Some(2));
        assert_eq!(
            cache.get_openid(IdentityKind::Group, 3).as_deref(),
            Some("G3")
        );

        let stale_gen = cache.generation();
        cache.invalidate(&[(IdentityKind::User, "U2".into())]);
        assert_eq!(cache.get_id(IdentityKind::User, "U2"), None);
        assert_eq!(cache.get_openid(IdentityKind::User, 2), None);
        assert_eq!(cache.get_id(IdentityKind::Group, "G3"), Some(3));
        assert_eq!(cache.order.len(), 1);
        cache.insert_if_generation(stale_gen, IdentityKind::User, "STALE".into(), 99);
        assert_eq!(cache.get_id(IdentityKind::User, "STALE"), None);
        assert_eq!(cache.get_openid(IdentityKind::User, 99), None);

        let current_gen = cache.generation();
        cache.insert_if_generation(current_gen, IdentityKind::User, "FRESH".into(), 100);
        assert_eq!(cache.get_id(IdentityKind::User, "FRESH"), Some(100));
        assert_eq!(
            cache.get_openid(IdentityKind::User, 100).as_deref(),
            Some("FRESH")
        );
    }
}
