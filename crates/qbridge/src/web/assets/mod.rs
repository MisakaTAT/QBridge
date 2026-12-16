//! Web 管理面板内嵌静态资源与内容哈希缓存版本控制。

use axum::{
    extract::{Path, Query},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::sync::LazyLock;

const INDEX_HTML: &str = include_str!("index.html");
const APP_CSS: &str = concat!(
    include_str!("styles/tailwind.css"),
    "\n",
    include_str!("styles/panel.css")
);

struct Script {
    body: String,
    version: String,
}

impl Script {
    fn new(body: impl Into<String>) -> Self {
        let body = body.into();
        let version = format!("{:x}", Sha1::digest(&body));
        Self { body, version }
    }

    fn with_imports(body: &str, imports: &[(&str, &Self)]) -> Self {
        let mut body = body.to_owned();
        for (path, source) in imports {
            body = body.replace(
                &format!("\"./{path}\""),
                &format!("\"./{path}?v={}\"", source.version),
            );
        }
        Self::new(body)
    }
}

static CSS_VERSION: LazyLock<String> = LazyLock::new(|| format!("{:x}", Sha1::digest(APP_CSS)));
static SCRIPTS: LazyLock<[(&str, Script); 6]> = LazyLock::new(|| {
    let api = Script::new(include_str!("scripts/api.js"));
    let secret = Script::new(include_str!("scripts/secret.js"));
    let config = Script::with_imports(
        include_str!("scripts/config.js"),
        &[("api.js", &api), ("secret.js", &secret)],
    );
    let logs = Script::with_imports(include_str!("scripts/logs.js"), &[("api.js", &api)]);
    let mappings = Script::with_imports(include_str!("scripts/mappings.js"), &[("api.js", &api)]);
    let app = Script::with_imports(
        include_str!("scripts/app.js"),
        &[
            ("api.js", &api),
            ("config.js", &config),
            ("logs.js", &logs),
            ("mappings.js", &mappings),
            ("secret.js", &secret),
        ],
    );
    [
        ("app.js", app),
        ("api.js", api),
        ("config.js", config),
        ("logs.js", logs),
        ("mappings.js", mappings),
        ("secret.js", secret),
    ]
});
static VERSIONED_INDEX: LazyLock<String> = LazyLock::new(|| {
    INDEX_HTML
        .replace(
            "/assets/app.css",
            &format!("/assets/app.css?v={}", *CSS_VERSION),
        )
        .replace(
            "/assets/app.js",
            &format!("/assets/app.js?v={}", SCRIPTS[0].1.version),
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

pub(super) async fn script_asset(
    Path(name): Path<String>,
    Query(query): Query<AssetQuery>,
) -> Response {
    let Some((_, script)) = SCRIPTS.iter().find(|(file, _)| *file == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, query.cache_control(&script.version)),
        ],
        script.body.as_str(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_all_local_module_imports_with_matching_content_hashes() {
        let lookup = |name: &str| {
            SCRIPTS
                .iter()
                .find(|(file, _)| *file == name)
                .map(|(_, script)| script)
                .unwrap_or_else(|| panic!("missing script {name}"))
        };

        for (file, script) in SCRIPTS.iter() {
            assert_eq!(
                script.version,
                format!("{:x}", Sha1::digest(&script.body)),
                "{file} version hash mismatch"
            );
            for part in script.body.split('"').skip(1).step_by(2) {
                let Some(rest) = part.strip_prefix("./") else {
                    continue;
                };
                if !rest.contains(".js") {
                    continue;
                }
                let (target, version) = rest
                    .split_once("?v=")
                    .unwrap_or_else(|| panic!("{file} has unversioned import {part}"));
                assert_eq!(
                    version,
                    lookup(target).version,
                    "{file} import {part} has stale version hash"
                );
            }
        }
    }
}
