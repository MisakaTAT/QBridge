//! 将 OB11 的普通文本嵌入 QQ Markdown 正文。

pub(super) fn escape(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        match character {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '\r' => {}
            character if character.is_control() && character != '\n' && character != '\t' => {}
            character => {
                if "\\`*_{}[]()#+-.!|~".contains(character) {
                    result.push('\\');
                }
                result.push(character);
            }
        }
    }
    result
}
