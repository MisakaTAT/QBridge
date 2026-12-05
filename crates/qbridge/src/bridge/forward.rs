//! 合并转发：把 OB11 node 消息渲染为一条 QQ 自定义 Markdown。

use crate::{
    bridge::{
        Bridge,
        markdown::{push_escaped, push_text},
        markdown_image,
        message_cache::{self, SendOpenIds},
        remote_image::ImageBytes,
    },
    error::{ActionError, UnsupportedKind},
    store::IdentityKind,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_ob11::{AtTarget, EventKind, Media, Message, Node, Segment};
use qbridge_qq::Peer;

/// 在发送和缓存之前丢弃自定义节点的作者字段。
pub(super) fn discard_authors(node: &mut Node) {
    if let Node::Custom {
        user_id,
        nickname,
        content,
        ..
    } = node
    {
        *user_id = None;
        *nickname = None;
        for segment in &mut content.0 {
            if let Segment::Node(child) = segment {
                discard_authors(child);
            }
        }
    }
}

/// 按节点顺序渲染合并转发正文。
pub async fn render(bridge: &Bridge, nodes: &[Node], now: i64) -> Result<String, ActionError> {
    render_nodes(bridge, nodes, now, None).await
}

pub(super) async fn render_for_send(
    bridge: &Bridge,
    peer: &Peer,
    nodes: &[Node],
    openids: &SendOpenIds,
    now: i64,
) -> Result<String, ActionError> {
    let bot_id = bridge.state.bot_id().await;
    let source = MentionSource {
        peer,
        targets: MentionTargets::Outbound {
            openids,
            bot_id: bot_id.as_deref(),
        },
    };
    render_nodes(bridge, nodes, now, Some(source)).await
}

async fn render_nodes(
    bridge: &Bridge,
    nodes: &[Node],
    now: i64,
    mut source: Option<MentionSource<'_>>,
) -> Result<String, ActionError> {
    if nodes.is_empty() {
        return Err(ActionError::BadParam(
            "forward messages must contain at least one node".into(),
        ));
    }
    let mut renderer = Renderer {
        bridge,
        now,
        remote_images: Default::default(),
    };
    let mut output = String::new();
    for node in nodes {
        let rendered = renderer.render_node(node, false, source.as_mut()).await?;
        push_block(&mut output, rendered);
    }
    if output.is_empty() {
        return Err(ActionError::BadParam(
            "forward message content must not be empty".into(),
        ));
    }
    Ok(output)
}

async fn upload_local_image(
    bridge: &Bridge,
    file: &str,
) -> Result<markdown_image::MarkdownImage, ActionError> {
    if let Some(encoded) = file.strip_prefix("base64://") {
        let data = STANDARD.decode(encoded).map_err(|error| {
            ActionError::BadParam(format!("invalid forward image base64: {error}"))
        })?;
        let image = ImageBytes::new(data.into());
        markdown_image::upload(bridge, &image, image.file_name).await
    } else {
        let path = if let Some(rest) = file.strip_prefix("file://") {
            std::path::PathBuf::from(percent_decode(rest))
        } else {
            std::path::PathBuf::from(file)
        };
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("forward.png")
            .to_owned();
        markdown_image::upload_file(bridge, &path, &file_name).await
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            output.push(byte);
            index += 3;
            continue;
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

struct Renderer<'a> {
    bridge: &'a Bridge,
    now: i64,
    remote_images: markdown_image::RemoteImages,
}

struct MentionSource<'a> {
    peer: &'a Peer,
    targets: MentionTargets<'a>,
}

enum MentionTargets<'a> {
    Outbound {
        openids: &'a SendOpenIds,
        bot_id: Option<&'a str>,
    },
    Cached(std::slice::Iter<'a, Option<String>>),
}

impl<'a> MentionSource<'a> {
    fn openid(&mut self, user_id: i64, self_id: i64) -> Option<&'a str> {
        match &mut self.targets {
            MentionTargets::Outbound { bot_id, .. } if user_id == self_id => *bot_id,
            MentionTargets::Outbound { openids, .. } => openids
                .get(&(IdentityKind::User, user_id))
                .map(String::as_str),
            MentionTargets::Cached(openids) => openids.next().and_then(Option::as_deref),
        }
    }
}

fn push_block(output: &mut String, block: String) {
    if block.is_empty() {
        return;
    }
    if output.is_empty() {
        *output = block;
        return;
    }
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str("\n-----\n\n");
    output.push_str(&block);
}

fn flush_inline_text(block: &mut String, text: &mut String, after_placeholder: &mut bool) {
    if std::mem::take(after_placeholder) {
        push_text(block, "\n");
    }
    push_text(block, text);
    text.clear();
}

impl Renderer<'_> {
    async fn render_node(
        &mut self,
        node: &Node,
        from_cache: bool,
        source: Option<&mut MentionSource<'_>>,
    ) -> Result<String, ActionError> {
        match node {
            Node::Custom { content, .. } => self.render_message(content, from_cache, source).await,
            Node::Reference(id) => {
                let cached = message_cache::read(self.bridge, *id, self.now).await?;
                let EventKind::Message(message) = cached.event.kind else {
                    unreachable!()
                };
                let mut source = MentionSource {
                    peer: &cached.peer,
                    targets: MentionTargets::Cached(cached.mention_openids.iter()),
                };
                self.render_message(&message.message, true, Some(&mut source))
                    .await
            }
        }
    }

    async fn render_message(
        &mut self,
        message: &Message,
        from_cache: bool,
        mut source: Option<&mut MentionSource<'_>>,
    ) -> Result<String, ActionError> {
        let mut output = String::new();
        let mut block = String::new();
        let mut pending_text = String::new();
        // 图片占位只在同一正文块还有内容时补换行。
        let mut after_placeholder = false;
        let mut skipped_reply = false;
        for segment in &message.0 {
            match segment {
                Segment::Reply(_) => skipped_reply = true,
                Segment::Text(text) => pending_text.push_str(text),
                Segment::Node(node) => {
                    let rendered =
                        Box::pin(self.render_node(node, from_cache, source.as_deref_mut())).await?;
                    if rendered.is_empty() {
                        skipped_reply = true;
                        continue;
                    }
                    if !pending_text.is_empty() {
                        flush_inline_text(&mut block, &mut pending_text, &mut after_placeholder);
                    }
                    push_block(&mut output, std::mem::take(&mut block));
                    push_block(&mut output, rendered);
                    after_placeholder = false;
                }
                Segment::At(AtTarget::All) => {
                    flush_inline_text(&mut block, &mut pending_text, &mut after_placeholder);
                    block.push_str("@全体成员");
                }
                Segment::At(AtTarget::User(user_id)) => {
                    flush_inline_text(&mut block, &mut pending_text, &mut after_placeholder);
                    let name = if let Some(source) = source.as_deref_mut()
                        && let Some(openid) = source.openid(*user_id, self.bridge.self_id)
                    {
                        self.bridge
                            .store
                            .forward_mention_name(source.peer, openid)
                            .await?
                    } else {
                        None
                    };
                    block.push('@');
                    push_escaped(&mut block, &name.unwrap_or_else(|| user_id.to_string()));
                }
                Segment::Image(media) => {
                    flush_inline_text(&mut block, &mut pending_text, &mut after_placeholder);
                    if !block.is_empty() && !block.ends_with('\n') {
                        block.push('\n');
                    }
                    match self.render_image(media, from_cache).await {
                        Ok(rendered) => {
                            block.push_str(&rendered);
                            block.push('\n');
                        }
                        Err(error) => {
                            let url = media.url.as_deref().unwrap_or(&media.file);
                            markdown_image::log_replacement(error, "forward", url)?;
                            markdown_image::push_placeholder(&mut block, false);
                            after_placeholder = true;
                        }
                    }
                }
                Segment::Other { .. }
                | Segment::Face(_)
                | Segment::Record(_)
                | Segment::Video(_)
                | Segment::File(_) => {
                    return Err(ActionError::Unsupported(UnsupportedKind::Segment));
                }
            }
        }
        if !pending_text.is_empty() {
            flush_inline_text(&mut block, &mut pending_text, &mut after_placeholder);
        }
        push_block(&mut output, block);
        if output.is_empty() && !skipped_reply {
            return Err(ActionError::BadParam(
                "forward node content must not be empty".into(),
            ));
        }
        Ok(output)
    }

    async fn render_image(
        &mut self,
        media: &Media,
        from_cache: bool,
    ) -> Result<String, ActionError> {
        let url = media.url.as_deref().unwrap_or(&media.file);
        if super::remote_image::is_http_url(url) {
            let image = self.remote_images.get(self.bridge, url).await?;
            return Ok(markdown_image::render(&image.url, image.dimensions));
        }
        if url.starts_with("qqbot-media://") {
            let dimension = |key: &str| u32::try_from(media.extra.get(key)?.as_u64()?).ok();
            return Ok(markdown_image::render(
                url,
                dimension("width").zip(dimension("height")),
            ));
        }
        // 缓存中的附件标识可能来自对端，只允许显式提交的节点读取本地文件。
        if from_cache || media.url.is_some() {
            return Err(ActionError::Unsupported(UnsupportedKind::ForwardMedia));
        }
        let image = upload_local_image(self.bridge, &media.file).await?;
        Ok(markdown_image::render(&image.url, image.dimensions))
    }
}
