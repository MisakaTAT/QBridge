//! 将 OB11 的普通文本嵌入 QQ Markdown 正文。

use linkify::{LinkFinder, LinkKind};
use std::{borrow::Cow, fmt::Write};

mod content;
pub(super) use content::{material_urls, resolve_images};

const TEXT_SPECIALS: &str = "\\`*_{}[]()#+-.!|~=$";

#[derive(Default)]
pub(super) struct Body {
    content: String,
    // 等下一个有正文输出的段出现，再判断是否需要在图片后补换行
    after_image: bool,
}

impl Body {
    pub(super) fn push_text(&mut self, text: &str) {
        if self.after_image {
            let Some(first) = text
                .chars()
                .find(|&character| !is_ignored_control(character))
            else {
                return;
            };
            if matches!(first, '\r' | '\n') {
                self.after_image = false;
            }
        }
        push_text(self.start_inline(), text);
    }

    pub(super) fn start_inline(&mut self) -> &mut String {
        if std::mem::take(&mut self.after_image) {
            self.content.push('\n');
        }
        &mut self.content
    }

    pub(super) fn start_image(&mut self) -> &mut String {
        if !self.content.is_empty() && !self.content.ends_with('\n') {
            self.content.push('\n');
        }
        self.after_image = true;
        &mut self.content
    }

    pub(super) fn into_content(self) -> String {
        self.content
    }
}

fn is_ignored_control(character: char) -> bool {
    character.is_control() && !matches!(character, '\r' | '\n' | '\t')
}

pub(super) fn push_text(output: &mut String, text: &str) {
    if !text.contains("://") {
        push_escaped(output, text);
        return;
    }

    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    let is_boundary = |character: char| !character.is_ascii_graphic();
    let mut offset = 0;
    let mut rendered_end = 0;
    for part in text.split_inclusive(is_boundary) {
        let part_start = offset;
        offset += part.len();
        let ascii = part.trim_end_matches(is_boundary);
        if !ascii.contains("://") {
            continue;
        }
        // 扫描时将 # 当成查询串起点，以识别紧跟域名的片段。输出使用原文字节范围。
        let scan = if ascii.contains('#') {
            Cow::Owned(ascii.replace('#', "?"))
        } else {
            Cow::Borrowed(ascii)
        };
        for link in finder.links(&scan) {
            let start = part_start + link.start();
            let end = part_start + link.end();
            let url = &text[start..end];
            let (scheme, _) = url.split_once(':').unwrap_or_default();
            if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                continue;
            }
            push_escaped(output, &text[rendered_end..start]);
            output.push('[');
            push_escaped(output, url);
            output.push_str("](");
            output.push_str(&link_destination(url));
            output.push(')');
            rendered_end = end;
        }
    }
    push_escaped(output, &text[rendered_end..]);
}

pub(super) fn push_escaped(output: &mut String, text: &str) {
    let mut line_start = output.is_empty() || output.ends_with('\n');
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' if characters.peek() == Some(&'\n') => continue,
            '\n' | '\r' => {
                if output.is_empty() || output.ends_with('\n') {
                    output.push('\u{200B}');
                }
                output.push_str("  \n");
                line_start = true;
                continue;
            }
            '\t' => {
                output.push_str("&nbsp;&nbsp;&nbsp;&nbsp;");
                continue;
            }
            ' ' if line_start || ends_with_entity(output) => {
                output.push_str("&nbsp;");
                continue;
            }
            character if is_ignored_control(character) => continue,
            character
                if character.is_ascii_punctuation()
                    && ("&<>".contains(character) || TEXT_SPECIALS.contains(character)) =>
            {
                if output.ends_with(' ') {
                    output.pop();
                    output.push_str("&nbsp;");
                }
                match character {
                    '&' => output.push_str("&amp;"),
                    '<' => output.push_str("&lt;"),
                    '>' => output.push_str("&gt;"),
                    character => write!(output, "&#{};", u32::from(character)).unwrap(),
                }
            }
            character => output.push(character),
        }
        line_start = false;
    }
}

fn ends_with_entity(output: &str) -> bool {
    output.ends_with(';')
        && (matches!(
            output.as_bytes(),
            [.., b'&', b'#', b'0'..=b'9', b'0'..=b'9', b';']
                | [.., b'&', b'#', b'1', b'0'..=b'9', b'0'..=b'9', b';']
        ) || ["&amp;", "&lt;", "&gt;", "&nbsp;"]
            .iter()
            .any(|entity| output.ends_with(entity)))
}

pub(super) fn link_destination(url: &str) -> String {
    url.replace('\\', "%5C")
        .replace('(', "%28")
        .replace(')', "%29")
}
