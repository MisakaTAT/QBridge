//! 将 OB11 的普通文本嵌入 QQ Markdown 正文。

use linkify::{LinkFinder, LinkKind};
use std::borrow::Cow;

mod content;
pub(super) use content::resolve_images;

const TEXT_SPECIALS: &str = "\\`*_{}[]()#+-.!|~";

pub(super) fn escape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    push_escaped(&mut result, text, TEXT_SPECIALS);
    result
}

fn push_escaped(result: &mut String, text: &str, specials: &str) {
    for character in text.chars() {
        match character {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '\r' => {}
            character if character.is_control() && character != '\n' && character != '\t' => {}
            character => {
                if specials.contains(character) {
                    result.push('\\');
                }
                result.push(character);
            }
        }
    }
}

pub(super) fn push_forward_text(output: &mut String, text: &str) {
    if !text.contains("://") {
        push_escaped(output, text, TEXT_SPECIALS);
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
            push_escaped(output, &part[end..link.start()], TEXT_SPECIALS);
            output.push('[');
            push_escaped(output, url, "\\`*_[]~");
            output.push_str("](");
            output.push_str(&link_destination(url));
            output.push(')');
            end = link.end();
        }
        push_escaped(output, &part[end..], TEXT_SPECIALS);
    }
}

pub(super) fn link_destination(url: &str) -> String {
    url.replace('\\', "%5C")
        .replace('(', "%28")
        .replace(')', "%29")
}
