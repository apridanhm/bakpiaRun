use axum::{
    body::Body,
    http::{header, StatusCode},
    response::Response,
};
use std::path::Path;
use tokio::fs;

// MIME type mapping
pub fn get_mime_type(extension: &str) -> &'static str {
    match extension.to_lowercase().as_str() {
        // Text
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",

        // Images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",

        // Fonts
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",

        // Media
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",

        // Documents
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",

        // Other
        "wasm" => "application/wasm",
        "map" => "application/json",

        _ => "application/octet-stream",
    }
}

// Check if URI path looks like a static file extension (not PHP)
pub fn is_static_file(path: &str) -> bool {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");

    matches!(
        extension.to_lowercase().as_str(),
        "css" | "js" | "mjs" | "json" | "xml" | "txt"
        | "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "ico"
        | "woff" | "woff2" | "ttf" | "otf" | "eot"
        | "mp3" | "mp4" | "webm" | "ogg" | "wav"
        | "pdf" | "zip" | "gz" | "wasm" | "map"
        | "html" | "htm"
    )
}

fn etag_matches(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(header_val) = if_none_match else {
        return false;
    };
    let trimmed = header_val.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').any(|candidate| {
        let c = candidate.trim();
        let stripped = c.strip_prefix("W/").unwrap_or(c);
        stripped == etag
    })
}

/// Attempts to serve an existing static file from `docroot` (with ETag `304 Not Modified`).
/// Returns:
/// - `Some(Response)` if the request is forbidden (`..`) or if the physical file exists on disk.
/// - `None` if no physical file exists at that path, allowing `front_controller: true` (e.g. Laravel)
///   to handle dynamic routes with file-like extensions such as `/api/report.pdf` or `/api/data.json`.
pub async fn try_serve_static_file(
    docroot: &str,
    uri: &str,
    cache_max_age: u64,
    if_none_match: Option<&str>,
) -> Option<Response<Body>> {
    let clean_path = uri.trim_start_matches('/');
    if clean_path.contains("..") {
        return Some(
            Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::from("403 Forbidden"))
                .unwrap(),
        );
    }

    let file_path = format!("{}/{}", docroot, clean_path);
    let path = Path::new(&file_path);

    // Single async metadata lookup (checks existence, is_file, size, and mtime together)
    let metadata = match fs::metadata(path).await {
        Ok(m) if m.is_file() => m,
        _ => return None,
    };

    let modified_time = metadata.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let modified_secs = modified_time
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let etag = format!("\"{}-{}\"", metadata.len(), modified_secs);
    let last_modified = chrono::DateTime::<chrono::Utc>::from(modified_time)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let cache_control = format!("public, max-age={}", cache_max_age);

    // Return 304 Not Modified immediately on ETag match (zero disk read!)
    if etag_matches(if_none_match, &etag) {
        return Some(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::CACHE_CONTROL, cache_control)
                .header(header::ETAG, etag)
                .header(header::LAST_MODIFIED, last_modified)
                .body(Body::empty())
                .unwrap(),
        );
    }

    // Read file content only on cache miss
    let content = match fs::read(path).await {
        Ok(c) => c,
        Err(_) => {
            return Some(
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("500 Internal Server Error"))
                    .unwrap(),
            );
        }
    };

    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    let mime_type = get_mime_type(extension);

    let content_len = content.len();

    Some(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime_type)
            .header(header::CONTENT_LENGTH, content_len)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, last_modified)
            .body(Body::from(content))
            .unwrap(),
    )
}

#[allow(dead_code)]
pub async fn serve_static_file(
    docroot: &str,
    uri: &str,
    cache_max_age: u64,
    if_none_match: Option<&str>,
) -> Response<Body> {
    try_serve_static_file(docroot, uri, cache_max_age, if_none_match)
        .await
        .unwrap_or_else(|| {
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from("404 Not Found"))
                .unwrap()
        })
}

#[inline]
fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

// Resolve PHP script path with directory traversal sanitization, minimal stat() syscalls,
// and MVC Front Controller fallback (`try_files $uri $uri/ /index.php`).
pub async fn find_php_file(docroot: &str, uri: &str, front_controller: bool) -> Option<String> {
    let clean_uri = uri.trim_start_matches('/');
    if clean_uri.contains("..") {
        return None;
    }

    let root = Path::new(docroot);

    // Fast-path for homepage `/` (single stat syscall!)
    if clean_uri.is_empty() {
        let root_index = root.join("index.php");
        if is_regular_file(&root_index) {
            return Some(root_index.to_string_lossy().to_string());
        }
        return None;
    }

    let path = root.join(clean_uri);

    // Case 1: Exact file exists (e.g., /index.php or /heavy-db.php)
    if is_regular_file(&path) {
        return Some(path.to_string_lossy().to_string());
    }

    // Case 2: Try adding .php extension (e.g., /users -> /users.php, /admin/dashboard -> /admin/dashboard.php)
    if !clean_uri.ends_with(".php") {
        let php_path = path.with_extension("php");
        if is_regular_file(&php_path) {
            return Some(php_path.to_string_lossy().to_string());
        }

        // Case 3: Try as directory with index.php (e.g., /admin -> /admin/index.php)
        let index_path = path.join("index.php");
        if is_regular_file(&index_path) {
            return Some(index_path.to_string_lossy().to_string());
        }

        // Case 4: Modern MVC Front Controller fallback (`try_files $uri $uri/ /index.php`)
        if front_controller {
            let root_index = root.join("index.php");
            if is_regular_file(&root_index) {
                return Some(root_index.to_string_lossy().to_string());
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_static_file_etag_304_not_modified() {
        let dir = tempfile::tempdir().unwrap();
        let css_path = dir.path().join("app.css");
        std::fs::write(&css_path, "body { color: black; }").unwrap();

        let resp_200 = serve_static_file(dir.path().to_str().unwrap(), "/app.css", 3600, None).await;
        assert_eq!(resp_200.status(), StatusCode::OK);
        let etag = resp_200
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let resp_304 = serve_static_file(
            dir.path().to_str().unwrap(),
            "/app.css",
            3600,
            Some(&etag),
        )
        .await;
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn test_missing_static_extension_returns_none_for_front_controller() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.php"), "<?php echo 'ok';").unwrap();

        // Missing `.json` / `.pdf` file returns None so Laravel front controller can handle it
        let res = try_serve_static_file(dir.path().to_str().unwrap(), "/api/export/report.pdf", 3600, None).await;
        assert!(res.is_none());

        let php_target = find_php_file(dir.path().to_str().unwrap(), "/api/export/report.pdf", true).await;
        assert!(php_target.unwrap().ends_with("index.php"));
    }
}
