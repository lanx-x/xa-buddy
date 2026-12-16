use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../xa-web/dist"]
struct WebAssets;

async fn web_asset(name: &str) -> Option<Vec<u8>> {
    // A cross-compiled debug build cannot read rust-embed's host source path.
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("XA_WEB_DIR") {
        let root = tokio::fs::canonicalize(dir).await.ok()?;
        let path = tokio::fs::canonicalize(root.join(name)).await.ok()?;
        if !path.starts_with(&root) {
            return None;
        }
        return tokio::fs::read(path).await.ok();
    }
    WebAssets::get(name).map(|file| file.data.into_owned())
}

pub async fn serve_spa(uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');

    // Do not serve SPA index.html for unknown API / internal / skill routes.
    if raw_path.starts_with("api/")
        || raw_path.starts_with("internal/")
        || raw_path.starts_with("skills/")
    {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "error": "not found" })),
        )
            .into_response();
    }

    let candidate = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    if let Some(file) = web_asset(candidate).await {
        return asset_response(candidate, file);
    }

    // Clean directory URLs (e.g. `/skill-dev-guide` -> `skill-dev-guide/index.html`)
    let dir_index = format!("{}/index.html", candidate.trim_end_matches('/'));
    if let Some(file) = web_asset(&dir_index).await {
        return asset_response(&dir_index, file);
    }

    // SPA client-side route fallback -> index.html
    if let Some(index) = web_asset("index.html").await {
        return asset_response("index.html", index);
    }

    (
        StatusCode::NOT_FOUND,
        "Web UI bundle not built yet (run `npm run build` in web/)",
    )
        .into_response()
}

fn asset_response(path: &str, bytes: Vec<u8>) -> Response {
    let mime = guess_mime(path);
    let mut resp = Response::new(Body::from(bytes));
    if let Ok(hv) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    resp
}

fn guess_mime(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}
