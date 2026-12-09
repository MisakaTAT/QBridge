//! Web 管理面板内嵌静态资源与内容哈希缓存版本控制。

use axum::{
    extract::Query,
    http::header,
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::sync::LazyLock;

const INDEX_HTML: &str = include_str!("index.html");
const APP_CSS: &str = include_str!("app.css");
const APP_JS: &str = include_str!("app.js");

static CSS_VERSION: LazyLock<String> = LazyLock::new(|| format!("{:x}", Sha1::digest(APP_CSS)));
static JS_VERSION: LazyLock<String> = LazyLock::new(|| format!("{:x}", Sha1::digest(APP_JS)));
static VERSIONED_INDEX: LazyLock<String> = LazyLock::new(|| {
    INDEX_HTML
        .replace(
            "/assets/app.css",
            &format!("/assets/app.css?v={}", *CSS_VERSION),
        )
        .replace(
            "/assets/app.js",
            &format!("/assets/app.js?v={}", *JS_VERSION),
        )
});

pub(super) async fn index() -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(VERSIONED_INDEX.as_str()),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(super) struct AssetQuery {
    v: Option<String>,
}

impl AssetQuery {
    fn cache_control(&self, version: &str) -> &'static str {
        if self.v.as_deref() == Some(version) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }
    }
}

pub(super) async fn app_css_asset(Query(query): Query<AssetQuery>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, query.cache_control(&CSS_VERSION)),
        ],
        APP_CSS,
    )
        .into_response()
}

pub(super) async fn app_js_asset(Query(query): Query<AssetQuery>) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, query.cache_control(&JS_VERSION)),
        ],
        APP_JS,
    )
        .into_response()
}
