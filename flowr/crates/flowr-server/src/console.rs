//! The A3T console, served by FlowR itself (`A3T_CONSOLE_DIR`, the static build of
//! `a3t/ui`). One origin for the console and the API, so a single container on
//! localhost is all A3T needs.
//!
//! The console's pages and the API share paths (`/agents` is a page and an API
//! route), so they are told apart the way a browser asks: a page load sends
//! `Accept: text/html`, the console's own calls never do. A file of the build is
//! served as it is; a page load anywhere else gets `index.html` (the console
//! routes in the browser), except under the paths the server itself answers in a
//! browser (sign-in redirects, OAuth, webhooks, health, live streams).

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// First path segments the server answers even in a browser.
const SERVER_PAGES: &[&str] = &[
    "auth", "oauth", "authorize", "token", "register", ".well-known", "webhook", "health",
    "metrics", "sse", "message", "mcp", "events", "ui", "scim", "inputs", "edition",
];

fn dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = PathBuf::from(std::env::var("A3T_CONSOLE_DIR").ok().filter(|d| !d.is_empty())?);
        if d.join("index.html").is_file() {
            tracing::info!(dir = %d.display(), "console served at /");
            Some(d)
        } else {
            tracing::warn!(dir = %d.display(), "A3T_CONSOLE_DIR has no index.html; the console is not served");
            None
        }
    })
    .as_deref()
}

/// Whether the console is served (A3T_CONSOLE_DIR set and built).
pub fn enabled() -> bool {
    dir().is_some()
}

fn content_type(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The file under `root` that `path` names, if it is one (no `..`, no escape).
fn file_for(root: &Path, path: &str) -> Option<PathBuf> {
    let rel = Path::new(path.trim_start_matches('/'));
    if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let p = root.join(rel);
    p.is_file().then_some(p)
}

/// A page load (not one of the console's own API calls).
fn wants_page(req: &Request) -> bool {
    let first = req.uri().path().trim_start_matches('/').split('/').next().unwrap_or("");
    if SERVER_PAGES.contains(&first) {
        return false;
    }
    req.headers().get(header::ACCEPT).and_then(|a| a.to_str().ok()).is_some_and(|a| a.contains("text/html"))
}

async fn send(p: &Path, cache: bool) -> Response {
    match tokio::fs::read(p).await {
        Ok(bytes) => {
            let mut r = Response::new(Body::from(bytes));
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(p)));
            // Built assets carry a hash in their name; index.html must not be kept.
            let cc = if cache { "public, max-age=31536000, immutable" } else { "no-cache" };
            r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
            r
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Middleware: the console's files and pages; everything else goes on to the API.
pub async fn serve(req: Request, next: Next) -> Response {
    let Some(root) = dir() else { return next.run(req).await };
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if let Some(f) = file_for(root, &path) {
        return send(&f, path.starts_with("/_app/immutable/")).await;
    }
    if path == "/" || wants_page(&req) {
        return send(&root.join("index.html"), false).await;
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_inside_the_build() {
        let d = std::env::temp_dir().join(format!("a3t-console-{}", std::process::id()));
        std::fs::create_dir_all(d.join("_app")).unwrap();
        std::fs::write(d.join("_app/x.js"), "1").unwrap();
        assert!(file_for(&d, "/_app/x.js").is_some());
        assert!(file_for(&d, "/_app/../_app/x.js").is_none(), "no ..");
        assert!(file_for(&d, "/").is_none());
        assert!(file_for(&d, "/agents").is_none());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn page_loads_and_api_calls() {
        let page = |path: &str, accept: &str| {
            let r = Request::builder().uri(path).header(header::ACCEPT, accept).body(Body::empty()).unwrap();
            wants_page(&r)
        };
        assert!(page("/agents", "text/html,application/xhtml+xml"));
        assert!(!page("/agents", "application/json"), "the console's own call");
        assert!(!page("/agents", "*/*"));
        assert!(!page("/auth/account", "text/html"), "the server's own page");
        assert!(!page("/sse", "text/html"));
    }
}
