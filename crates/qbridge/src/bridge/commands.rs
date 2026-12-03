//! 内置群聊/私聊身份映射指令（默认 `/getopenid` 与 `/registermapping`）。

use crate::{
    bridge::{
        Bridge,
        events::{GroupMention, next_group_mention},
    },
    store::{CustomMappings, Error as StoreError, IdentityKind, UnregisterOutcome},
};
use qbridge_qq::{
    GroupOpenId, MemberOpenId, OutgoingMessage, Peer, UserOpenId,
    dispatch::{Author, C2cMessage, GroupMessage},
};

/// 身份映射聊天指令配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityCommandOptions {
    pub get_openid: bool,
    pub get_openid_command: String,
    pub register_mapping: bool,
    pub register_mapping_command: String,
    pub allow_self_mapping: bool,
    pub admin_openids: Vec<String>,
}

impl Default for IdentityCommandOptions {
    fn default() -> Self {
        Self {
            get_openid: false,
            get_openid_command: "/getopenid".into(),
            register_mapping: false,
            register_mapping_command: "/registermapping".into(),
            allow_self_mapping: false,
            admin_openids: Vec::new(),
        }
    }
}

impl IdentityCommandOptions {
    pub fn any_enabled(&self) -> bool {
        self.get_openid || self.register_mapping
    }

    pub fn is_authorized(&self, sender_openid: &str, union_openid: Option<&str>) -> bool {
        self.admin_openids.iter().any(|allowed| {
            allowed == sender_openid || union_openid.is_some_and(|union| allowed == union)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandScene {
    Private,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionTarget {
    /// 群聊表示当前群；私聊表示发送者自己。
    Default,
    /// 群聊中显式指定发送者自己（`me`）。
    SelfMember,
    /// 群聊中被 `@` 提及的成员 OpenID。
    Member(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    GetOpenId {
        target: MentionTarget,
    },
    RegisterMapping {
        target: MentionTarget,
        target_id: i64,
    },
    UnregisterMapping {
        target: MentionTarget,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseCommandError {
    Usage(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token<'a> {
    Text(&'a str),
    Mention(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchedCommand {
    GetOpenId,
    RegisterMapping,
}

fn tokenize<'a>(content: &'a str, bot_id: Option<&str>) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        let Some((index, tag)) = next_group_mention(rest) else {
            push_words(&mut tokens, rest);
            break;
        };
        if index > 0 {
            push_words(&mut tokens, &rest[..index]);
        }
        match tag {
            GroupMention::All(len) => {
                rest = &rest[index + len..];
            }
            GroupMention::User { id, len } => {
                if bot_id != Some(id) {
                    tokens.push(Token::Mention(id));
                }
                rest = &rest[index + len..];
            }
        }
    }
    tokens
}

fn push_words<'a>(tokens: &mut Vec<Token<'a>>, slice: &'a str) {
    for word in slice.split_whitespace() {
        tokens.push(Token::Text(word));
    }
}

fn match_command<'a>(
    tokens: &[Token<'a>],
    options: &IdentityCommandOptions,
) -> Option<MatchedCommand> {
    let Some(Token::Text(first)) = tokens.first() else {
        return None;
    };
    if options.get_openid && *first == options.get_openid_command {
        return Some(MatchedCommand::GetOpenId);
    }
    if options.register_mapping && *first == options.register_mapping_command {
        return Some(MatchedCommand::RegisterMapping);
    }
    None
}

fn extract_event_mentions<'a>(mentions: &'a [Author], bot_id: Option<&str>) -> Vec<&'a str> {
    mentions
        .iter()
        .filter(|mention| mention.bot != Some(true))
        .filter_map(|mention| mention.mention_openid())
        .filter(|id| bot_id != Some(*id) && MemberOpenId::new(*id).is_ok())
        .collect()
}

/// 纯函数解析内置身份映射指令（不含事件 `mentions` 列表）。
pub fn parse(
    content: &str,
    scene: CommandScene,
    bot_id: Option<&str>,
    options: &IdentityCommandOptions,
) -> Option<Result<Command, ParseCommandError>> {
    parse_with_mentions(content, scene, bot_id, &[], options)
}

/// 纯函数解析内置身份映射指令，支持结合事件 `mentions` 中的非机器人成员 OpenID。
pub fn parse_with_mentions(
    content: &str,
    scene: CommandScene,
    bot_id: Option<&str>,
    event_mentions: &[&str],
    options: &IdentityCommandOptions,
) -> Option<Result<Command, ParseCommandError>> {
    if !options.any_enabled() {
        return None;
    }
    let tokens = tokenize(content, bot_id);
    let matched = match_command(&tokens, options)?;
    let args = &tokens[1..];
    Some(match matched {
        MatchedCommand::GetOpenId => {
            parse_get_openid(args, scene, event_mentions, &options.get_openid_command)
        }
        MatchedCommand::RegisterMapping => parse_register_mapping(
            args,
            scene,
            event_mentions,
            &options.register_mapping_command,
        ),
    })
}

fn is_self_keyword(text: &str) -> bool {
    text.eq_ignore_ascii_case("me")
}

fn is_unbind_keyword(text: &str) -> bool {
    text.eq_ignore_ascii_case("unbind")
}

fn parse_get_openid(
    args: &[Token<'_>],
    scene: CommandScene,
    event_mentions: &[&str],
    command: &str,
) -> Result<Command, ParseCommandError> {
    match scene {
        CommandScene::Private => {
            if args.is_empty() {
                Ok(Command::GetOpenId {
                    target: MentionTarget::Default,
                })
            } else {
                Err(ParseCommandError::Usage(format!(
                    "Usage: send {command} in private chat to get your OpenID."
                )))
            }
        }
        CommandScene::Group => match args {
            [] => match event_mentions {
                [] => Ok(Command::GetOpenId {
                    target: MentionTarget::Default,
                }),
                [id] => Ok(Command::GetOpenId {
                    target: MentionTarget::Member((*id).to_owned()),
                }),
                _ => Err(ParseCommandError::Usage(
                    "Only one member can be queried at a time.".into(),
                )),
            },
            [Token::Text(word)] if is_self_keyword(word) => Ok(Command::GetOpenId {
                target: MentionTarget::SelfMember,
            }),
            [Token::Mention(id)] => {
                if MemberOpenId::new(*id).is_err() {
                    return Err(ParseCommandError::Usage(
                        "Invalid mentioned member OpenID.".into(),
                    ));
                }
                Ok(Command::GetOpenId {
                    target: MentionTarget::Member((*id).to_owned()),
                })
            }
            _ => {
                let inline_mentions: Vec<&str> = args
                    .iter()
                    .filter_map(|token| match token {
                        Token::Mention(id) => Some(*id),
                        Token::Text(_) => None,
                    })
                    .collect();
                if inline_mentions.len() > 1 {
                    return Err(ParseCommandError::Usage(
                        "Only one member can be queried at a time.".into(),
                    ));
                }
                if matches!(args.first(), Some(Token::Text(text)) if text.starts_with('@')) {
                    return match event_mentions {
                        [id] => Ok(Command::GetOpenId {
                            target: MentionTarget::Member((*id).to_owned()),
                        }),
                        [] => Err(ParseCommandError::Usage(format!(
                            "No member OpenID found in this mention (plain text @ or mentions not provided by QQ). Use a native @ mention, or send {command} me to get your own member OpenID."
                        ))),
                        _ => Err(ParseCommandError::Usage(
                            "Only one member can be queried at a time.".into(),
                        )),
                    };
                }
                Err(ParseCommandError::Usage(format!(
                    "Usage: {command} (group OpenID), {command} me (your member OpenID), or {command} @member (member OpenID)."
                )))
            }
        },
    }
}

fn parse_register_mapping(
    args: &[Token<'_>],
    scene: CommandScene,
    event_mentions: &[&str],
    command: &str,
) -> Result<Command, ParseCommandError> {
    if scene == CommandScene::Private {
        return parse_private_register_mapping(args, command);
    }

    let mut mention: Option<&str> = None;
    let mut self_member = false;
    let mut unbind = false;
    let mut plain_at = false;
    let mut text_args = Vec::new();

    for token in args {
        match token {
            Token::Mention(id) => {
                if mention.is_some() {
                    return Err(ParseCommandError::Usage(
                        "Only one member can be mapped at a time.".into(),
                    ));
                }
                if MemberOpenId::new(*id).is_err() {
                    return Err(ParseCommandError::Usage(
                        "Invalid mentioned member OpenID.".into(),
                    ));
                }
                mention = Some(*id);
            }
            Token::Text(text) => {
                if text.starts_with('@') {
                    plain_at = true;
                } else if is_unbind_keyword(text) && !plain_at {
                    unbind = true;
                } else if is_self_keyword(text) && !plain_at {
                    self_member = true;
                } else {
                    text_args.push(*text);
                }
            }
        }
    }

    if self_member && (mention.is_some() || plain_at) {
        return Err(ParseCommandError::Usage(register_usage(command)));
    }

    if unbind {
        if !plain_at && !text_args.is_empty() {
            return Err(ParseCommandError::Usage(register_usage(command)));
        }
        let target = if let Some(id) = mention {
            MentionTarget::Member(id.to_owned())
        } else if plain_at {
            match event_mentions {
                [id] => MentionTarget::Member((*id).to_owned()),
                [] => {
                    return Err(ParseCommandError::Usage(format!(
                        "No member OpenID found in this mention (plain text @ or mentions not provided by QQ). Use a native @ mention, or send {command} unbind me to unbind yourself."
                    )));
                }
                _ => {
                    return Err(ParseCommandError::Usage(
                        "Only one member can be unbound at a time.".into(),
                    ));
                }
            }
        } else if self_member {
            MentionTarget::SelfMember
        } else if !event_mentions.is_empty() {
            match event_mentions {
                [id] => MentionTarget::Member((*id).to_owned()),
                _ => {
                    return Err(ParseCommandError::Usage(
                        "Only one member can be unbound at a time.".into(),
                    ));
                }
            }
        } else {
            MentionTarget::Default
        };
        return Ok(Command::UnregisterMapping { target });
    }

    let number_text = if plain_at {
        text_args
            .iter()
            .rev()
            .find(|text| text.parse::<i64>().is_ok())
            .copied()
    } else if text_args.len() == 1 {
        Some(text_args[0])
    } else {
        None
    };

    if plain_at {
        let resolved_mention = match event_mentions {
            [id] => *id,
            [] => {
                return Err(ParseCommandError::Usage(format!(
                    "No member OpenID found in this mention (plain text @ or mentions not provided by QQ). Use a native @ mention, or send {command} me <user_id> to map yourself."
                )));
            }
            _ => {
                return Err(ParseCommandError::Usage(
                    "Only one member can be mapped at a time.".into(),
                ));
            }
        };
        let Some(number_text) = number_text else {
            return Err(ParseCommandError::Usage(register_usage(command)));
        };
        let target_id = parse_positive_id(number_text, command)?;
        return Ok(Command::RegisterMapping {
            target: MentionTarget::Member(resolved_mention.to_owned()),
            target_id,
        });
    }

    let Some(number_text) = number_text else {
        return Err(ParseCommandError::Usage(register_usage(command)));
    };
    let target_id = parse_positive_id(number_text, command)?;

    let target = if let Some(id) = mention {
        MentionTarget::Member(id.to_owned())
    } else if self_member {
        MentionTarget::SelfMember
    } else if !event_mentions.is_empty() {
        match event_mentions {
            [id] => MentionTarget::Member((*id).to_owned()),
            _ => {
                return Err(ParseCommandError::Usage(
                    "Only one member can be mapped at a time.".into(),
                ));
            }
        }
    } else {
        MentionTarget::Default
    };

    Ok(Command::RegisterMapping { target, target_id })
}

fn parse_private_register_mapping(
    args: &[Token<'_>],
    command: &str,
) -> Result<Command, ParseCommandError> {
    let mut unbind = false;
    let mut text_args = Vec::new();
    for token in args {
        match token {
            Token::Mention(_) => {
                return Err(ParseCommandError::Usage(private_register_usage(command)));
            }
            Token::Text(text) => {
                if is_unbind_keyword(text) {
                    unbind = true;
                } else if !is_self_keyword(text) {
                    text_args.push(*text);
                }
            }
        }
    }
    if unbind {
        if !text_args.is_empty() {
            return Err(ParseCommandError::Usage(private_register_usage(command)));
        }
        return Ok(Command::UnregisterMapping {
            target: MentionTarget::Default,
        });
    }
    let [number_text] = text_args.as_slice() else {
        return Err(ParseCommandError::Usage(private_register_usage(command)));
    };
    let target_id = number_text
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            ParseCommandError::Usage(format!(
                "ID must be a positive integer. {}",
                private_register_usage(command)
            ))
        })?;
    Ok(Command::RegisterMapping {
        target: MentionTarget::Default,
        target_id,
    })
}

fn parse_positive_id(text: &str, command: &str) -> Result<i64, ParseCommandError> {
    text.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            ParseCommandError::Usage(format!(
                "ID must be a positive integer. {}",
                register_usage(command)
            ))
        })
}

fn register_usage(command: &str) -> String {
    format!(
        "Usage: {command} <group_id>, {command} me <user_id>, {command} @member <user_id>, or {command} unbind [me|@member]."
    )
}

fn private_register_usage(command: &str) -> String {
    format!("Usage: {command} <user_id> or {command} unbind.")
}

async fn custom_mapped_id(
    bridge: &Bridge,
    kind: IdentityKind,
    openid: &str,
) -> Result<Option<i64>, String> {
    let Some(path) = bridge.mapping_file.clone() else {
        return Ok(None);
    };
    let self_id = bridge.self_id;
    let mappings = tokio::task::spawn_blocking(move || CustomMappings::load(&path, self_id))
        .await
        .map_err(|error| {
            if error.is_cancelled() {
                "mapping lookup task cancelled"
            } else {
                "mapping lookup task panicked"
            }
        })?
        .map_err(|error| error.to_string())?;
    Ok(match kind {
        IdentityKind::Group => mappings.groups.get(openid).copied(),
        IdentityKind::User | IdentityKind::Member => mappings.users.get(openid).copied(),
    })
}

fn format_openid_reply(
    openid_label: &str,
    openid: &str,
    id_label: &str,
    mapped: Result<Option<i64>, String>,
) -> String {
    match mapped {
        Ok(Some(id)) => format!("{openid_label}: {openid}\n{id_label}: {id}"),
        Ok(None) => format!("{openid_label}: {openid}"),
        Err(reason) => {
            tracing::warn!(%reason, "identity command mapping lookup failed");
            "Lookup failed: could not read the mapping file.".into()
        }
    }
}

fn is_self_group_target(target: &MentionTarget, sender_openid: &str) -> bool {
    match target {
        MentionTarget::SelfMember => true,
        MentionTarget::Member(openid) => openid == sender_openid,
        MentionTarget::Default => false,
    }
}

/// 若私聊消息命中已启用的内置指令，直接回复并返回 `true`（不再转发给下游 OB11）。
pub(super) async fn try_handle_c2c(bridge: &Bridge, message: &C2cMessage) -> bool {
    if !bridge.identity_commands.any_enabled() {
        return false;
    }
    let Some(user_openid) = message.author.user_openid() else {
        return false;
    };
    let tokens = tokenize(&message.content, None);
    if match_command(&tokens, &bridge.identity_commands).is_none() {
        return false;
    }
    let Ok(user) = UserOpenId::new(user_openid) else {
        tracing::warn!("identity command skipped: invalid C2C reply peer");
        return true;
    };
    let is_admin = bridge
        .identity_commands
        .is_authorized(user_openid, message.author.union_openid.as_deref());
    let reply = if !is_admin && !bridge.identity_commands.allow_self_mapping {
        "Permission denied.".to_owned()
    } else {
        match parse(
            &message.content,
            CommandScene::Private,
            None,
            &bridge.identity_commands,
        ) {
            Some(Ok(Command::GetOpenId { .. })) => {
                let mapped = custom_mapped_id(bridge, IdentityKind::User, user_openid).await;
                format_openid_reply("user_openid", user_openid, "user_id", mapped)
            }
            Some(Ok(Command::RegisterMapping { target_id, .. })) => {
                execute_register(bridge, IdentityKind::User, user_openid, target_id).await
            }
            Some(Ok(Command::UnregisterMapping { .. })) => {
                execute_unregister(bridge, IdentityKind::User, user_openid).await
            }
            Some(Err(ParseCommandError::Usage(message))) => message,
            None => return false,
        }
    };
    send_passive_reply(bridge, &Peer::User(user), &message.id, reply).await;
    true
}

/// 若群聊消息命中已启用的内置指令，直接回复并返回 `true`（不再转发给下游 OB11）。
pub(super) async fn try_handle_group(bridge: &Bridge, message: &GroupMessage) -> bool {
    if !bridge.identity_commands.any_enabled() {
        return false;
    }
    let Some(sender_openid) = message.author.member_openid() else {
        return false;
    };
    let bot_id = bridge.state.bot_id().await;
    let tokens = tokenize(&message.content, bot_id.as_deref());
    if match_command(&tokens, &bridge.identity_commands).is_none() {
        return false;
    }
    let Ok(group) = GroupOpenId::new(&message.group_openid) else {
        tracing::warn!("identity command skipped: invalid group reply peer");
        return true;
    };
    let event_mentions = extract_event_mentions(&message.mentions, bot_id.as_deref());
    let is_admin = bridge
        .identity_commands
        .is_authorized(sender_openid, message.author.union_openid.as_deref());
    let reply = if !is_admin && !bridge.identity_commands.allow_self_mapping {
        "Permission denied.".to_owned()
    } else {
        match parse_with_mentions(
            &message.content,
            CommandScene::Group,
            bot_id.as_deref(),
            &event_mentions,
            &bridge.identity_commands,
        ) {
            Some(Ok(Command::GetOpenId { target })) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "Permission denied: non-admin users can only query or bind themselves."
                        .to_owned()
                } else {
                    match target {
                        MentionTarget::Default => {
                            let group_openid = message.group_openid.as_str();
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::Group, group_openid).await;
                            format_openid_reply("group_openid", group_openid, "group_id", mapped)
                        }
                        MentionTarget::SelfMember => {
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::Member, sender_openid).await;
                            format_openid_reply("member_openid", sender_openid, "user_id", mapped)
                        }
                        MentionTarget::Member(member_openid) => {
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::Member, &member_openid)
                                    .await;
                            format_openid_reply("member_openid", &member_openid, "user_id", mapped)
                        }
                    }
                }
            }
            Some(Ok(Command::RegisterMapping { target, target_id })) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "Permission denied: non-admin users can only bind themselves.".to_owned()
                } else {
                    let (kind, openid) = match target {
                        MentionTarget::Default => {
                            (IdentityKind::Group, message.group_openid.as_str())
                        }
                        MentionTarget::SelfMember => (IdentityKind::Member, sender_openid),
                        MentionTarget::Member(ref openid) => {
                            (IdentityKind::Member, openid.as_str())
                        }
                    };
                    execute_register(bridge, kind, openid, target_id).await
                }
            }
            Some(Ok(Command::UnregisterMapping { target })) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "Permission denied: non-admin users can only unbind themselves.".to_owned()
                } else {
                    let (kind, openid) = match target {
                        MentionTarget::Default => {
                            (IdentityKind::Group, message.group_openid.as_str())
                        }
                        MentionTarget::SelfMember => (IdentityKind::Member, sender_openid),
                        MentionTarget::Member(ref openid) => {
                            (IdentityKind::Member, openid.as_str())
                        }
                    };
                    execute_unregister(bridge, kind, openid).await
                }
            }
            Some(Err(ParseCommandError::Usage(message))) => message,
            None => return false,
        }
    };
    send_passive_reply(bridge, &Peer::Group(group), &message.id, reply).await;
    true
}

async fn execute_register(
    bridge: &Bridge,
    kind: IdentityKind,
    openid: &str,
    target_id: i64,
) -> String {
    if target_id == bridge.self_id {
        return format!(
            "Mapping failed: target ID cannot equal bot self_id ({}).",
            bridge.self_id
        );
    }
    let (target_label, id_label, other_label) = match kind {
        IdentityKind::Group => ("current group", "group_id", "another group"),
        IdentityKind::User => ("user", "user_id", "another user"),
        IdentityKind::Member => ("member", "user_id", "another user"),
    };
    match bridge
        .store
        .register_custom_mapping(
            kind,
            openid,
            target_id,
            bridge.mapping_file.as_deref(),
            bridge.self_id,
        )
        .await
    {
        Ok(change) => {
            if !change.changed {
                format!("{target_label} is already mapped to {id_label} {target_id}.")
            } else if let Some(previous) = change.previous_id {
                format!("Mapped {target_label} to {id_label} {target_id} (previous: {previous}).")
            } else {
                format!("Mapped {target_label} to {id_label} {target_id}.")
            }
        }
        Err(StoreError::MappingConflict) => {
            format!("Mapping failed: {id_label} {target_id} is already mapped to {other_label}.")
        }
        Err(StoreError::MappingFile(reason)) => {
            tracing::warn!(reason = %reason, "failed to persist custom identity mapping");
            "Mapping failed: could not write mapping file. Check server logs and file permissions."
                .into()
        }
        Err(error) => {
            tracing::warn!(reason = %error, "failed to update custom identity mapping");
            "Mapping failed: internal storage error.".into()
        }
    }
}

async fn execute_unregister(bridge: &Bridge, kind: IdentityKind, openid: &str) -> String {
    let (target_label, id_label) = match kind {
        IdentityKind::Group => ("current group", "group_id"),
        IdentityKind::User => ("user", "user_id"),
        IdentityKind::Member => ("member", "user_id"),
    };
    match bridge
        .store
        .unregister_custom_mapping(kind, openid, bridge.mapping_file.as_deref(), bridge.self_id)
        .await
    {
        Ok(UnregisterOutcome::NotMapped) => format!("No custom mapping found for {target_label}."),
        Ok(UnregisterOutcome::Unbound {
            previous_id,
            new_id: Some(new_id),
        }) => format!(
            "Removed custom mapping for {target_label} (was {id_label} {previous_id}, now {new_id})."
        ),
        Ok(UnregisterOutcome::Unbound {
            previous_id,
            new_id: None,
        }) => format!("Removed custom mapping for {target_label} (was {id_label} {previous_id})."),
        Err(StoreError::MappingFile(reason)) => {
            tracing::warn!(reason = %reason, "failed to persist custom identity mapping");
            "Unbind failed: could not write mapping file. Check server logs and file permissions."
                .into()
        }
        Err(error) => {
            tracing::warn!(reason = %error, "failed to remove custom identity mapping");
            "Unbind failed: internal storage error.".into()
        }
    }
}

async fn send_passive_reply(bridge: &Bridge, peer: &Peer, msg_id: &str, content: String) {
    let body = OutgoingMessage::text(content).passive(msg_id, 1);
    if let Err(error) = bridge.qq.send_message(peer, &body).await {
        tracing::warn!(reason = %error.log_detail(), "failed to send identity command reply");
    }
}
