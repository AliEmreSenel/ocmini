//! Browser interface for `ocmini serve`.
//!
//! The page is embedded in the binary and talks to the existing v2 HTTP/SSE
//! routes for sessions, prompts, approvals and events. The additions are a few
//! file routes for the editor, plus settings and sandbox selection
//! ([`settings`]). File routes run as the server's OS user, like the terminal
//! client's operator, and reuse the tools' atomic write and per-file edit locks
//! so a browser save serializes with agent edits to the same file.
use axum::{
    body::Body,
    extract::Query,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use futures::StreamExt;
use ocmini_core::tools::{changes, files};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

mod settings;

const INDEX: &str = include_str!("../assets/index.html");
const SCRIPT: &str = include_str!("../assets/app.js");
const STYLE: &str = include_str!("../assets/app.css");
/// Bytes inspected to tell text from binary before streaming the rest.
const SNIFF: usize = 8192;

/// One ETag covers all assets; they only change together with the binary.
static ETAG: LazyLock<HeaderValue> = LazyLock::new(|| {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in [INDEX, SCRIPT, STYLE].iter().flat_map(|s| s.bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    HeaderValue::from_str(&format!("\"{hash:016x}\"")).expect("ASCII ETag")
});

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Routes for the page and its APIs. Merge them into the server router before
/// its layers so they share the password gate and body limit.
pub fn router() -> Router<ocmini_server::server::AppState> {
    files().merge(settings::router())
}

/// The page and its file API, which need no server state.
fn files<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(|h| asset(h, INDEX, "text/html; charset=utf-8")))
        .route(
            "/web/app.js",
            get(|h| asset(h, SCRIPT, "text/javascript; charset=utf-8")),
        )
        .route(
            "/web/app.css",
            get(|h| asset(h, STYLE, "text/css; charset=utf-8")),
        )
        .route("/web/api/info", get(info))
        .route("/web/api/fs/list", get(list))
        .route("/web/api/fs/find", get(find))
        .route("/web/api/fs/read", get(read))
        .route("/web/api/fs/write", put(write))
        .route("/web/api/fs/mkdir", post(mkdir))
        .route("/web/api/fs/rename", post(rename))
        .route("/web/api/fs/delete", post(remove))
}

fn etag_matches(header: &HeaderValue, etag: &HeaderValue) -> bool {
    let (Ok(value), Ok(target)) = (header.to_str(), etag.to_str()) else {
        return false;
    };
    let target = target.strip_prefix("W/").unwrap_or(target).trim();
    value.split(',').any(|part| {
        let candidate = part.trim();
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate).trim() == target
    })
}

async fn asset(headers: HeaderMap, body: &'static str, kind: &'static str) -> Response {
    let mut response = if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|tag| etag_matches(tag, &ETAG))
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, kind)], body).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::ETAG, ETAG.clone());
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    response
}

struct WebError {
    status: StatusCode,
    tag: &'static str,
    message: String,
    extra: Value,
}
type Result<T> = std::result::Result<T, WebError>;

impl WebError {
    fn new(status: StatusCode, tag: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            tag,
            message: message.into(),
            extra: json!({}),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "InvalidRequestError", message)
    }
    fn io(path: &Path, error: std::io::Error) -> Self {
        let status = match error.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            std::io::ErrorKind::AlreadyExists => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(
            status,
            "FileSystemError",
            format!("{}: {error}", path.display()),
        )
    }
}
impl From<String> for WebError {
    fn from(message: String) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "FileSystemError",
            message,
        )
    }
}
impl From<ocmini_core::tools::types::OperationError> for WebError {
    fn from(error: ocmini_core::tools::types::OperationError) -> Self {
        Self::invalid(error.message)
    }
}
impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let mut body = json!({"_tag": self.tag, "message": self.message});
        if let (Some(body), Some(extra)) = (body.as_object_mut(), self.extra.as_object()) {
            body.extend(extra.clone());
        }
        (self.status, Json(body)).into_response()
    }
}

fn absolute(path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return Err(WebError::invalid("path must be a nonempty string"));
    }
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(WebError::invalid("path must be absolute"));
    }
    Ok(path)
}

/// Identifies the revision a client loaded, so a save can refuse to overwrite
/// a change made by an agent or another editor. Modification time and length
/// alone miss a same-size write by a tool that restores the old timestamp;
/// on Unix the status-change time and inode cannot be set back that way.
fn version(meta: &std::fs::Metadata) -> String {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{modified:x}-{:x}-{:x}.{:x}-{:x}",
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.ino()
        )
    }
    #[cfg(not(unix))]
    {
        let created = meta
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_nanos());
        format!("{modified:x}-{:x}-{created:x}", meta.len())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| WebError::from(error.to_string()))?
}

/// Takes the same in-process path locks as the agent's file tools.
async fn locked(paths: &[PathBuf]) -> Result<Vec<tokio::sync::OwnedMutexGuard<()>>> {
    Ok(changes::coordinate_commit(paths, &CancellationToken::new()).await?)
}

async fn info() -> Json<Value> {
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|path| path.to_string_lossy().into_owned());
    Json(json!({
        "version": ocmini_core::OPENCODE_COMPAT_VERSION,
        "cwd": cwd,
        "home": home,
        "separator": std::path::MAIN_SEPARATOR_STR,
    }))
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
    #[serde(default)]
    raw: bool,
}

async fn list(Query(query): Query<PathQuery>) -> Result<Json<Value>> {
    let path = absolute(&query.path)?;
    blocking(move || {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(|e| WebError::io(&path, e))? {
            let entry = entry.map_err(|e| WebError::io(&path, e))?;
            let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            // Follow links to show what they open; a dangling link lists as a file.
            let meta = std::fs::metadata(entry.path()).ok();
            let dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
            let mut item = json!({
                "name": entry.file_name().to_string_lossy(),
                "path": entry.path().to_string_lossy(),
                "type": if dir { "directory" } else { "file" },
            });
            if link {
                item["link"] = json!(true);
            }
            if let Some(meta) = meta.filter(|meta| meta.is_file()) {
                item["size"] = json!(meta.len());
            }
            entries.push((
                dir,
                entry.file_name().to_string_lossy().to_lowercase(),
                item,
            ));
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let parent = path.parent().map(|p| p.to_string_lossy().into_owned());
        Ok(Json(json!({
            "path": path.to_string_lossy(),
            "parent": parent,
            "entries": entries.into_iter().map(|e| e.2).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
struct FindQuery {
    root: String,
    #[serde(default)]
    query: String,
    limit: Option<usize>,
}

/// Sets a flag when dropped. Axum drops a handler whose client went away, so
/// blocking work polling the flag stops instead of running to completion.
struct StopOnDrop(Arc<AtomicBool>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn find(Query(query): Query<FindQuery>) -> Result<Json<Value>> {
    let root = absolute(&query.root)?;
    let needle = query.query.trim().to_lowercase();
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let include_hidden = needle.starts_with('.') || needle.contains("/.");
    let stopped = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(stopped.clone());
    blocking(move || {
        if !root.is_dir() {
            return Err(WebError::invalid(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        let mut stack = vec![root.clone()];
        // The best `limit` hits so far, worst on top: a better hit replaces
        // it, so memory follows the limit rather than the size of the tree.
        let mut best: BinaryHeap<(u8, String, PathBuf)> = BinaryHeap::with_capacity(limit + 1);
        while let Some(dir) = stack.pop() {
            if stopped.load(Ordering::Relaxed) {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
                    continue;
                }
                if !include_hidden && name_str.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !ft.is_file() {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&root) else {
                    continue;
                };
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let rel_lower = rel_str.to_lowercase();
                if !needle.is_empty() && !rel_lower.contains(&needle) {
                    continue;
                }
                let rank = if needle.is_empty() || name_str.to_lowercase().starts_with(&needle) {
                    0
                } else if rel_lower.starts_with(&needle) {
                    1
                } else {
                    2
                };
                if best.len() == limit
                    && best.peek().is_some_and(|worst| {
                        (rank, rel_str.as_str()) >= (worst.0, worst.1.as_str())
                    })
                {
                    continue;
                }
                best.push((rank, rel_str, path));
                if best.len() > limit {
                    best.pop();
                }
            }
        }
        let entries: Vec<Value> = best
            .into_sorted_vec()
            .into_iter()
            .map(
                |(_, relative, path)| json!({"relative": relative, "path": path.to_string_lossy()}),
            )
            .collect();
        Ok(Json(json!({
            "root": root.to_string_lossy(),
            "entries": entries,
        })))
    })
    .await
}

fn binary(prefix: &[u8]) -> bool {
    prefix.contains(&0)
        || std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some())
}

fn content_disposition(path: &Path) -> HeaderValue {
    let raw = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let sanitized: String = raw
        .chars()
        .filter(|&c| c.is_ascii_graphic() || c == ' ')
        .map(|c| match c {
            '"' | '\\' | '/' | ';' => '_',
            _ => c,
        })
        .collect();
    let filename = sanitized.trim();
    let filename = if filename.is_empty() {
        "download"
    } else {
        filename
    };
    HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// Canonicalizes only the parent directory so symlink renames and deletes
/// operate on the link itself (including dangling links) rather than its target.
fn entry_target(path: &Path) -> Result<PathBuf> {
    let normalized = ocmini_core::config::normalize_path(path);
    let name = normalized
        .file_name()
        .ok_or_else(|| WebError::invalid("path must name a file or directory"))?;
    let parent = normalized
        .parent()
        .ok_or_else(|| WebError::invalid("path must have a parent directory"))?;
    let parent = changes::target(parent)?;
    Ok(parent.join(name))
}

/// Streams a file so a large one is not buffered in server memory. Binary
/// files are refused unless `raw` is set, since the editor only handles text.
/// `If-None-Match` with the loaded version answers 304 without reading.
async fn read(headers: HeaderMap, Query(query): Query<PathQuery>) -> Result<Response> {
    let path = absolute(&query.path)?;
    // Check metadata before opening so FIFOs and devices cannot block File::open.
    let pre_meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| WebError::io(&path, e))?;
    if !pre_meta.is_file() {
        return Err(WebError::invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| WebError::io(&path, e))?;
    let meta = file.metadata().await.map_err(|e| WebError::io(&path, e))?;
    if !meta.is_file() {
        return Err(WebError::invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let revision = HeaderValue::from_str(&version(&meta)).expect("ASCII version");
    if headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|tag| etag_matches(tag, &revision))
    {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(
                header::HeaderName::from_static("x-ocmini-version"),
                revision,
            )],
        )
            .into_response());
    }
    let mut prefix = vec![0; SNIFF.min(usize::try_from(meta.len()).unwrap_or(SNIFF))];
    let mut filled = 0;
    while filled < prefix.len() {
        match file.read(&mut prefix[filled..]).await {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) => return Err(WebError::io(&path, error)),
        }
    }
    prefix.truncate(filled);
    if !query.raw && binary(&prefix) {
        let mut error = WebError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "BinaryFileError",
            format!("{} is not a text file", path.display()),
        );
        error.extra = json!({"size": meta.len()});
        return Err(error);
    }
    let body = futures::stream::once(async move { Ok(prefix.into()) })
        .chain(tokio_util::io::ReaderStream::new(file));
    let kind = if query.raw {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::HeaderName::from_static("x-ocmini-version"),
                revision,
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Body::from_stream(body),
    )
        .into_response();
    if query.raw {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, content_disposition(&path));
    }
    Ok(response)
}

#[derive(Deserialize)]
struct WriteBody {
    path: String,
    content: String,
    /// Revision the client loaded; omitted to overwrite unconditionally.
    version: Option<String>,
    /// Refuse to replace an existing file.
    #[serde(default)]
    create: bool,
}

async fn write(Json(body): Json<WriteBody>) -> Result<Json<Value>> {
    let target = changes::target(&absolute(&body.path)?)?;
    let guards = locked(std::slice::from_ref(&target)).await?;
    let result = blocking(move || {
        let current = match std::fs::metadata(&target) {
            Ok(meta) if meta.is_file() => Some(version(&meta)),
            Ok(_) => {
                return Err(WebError::invalid(format!(
                    "{} is not a regular file",
                    target.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(WebError::io(&target, error)),
        };
        if body.create && current.is_some() {
            return Err(WebError::new(
                StatusCode::CONFLICT,
                "FileExistsError",
                format!("{} already exists", target.display()),
            ));
        }
        if body.version.is_some() && body.version != current {
            let mut error = WebError::new(
                StatusCode::CONFLICT,
                "FileChangedError",
                format!("{} changed since it was opened", target.display()),
            );
            error.extra = json!({"version": current});
            return Err(error);
        }
        files::atomic_write(&target, body.content.as_bytes())?;
        let meta = std::fs::metadata(&target).map_err(|e| WebError::io(&target, e))?;
        Ok(Json(json!({
            "path": target.to_string_lossy(),
            "version": version(&meta),
        })))
    })
    .await;
    drop(guards);
    result
}

#[derive(Deserialize)]
struct PathBody {
    path: String,
}

async fn mkdir(Json(body): Json<PathBody>) -> Result<StatusCode> {
    let path = absolute(&body.path)?;
    blocking(move || {
        std::fs::create_dir_all(&path).map_err(|e| WebError::io(&path, e))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
struct RenameBody {
    from: String,
    to: String,
}

async fn rename(Json(body): Json<RenameBody>) -> Result<StatusCode> {
    let from = entry_target(&absolute(&body.from)?)?;
    let to = entry_target(&absolute(&body.to)?)?;
    let guards = locked(&[from.clone(), to.clone()]).await?;
    let result = blocking(move || {
        from.symlink_metadata()
            .map_err(|e| WebError::io(&from, e))?;
        // std::fs::rename replaces an existing file; the browser asks for a move.
        match to.symlink_metadata() {
            Ok(_) => {
                return Err(WebError::new(
                    StatusCode::CONFLICT,
                    "FileExistsError",
                    format!("{} already exists", to.display()),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(WebError::io(&to, error)),
        }
        std::fs::rename(&from, &to).map_err(|e| WebError::io(&from, e))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await;
    drop(guards);
    result
}

/// Deletes a file, a link (not its target) or a directory tree.
async fn remove(Json(body): Json<PathBody>) -> Result<StatusCode> {
    let path = entry_target(&absolute(&body.path)?)?;
    let guards = locked(std::slice::from_ref(&path)).await?;
    let result = blocking(move || {
        let meta = path
            .symlink_metadata()
            .map_err(|e| WebError::io(&path, e))?;
        if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .map_err(|e| WebError::io(&path, e))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await;
    drop(guards);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn a_same_size_write_with_a_restored_timestamp_changes_the_version() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file.txt");
        std::fs::write(&path, "aaaa").unwrap();
        let before = std::fs::metadata(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_ne!(version(&before), version(&after));
    }
    use axum::body::to_bytes;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn call(method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = files::<()>()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
    }
    fn query(path: &Path) -> String {
        let mut encoded = String::new();
        for byte in path.to_string_lossy().bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                encoded.push(byte as char);
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    #[tokio::test]
    async fn raw_download_is_sandboxed_and_editor_text_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("test.html");
        std::fs::write(&file, "<script>alert(1)</script>").unwrap();
        for raw in [false, true] {
            let uri = format!("/web/api/fs/read?path={}&raw={raw}", query(&file));
            let response = files::<()>()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            if raw {
                assert_eq!(
                    response.headers()[header::CONTENT_SECURITY_POLICY],
                    "sandbox"
                );
                assert_eq!(
                    response.headers()[header::CONTENT_DISPOSITION],
                    "attachment; filename=\"test.html\""
                );
            } else {
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "text/plain; charset=utf-8"
                );
                assert!(!response.headers().contains_key(header::CONTENT_DISPOSITION));
            }
            assert_eq!(
                to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .as_ref(),
                b"<script>alert(1)</script>"
            );
        }
    }

    #[tokio::test]
    async fn page_is_served_with_a_restrictive_policy() {
        let response = files::<()>()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let tag = response.headers()[header::ETAG].clone();
        assert!(response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
        let cached = files::<()>()
            .oneshot(
                Request::get("/web/app.js")
                    .header(header::IF_NONE_MATCH, tag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn saves_refuse_to_overwrite_a_newer_revision() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("nested").join("main.rs");
        let path = file.to_string_lossy().to_string();
        let (status, body) = call(
            "PUT",
            "/web/api/fs/write",
            Some(json!({"path": path, "content": "one", "create": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let loaded: Value = serde_json::from_slice(&body).unwrap();
        let (status, _) = call(
            "PUT",
            "/web/api/fs/write",
            Some(json!({"path": path, "content": "two", "create": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        std::fs::write(&file, "external change").unwrap();
        let (status, body) = call(
            "PUT",
            "/web/api/fs/write",
            Some(json!({"path": path, "content": "stale", "version": loaded["version"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "external change");
        let current: Value = serde_json::from_slice(&body).unwrap();
        let (status, _) = call(
            "PUT",
            "/web/api/fs/write",
            Some(json!({"path": path, "content": "merged", "version": current["version"]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(
            "GET",
            &format!("/web/api/fs/read?path={}", query(&file)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"merged");
    }

    #[tokio::test]
    async fn listing_reading_and_tree_operations() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("b.txt"), "text").unwrap();
        std::fs::write(root.path().join("image.bin"), [0u8, 1, 2]).unwrap();
        std::fs::create_dir(root.path().join("a")).unwrap();
        let (status, body) = call(
            "GET",
            &format!("/web/api/fs/list?path={}", query(root.path())),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listing: Value = serde_json::from_slice(&body).unwrap();
        let names: Vec<_> = listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a", "b.txt", "image.bin"]);
        let (status, _) = call(
            "GET",
            &format!(
                "/web/api/fs/read?path={}",
                query(&root.path().join("image.bin"))
            ),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let (status, _) = call("GET", "/web/api/fs/list?path=relative", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let moved = root.path().join("a").join("c.txt");
        let (status, _) = call(
            "POST",
            "/web/api/fs/rename",
            Some(json!({"from": root.path().join("b.txt"), "to": root.path().join("image.bin")})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a move must not replace a file"
        );
        let (status, _) = call(
            "POST",
            "/web/api/fs/rename",
            Some(json!({"from": root.path().join("b.txt"), "to": moved})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "text");
        let (status, _) = call(
            "POST",
            "/web/api/fs/mkdir",
            Some(json!({"path": root.path().join("x").join("y")})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(
            "POST",
            "/web/api/fs/delete",
            Some(json!({"path": root.path().join("a")})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!root.path().join("a").exists());
    }

    #[tokio::test]
    async fn find_searches_workspace_files_and_skips_git() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/ui")).unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.path().join("src/ui/panel.rs"), "").unwrap();
        std::fs::write(root.path().join(".git/config"), "").unwrap();

        let (status, body) = call(
            "GET",
            &format!("/web/api/fs/find?root={}&query=panel", query(root.path())),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let found: Value = serde_json::from_slice(&body).unwrap();
        let rels: Vec<_> = found["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["relative"].as_str().unwrap())
            .collect();
        assert_eq!(rels, ["src/ui/panel.rs"]);

        let (status, body) = call(
            "GET",
            &format!("/web/api/fs/find?root={}", query(root.path())),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let all: Value = serde_json::from_slice(&body).unwrap();
        let rels: Vec<_> = all["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["relative"].as_str().unwrap())
            .collect();
        assert_eq!(rels, ["src/main.rs", "src/ui/panel.rs"]);
    }

    #[tokio::test]
    async fn find_limit_keeps_the_best_ranked_hits_in_order() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["a", "b/deep", "c", "logdir"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        // Ranks: name starts with the query (0), path does (1), contains it (2).
        for file in [
            "a/x-log.txt",
            "b/deep/log-2.txt",
            "c/zz-log.txt",
            "log-1.txt",
            "logs.md",
            "c/log-0.txt",
            "logdir/notes.txt",
        ] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let find = |limit: usize| {
            let uri = format!(
                "/web/api/fs/find?root={}&query=log&limit={limit}",
                query(root.path())
            );
            async move {
                let (status, body) = call("GET", &uri, None).await;
                assert_eq!(status, StatusCode::OK);
                let found: Value = serde_json::from_slice(&body).unwrap();
                found["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["relative"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            }
        };
        let all = find(500).await;
        assert_eq!(
            all,
            [
                "b/deep/log-2.txt",
                "c/log-0.txt",
                "log-1.txt",
                "logs.md",
                "logdir/notes.txt",
                "a/x-log.txt",
                "c/zz-log.txt"
            ]
        );
        for limit in 1..=all.len() {
            assert_eq!(find(limit).await, all[..limit], "limit {limit}");
        }
    }

    #[tokio::test]
    async fn asset_if_none_match_supports_weak_etags_lists_and_wildcard() {
        let app = files::<()>();
        let initial = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/web/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let etag = initial
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        for header_value in [
            etag.clone(),
            format!("W/{etag}"),
            format!("\"other\", W/{etag}"),
            "*".to_owned(),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/web/app.js")
                        .header(header::IF_NONE_MATCH, header_value.as_str())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_MODIFIED,
                "{header_value}"
            );
        }
        let miss = app
            .oneshot(
                Request::builder()
                    .uri("/web/app.js")
                    .header(header::IF_NONE_MATCH, "W/\"0000000000000000\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss.status(), StatusCode::OK);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rename_and_delete_operate_on_symlinks_including_dangling_ones() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("real.txt");
        std::fs::write(&target, "keep me").unwrap();
        let link = root.path().join("link.txt");
        symlink(&target, &link).unwrap();
        let moved_link = root.path().join("renamed-link.txt");

        let (status, _) = call(
            "POST",
            "/web/api/fs/rename",
            Some(json!({"from": link, "to": moved_link})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            target.exists(),
            "renaming a symlink must not move its target"
        );
        assert!(moved_link
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        let dangling = root.path().join("dangling");
        let moved_dangling = root.path().join("dangling-moved");
        symlink(root.path().join("missing-target"), &dangling).unwrap();
        let (status, _) = call(
            "POST",
            "/web/api/fs/rename",
            Some(json!({"from": dangling, "to": moved_dangling})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(moved_dangling
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        let (status, _) = call(
            "POST",
            "/web/api/fs/delete",
            Some(json!({"path": moved_dangling})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(moved_dangling.symlink_metadata().is_err());
    }
}
