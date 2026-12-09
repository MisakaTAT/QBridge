//! 内置群聊/私聊身份映射指令（默认 `/getopenid` 与 `/registermapping`）。

use crate::{
    bridge::{
        Bridge,
        events::{GroupMention, is_you, next_group_mention},
    },
    store::{IdentityError, IdentityKind, UnregisterOutcome},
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

fn tokenize_args<'a>(content: &'a str, bot_id: Option<&str>) -> Vec<Token<'a>> {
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

fn split_command<'a>(
    content: &'a str,
    options: &IdentityCommandOptions,
) -> Option<(Option<&'a str>, MatchedCommand, &'a str)> {
    if !options.any_enabled() {
        return None;
    }
    let content = content.trim_start();
    let (prefix, content, next_mention) = match next_group_mention(content) {
        Some((0, GroupMention::User { id, len })) => {
            let rest = content[len..].trim_start();
            (Some(id), rest, next_group_mention(rest))
        }
        next_mention => (None, content, next_mention),
    };
    let end = next_mention.map_or(content.len(), |(index, _)| index);
    let name = content[..end].split_whitespace().next()?;
    let matched = if options.get_openid && name == options.get_openid_command {
        MatchedCommand::GetOpenId
    } else if options.register_mapping && name == options.register_mapping_command {
        MatchedCommand::RegisterMapping
    } else {
        return None;
    };
    Some((prefix, matched, &content[name.len()..]))
}

async fn match_message_command<'a>(
    bridge: &Bridge,
    content: &'a str,
    mentions: &[Author],
) -> Option<(MatchedCommand, &'a str, Option<String>)> {
    let (prefix, matched, args) = split_command(content, &bridge.identity_commands)?;
    let mut bot_id = bridge.state.bot_id().await;
    if let Some(prefix) = prefix {
        let event_match = {
            let mut event_bot_ids = mentions
                .iter()
                .filter(|mention| is_you(mention))
                .filter_map(Author::mention_openid);
            event_bot_ids
                .next()
                .map(|first| first == prefix || event_bot_ids.any(|id| id == prefix))
        };
        if bot_id.is_none() && event_match.is_none() {
            bot_id = Some(bridge.sync_bot_profile().await.ok()?.id);
        }
        if bot_id.as_deref() != Some(prefix) && event_match != Some(true) {
            return None;
        }
    }
    Some((matched, args, bot_id))
}

fn extract_event_mentions<'a>(mentions: &'a [Author], bot_id: Option<&str>) -> Vec<&'a str> {
    mentions
        .iter()
        .filter(|mention| mention.bot != Some(true) && !is_you(mention))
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
    let (prefix, matched, args) = split_command(content, options)?;
    if prefix.is_some() && prefix != bot_id {
        return None;
    }
    Some(parse_args(
        matched,
        args,
        scene,
        bot_id,
        event_mentions,
        options,
    ))
}

fn parse_args(
    matched: MatchedCommand,
    args: &str,
    scene: CommandScene,
    bot_id: Option<&str>,
    event_mentions: &[&str],
    options: &IdentityCommandOptions,
) -> Result<Command, ParseCommandError> {
    let args = tokenize_args(args, bot_id);
    match matched {
        MatchedCommand::GetOpenId => {
            parse_get_openid(&args, scene, event_mentions, &options.get_openid_command)
        }
        MatchedCommand::RegisterMapping => parse_register_mapping(
            &args,
            scene,
            event_mentions,
            &options.register_mapping_command,
        ),
    }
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
                    "在私聊中直接发送 {command} 即可查询自己的 OpenID。"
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
                _ => Err(ParseCommandError::Usage("每次只能查询一名成员。".into())),
            },
            [Token::Text(word)] if is_self_keyword(word) => Ok(Command::GetOpenId {
                target: MentionTarget::SelfMember,
            }),
            [Token::Mention(id)] => {
                if MemberOpenId::new(*id).is_err() {
                    return Err(ParseCommandError::Usage(
                        "被提及成员的 OpenID 无效。".into(),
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
                    return Err(ParseCommandError::Usage("每次只能查询一名成员。".into()));
                }
                if matches!(args.first(), Some(Token::Text(text)) if text.starts_with('@')) {
                    return match event_mentions {
                        [id] => Ok(Command::GetOpenId {
                            target: MentionTarget::Member((*id).to_owned()),
                        }),
                        [] => Err(ParseCommandError::Usage(format!(
                            "未收到被提及成员的 OpenID。请在 QQ 中选择要提及的成员，或发送 {command} me 查询自己的成员 OpenID。"
                        ))),
                        _ => Err(ParseCommandError::Usage("每次只能查询一名成员。".into())),
                    };
                }
                Err(ParseCommandError::Usage(format!(
                    "发送 {command} 查询本群 OpenID，发送 {command} me 查询自己的成员 OpenID，或发送 {command} @成员 查询该成员的 OpenID。"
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
                    return Err(ParseCommandError::Usage("每次只能绑定一名成员。".into()));
                }
                if MemberOpenId::new(*id).is_err() {
                    return Err(ParseCommandError::Usage(
                        "被提及成员的 OpenID 无效。".into(),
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
                        "未收到被提及成员的 OpenID。请在 QQ 中选择要提及的成员，或发送 {command} unbind me 解除自己的绑定。"
                    )));
                }
                _ => {
                    return Err(ParseCommandError::Usage("每次只能解绑一名成员。".into()));
                }
            }
        } else if self_member {
            MentionTarget::SelfMember
        } else if !event_mentions.is_empty() {
            match event_mentions {
                [id] => MentionTarget::Member((*id).to_owned()),
                _ => {
                    return Err(ParseCommandError::Usage("每次只能解绑一名成员。".into()));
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
                    "未收到被提及成员的 OpenID。请在 QQ 中选择要提及的成员，或发送 {command} me <QQ号> 绑定自己。"
                )));
            }
            _ => {
                return Err(ParseCommandError::Usage("每次只能绑定一名成员。".into()));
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
                return Err(ParseCommandError::Usage("每次只能绑定一名成员。".into()));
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
                "号码必须是正整数。{}",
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
            ParseCommandError::Usage(format!("号码必须是正整数。{}", register_usage(command)))
        })
}

fn register_usage(command: &str) -> String {
    format!(
        "绑定本群：{command} <群号>\n绑定自己：{command} me <QQ号>\n绑定成员：{command} @成员 <QQ号>\n解绑：{command} unbind [me|@成员]（省略目标时解绑本群）"
    )
}

fn private_register_usage(command: &str) -> String {
    format!("绑定自己的 QQ 号：{command} <QQ号>\n解除绑定：{command} unbind")
}

async fn custom_mapped_id(
    bridge: &Bridge,
    kind: IdentityKind,
    openid: &str,
) -> Result<Option<i64>, String> {
    bridge
        .store
        .identities()
        .custom_number(kind, openid)
        .await
        .map_err(|error| error.to_string())
}

fn format_openid_reply(
    openid_label: &str,
    openid: &str,
    id_label: &str,
    mapped: Result<Option<i64>, String>,
) -> String {
    match mapped {
        Ok(Some(id)) => format!("{openid_label}：{openid}\n{id_label}：{id}"),
        Ok(None) => format!("{openid_label}：{openid}"),
        Err(reason) => {
            tracing::warn!(%reason, "identity command mapping lookup failed");
            "查询失败，无法读取映射。".into()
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

impl Bridge {
    /// 快速排除不会改变身份映射的普通事件。允许保守地等待包含命令名的普通文本。
    pub(crate) fn may_change_mapping(&self, dispatch: &qbridge_qq::Dispatch) -> bool {
        if !self.identity_commands.register_mapping {
            return false;
        }
        let content = match dispatch {
            qbridge_qq::Dispatch::C2cMessage(message) => &message.content,
            qbridge_qq::Dispatch::GroupAtMessage(message)
            | qbridge_qq::Dispatch::GroupMessage(message) => &message.content,
            _ => return false,
        };
        content.contains(&self.identity_commands.register_mapping_command)
    }
}

pub(super) enum CommandOutcome {
    NotMatched,
    Duplicate,
    Reply(CommandReply),
}

/// 若私聊消息命中已启用的内置指令，先应用本地变更，再返回待发送的被动回复。
pub(super) async fn prepare_c2c(
    bridge: &Bridge,
    message: &C2cMessage,
) -> Result<CommandOutcome, String> {
    let Some(user_openid) = message.author.user_openid() else {
        return Ok(CommandOutcome::NotMatched);
    };
    let Some((matched, args, _)) = match_message_command(bridge, &message.content, &[]).await
    else {
        return Ok(CommandOutcome::NotMatched);
    };
    let Ok(user) = UserOpenId::new(user_openid) else {
        return Err("identity command has invalid C2C reply peer".into());
    };
    let peer = Peer::User(user);
    if !bridge.handled_commands.record(&peer, &message.id) {
        return Ok(CommandOutcome::Duplicate);
    }
    let is_admin = bridge
        .identity_commands
        .is_authorized(user_openid, message.author.union_openid.as_deref());
    let reply = if !is_admin && !bridge.identity_commands.allow_self_mapping {
        "权限不足。".to_owned()
    } else {
        match parse_args(
            matched,
            args,
            CommandScene::Private,
            None,
            &[],
            &bridge.identity_commands,
        ) {
            Ok(Command::GetOpenId { .. }) => {
                let mapped = custom_mapped_id(bridge, IdentityKind::User, user_openid).await;
                format_openid_reply("用户 OpenID", user_openid, "QQ 号", mapped)
            }
            Ok(Command::RegisterMapping { target_id, .. }) => {
                execute_register(bridge, IdentityKind::User, user_openid, target_id).await
            }
            Ok(Command::UnregisterMapping { .. }) => {
                execute_unregister(bridge, IdentityKind::User, user_openid).await
            }
            Err(ParseCommandError::Usage(message)) => message,
        }
    };
    Ok(CommandOutcome::Reply(CommandReply {
        peer,
        msg_id: message.id.clone(),
        content: reply,
    }))
}

/// 若群聊消息命中已启用的内置指令，先应用本地变更，再返回待发送的被动回复。
pub(super) async fn prepare_group(
    bridge: &Bridge,
    message: &GroupMessage,
) -> Result<CommandOutcome, String> {
    let Some(sender_openid) = message.author.member_openid() else {
        return Ok(CommandOutcome::NotMatched);
    };
    let Some((matched, args, bot_id)) =
        match_message_command(bridge, &message.content, &message.mentions).await
    else {
        return Ok(CommandOutcome::NotMatched);
    };
    let Ok(group) = GroupOpenId::new(&message.group_openid) else {
        return Err("identity command has invalid group reply peer".into());
    };
    let peer = Peer::Group(group);
    if !bridge.handled_commands.record(&peer, &message.id) {
        return Ok(CommandOutcome::Duplicate);
    }
    let event_mentions = extract_event_mentions(&message.mentions, bot_id.as_deref());
    let is_admin = bridge
        .identity_commands
        .is_authorized(sender_openid, message.author.union_openid.as_deref());
    let reply = if !is_admin && !bridge.identity_commands.allow_self_mapping {
        "权限不足。".to_owned()
    } else {
        match parse_args(
            matched,
            args,
            CommandScene::Group,
            bot_id.as_deref(),
            &event_mentions,
            &bridge.identity_commands,
        ) {
            Ok(Command::GetOpenId { target }) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "权限不足，普通用户只能查询自己的 OpenID。".to_owned()
                } else {
                    match target {
                        MentionTarget::Default => {
                            let group_openid = message.group_openid.as_str();
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::Group, group_openid).await;
                            format_openid_reply("群 OpenID", group_openid, "群号", mapped)
                        }
                        MentionTarget::SelfMember => {
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::User, sender_openid).await;
                            format_openid_reply("成员 OpenID", sender_openid, "QQ 号", mapped)
                        }
                        MentionTarget::Member(member_openid) => {
                            let mapped =
                                custom_mapped_id(bridge, IdentityKind::User, &member_openid).await;
                            format_openid_reply("成员 OpenID", &member_openid, "QQ 号", mapped)
                        }
                    }
                }
            }
            Ok(Command::RegisterMapping { target, target_id }) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "权限不足，普通用户只能绑定自己的 QQ 号。".to_owned()
                } else {
                    let (kind, openid) = match target {
                        MentionTarget::Default => {
                            (IdentityKind::Group, message.group_openid.as_str())
                        }
                        MentionTarget::SelfMember => (IdentityKind::User, sender_openid),
                        MentionTarget::Member(ref openid) => (IdentityKind::User, openid.as_str()),
                    };
                    execute_register(bridge, kind, openid, target_id).await
                }
            }
            Ok(Command::UnregisterMapping { target }) => {
                if !is_admin && !is_self_group_target(&target, sender_openid) {
                    "权限不足，普通用户只能解除自己的绑定。".to_owned()
                } else {
                    let (kind, openid) = match target {
                        MentionTarget::Default => {
                            (IdentityKind::Group, message.group_openid.as_str())
                        }
                        MentionTarget::SelfMember => (IdentityKind::User, sender_openid),
                        MentionTarget::Member(ref openid) => (IdentityKind::User, openid.as_str()),
                    };
                    execute_unregister(bridge, kind, openid).await
                }
            }
            Err(ParseCommandError::Usage(message)) => message,
        }
    };
    Ok(CommandOutcome::Reply(CommandReply {
        peer,
        msg_id: message.id.clone(),
        content: reply,
    }))
}

async fn execute_register(
    bridge: &Bridge,
    kind: IdentityKind,
    openid: &str,
    target_id: i64,
) -> String {
    if target_id == bridge.self_id {
        return format!(
            "绑定失败，目标号码不能与机器人自身的号码（{}）相同。",
            bridge.self_id
        );
    }
    let (target_label, id_label, other_label) = match kind {
        IdentityKind::Group => ("本群", "群号", "其他群"),
        IdentityKind::User => ("该用户", "QQ 号", "其他用户"),
    };
    match bridge
        .store
        .identities()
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
                format!("{target_label}已绑定到{id_label} {target_id}。")
            } else if let Some(previous) = change.previous_custom_id {
                format!("已将{target_label}绑定的{id_label}从 {previous} 改为 {target_id}。")
            } else {
                format!("已将{target_label}绑定到{id_label} {target_id}。")
            }
        }
        Err(IdentityError::Conflict) => {
            format!("绑定失败，{id_label} {target_id} 已被{other_label}绑定。")
        }
        Err(IdentityError::MappingFile(reason)) => {
            tracing::warn!(reason = %reason, "failed to persist custom identity mapping");
            "绑定失败，无法写入映射文件。请检查服务日志和文件权限。".into()
        }
        Err(error) => {
            tracing::warn!(reason = %error, "failed to update custom identity mapping");
            "绑定失败，存储服务出现错误。".into()
        }
    }
}

async fn execute_unregister(bridge: &Bridge, kind: IdentityKind, openid: &str) -> String {
    let (target_label, id_label) = match kind {
        IdentityKind::Group => ("本群", "群号"),
        IdentityKind::User => ("该用户", "QQ 号"),
    };
    match bridge
        .store
        .identities()
        .unregister_custom_mapping(kind, openid, bridge.mapping_file.as_deref(), bridge.self_id)
        .await
    {
        Ok(UnregisterOutcome::NotMapped) => format!("{target_label}没有自定义映射。"),
        Ok(UnregisterOutcome::Unbound {
            previous_id,
            new_id,
        }) => format!(
            "已解除{target_label}的绑定。原绑定的{id_label}为 {previous_id}，当前映射号码为 {new_id}。"
        ),
        Err(IdentityError::Conflict) => format!("解绑失败，自动分配的{id_label}已被占用。"),
        Err(IdentityError::MappingFile(reason)) => {
            tracing::warn!(reason = %reason, "failed to persist custom identity mapping");
            "解绑失败，无法写入映射文件。请检查服务日志和文件权限。".into()
        }
        Err(error) => {
            tracing::warn!(reason = %error, "failed to remove custom identity mapping");
            "解绑失败，存储服务出现错误。".into()
        }
    }
}

pub(crate) struct CommandReply {
    pub(crate) peer: Peer,
    msg_id: String,
    content: String,
}

impl CommandReply {
    pub(crate) async fn send(self, bridge: &Bridge) {
        let body = OutgoingMessage::text(self.content).passive(&self.msg_id, 1);
        if let Err(error) = bridge.qq.send_message(&self.peer, &body).await {
            tracing::warn!(reason = %error.log_detail(), "failed to send identity command reply");
        }
    }
}
