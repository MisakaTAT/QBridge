//! 合并转发：把 OB11 node 消息渲染为一条 QQ 自定义 Markdown。

use crate::{
    bridge::{Bridge, markdown::push_text, markdown_image, remote_image::ImageBytes},
    error::{ActionError, NotFoundKind, UnsupportedKind},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_ob11::{Media, Message, Node, Segment};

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
    if nodes.is_empty() {
        return Err(ActionError::BadParam(
            "forward messages must contain at least one node".into(),
        ));
    }
    let mut renderer = Renderer {
        bridge,
        now,
        output: String::new(),
        remote_images: Default::default(),
    };
    for node in nodes {
        renderer.render_node(node, false).await?;
    }
    Ok(renderer.output)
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
    output: String,
    remote_images: markdown_image::RemoteImages,
}

impl Renderer<'_> {
    fn push_block(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.output.is_empty() {
            if !self.output.ends_with('\n') {
                self.output.push('\n');
            }
            self.output.push_str("\n-----\n\n");
        }
        self.output.push_str(text);
    }

    async fn render_node(&mut self, node: &Node, from_cache: bool) -> Result<(), ActionError> {
        match node {
            Node::Custom { content, .. } => self.render_message(content, from_cache).await,
            Node::Reference(id) => {
                let mut event = self
                    .bridge
                    .store
                    .message(*id, self.now)
                    .await?
                    .ok_or(ActionError::NotFound(NotFoundKind::MessageNotCached))?;
                let message = event.get_mut("message").ok_or_else(|| {
                    ActionError::BadParam("cached forward node has no message".into())
                })?;
                let content = Message::from_value(message.take(), false)
                    .map_err(|error| ActionError::BadParam(error.to_string()))?;
                self.render_message(&content, true).await
            }
        }
    }

    async fn render_message(
        &mut self,
        message: &Message,
        from_cache: bool,
    ) -> Result<(), ActionError> {
        let before = self.output.len();
        let mut block = String::new();
        let mut pending_text = String::new();
        for (index, segment) in message.0.iter().enumerate() {
            match segment {
                Segment::Node(node) => {
                    self.push_block(&block);
                    block.clear();
                    Box::pin(self.render_node(node, from_cache)).await?;
                }
                Segment::Text(text) => {
                    pending_text.push_str(text);
                    if !matches!(message.0.get(index + 1), Some(Segment::Text(_))) {
                        push_text(&mut block, &pending_text);
                        pending_text.clear();
                    }
                }
                Segment::Image(media) => {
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
                            let following = message.0[index + 1..]
                                .iter()
                                .take_while(|part| !matches!(part, Segment::Node(_)))
                                .any(
                                    |part| !matches!(part, Segment::Text(text) if text.is_empty()),
                                );
                            markdown_image::push_placeholder(&mut block, following);
                        }
                    }
                }
                Segment::Other { .. }
                | Segment::At(_)
                | Segment::Reply(_)
                | Segment::Face(_)
                | Segment::Record(_)
                | Segment::Video(_)
                | Segment::File(_) => {
                    return Err(ActionError::Unsupported(UnsupportedKind::Segment));
                }
            }
        }
        self.push_block(&block);
        if self.output.len() == before {
            return Err(ActionError::BadParam(
                "forward node content must not be empty".into(),
            ));
        }
        Ok(())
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
