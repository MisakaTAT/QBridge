//! 在原始 QQ Markdown 中只替换 HTTP(S) 图片，保留其他标记和文本。

use super::{link_destination, push_text};
use crate::{
    bridge::{
        Bridge,
        media::{is_http_url, markdown_image},
    },
    error::ActionError,
};
use pulldown_cmark::{CowStr, Event, Parser, Tag, TagEnd};
use std::{borrow::Cow, fmt::Write, ops::Range};

struct Image<'a> {
    range: Range<usize>,
    alt: Range<usize>,
    url: CowStr<'a>,
    title: CowStr<'a>,
}

// QQ 的独行标签仍是行内元素。让 CommonMark 按行内 HTML 解析它，使后续行继续参与解析。
// 替换前缀等长，所有事件的字节偏移仍可用于原文。
fn parser_source(content: &str) -> Cow<'_, str> {
    let mut scan = Cow::Borrowed(content);
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.starts_with("<qqbot-") && trimmed.trim_end().ends_with("/>") {
            let start = offset + line.len() - trimmed.len();
            scan.to_mut().replace_range(start..start + 2, "x<");
        }
        offset += line.len();
    }
    scan
}

#[derive(Default)]
struct ParsedImages<'a> {
    images: Vec<Image<'a>>,
    visible: Vec<usize>,
    inline_closures: Vec<Range<usize>>,
}

fn parse_images(content: &str) -> ParsedImages<'_> {
    let mut parsed = ParsedImages::default();
    let mut events = Parser::new(content).into_offset_iter();
    while let Some((event, range)) = events.next() {
        let Event::Start(Tag::Image {
            dest_url, title, ..
        }) = event
        else {
            match event {
                Event::Text(text) if !text.trim().is_empty() => parsed.visible.push(range.start),
                Event::Code(_)
                | Event::Html(_)
                | Event::InlineHtml(_)
                | Event::Rule
                | Event::FootnoteReference(_)
                | Event::TaskListMarker(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_) => parsed.visible.push(range.start),
                Event::End(
                    TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
                ) => {
                    parsed.inline_closures.push(range);
                }
                _ => {}
            }
            continue;
        };
        parsed.visible.push(range.start);
        // 子事件给出原文中替代文本的范围，含转义、强调和嵌套的方括号。
        let alt_start = range.start + 2;
        let mut alt_end = alt_start;
        for (child, span) in events.by_ref() {
            if child == Event::End(TagEnd::Image) && span == range {
                break;
            }
            alt_end = alt_end.max(span.end);
        }
        if is_http_url(&dest_url) || dest_url.starts_with("qqbot-media://") {
            // 解析器可以省略换行后的缩进，原文一直保留到闭合方括号。
            let Some(offset) = content[alt_end..range.end].find(']') else {
                continue;
            };
            parsed.images.push(Image {
                range,
                alt: alt_start..alt_end + offset,
                url: dest_url,
                title,
            });
        }
    }
    parsed
}

impl ParsedImages<'_> {
    fn placeholder_newline(&self, content: &str, image: &Range<usize>) -> Option<usize> {
        let next = *self
            .visible
            .get(self.visible.partition_point(|start| *start < image.end))?;
        // 在后文前插入换行时保留包裹图片的强调和链接标记
        let after_closures = self
            .inline_closures
            .iter()
            .filter(|range| range.start <= image.start && range.end <= next)
            .map(|range| range.end)
            .fold(image.end, usize::max);
        (!content[after_closures..next].contains(['\n', '\r'])).then_some(after_closures)
    }
}

pub(in crate::bridge) fn material_urls(content: &str) -> Vec<String> {
    if !content.contains("qqbot-media://") {
        return Vec::new();
    }
    let scan = parser_source(content);
    parse_images(&scan)
        .images
        .into_iter()
        .filter(|image| image.url.starts_with("qqbot-media://"))
        .map(|image| image.url.into_string())
        .collect()
}

fn strip_dimension(alt: &str) -> Option<&str> {
    let text = alt.trim_end();
    let (prefix, token) = text.rsplit_once(char::is_whitespace).unwrap_or(("", text));
    let pixels = token.strip_prefix('#')?.strip_suffix("px")?;
    (!pixels.is_empty() && pixels.bytes().all(|ch| ch.is_ascii_digit())).then(|| prefix.trim_end())
}

pub(in crate::bridge) async fn resolve_images(
    bridge: &Bridge,
    content: String,
) -> Result<String, ActionError> {
    if !content.contains("![") {
        return Ok(content);
    }
    let scan = parser_source(&content);
    let parsed = parse_images(&scan);
    let mut uploaded = markdown_image::RemoteImages::default();
    let mut output = String::with_capacity(content.len());
    let mut end = 0;
    for image in parsed.images.iter().filter(|image| is_http_url(&image.url)) {
        output.push_str(&content[end..image.range.start]);
        end = image.range.end;
        let media = match uploaded.get(bridge, &image.url).await {
            Ok(media) => media,
            Err(error) => {
                markdown_image::log_replacement(error, "markdown_content", &image.url)?;
                markdown_image::push_placeholder(&mut output);
                if let Some(at) = parsed.placeholder_newline(&content, &image.range) {
                    output.push_str(&content[end..at]);
                    push_text(&mut output, "\n");
                    end = at;
                }
                continue;
            }
        };
        output.push_str("![");
        let original_alt = &content[image.alt.clone()];
        let alt = strip_dimension(original_alt)
            .and_then(strip_dimension)
            .unwrap_or(original_alt);
        if let Some((width, height)) = media.dimensions {
            output.push_str(alt);
            if !alt.is_empty() && !alt.ends_with(char::is_whitespace) {
                output.push(' ');
            }
            write!(output, "#{width}px #{height}px").unwrap();
        } else {
            output.push_str(alt);
        }
        output.push_str("](");
        output.push_str(&link_destination(&media.url));
        if !image.title.is_empty() {
            output.push_str(" \"");
            output.push_str(
                &image
                    .title
                    .replace('&', "&amp;")
                    .replace('\\', "\\\\")
                    .replace('"', "\\\""),
            );
            output.push('"');
        }
        output.push(')');
    }
    output.push_str(&content[end..]);
    Ok(output)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
