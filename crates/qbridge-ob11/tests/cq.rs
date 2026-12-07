use qbridge_ob11::message::{escape_param, escape_text, unescape_param, unescape_text};

#[test]
fn text_escaping_round_trips() {
    let text = "a&b[c]d,e";
    assert_eq!(escape_text(text), "a&amp;b&#91;c&#93;d,e");
    assert_eq!(unescape_text(&escape_text(text)), text);
}

#[test]
fn param_escaping_also_escapes_commas() {
    let value = "a&b[c]d,e";
    assert_eq!(escape_param(value), "a&amp;b&#91;c&#93;d&#44;e");
    assert_eq!(unescape_param(&escape_param(value)), value);
}

#[test]
fn ampersand_is_unescaped_last() {
    assert_eq!(unescape_text("&amp;#91;"), "&#91;");
    assert_eq!(unescape_param("&amp;#44;"), "&#44;");
}

#[test]
fn malformed_cq_prefix_does_not_swallow_following_valid_cq_code() {
    use qbridge_ob11::message::{AtTarget, Message, Segment};

    let parsed = Message::from_cq("[CQ:not a tag [CQ:at,qq=123]").unwrap();
    assert_eq!(
        parsed.0,
        vec![
            Segment::Text("[CQ:not a tag ".into()),
            Segment::At(AtTarget::User(123)),
        ]
    );

    let unescaped_bracket = Message::from_cq("[CQ:text,foo=bar[CQ:at,qq=123]").unwrap();
    assert_eq!(
        unescaped_bracket.0,
        vec![
            Segment::Text("[CQ:text,foo=bar".into()),
            Segment::At(AtTarget::User(123)),
        ]
    );
}
