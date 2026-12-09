//! 合并转发：把 OB11 node 消息渲染为一条 QQ 自定义 Markdown。

use crate::{
    bridge::{
        Bridge, face,
        markdown::{self, push_escaped},
        media::{ImageBytes, markdown_image},
        message_cache::{self, SendOpenIds},
    },
    error::{ActionError, UnsupportedKind},
    store::IdentityKind,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_ob11::{AtTarget, EventKind, Media, Message, Node, Segment};
use qbridge_qq::Peer;

/// 按节点顺序渲染合并转发正文。
pub async fn render(bridge: &Bridge, nodes: &[Node], now: i64) -> Result<String, ActionError> {
    let mut message = Message(nodes.iter().cloned().map(Segment::Node).collect());
    let (content, _) = render_nodes(bridge, &mut message, now, None).await?;
    Ok(content)
}

pub(super) async fn render_for_send(
    bridge: &Bridge,
    peer: &Peer,
    message: &mut Message,
    openids: &SendOpenIds,
    now: i64,
) -> Result<(String, usize), ActionError> {
    let bot_id = bridge.state.bot_id().await;
    let source = MentionSource {
        peer,
        targets: MentionTargets::Outbound {
            openids,
            bot_id: bot_id.as_deref(),
        },
    };
    render_nodes(bridge, message, now, Some(source)).await
}

async fn render_nodes(
    bridge: &Bridge,
    message: &mut Message,
    now: i64,
    mut source: Option<MentionSource<'_>>,
) -> Result<(String, usize), ActionError> {
    if message.0.is_empty() {
        return Err(ActionError::BadParam(
            "forward messages must contain at least one node".into(),
        ));
    }
    let mut renderer = Renderer {
        bridge,
        now,
        remote_images: Default::default(),
        dropped_faces: 0,
    };
    let mut output = String::new();
    for mut segment in std::mem::take(&mut message.0) {
        if let Segment::Node(node) = &mut segment {
            let rendered = renderer.render_node(node, false, source.as_mut()).await?;
            if rendered.is_empty() {
                continue;
            }
            push_block(&mut output, rendered);
        }
        message.0.push(segment);
    }
    if output.is_empty() {
        if renderer.dropped_faces != 0 {
            return Err(ActionError::Unsupported(UnsupportedKind::Segment));
        }
        return Err(ActionError::BadParam(
            "forward message content must not be empty".into(),
        ));
    }
    Ok((output, renderer.dropped_faces))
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
    } else if file.starts_with("file://") {
        let path = super::send::parse_file_uri(file)?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("forward.png")
            .to_owned();
        markdown_image::upload_file(bridge, &path, &file_name).await
    } else {
        Err(ActionError::BadParam(
            "forward image must use HTTP(S), qqbot-media://, base64:// or file://".into(),
        ))
    }
}

struct Renderer<'a> {
    bridge: &'a Bridge,
    now: i64,
    remote_images: markdown_image::RemoteImages,
    dropped_faces: usize,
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

fn flush_inline_text(block: &mut markdown::Body, text: &mut String) {
    block.push_text(text);
    text.clear();
}

impl Renderer<'_> {
    async fn render_node(
        &mut self,
        node: &mut Node,
        from_cache: bool,
        source: Option<&mut MentionSource<'_>>,
    ) -> Result<String, ActionError> {
        match node {
            Node::Custom {
                user_id,
                nickname,
                content,
                ..
            } => {
                // 在渲染和缓存之前丢弃自定义节点的作者字段
                *user_id = None;
                *nickname = None;
                self.render_message(content, from_cache, source).await
            }
            Node::Reference(id) => {
                let cached = message_cache::read(self.bridge, *id, self.now).await?;
                let EventKind::Message(mut message) = cached.event.kind else {
                    unreachable!()
                };
                let mut source = MentionSource {
                    peer: &cached.peer,
                    targets: MentionTargets::Cached(cached.mention_openids.iter()),
                };
                self.render_message(&mut message.message, true, Some(&mut source))
                    .await
            }
        }
    }

    async fn render_message(
        &mut self,
        message: &mut Message,
        from_cache: bool,
        mut source: Option<&mut MentionSource<'_>>,
    ) -> Result<String, ActionError> {
        let mut output = String::new();
        let mut block = markdown::Body::default();
        let mut pending_text = String::new();
        let dropped = face::replace_for_send(message);
        self.dropped_faces += dropped;
        let mut skipped_content = dropped != 0;
        for mut segment in std::mem::take(&mut message.0) {
            match &mut segment {
                Segment::Reply(_) => skipped_content = true,
                Segment::Text(text) => pending_text.push_str(text),
                Segment::Node(node) => {
                    let rendered =
                        Box::pin(self.render_node(node, from_cache, source.as_deref_mut())).await?;
                    if rendered.is_empty() {
                        skipped_content = true;
                        continue;
                    }
                    flush_inline_text(&mut block, &mut pending_text);
                    push_block(&mut output, std::mem::take(&mut block).into_content());
                    push_block(&mut output, rendered);
                }
                Segment::At(AtTarget::All) => {
                    flush_inline_text(&mut block, &mut pending_text);
                    block.start_inline().push_str("@全体成员");
                }
                Segment::At(AtTarget::User(user_id)) => {
                    flush_inline_text(&mut block, &mut pending_text);
                    let name = if let Some(source) = source.as_deref_mut()
                        && let Some(openid) = source.openid(*user_id, self.bridge.self_id)
                    {
                        self.bridge
                            .store
                            .profiles()
                            .forward_mention_name(source.peer, openid)
                            .await?
                    } else {
                        None
                    };
                    let text = block.start_inline();
                    text.push('@');
                    push_escaped(text, &name.unwrap_or_else(|| user_id.to_string()));
                }
                Segment::Image(media) => {
                    flush_inline_text(&mut block, &mut pending_text);
                    match self.render_image(media, from_cache).await {
                        Ok(rendered) => block.start_image().push_str(&rendered),
                        Err(error) => {
                            let url = media.url.as_deref().unwrap_or(&media.file);
                            markdown_image::log_replacement(error, "forward", url)?;
                            markdown_image::push_placeholder(block.start_image());
                        }
                    }
                }
                Segment::Other { .. }
                | Segment::Face { .. }
                | Segment::Record(_)
                | Segment::Video(_)
                | Segment::File(_) => {
                    return Err(ActionError::Unsupported(UnsupportedKind::Segment));
                }
            }
            message.0.push(segment);
        }
        flush_inline_text(&mut block, &mut pending_text);
        push_block(&mut output, block.into_content());
        if output.is_empty() && !skipped_content {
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
        if super::media::is_http_url(url) {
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
