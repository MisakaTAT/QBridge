use super::{parser_source, remote_images};

#[test]
fn preserves_the_source_of_multiline_and_empty_image_labels() {
    let content = "![\n logo \n ](https://cdn.example/a) ![](https://cdn.example/b)";
    let images = remote_images(content);
    assert_eq!(&content[images[0].alt.clone()], "\n logo \n ");
    assert_eq!(&content[images[1].alt.clone()], "");
}

#[test]
fn real_html_blocks_and_qq_tag_attributes_are_opaque() {
    let content = "<pre>\n![demo](https://cdn.example/code)\n</pre>\n\n<qqbot-custom value=\"![attribute](https://cdn.example/attr)\" />\n![image](https://cdn.example/show)";
    let scan = parser_source(content);
    let images = remote_images(&scan);
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].url.as_ref(), "https://cdn.example/show");
}
