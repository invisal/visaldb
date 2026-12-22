//! The files of the admin pages: `admin/dist`, in the binary with the feature `admin-ui`.
//!
//! The pages are one app, which finds out in the browser which of its pages a path is. So a
//! path that is not a file, such as `/databases/shop`, gets `index.html`. A path that looks like
//! a file and is not one gets nothing: HTML in place of a script only gives a strange error.

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};

#[cfg(feature = "admin-ui")]
static FILES: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/../admin/dist");

/// Without the feature, in place of the app.
#[cfg(not(feature = "admin-ui"))]
const NOT_BUILT: &str = "<!DOCTYPE html>
<html><head><meta charset=\"utf-8\"><title>VisalDB</title></head>
<body><h1>VisalDB</h1>
<p>This server was built without the admin pages. Build them with <code>pnpm build</code> in
<code>admin</code>, then the server with <code>cargo build --features admin-ui</code>.</p>
</body></html>
";

/// For any path that is not under `/api`.
pub async fn page(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if let Some(bytes) = file(path) {
        return answer(path, bytes);
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    if name.contains('.') {
        return StatusCode::NOT_FOUND.into_response();
    }
    match file("index.html") {
        Some(bytes) => answer("index.html", bytes),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(feature = "admin-ui")]
fn file(path: &str) -> Option<&'static [u8]> {
    // The directory itself is not a file.
    if path.is_empty() {
        return None;
    }
    FILES.get_file(path).map(include_dir::File::contents)
}

#[cfg(not(feature = "admin-ui"))]
fn file(path: &str) -> Option<&'static [u8]> {
    (path == "index.html").then_some(NOT_BUILT.as_bytes())
}

fn answer(path: &str, bytes: &'static [u8]) -> Response {
    let mut response = Body::from(bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind(path)));
    // Vite puts a hash of the contents in the names under assets, so they never change. The
    // others, index.html above all, must be asked for again, or a new server shows old pages.
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    response
}

fn kind(path: &str) -> &'static str {
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_sent_as_what_they_are() {
        assert_eq!(kind("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            kind("assets/index-BjweIXzZ.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(kind("assets/index-BjweIXzZ.css"), "text/css; charset=utf-8");
        assert_eq!(kind("assets/font.woff2"), "font/woff2");
        assert_eq!(kind("README"), "application/octet-stream");
    }
}
