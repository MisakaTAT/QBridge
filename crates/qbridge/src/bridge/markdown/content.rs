//! 在原始 QQ Markdown 中只替换 HTTP(S) 图片，保留其他标记和文本。

use super::link_destination;
use crate::{
    bridge::{Bridge, markdown_image, remote_image::is_http_url},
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

fn remote_images(content: &str) -> Vec<Image<'_>> {
    let mut images = Vec::new();
    let mut events = Parser::new(content).into_offset_iter();
    while let Some((event, range)) = events.next() {
        let Event::Start(Tag::Image {
            dest_url, title, ..
        }) = event
        else {
            continue;
        };
        // 子事件给出原文中替代文本的范围，含转义、强调和嵌套的方括号。
        let alt_start = range.start + 2;
        let mut alt_end = alt_start;
        for (child, span) in events.by_ref() {
            if child == Event::End(TagEnd::Image) && span == range {
                break;
            }
            alt_end = alt_end.max(span.end);
        }
        if is_http_url(&dest_url) {
            // 解析器可以省略换行后的缩进，原文一直保留到闭合方括号。
            let Some(offset) = content[alt_end..range.end].find(']') else {
                continue;
            };
            images.push(Image {
                range,
                alt: alt_start..alt_end + offset,
                url: dest_url,
                title,
            });
        }
    }
    images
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
    let images = remote_images(&scan);
    if images.is_empty() {
        return Ok(content);
    }

    let mut uploaded = markdown_image::RemoteImages::default();
    let mut output = String::with_capacity(content.len());
    let mut end = 0;
    for image in images {
        let media = uploaded.get(bridge, &image.url).await?;
        output.push_str(&content[end..image.range.start]);
        output.push_str("![");
        let alt = &content[image.alt];
        if let Some((width, height)) = media.dimensions {
            let alt = strip_dimension(alt)
                .and_then(strip_dimension)
                .unwrap_or(alt);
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
        end = image.range.end;
    }
    output.push_str(&content[end..]);
    Ok(output)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
