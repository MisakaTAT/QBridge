//! 将 OB11 的普通文本嵌入 QQ Markdown 正文。

use linkify::{LinkFinder, LinkKind};
use std::{borrow::Cow, fmt::Write};

mod content;
pub(super) use content::resolve_images;

const TEXT_SPECIALS: &str = "\\`*_{}[]()#+-.!|~=";

pub(super) fn push_text(output: &mut String, text: &str) {
    push_escaped(output, text, TEXT_SPECIALS);
}

fn push_escaped(output: &mut String, text: &str, specials: &str) {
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
            character if character.is_control() => continue,
            character
                if character.is_ascii_punctuation()
                    && ("&<>".contains(character) || specials.contains(character)) =>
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

pub(super) fn push_forward_text(output: &mut String, text: &str) {
    if !text.contains("://") {
        push_text(output, text);
        return;
    }

    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url]);
    // 中文句读是正文边界；其余 Unicode 字符仍可出现在域名和路径中。
    const PUNCTUATION: &[char] = &[
        '。', '，', '、', '；', '：', '！', '？', '（', '）', '【', '】', '「', '」', '《', '》',
        '“', '”', '‘', '’',
    ];
    for part in text.split_inclusive(PUNCTUATION) {
        let sentence = part.trim_end_matches(PUNCTUATION);
        // linkify 能识别紧跟域名的查询串，但会漏掉同一位置的片段。只替换扫描文本，保留原始字节偏移和网址。
        let scan = if sentence.contains('#') {
            Cow::Owned(sentence.replace('#', "?"))
        } else {
            Cow::Borrowed(sentence)
        };
        let mut end = 0;
        for link in finder.links(&scan) {
            let url = &sentence[link.start()..link.end()];
            let (scheme, _) = url.split_once(':').unwrap_or_default();
            if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                continue;
            }
            push_text(output, &part[end..link.start()]);
            output.push('[');
            push_escaped(output, url, "\\`*_[]~");
            output.push_str("](");
            output.push_str(&link_destination(url));
            output.push(')');
            end = link.end();
        }
        push_text(output, &part[end..]);
    }
}

pub(super) fn link_destination(url: &str) -> String {
    url.replace('\\', "%5C")
        .replace('(', "%28")
        .replace(')', "%29")
}
