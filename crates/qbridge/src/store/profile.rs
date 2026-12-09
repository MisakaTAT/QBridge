//! 私聊与群成员资料，以及 QQ 请求期间的更新保护。

use super::{Error, IdentityKind, Store, database, mapping::mapping_id};
#[cfg(test)]
use crate::infra::unix_now;
use qbridge_qq::{GroupOpenId, MemberOpenId, Peer, UserOpenId};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, atomic::Ordering},
};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct PrivateProfileUpdate {
    pub nickname: Option<String>,
    pub avatar_url: Option<String>,
    pub union_openid: Option<String>,
    pub is_bot: Option<bool>,
    pub allow_proactive_msg: Option<bool>,
}

#[derive(Default)]
pub(crate) struct GroupProfileUpdate {
    pub nickname: Option<String>,
    pub card: Option<String>,
    pub role: Option<String>,
    pub join_time: Option<i64>,
    pub last_sent_time: Option<i64>,
    pub avatar_url: Option<String>,
    pub union_openid: Option<String>,
    pub is_bot: Option<bool>,
}

impl GroupProfileUpdate {
    pub(crate) fn has_fields(&self) -> bool {
        nonempty(&self.nickname).is_some()
            || nonempty(&self.card).is_some()
            || role(&self.role).is_some()
            || self.join_time.is_some()
            || self.last_sent_time.is_some()
            || nonempty(&self.avatar_url).is_some()
            || nonempty(&self.union_openid).is_some()
            || self.is_bot.is_some()
    }
}

pub(crate) struct GroupMemberProfile {
    openid: String,
    pub group_id: i64,
    pub user_id: i64,
    pub nickname: Option<String>,
    pub card: Option<String>,
    pub role: Option<String>,
    pub join_time: Option<i64>,
    pub last_sent_time: Option<i64>,
    updated_at: i64,
    pub expires_at: i64,
}

#[derive(Default)]
pub(super) struct ProfileQueries {
    next_id: u64,
    active: HashMap<u64, PendingQuery>,
}

struct PendingQuery {
    peer: Peer,
    member: Option<MemberOpenId>,
    started_at: i64,
    protected: HashSet<String>,
    removed: bool,
    superseded: bool,
    group_left: bool,
}

/// 跟踪窗口随请求结束或取消释放，供数据库提交时比较先后顺序。
pub(crate) struct ProfileQuery {
    id: u64,
    pub started_at: i64,
    queries: Arc<Mutex<ProfileQueries>>,
}

impl ProfileQuery {
    fn take(&self) -> PendingQuery {
        self.queries
            .lock()
            .unwrap()
            .active
            .remove(&self.id)
            .unwrap()
    }
}

impl Drop for ProfileQuery {
    fn drop(&mut self) {
        self.queries.lock().unwrap().active.remove(&self.id);
    }
}

impl ProfileQueries {
    fn private_change(&mut self, user: &UserOpenId, source: Option<u64>, time: i64) {
        for (&id, pending) in &mut self.active {
            if matches!(&pending.peer, Peer::User(peer) if peer == user)
                && source.is_none_or(|source| id < source)
                && time >= pending.started_at
            {
                pending.superseded = true;
            }
        }
    }

    fn group_changes(
        &mut self,
        group: &GroupOpenId,
        source: Option<u64>,
        changed: &[String],
        removed: &[String],
        complete: bool,
    ) {
        for (&id, pending) in &mut self.active {
            if !matches!(&pending.peer, Peer::Group(peer) if peer == group) {
                continue;
            }
            if let Some(member) = &pending.member {
                pending.removed |= removed.iter().any(|openid| openid == member.as_str());
            }
            if source.is_some_and(|source| id >= source) {
                continue;
            }
            if complete {
                pending.superseded = true;
            } else {
                pending.protected.extend(
                    changed
                        .iter()
                        .chain(removed)
                        .filter(|openid| {
                            pending
                                .member
                                .as_ref()
                                .is_none_or(|member| member.as_str() == openid.as_str())
                        })
                        .cloned(),
                );
            }
        }
    }
}

pub(crate) struct Profiles<'a>(pub(super) &'a Store);

impl Profiles<'_> {
    pub(crate) async fn observe_private(
        &self,
        user: UserOpenId,
        update: PrivateProfileUpdate,
        ttl: i64,
        time: i64,
    ) -> Result<(), Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                store.ensure_mapping(&transaction, IdentityKind::User, user.as_str())?;
                transaction
                    .execute(
                        "UPDATE user_mapping SET seen_private=1 WHERE openid=?1 AND seen_private=0",
                        [user.as_str()],
                    )
                    .map_err(database)?;
                let changed = write_private(
                    &transaction,
                    &store.app_id,
                    &user,
                    &update,
                    time,
                    ttl,
                    store.now(),
                )?;
                transaction.commit().map_err(database)?;
                if changed {
                    store
                        .profile_queries
                        .lock()
                        .unwrap()
                        .private_change(&user, None, time);
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn private_nickname(
        &self,
        user: &UserOpenId,
        now: i64,
    ) -> Result<Option<(i64, String)>, Error> {
        let app_id = self.0.app_id.clone();
        let user = user.clone();
        let profile = self.0.read(move |connection| {
            connection.query_row(
                "SELECT u.onebot_id, p.nickname FROM private_profile_cache p
                 JOIN user_mapping u ON u.openid=p.user_openid
                 WHERE p.app_id=?1 AND p.user_openid=?2 AND p.expires_at>?3 AND p.nickname IS NOT NULL",
                params![&*app_id, user.as_str(), now], |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(database)
        }).await?;
        self.0.count_profile_lookup(profile.is_some());
        Ok(profile)
    }

    pub(crate) async fn forward_mention_name(
        &self,
        peer: &Peer,
        openid: &str,
    ) -> Result<Option<String>, Error> {
        let app_id = self.0.app_id.clone();
        let peer = peer.clone();
        let openid = openid.to_owned();
        self.0
            .read(move |connection| {
                let names = |row: &Row<'_>| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                };
                let names = match &peer {
                    Peer::Group(group) => connection.query_row(
                        "SELECT card, nickname FROM group_profile_cache
                     WHERE app_id=?1 AND group_openid=?2 AND user_openid=?3",
                        params![&*app_id, group.as_str(), openid],
                        names,
                    ),
                    Peer::User(_) => connection.query_row(
                        "SELECT NULL, nickname FROM private_profile_cache
                     WHERE app_id=?1 AND user_openid=?2",
                        params![&*app_id, openid],
                        names,
                    ),
                }
                .optional()
                .map_err(database)?;
                Ok(names.and_then(|(card, nickname)| {
                    [card, nickname]
                        .into_iter()
                        .flatten()
                        .find(|name| !name.trim().is_empty())
                }))
            })
            .await
    }

    pub(crate) async fn private_friends(&self, now: i64) -> Result<Vec<(i64, String)>, Error> {
        let app_id = self.0.app_id.clone();
        self.0.read(move |connection| {
            let mut statement = connection.prepare_cached(
                "SELECT u.onebot_id, COALESCE(p.nickname, '') FROM user_mapping u
                 LEFT JOIN private_profile_cache p ON p.app_id=?1 AND p.user_openid=u.openid AND p.expires_at>?2
                 WHERE u.seen_private=1 ORDER BY u.onebot_id",
            ).map_err(database)?;
            let rows = statement.query_map(params![&*app_id, now], |row| Ok((row.get(0)?, row.get(1)?))).map_err(database)?;
            rows.collect::<Result<_, _>>().map_err(database)
        }).await
    }

    pub(crate) async fn start_profile_query(&self, peer: Peer) -> Result<ProfileQuery, Error> {
        let store = self.0.clone();
        self.0
            .call(move |_| Ok(store.track_query(peer, None)))
            .await
    }

    pub(crate) async fn finish_private_query(
        &self,
        query: ProfileQuery,
        update: PrivateProfileUpdate,
        ttl: i64,
    ) -> Result<(i64, String), Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let pending = query.take();
                let Peer::User(user) = pending.peer else {
                    return Err(Error::InvalidConfig);
                };
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let changed = !pending.superseded
                    && write_private(
                        &transaction,
                        &store.app_id,
                        &user,
                        &update,
                        query.started_at,
                        ttl,
                        store.now(),
                    )?;
                let profile = transaction
                    .query_row(
                        "SELECT u.onebot_id, COALESCE(p.nickname, '') FROM user_mapping u
                 LEFT JOIN private_profile_cache p ON p.app_id=?1 AND p.user_openid=u.openid
                   AND (p.expires_at>?3 OR ?4)
                 WHERE u.openid=?2",
                        params![&*store.app_id, user.as_str(), store.now(), changed],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(database)?;
                transaction.commit().map_err(database)?;
                if changed {
                    store.profile_queries.lock().unwrap().private_change(
                        &user,
                        Some(query.id),
                        query.started_at,
                    );
                }
                Ok(profile)
            })
            .await
    }

    pub(crate) async fn observe_group(
        &self,
        group: GroupOpenId,
        updates: Vec<(MemberOpenId, GroupProfileUpdate)>,
        ttl: i64,
        time: i64,
    ) -> Result<(), Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                store.ensure_mapping(&transaction, IdentityKind::Group, group.as_str())?;
                let mut changed = Vec::new();
                for (member, update) in updates {
                    store.ensure_mapping(&transaction, IdentityKind::User, member.as_str())?;
                    if write_group(
                        &transaction,
                        &store.app_id,
                        &group,
                        &member,
                        &update,
                        time,
                        ttl,
                    )? {
                        changed.push(String::from(member));
                    }
                }
                transaction.commit().map_err(database)?;
                store.profile_queries.lock().unwrap().group_changes(
                    &group,
                    None,
                    &changed,
                    &[],
                    false,
                );
                Ok(())
            })
            .await
    }

    pub(crate) async fn remove_group_profiles(
        &self,
        group: GroupOpenId,
        member: Option<MemberOpenId>,
    ) -> Result<(), Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                if let Some(member) = member {
                    delete_group_member(connection, &store.app_id, &group, member.as_str())?;
                    store.profile_queries.lock().unwrap().group_changes(
                        &group,
                        None,
                        &[],
                        &[member.into()],
                        false,
                    );
                } else {
                    connection
                        .execute(
                            "DELETE FROM group_profile_cache WHERE app_id=?1 AND group_openid=?2",
                            params![&*store.app_id, group.as_str()],
                        )
                        .map_err(database)?;
                    for pending in store.profile_queries.lock().unwrap().active.values_mut() {
                        if matches!(&pending.peer, Peer::Group(peer) if peer == &group) {
                            pending.group_left = true;
                        }
                    }
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn start_group_member_query(
        &self,
        group: GroupOpenId,
        member: MemberOpenId,
        read_cache: bool,
    ) -> Result<(ProfileQuery, Option<GroupMemberProfile>), Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let cached = if read_cache {
                    read_group_member(connection, &store.app_id, &group, &member)?
                } else {
                    None
                };
                let query = store.track_query(Peer::Group(group), Some(member));
                if read_cache {
                    store.count_profile_lookup(
                        cached
                            .as_ref()
                            .is_some_and(|row| row.expires_at > query.started_at),
                    );
                }
                Ok((query, cached))
            })
            .await
    }

    pub(crate) async fn group_member_fallback(
        &self,
        query: ProfileQuery,
        cached: Option<GroupMemberProfile>,
        no_cache: bool,
    ) -> Result<Option<GroupMemberProfile>, Error> {
        let app_id = self.0.app_id.clone();
        self.0
            .call(move |connection| {
                let pending = query.take();
                let (Peer::Group(group), Some(member)) = (pending.peer, pending.member) else {
                    return Err(Error::InvalidConfig);
                };
                if pending.group_left {
                    return Ok(None);
                }
                if no_cache {
                    return read_group_member(connection, &app_id, &group, &member);
                }
                if pending.removed {
                    return Ok(None);
                }
                if let Some(mut row) = cached {
                    row.group_id = mapping_id(connection, IdentityKind::Group, group.as_str())?
                        .ok_or(Error::UnknownTarget)?;
                    row.user_id = mapping_id(connection, IdentityKind::User, member.as_str())?
                        .ok_or(Error::UnknownTarget)?;
                    return Ok(Some(row));
                }
                Ok(None)
            })
            .await
    }

    pub(crate) async fn finish_group_member_query(
        &self,
        query: ProfileQuery,
        update: GroupProfileUpdate,
        ttl: i64,
    ) -> Result<GroupMemberProfile, Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let pending = query.take();
                let (Peer::Group(group), Some(member)) = (pending.peer, pending.member) else {
                    return Err(Error::InvalidConfig);
                };
                if pending.group_left {
                    return Err(Error::UnknownTarget);
                }
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let changed = !pending.superseded
                    && !pending.protected.contains(member.as_str())
                    && write_group(
                        &transaction,
                        &store.app_id,
                        &group,
                        &member,
                        &update,
                        query.started_at,
                        ttl,
                    )?;
                let row = read_group_member(&transaction, &store.app_id, &group, &member)?;
                transaction.commit().map_err(database)?;
                if changed {
                    store.profile_queries.lock().unwrap().group_changes(
                        &group,
                        Some(query.id),
                        &[member.into()],
                        &[],
                        false,
                    );
                }
                row.ok_or(Error::UnknownTarget)
            })
            .await
    }

    pub(crate) async fn finish_group_members_query(
        &self,
        query: ProfileQuery,
        updates: Vec<(MemberOpenId, GroupProfileUpdate)>,
        ttl: i64,
        complete: bool,
    ) -> Result<Vec<GroupMemberProfile>, Error> {
        let store = self.0.clone();
        self.0
            .call(move |connection| {
                let pending = query.take();
                let Peer::Group(group) = pending.peer else {
                    return Err(Error::InvalidConfig);
                };
                if pending.group_left {
                    return Ok(Vec::new());
                }
                if !complete && (updates.is_empty() || pending.superseded) {
                    return read_group_members(connection, &store.app_id, &group);
                }

                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let mut changed = Vec::new();
                if !pending.superseded {
                    for (member, update) in &updates {
                        if pending.protected.contains(member.as_str()) {
                            continue;
                        }
                        store.ensure_mapping(&transaction, IdentityKind::User, member.as_str())?;
                        if write_group(
                            &transaction,
                            &store.app_id,
                            &group,
                            member,
                            update,
                            query.started_at,
                            ttl,
                        )? {
                            changed.push(member.as_str().to_owned());
                        }
                    }
                }
                let mut rows = read_group_members(&transaction, &store.app_id, &group)?;
                let mut removed = Vec::new();
                if complete && !pending.superseded {
                    let present: HashSet<_> =
                        updates.iter().map(|(member, _)| member.as_str()).collect();
                    for row in &rows {
                        if !present.contains(row.openid.as_str())
                            && !pending.protected.contains(&row.openid)
                            && row.updated_at <= query.started_at
                        {
                            delete_group_member(&transaction, &store.app_id, &group, &row.openid)?;
                            removed.push(row.openid.clone());
                        }
                    }
                }
                transaction.commit().map_err(database)?;
                store.profile_queries.lock().unwrap().group_changes(
                    &group,
                    Some(query.id),
                    &changed,
                    &removed,
                    complete && !pending.superseded,
                );
                if complete {
                    let mut by_openid: HashMap<_, _> = rows
                        .drain(..)
                        .map(|row| (row.openid.clone(), row))
                        .collect();
                    rows.extend(
                        updates
                            .into_iter()
                            .filter_map(|(member, _)| by_openid.remove(member.as_str())),
                    );
                }
                Ok(rows)
            })
            .await
    }
}

impl Store {
    fn track_query(&self, peer: Peer, member: Option<MemberOpenId>) -> ProfileQuery {
        let mut queries = self.profile_queries.lock().unwrap();
        let id = queries.next_id;
        let started_at = self.now();
        queries.next_id += 1;
        queries.active.insert(
            id,
            PendingQuery {
                peer,
                member,
                started_at,
                protected: HashSet::new(),
                removed: false,
                superseded: false,
                group_left: false,
            },
        );
        ProfileQuery {
            id,
            started_at,
            queries: self.profile_queries.clone(),
        }
    }

    fn count_profile_lookup(&self, hit: bool) {
        let count = if hit {
            &self.metrics.profile_hits
        } else {
            &self.metrics.profile_misses
        };
        count.fetch_add(1, Ordering::Relaxed);
    }
}

fn nonempty(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.trim().is_empty())
}

fn role(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .filter(|value| matches!(*value, "owner" | "admin" | "member"))
}

fn write_private(
    transaction: &Transaction<'_>,
    app_id: &str,
    user: &UserOpenId,
    update: &PrivateProfileUpdate,
    time: i64,
    ttl: i64,
    now: i64,
) -> Result<bool, Error> {
    let nickname = nonempty(&update.nickname);
    let avatar = nonempty(&update.avatar_url);
    let union = nonempty(&update.union_openid);
    if nickname.is_none()
        && avatar.is_none()
        && union.is_none()
        && update.is_bot.is_none()
        && update.allow_proactive_msg.is_none()
    {
        return Ok(false);
    }
    let changed = transaction.prepare_cached(
        "INSERT INTO private_profile_cache(app_id, user_openid, nickname, avatar_url, union_openid,
                                           is_bot, allow_proactive_msg, updated_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(app_id, user_openid) DO UPDATE SET
           nickname=COALESCE(excluded.nickname, CASE WHEN private_profile_cache.expires_at>?10 THEN private_profile_cache.nickname END),
           avatar_url=COALESCE(excluded.avatar_url, CASE WHEN private_profile_cache.expires_at>?10 THEN private_profile_cache.avatar_url END),
           union_openid=COALESCE(excluded.union_openid, CASE WHEN private_profile_cache.expires_at>?10 THEN private_profile_cache.union_openid END),
           is_bot=COALESCE(excluded.is_bot, CASE WHEN private_profile_cache.expires_at>?10 THEN private_profile_cache.is_bot END),
           allow_proactive_msg=COALESCE(excluded.allow_proactive_msg, CASE WHEN private_profile_cache.expires_at>?10 THEN private_profile_cache.allow_proactive_msg END),
           updated_at=excluded.updated_at, expires_at=excluded.expires_at
         WHERE excluded.updated_at>=private_profile_cache.updated_at",
    ).map_err(database)?.execute(params![app_id, user.as_str(), nickname, avatar, union, update.is_bot,
        update.allow_proactive_msg, time, time.saturating_add(ttl), now]).map_err(database)?;
    Ok(changed != 0)
}

fn write_group(
    transaction: &Transaction<'_>,
    app_id: &str,
    group: &GroupOpenId,
    member: &MemberOpenId,
    update: &GroupProfileUpdate,
    time: i64,
    ttl: i64,
) -> Result<bool, Error> {
    let changed = transaction.prepare_cached(
        "INSERT INTO group_profile_cache(app_id, group_openid, user_openid, nickname, card, role,
                                         join_time, last_sent_time, avatar_url, union_openid, is_bot, updated_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(app_id, group_openid, user_openid) DO UPDATE SET
           nickname=COALESCE(excluded.nickname, group_profile_cache.nickname),
           card=COALESCE(excluded.card, group_profile_cache.card),
           role=COALESCE(excluded.role, group_profile_cache.role),
           join_time=COALESCE(excluded.join_time, group_profile_cache.join_time),
           last_sent_time=COALESCE(MAX(excluded.last_sent_time, group_profile_cache.last_sent_time),
                                   group_profile_cache.last_sent_time, excluded.last_sent_time),
           avatar_url=COALESCE(excluded.avatar_url, group_profile_cache.avatar_url),
           union_openid=COALESCE(excluded.union_openid, group_profile_cache.union_openid),
           is_bot=COALESCE(excluded.is_bot, group_profile_cache.is_bot),
           updated_at=excluded.updated_at, expires_at=excluded.expires_at
         WHERE excluded.updated_at>=group_profile_cache.updated_at",
    ).map_err(database)?.execute(params![app_id, group.as_str(), member.as_str(), nonempty(&update.nickname),
        nonempty(&update.card), role(&update.role), update.join_time, update.last_sent_time, nonempty(&update.avatar_url),
        nonempty(&update.union_openid), update.is_bot, time, time.saturating_add(ttl)]).map_err(database)?;
    if changed == 0
        && let Some(sent) = update.last_sent_time
    {
        let last_sent = transaction.prepare_cached(
            "UPDATE group_profile_cache SET last_sent_time=?4 WHERE app_id=?1 AND group_openid=?2 AND user_openid=?3
             AND (last_sent_time IS NULL OR last_sent_time<?4) AND (join_time IS NULL OR join_time<=?4)",
        ).map_err(database)?.execute(params![app_id, group.as_str(), member.as_str(), sent]).map_err(database)?;
        return Ok(last_sent != 0);
    }
    Ok(changed != 0)
}

const GROUP_PROFILES: &str =
    "SELECT p.user_openid, g.onebot_id, u.onebot_id, p.nickname, p.card, p.role,
                                     p.join_time, p.last_sent_time, p.updated_at, p.expires_at
                              FROM group_profile_cache p
                              JOIN group_mapping g ON g.openid=p.group_openid
                              JOIN user_mapping u ON u.openid=p.user_openid
                              WHERE p.app_id=?1 AND p.group_openid=?2";

fn group_profile(row: &Row<'_>) -> rusqlite::Result<GroupMemberProfile> {
    Ok(GroupMemberProfile {
        openid: row.get(0)?,
        group_id: row.get(1)?,
        user_id: row.get(2)?,
        nickname: row.get(3)?,
        card: row.get(4)?,
        role: row.get(5)?,
        join_time: row.get(6)?,
        last_sent_time: row.get(7)?,
        updated_at: row.get(8)?,
        expires_at: row.get(9)?,
    })
}

fn read_group_member(
    connection: &Connection,
    app_id: &str,
    group: &GroupOpenId,
    member: &MemberOpenId,
) -> Result<Option<GroupMemberProfile>, Error> {
    connection
        .prepare_cached(&format!("{GROUP_PROFILES} AND p.user_openid=?3"))
        .map_err(database)?
        .query_row(
            params![app_id, group.as_str(), member.as_str()],
            group_profile,
        )
        .optional()
        .map_err(database)
}

fn read_group_members(
    connection: &Connection,
    app_id: &str,
    group: &GroupOpenId,
) -> Result<Vec<GroupMemberProfile>, Error> {
    let mut statement = connection
        .prepare_cached(&format!("{GROUP_PROFILES} ORDER BY u.onebot_id"))
        .map_err(database)?;
    let rows = statement
        .query_map(params![app_id, group.as_str()], group_profile)
        .map_err(database)?;
    rows.collect::<Result<_, _>>().map_err(database)
}

fn delete_group_member(
    connection: &Connection,
    app_id: &str,
    group: &GroupOpenId,
    member: &str,
) -> Result<(), Error> {
    connection.prepare_cached("DELETE FROM group_profile_cache WHERE app_id=?1 AND group_openid=?2 AND user_openid=?3")
        .map_err(database)?.execute(params![app_id, group.as_str(), member]).map_err(database)?;
    Ok(())
}
