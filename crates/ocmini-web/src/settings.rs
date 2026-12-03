//! Configuration and sandbox selection for the browser interface.
//!
//! Settings live in the existing OpenCode configuration files; there is no
//! separate store. Every route does its work on request and holds nothing
//! afterwards.
use crate::{blocking, locked, Result, WebError};
use axum::{
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use ocmini_core::{config::Config, sessions, tools::changes, types::FailureKind};
use ocmini_server::server::AppState;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Settings the form edits. Nested keys use dots; everything else is edited
/// in the file itself.
const FIELDS: [&str; 7] = [
    "model",
    "small_model",
    "title_model",
    "sandbox",
    "sandbox.restart_warning",
    "compaction.auto",
    "compaction.prune",
];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/web/api/config", get(read_config).patch(patch_config))
        .route("/web/api/sandbox", get(sandbox_choices))
        .route(
            "/web/api/session/{sid}/sandbox",
            get(session_sandbox).put(select_sandbox),
        )
        .route("/web/api/session/{sid}/status", get(session_status))
}

/// Whether a session is running, and whether this process runs it. Live
/// events only cover this process; a page watching work owned by another
/// ocmini process (for example T3's server) reads history instead.
async fn session_status(
    State(st): State<AppState>,
    UrlPath(sid): UrlPath<String>,
) -> Result<Json<Value>> {
    blocking(move || {
        if st.app.store.get_session(&sid)?.is_none() {
            return Err(WebError::new(
                StatusCode::NOT_FOUND,
                "NotFoundError",
                "Session not found",
            ));
        }
        let busy = st.app.store.is_busy(&sid)?;
        let local = st
            .app
            .statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&sid);
        Ok(Json(json!({"busy": busy, "local": local})))
    })
    .await
}

impl From<ocmini_core::types::OperationError> for WebError {
    fn from(error: ocmini_core::types::OperationError) -> Self {
        let (status, tag) = match error.kind {
            FailureKind::Invalid | FailureKind::SandboxRefused => {
                (StatusCode::BAD_REQUEST, "InvalidRequestError")
            }
            FailureKind::NotFound => (StatusCode::NOT_FOUND, "NotFoundError"),
            FailureKind::Busy => (StatusCode::CONFLICT, "SessionBusyError"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "UnknownError"),
        };
        WebError::new(status, tag, error.message)
    }
}

#[derive(Deserialize)]
struct DirectoryQuery {
    directory: String,
}

fn directory(raw: &str) -> Result<String> {
    Ok(sessions::directory(
        &crate::absolute(raw)?.to_string_lossy(),
    )?)
}

/// Where a scope's settings are written. The loader merges `opencode.jsonc`
/// after `opencode.json`, so the form edits the file whose values take
/// effect: an `opencode.jsonc` in plain JSON, else `opencode.json`, existing
/// or new. A commented `opencode.jsonc` is never rewritten, which would drop
/// its comments; the settings it decides are edited there by hand.
struct ScopeFiles {
    path: PathBuf,
    /// A commented `opencode.jsonc` merged over `path`, and its values.
    over: Option<(PathBuf, Value)>,
}

fn scope_files(scope: &str, directory: &str) -> Result<ScopeFiles> {
    let folder = match scope {
        "global" => PathBuf::from(ocmini_core::config::config_home()).join("opencode"),
        "project" => PathBuf::from(directory),
        _ => return Err(WebError::invalid("scope must be global or project")),
    };
    let jsonc = folder.join("opencode.jsonc");
    let plain = ScopeFiles {
        path: folder.join("opencode.json"),
        over: None,
    };
    let text = match std::fs::read_to_string(&jsonc) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(plain),
        // Reported as it is: an unreadable file is not edited around.
        Err(_) => {
            return Ok(ScopeFiles {
                path: jsonc,
                over: None,
            })
        }
    };
    if serde_json::from_str::<Value>(&text).is_ok() {
        return Ok(ScopeFiles {
            path: jsonc,
            over: None,
        });
    }
    Ok(match ocmini_core::config::parse_jsonc(&text) {
        Ok(value) if value.is_object() => ScopeFiles {
            over: Some((jsonc, value)),
            ..plain
        },
        // Malformed: reported as not editable, and the loader reports it too.
        _ => ScopeFiles {
            path: jsonc,
            over: None,
        },
    })
}

/// Whether `over`, merged after the edited file, decides form field `key`,
/// so an edit to the edited file would not take effect.
fn decides(over: &Value, key: &str) -> bool {
    // A preset merges into a `sandbox` object set after it, since the edit
    // then keeps the object form (see `patch_config`); a short-form preset
    // there replaces it.
    if key == "sandbox" {
        return match over.get("sandbox") {
            None => false,
            Some(Value::Object(sandbox)) => sandbox.contains_key("preset"),
            Some(_) => true,
        };
    }
    let mut value = over;
    for part in key.split('.') {
        match value.get(part) {
            None => return false,
            Some(next) if !next.is_object() => return true,
            Some(next) => value = next,
        }
    }
    true
}

/// Form fields a scope's commented `opencode.jsonc` decides.
fn decided(files: &ScopeFiles) -> Vec<&'static str> {
    files.over.as_ref().map_or_else(Vec::new, |(_, over)| {
        FIELDS
            .into_iter()
            .filter(|key| decides(over, key))
            .collect()
    })
}

fn get_path<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.')
        .try_fold(value, |value, part| value.get(part))
}

fn set_path(root: &mut Map<String, Value>, key: &str, value: Value) {
    let (head, rest) = match key.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (key, None),
    };
    match rest {
        None if value.is_null() => {
            root.remove(head);
        }
        None => {
            root.insert(head.to_owned(), value);
        }
        Some(rest) => {
            let child = root
                .entry(head.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() {
                *child = Value::Object(Map::new());
            }
            let object = child.as_object_mut().expect("object");
            set_path(object, rest, value);
            if object.is_empty() {
                root.remove(head);
            }
        }
    }
}

/// A scope's own settings. A file with comments is reported as not editable
/// here: rewriting it would drop the comments. Fields a commented
/// `opencode.jsonc` decides are listed as `locked`, with its values.
fn scope_state(files: &ScopeFiles) -> Value {
    let mut state = file_state(&files.path);
    if let Some((path, over)) = &files.over {
        let keys = decided(files);
        if let Some(values) = state["values"].as_object_mut() {
            for key in &keys {
                match get_path(over, key) {
                    Some(value) => values.insert((*key).to_owned(), value.clone()),
                    None => values.remove(*key),
                };
            }
        }
        state["locked"] = json!(keys);
        state["lockedBy"] = json!(path);
    }
    state
}

fn file_state(path: &Path) -> Value {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({"path": path, "exists": false, "editable": true, "values": {}});
        }
        Err(error) => {
            return json!({"path": path, "exists": true, "editable": false, "error": error.to_string()});
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => {
            let values: Map<String, Value> = FIELDS
                .iter()
                .filter_map(|key| get_path(&value, key).map(|v| ((*key).to_owned(), v.clone())))
                .collect();
            json!({"path": path, "exists": true, "editable": true, "values": values})
        }
        _ => json!({"path": path, "exists": true, "editable": false, "values": {}}),
    }
}

fn snapshot(st: &AppState, directory: &str) -> Result<Value> {
    let mut files = Map::new();
    for scope in ["global", "project"] {
        files.insert(scope.into(), scope_state(&scope_files(scope, directory)?));
    }
    let config = Config::load_fresh(directory);
    let (effective, error) = match &config {
        Ok(config) => (
            json!({
                "model": config.model,
                "small_model": config.small_model,
                "title_model": config.title_model,
                "compaction": {"auto": config.compaction.auto.unwrap_or(true), "prune": config.compaction.prune.unwrap_or(false)},
            }),
            Value::Null,
        ),
        Err(error) => (Value::Null, json!(error)),
    };
    let sandbox = match &config {
        Ok(config) => sessions::sandbox_choices(&st.app, config)
            .unwrap_or_else(|error| json!({"error": error.message})),
        Err(_) => Value::Null,
    };
    Ok(json!({
        "directory": directory,
        "files": files,
        "effective": effective,
        "error": error,
        "sandbox": sandbox,
    }))
}

async fn read_config(
    State(st): State<AppState>,
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<Value>> {
    let directory = directory(&query.directory)?;
    blocking(move || snapshot(&st, &directory).map(Json)).await
}

#[derive(Deserialize)]
struct ConfigPatch {
    scope: String,
    directory: String,
    set: Map<String, Value>,
}

/// Sets or (with null) removes form fields in one scope's file. The merged
/// configuration is validated in memory before writing to disk.
async fn patch_config(
    State(st): State<AppState>,
    Json(body): Json<ConfigPatch>,
) -> Result<Json<Value>> {
    let directory = directory(&body.directory)?;
    if let Some(key) = body.set.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(WebError::invalid(format!("{key} is not editable here")));
    }
    let files = scope_files(&body.scope, &directory)?;
    if let Some(key) = decided(&files)
        .into_iter()
        .find(|key| body.set.contains_key(*key))
    {
        let (over, _) = files
            .over
            .as_ref()
            .expect("locked fields come from a JSONC file");
        return Err(WebError::new(
            StatusCode::CONFLICT,
            "ConfigNotEditableError",
            format!(
                "{key} is set in {}; edit it there to keep its comments",
                over.display()
            ),
        ));
    }
    // A short-form preset here would be replaced by a `sandbox` object the
    // commented file merges after it; the object form merges with it.
    // This file's sandbox setting must then stay an object, whatever else a
    // save changes; a short form it already had is left as it is.
    let merges = files
        .over
        .as_ref()
        .is_some_and(|(_, over)| over.get("sandbox").is_some_and(Value::is_object));
    let edits_sandbox = body.set.keys().any(|key| key.starts_with("sandbox"));
    let path = changes::target(&files.path)?;
    let guards = locked(std::slice::from_ref(&path)).await?;
    let result = blocking(move || {
        let previous = match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(WebError::io(&path, error)),
        };
        let mut value = match &previous {
            Some(text) => serde_json::from_str::<Value>(text).map_err(|_| {
                WebError::new(
                    StatusCode::CONFLICT,
                    "ConfigNotEditableError",
                    format!(
                        "{} uses JSONC syntax; edit it in the editor to keep its comments",
                        path.display()
                    ),
                )
            })?,
            None => json!({"$schema": "https://opencode.ai/config.json"}),
        };
        let object = value
            .as_object_mut()
            .ok_or_else(|| WebError::invalid(format!("{} is not a JSON object", path.display())))?;
        for (key, field) in body.set {
            // A preset name and other sandbox fields share the object form.
            if key.starts_with("sandbox.") {
                if let Some(Value::String(preset)) = object.get("sandbox") {
                    let preset = preset.clone();
                    object.insert("sandbox".into(), json!({"preset": preset}));
                }
            }
            if key == "sandbox" {
                if let Some(existing) = object.get_mut("sandbox").and_then(Value::as_object_mut) {
                    if field.is_null() {
                        existing.remove("preset");
                        if existing.is_empty() {
                            object.remove("sandbox");
                        }
                        continue;
                    }
                    if field.is_string() {
                        existing.insert("preset".into(), field);
                        continue;
                    }
                }
            }
            set_path(object, &key, field);
        }
        match object.get("sandbox") {
            Some(Value::String(preset)) if merges && edits_sandbox => {
                let preset = preset.clone();
                object.insert("sandbox".into(), json!({"preset": preset}));
            }
            // Keep the short form once only a preset remains.
            Some(Value::Object(sandbox))
                if !merges
                    && sandbox.len() == 1
                    && sandbox.get("preset").is_some_and(Value::is_string) =>
            {
                let preset = sandbox["preset"].clone();
                object.insert("sandbox".into(), preset);
            }
            _ => {}
        }
        let text = serde_json::to_string_pretty(&value).expect("JSON") + "\n";
        let checked = Config::load_with_override(&directory, &path, &text).and_then(|config| {
            sessions::sandbox_choices(&st.app, &config)
                .map(|_| ())
                .map_err(|error| error.message)
        });
        if let Err(error) = checked {
            return Err(WebError::invalid(format!(
                "The configuration was not saved: {error}"
            )));
        }
        ocmini_core::tools::files::atomic_write(&path, text.as_bytes())?;
        snapshot(&st, &directory).map(Json)
    })
    .await;
    drop(guards);
    result
}

async fn sandbox_choices(
    State(st): State<AppState>,
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<Value>> {
    let directory = directory(&query.directory)?;
    blocking(move || {
        let config = Config::load_for(&directory).map_err(WebError::invalid)?;
        Ok(Json(sessions::sandbox_choices(&st.app, &config)?))
    })
    .await
}

fn load_session(st: &AppState, sid: &str) -> Result<ocmini_core::types::Session> {
    st.app
        .store
        .get_session(sid)?
        .ok_or_else(|| WebError::new(StatusCode::NOT_FOUND, "NotFoundError", "Session not found"))
}

async fn session_sandbox(
    State(st): State<AppState>,
    UrlPath(sid): UrlPath<String>,
) -> Result<Json<Value>> {
    let session = blocking({
        let st = st.clone();
        move || load_session(&st, &sid)
    })
    .await?;
    Ok(Json(sessions::sandbox_state(&st.app, &session).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxChange {
    preset: Option<String>,
    rules: Option<Value>,
}

/// Changes a root session's preset, rules or both. The session's sandbox
/// restarts with them at once; clients warn first about running jobs.
async fn select_sandbox(
    State(st): State<AppState>,
    UrlPath(sid): UrlPath<String>,
    Json(body): Json<SandboxChange>,
) -> Result<Json<Value>> {
    let session = blocking({
        let st = st.clone();
        move || -> Result<_> {
            let session = load_session(&st, &sid)?;
            sessions::update_sandbox(&st.app, &session, body.preset.as_deref(), body.rules)?;
            load_session(&st, &sid)
        }
    })
    .await?;
    Ok(Json(sessions::sandbox_state(&st.app, &session).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_fields_set_and_remove_nested_keys() {
        let mut root = Map::new();
        set_path(&mut root, "model", json!("a/b"));
        set_path(&mut root, "compaction.auto", json!(false));
        assert_eq!(
            Value::Object(root.clone()),
            json!({"model":"a/b","compaction":{"auto":false}})
        );
        assert_eq!(
            get_path(&Value::Object(root.clone()), "compaction.auto"),
            Some(&json!(false))
        );
        set_path(&mut root, "compaction.auto", Value::Null);
        set_path(&mut root, "model", Value::Null);
        assert!(
            root.is_empty(),
            "removing the last nested key drops its parent"
        );
    }

    #[test]
    fn jsonc_files_are_reported_but_not_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().to_str().unwrap();
        let path = root.path().join("opencode.jsonc");
        let plain = root.path().join("opencode.json");
        // A plain-JSON opencode.jsonc takes effect over opencode.json, so it
        // is the file edited.
        std::fs::write(&path, r#"{"model":"a/b"}"#).unwrap();
        std::fs::write(&plain, r#"{"model":"c/d","sandbox":"off","other":1}"#).unwrap();
        let files = scope_files("project", directory).ok().unwrap();
        assert_eq!(files.path, path);
        assert!(files.over.is_none());
        // A commented one is never rewritten: edits go to opencode.json,
        // except the fields the commented file decides.
        std::fs::write(
            &path,
            "{\n  // keep me\n  \"model\": \"a/b\",\n  \"compaction\": {\"auto\": false}\n}\n",
        )
        .unwrap();
        let files = scope_files("project", directory).ok().unwrap();
        assert_eq!(files.path, plain);
        assert_eq!(decided(&files), ["model", "compaction.auto"]);
        let state = scope_state(&files);
        assert_eq!(state["editable"], true);
        assert_eq!(state["locked"], json!(["model", "compaction.auto"]));
        assert_eq!(
            state["values"],
            json!({"model":"a/b","sandbox":"off","compaction.auto":false})
        );
        // A commented file alone is reported, not rewritten.
        std::fs::remove_file(&plain).unwrap();
        assert_eq!(file_state(&path)["editable"], false);
        std::fs::remove_file(&path).unwrap();
        let files = scope_files("project", directory).ok().unwrap();
        assert_eq!(files.path, plain);
        assert!(files.over.is_none());
    }

    #[test]
    fn a_later_file_decides_a_field_it_sets_or_replaces() {
        assert!(decides(&json!({"model":"a/b"}), "model"));
        assert!(!decides(&json!({"model":"a/b"}), "small_model"));
        assert!(decides(
            &json!({"compaction":{"auto":false}}),
            "compaction.auto"
        ));
        assert!(!decides(
            &json!({"compaction":{"auto":false}}),
            "compaction.prune"
        ));
        // A string preset replaces the object holding the restart warning.
        // A sandbox object decides the preset only when it sets one: an
        // edited preset is then saved in the object form, which merges.
        assert!(decides(
            &json!({"sandbox":"off"}),
            "sandbox.restart_warning"
        ));
        assert!(decides(&json!({"sandbox":"off"}), "sandbox"));
        assert!(decides(&json!({"sandbox":{"preset":"off"}}), "sandbox"));
        assert!(!decides(
            &json!({"sandbox":{"restart_warning":false}}),
            "sandbox"
        ));
        assert!(!decides(
            &json!({"sandbox":{"preset":"off"}}),
            "sandbox.restart_warning"
        ));
    }
}
