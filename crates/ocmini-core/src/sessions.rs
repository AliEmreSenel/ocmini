use crate::events as event;
pub mod hooks;
use crate::engine::App;
use crate::store::Store;
use crate::types::{OperationError, PermissionRule, Session};
use serde_json::{json, Value};
use std::path::Path;

/// Titles a launcher gives a fresh session. The first prompt replaces one of
/// these so `--resume` and `session list` say what each conversation was about.
const PLACEHOLDER_TITLES: [&str; 3] = ["tui session", "run", "New session"];

/// Longest auto-title in characters; the picker truncates further to fit.
const TITLE_MAX: usize = 80;

pub fn directory(path: &str) -> Result<String, OperationError> {
    let path = Path::new(path).canonicalize().map_err(|error| {
        OperationError::invalid(format!("Cannot open directory {path}: {error}"))
    })?;
    if !path.is_dir() {
        return Err(OperationError::invalid(format!(
            "Not a directory: {}",
            path.display()
        )));
    }
    Ok(path.to_string_lossy().into_owned())
}

pub fn open(
    store: &Store,
    path: Option<&str>,
    id: Option<&str>,
    continue_last: bool,
) -> Result<Session, OperationError> {
    let path = path.map(directory).transpose()?;
    let session = if let Some(id) = id {
        let session = store
            .get_session(id)?
            .ok_or_else(|| OperationError::not_found(format!("Session not found: {id}")))?;
        if let Some(path) = &path {
            if *path != directory(&session.directory)? {
                return Err(OperationError::not_found(format!(
                    "Session {id} belongs to {}",
                    session.directory
                )));
            }
        }
        session
    } else {
        let path = path.map_or_else(|| directory("."), Ok)?;
        if continue_last {
            store
                .list_sessions(Some(&path))?
                .into_iter()
                .find(|session| session.parent_id.is_none())
                .ok_or_else(|| OperationError::not_found(format!("No saved sessions in {path}")))?
        } else {
            return Err("Fresh sessions must be created through the application lifecycle".into());
        }
    };
    if store.is_busy(&session.id)? {
        return Err(OperationError::busy(format!(
            "Session {} is already busy",
            session.id
        )));
    }
    // Verify the saved project still exists before entering terminal raw mode.
    directory(&session.directory)?;
    Ok(session)
}

/// CLI subprocesses inherit explicit hook correlation from the command runner.
pub fn reject_correlated_reentry(session_id: &str) -> Result<(), OperationError> {
    let invocation = std::env::var("OCMINI_HOOK_INVOCATION_ID").ok();
    let origin_session = std::env::var("OCMINI_HOOK_SESSION_ID").ok();
    if invocation.as_ref().is_some_and(|value| !value.is_empty())
        && origin_session.as_deref() == Some(session_id)
    {
        return Err(OperationError::new(
            crate::types::FailureKind::HookReentry,
            "A hook cannot synchronously wait for a prompt in its own session",
        ));
    }
    Ok(())
}

/// Open a launcher session through the resource lifecycle. Resuming is read-only.
pub async fn open_for_app(
    app: &App,
    path: Option<&str>,
    id: Option<&str>,
    continue_last: bool,
) -> Result<Session, OperationError> {
    if id.is_some() || continue_last {
        return open(&app.store, path, id, continue_last);
    }
    let path = directory(path.unwrap_or("."))?;
    create(app, Session::new("tui session", &path), None).await
}

pub fn start_sandbox(app: &App, session: &Session) -> Result<(), OperationError> {
    #[cfg(feature = "sandbox")]
    return crate::blocking::run(|| app.sandbox.start(session, app));
    #[cfg(not(feature = "sandbox"))]
    {
        let settings = disabled_sandbox(app, session)?;
        if session.sandbox.as_ref() != Some(&settings) {
            app.store.mutate_session(&session.id, |current| {
                if current.sandbox.as_ref() == Some(&settings) {
                    return Ok(false);
                }
                current.sandbox = Some(settings);
                Ok(true)
            })?;
        }
        Ok(())
    }
}

/// Sandbox choices for clients: available presets, the default `config`
/// selects, and a process-wide preset that overrides any choice. A default
/// naming a missing preset is an error, since new sessions could not start.
pub fn sandbox_choices(app: &App, config: &crate::config::Config) -> Result<Value, OperationError> {
    #[cfg(feature = "sandbox")]
    {
        let presets = app.sandbox.presets().map_err(OperationError::from)?;
        let default = app
            .sandbox
            .default_preset(config)
            .map_err(OperationError::invalid)?;
        if !presets.iter().any(|p| p == default) {
            return Err(OperationError::invalid(format!(
                "Unknown sandbox preset: {default}"
            )));
        }
        Ok(json!({
            "available": true,
            "presets": presets,
            "default": default,
            "forced": app.sandbox.forced(),
            "folder": app.sandbox.folder(),
            "restartWarning": config.sandbox_restart_warning(),
        }))
    }
    #[cfg(not(feature = "sandbox"))]
    {
        let _ = app;
        config
            .check_sandbox_support()
            .map_err(OperationError::invalid)?;
        Ok(json!({
            "available": false,
            "presets": ["off"],
            "default": "off",
            "forced": null,
            "folder": null,
            "restartWarning": config.sandbox_restart_warning(),
        }))
    }
}

/// Saved settings selecting `preset` for a new root session in `directory`.
pub fn sandbox_settings(app: &App, directory: &str, preset: &str) -> Result<Value, OperationError> {
    #[cfg(feature = "sandbox")]
    return crate::blocking::run(|| app.sandbox.settings_for(directory, preset));
    #[cfg(not(feature = "sandbox"))]
    {
        let _ = (app, directory);
        if preset != "off" {
            return Err(OperationError::sandbox_refused(
                "Sandbox startup refused: this binary was built without the sandbox feature",
            ));
        }
        Ok(json!({"preset":"off","config":{"off":true}}))
    }
}

/// Switches a root session's sandbox preset, keeping its rules.
pub fn select_sandbox(app: &App, session: &Session, preset: &str) -> Result<Value, OperationError> {
    update_sandbox(app, session, Some(preset), None)
}

/// Changes a root session's preset, its switchable rules, or both, and moves
/// the session onto the result at once: its sandbox restarts, stopping
/// background jobs, and a command running at that moment fails. Returns the
/// new saved settings.
pub fn update_sandbox(
    app: &App,
    session: &Session,
    preset: Option<&str>,
    rules: Option<Value>,
) -> Result<Value, OperationError> {
    #[cfg(feature = "sandbox")]
    return crate::blocking::run(|| app.sandbox.update(session, preset, rules, app));
    #[cfg(not(feature = "sandbox"))]
    {
        if session.parent_id.is_some() {
            return Err(OperationError::invalid(
                "A subagent session uses its parent's sandbox",
            ));
        }
        if rules.is_some() {
            return Err(OperationError::invalid(
                "Sandbox rules need a build with the sandbox feature",
            ));
        }
        let Some(preset) = preset else {
            return Ok(session.sandbox.clone().unwrap_or(Value::Null));
        };
        let settings = sandbox_settings(app, &session.directory, preset)?;
        app.store.mutate_session(&session.id, |current| {
            if current.sandbox.as_ref() == Some(&settings) {
                return Ok(false);
            }
            current.sandbox = Some(settings.clone());
            Ok(true)
        })?;
        Ok(settings)
    }
}

/// The session whose saved settings a session's sandbox follows.
pub fn sandbox_root(app: &App, session: &Session) -> Result<Session, OperationError> {
    let mut root = session.clone();
    let mut seen = std::collections::HashSet::new();
    while let Some(parent) = root.parent_id.clone() {
        if !seen.insert(parent.clone()) {
            return Err(OperationError::invalid("Session ancestry contains a cycle"));
        }
        root = app
            .store
            .get_session(&parent)?
            .ok_or_else(|| OperationError::not_found("Parent session not found"))?;
    }
    Ok(root)
}

/// What clients show about a session's sandbox: [`sandbox_choices`] for its
/// directory, the root's saved preset (null before its first turn), the
/// preset and switchable rules it runs with, and what a change would stop.
/// Subagents report their root's sandbox with `root: false`.
pub async fn sandbox_state(app: &App, session: &Session) -> Result<Value, OperationError> {
    let (mut value, root) = crate::blocking::run(|| -> Result<_, OperationError> {
        let root = sandbox_root(app, session)?;
        let config =
            crate::config::Config::load_for(&root.directory).map_err(OperationError::invalid)?;
        let mut value = sandbox_choices(app, &config)?;
        value["preset"] = root
            .sandbox
            .as_ref()
            .and_then(|saved| saved.get("preset").cloned())
            .unwrap_or(Value::Null);
        value["root"] = json!(session.parent_id.is_none());
        value["rootID"] = json!(root.id);
        // A restart interrupts every session in the tree, so any busy one
        // warrants the warning.
        let mut tree = vec![root.id.clone()];
        let mut at = 0;
        let mut busy = false;
        while at < tree.len() && !busy {
            busy = app.store.is_busy(&tree[at])?;
            tree.extend(app.store.children(&tree[at])?.into_iter().map(|c| c.id));
            at += 1;
        }
        value["busy"] = json!(busy);
        value["rules"] = json!([]);
        value["summaries"] = json!([]);
        value["effective"] = value["default"].clone();
        value["off"] = json!(value["effective"] == "off");
        #[cfg(feature = "sandbox")]
        match app.sandbox.effective(&root) {
            Ok(settings) => {
                value["effective"] = settings["preset"].clone();
                value["off"] =
                    json!(settings["preset"] == "off" || settings["config"]["off"] == true);
                value["summaries"] = json!(crate::sandbox::describe(&settings["rules"]));
                value["rules"] = settings.get("rules").cloned().unwrap_or(json!([]));
                value["config"] = settings["config"].clone();
            }
            Err(error) => value["error"] = json!(error.message),
        }
        Ok((value, root))
    })?;
    value["jobs"] = json!(sandbox_jobs(app, &root).await?);
    Ok(value)
}

/// Background jobs, inside or outside a sandbox, that changing `root`'s
/// sandbox would stop.
pub async fn sandbox_jobs(app: &App, root: &Session) -> Result<usize, OperationError> {
    let host = crate::blocking::run(|| -> Result<usize, OperationError> {
        let mut ids = vec![root.id.clone()];
        let mut at = 0;
        while at < ids.len() {
            ids.extend(app.store.children(&ids[at])?.into_iter().map(|c| c.id));
            at += 1;
        }
        Ok(ids.iter().map(|id| crate::tools::running_jobs(id)).sum())
    })?;
    #[cfg(feature = "sandbox")]
    return Ok(host + app.sandbox.running_jobs(&root.id).await);
    #[cfg(not(feature = "sandbox"))]
    Ok(host)
}

fn save_new_session(app: &App, session: &mut Session) -> Result<(), OperationError> {
    #[cfg(feature = "sandbox")]
    return crate::blocking::run(|| app.sandbox.create_session(session, app));
    #[cfg(not(feature = "sandbox"))]
    {
        session.sandbox = Some(disabled_sandbox(app, session)?);
        app.store.create_session(session)
    }
}

#[cfg(not(feature = "sandbox"))]
fn disabled_sandbox(app: &App, session: &Session) -> Result<Value, OperationError> {
    let refusal = || {
        OperationError::sandbox_refused(
            "Sandbox startup refused: this binary was built without the sandbox feature",
        )
    };
    // The full build keeps a session's switchable rules while its sandbox is
    // off; they stay saved for a build that can apply them.
    let is_off = |value: &Value| {
        value.as_object().is_some_and(|o| {
            o.len() == 2 || (o.len() == 3 && o.get("rules").is_some_and(Value::is_array))
        }) && value["preset"].as_str().is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }) && value["config"] == json!({"off":true})
    };
    let mut parent = session.parent_id.clone();
    let mut inherited = None;
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = parent {
        if id == session.id || !seen.insert(id.clone()) {
            return Err(refusal());
        }
        let ancestor = app
            .store
            .get_session(&id)?
            .ok_or_else(|| OperationError::not_found("Parent session not found"))?;
        if ancestor.sandbox.is_some() {
            inherited = ancestor.sandbox;
        }
        parent = ancestor.parent_id;
    }
    if let Some(settings) = inherited {
        return if is_off(&settings) {
            Ok(settings)
        } else {
            Err(refusal())
        };
    }
    if std::env::var("OCMINI_SANDBOX_PRESET").as_deref() != Ok("off") {
        if let Some(settings) = &session.sandbox {
            return if is_off(settings) {
                Ok(settings.clone())
            } else {
                Err(refusal())
            };
        }
    }
    app.config
        .check_sandbox_support()
        .map_err(OperationError::sandbox_refused)?;
    Ok(json!({"preset":"off","config":{"off":true}}))
}

/// User/resource creation; automatic accounting and title updates use Store directly.
pub fn set_status(app: &App, sid: &str, status: event::SessionStatus) {
    let mut statuses = app.statuses.lock().unwrap_or_else(|e| e.into_inner());
    match status {
        event::SessionStatus::Idle => {
            statuses.remove(sid);
        }
        _ => {
            statuses.insert(sid.to_owned(), status.clone());
        }
    }
    drop(statuses);
    app.hooks.emit(
        event::Session::Status {
            session_id: sid,
            status: &status,
        },
        &app.session_context(sid, json!({})),
    );
}

pub async fn create(
    app: &App,
    mut session: Session,
    metadata: Option<&Value>,
) -> Result<Session, OperationError> {
    if let Some(metadata) = metadata {
        apply_public_fields(&mut session, &json!({"metadata":metadata}), false)?;
    }
    let app = app.for_directory(&session.directory)?;
    validate_parent(&app, &session)?;
    let context =
        json!({"directory":session.directory,"sessionID":session.id,"parentID":session.parent_id});
    let input = app
        .hooks
        .run(
            crate::sessions::hooks::SESSION_CREATE_BEFORE,
            &context,
            json!({"title":session.title,"metadata":session.extra,"permission":session.permission}),
            None,
        )
        .await?
        .input;
    apply_public_fields(&mut session, &input, true)?;
    validate_parent(&app, &session)?;
    save_new_session(&app, &mut session)?;
    app.hooks
        .emit(event::Session::Created { info: &session }, &context);
    Ok(session)
}

fn validate_parent(app: &App, session: &Session) -> Result<(), OperationError> {
    if let Some(parent) = &session.parent_id {
        let parent = app
            .store
            .get_session(parent)?
            .ok_or_else(|| OperationError::not_found("Parent session not found"))?;
        if directory(&parent.directory)? != directory(&session.directory)? {
            return Err(OperationError::not_found(
                "Parent session not found in this directory",
            ));
        }
    }
    Ok(())
}

fn apply_public_fields(
    session: &mut Session,
    input: &Value,
    title_allowed: bool,
) -> Result<(), OperationError> {
    if title_allowed {
        if let Some(title) = input.get("title") {
            session.title = title
                .as_str()
                .ok_or_else(|| OperationError::invalid("title must be a string"))?
                .into();
        }
    }
    if let Some(archived) = input.get("archived") {
        let archived = archived
            .as_bool()
            .ok_or_else(|| OperationError::invalid("archived must be boolean"))?;
        if archived {
            session
                .time
                .extra
                .entry("archived")
                .or_insert_with(|| json!(crate::types::now_ms()));
        } else {
            session.time.extra.remove("archived");
        }
    }
    if let Some(metadata) = input.get("metadata") {
        let metadata = metadata
            .as_object()
            .ok_or_else(|| OperationError::invalid("metadata must be an object"))?;
        // These flattened keys are authority or persisted runtime state, never public metadata.
        const RESERVED: &[&str] = &[
            "id",
            "slug",
            "projectID",
            "directory",
            "path",
            "parentID",
            "permission",
            "title",
            "version",
            "time",
            "tokens",
            "cost",
            "revert",
            "share",
            "summary",
            "ocminiTitleSource",
            "ocminiSandbox",
        ];
        if metadata.keys().any(|key| RESERVED.contains(&key.as_str())) {
            return Err(OperationError::invalid(
                "metadata contains a reserved session field",
            ));
        }
        let mut fields: serde_json::Map<String, Value> = session
            .extra
            .iter()
            .filter(|(key, _)| RESERVED.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        fields.extend(
            metadata
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        session.extra = fields;
    }
    Ok(())
}

pub async fn update(
    app: &App,
    source: &Session,
    requested: Value,
) -> Result<Session, OperationError> {
    let app = app.for_directory(&source.directory)?;
    if !requested.is_object() {
        return Err(OperationError::invalid("Session body must be an object"));
    }
    // Validate before a handler runs. Permission authority is visible but immutable to hooks.
    let mut validated = source.clone();
    apply_public_fields(&mut validated, &requested, true)?;
    let permission: Option<Vec<PermissionRule>> = requested
        .get("permission")
        .map(crate::permission::parse_rules)
        .transpose()
        .map_err(OperationError::invalid)?;
    let title_requested = requested.get("title").is_some();
    let metadata_requested = requested.get("metadata").is_some();
    let context =
        json!({"directory":source.directory,"sessionID":source.id,"parentID":source.parent_id});
    let input = app
        .hooks
        .run(
            crate::sessions::hooks::SESSION_UPDATE_BEFORE,
            &context,
            requested,
            None,
        )
        .await?
        .input;
    if (!title_requested && input.get("title").is_some())
        || (!metadata_requested && input.get("metadata").is_some())
    {
        return Err(OperationError::invalid(
            "Session hooks may only change explicitly requested fields",
        ));
    }
    let session = app
        .store
        .mutate_session(&source.id, |session| {
            apply_public_fields(session, &input, title_requested)?;
            if title_requested {
                session.title_source = Some(crate::types::TitleSource::Explicit);
            }
            if let Some(permission) = permission {
                session.permission = Some(permission);
            }
            Ok(true)
        })?
        .ok_or_else(|| OperationError::not_found("Session not found"))?;
    app.hooks
        .emit(event::Session::Updated { info: &session }, &context);
    if app.v2.enabled(&session.id) {
        if source.title != session.title {
            app.v2.emit(
                &session.id,
                "session.renamed",
                json!({"sessionID":session.id,"title":session.title}),
                true,
            );
        }
        if source.extra != session.extra {
            app.v2.emit(
                &session.id,
                "session.metadata.updated",
                json!({"sessionID":session.id,"metadata":session.extra}),
                true,
            );
        }
        if source.permission.as_ref().map(|p| json!(p))
            != session.permission.as_ref().map(|p| json!(p))
        {
            app.v2.emit(&session.id,"session.permissions",json!({"sessionID":session.id,"permissions":crate::v2::wire::rules_out(session.permission.as_deref().unwrap_or_default())}),true);
        }
        if source.time.extra.get("archived") != session.time.extra.get("archived") {
            app.v2.emit(
                &session.id,
                if session.time.extra.contains_key("archived") {
                    "session.archived"
                } else {
                    "session.unarchived"
                },
                json!({"sessionID":session.id}),
                true,
            );
        }
    }
    Ok(session)
}

pub async fn fork(
    app: &App,
    source: &Session,
    boundary: Option<&str>,
) -> Result<Session, OperationError> {
    fork_inner(app, source, boundary, false).await
}

pub async fn fork_v2(
    app: &App,
    source: &Session,
    boundary: Option<&str>,
) -> Result<Session, OperationError> {
    fork_inner(app, source, boundary, true).await
}

async fn fork_inner(
    app: &App,
    source: &Session,
    boundary: Option<&str>,
    v2: bool,
) -> Result<Session, OperationError> {
    let app = app.for_directory(&source.directory)?;
    if app.store.is_busy(&source.id)? {
        return Err(OperationError::busy("Session is busy"));
    }
    if let Some(boundary) = boundary {
        if app.store.message_owner(boundary)?.as_deref() != Some(&source.id) {
            return Err(OperationError::not_found("Fork boundary message not found"));
        }
    }
    let context =
        json!({"directory":source.directory,"sessionID":source.id,"parentID":source.parent_id});
    let input = app.hooks.run(crate::sessions::hooks::SESSION_FORK_BEFORE, &context,
        json!({"title":format!("{} (fork)",source.title),"sourceID":source.id,"messageID":boundary}), None).await?.input;
    let title = input["title"]
        .as_str()
        .ok_or_else(|| OperationError::invalid("title must be a string"))?;
    let input = app
        .hooks
        .run(
            crate::sessions::hooks::SESSION_CREATE_BEFORE,
            &context,
            json!({"title":title,"metadata":{},"permission":source.permission}),
            None,
        )
        .await?
        .input;
    let mut fields = source.clone();
    // A stored child's snapshot can predate its root's last explicit selection.
    let mut parent = source.parent_id.clone();
    let mut seen = std::collections::HashSet::from([source.id.clone()]);
    while let Some(id) = parent {
        if !seen.insert(id.clone()) {
            return Err(OperationError::invalid("Session ancestry contains a cycle"));
        }
        let ancestor = app
            .store
            .get_session(&id)?
            .ok_or_else(|| OperationError::not_found("Parent session not found"))?;
        if ancestor.sandbox.is_some() {
            fields.sandbox = ancestor.sandbox;
        }
        parent = ancestor.parent_id;
    }
    fields.extra.clear();
    apply_public_fields(&mut fields, &input, true)?;
    let fork = {
        let mut fork = crate::store::new_fork(source);
        fork.title = fields.title;
        fork.sandbox = fields.sandbox;
        fork.extra.extend(fields.extra);
        fork
    };
    // A v2 fork inherits the source's selections and instructions and records
    // where it was cut, taken from the same snapshot as the copied history.
    let save = |fork| {
        app.store
            .try_fork_with(source, boundary, fork, v2, |source_state, history| {
                let Some(mut state) = source_state else {
                    return Ok(None);
                };
                if let Some(state) = state.as_object_mut() {
                    for key in ["revert", "outcome", "busy", "idle", "fork"] {
                        state.remove(key);
                    }
                }
                let cut = match boundary {
                    Some(id) => Some(json!({"type":"before","messageID":id})),
                    None => history
                        .iter()
                        .rev()
                        .find(|m| crate::v2::wire::message(m).is_some())
                        .map(|m| json!({"type":"through","messageID":m.info.id})),
                };
                if let Some(cut) = cut {
                    state["fork"] = json!({"sessionID":source.id,"boundary":cut});
                }
                Ok(Some(state))
            })
    };
    #[cfg(feature = "sandbox")]
    let session = crate::blocking::run(|| app.sandbox.save_fork(fork, &app, save))?;
    #[cfg(not(feature = "sandbox"))]
    let session = {
        let mut fork = fork;
        fork.sandbox = Some(disabled_sandbox(&app, &fork)?);
        save(fork)?
    };
    let created_context =
        json!({"directory":session.directory,"sessionID":session.id,"parentID":session.parent_id});
    app.hooks
        .emit(event::Session::Created { info: &session }, &created_context);
    app.hooks.emit(
        event::Session::Forked {
            source_id: &source.id,
            session_id: &session.id,
            message_id: boundary,
        },
        &created_context,
    );
    Ok(session)
}

/// A session and its descendants, parents before children.
fn tree(store: &Store, root: &Session) -> Result<Vec<Session>, OperationError> {
    let mut sessions = vec![root.clone()];
    let mut ids = std::collections::HashSet::from([root.id.clone()]);
    let mut index = 0;
    while index < sessions.len() {
        for child in store.children(&sessions[index].id)? {
            if !ids.insert(child.id.clone()) {
                return Err("Session ancestry contains a cycle".into());
            }
            sessions.push(child);
        }
        index += 1;
    }
    Ok(sessions)
}

pub async fn delete(app: &App, session: &Session) -> Result<(), OperationError> {
    delete_inner(app, session, true, |_| async { Ok(()) }).await
}

pub async fn delete_stopping<F, Fut>(
    app: &App,
    session: &Session,
    stop: F,
) -> Result<(), OperationError>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(), OperationError>>,
{
    delete_inner(app, session, false, stop).await
}

async fn delete_inner<F, Fut>(
    app: &App,
    session: &Session,
    require_idle_before_hooks: bool,
    stop: F,
) -> Result<(), OperationError>
where
    F: FnOnce(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(), OperationError>>,
{
    let sessions = tree(&app.store, session)?;
    // Cascade vetoes all run before the transaction or process cleanup begins.
    if require_idle_before_hooks {
        for session in &sessions {
            if app.store.is_busy(&session.id)? {
                return Err(OperationError::busy("Session or a child session is busy"));
            }
        }
    }
    let scopes = sessions
        .iter()
        .map(|session| app.for_directory(&session.directory))
        .collect::<Result<Vec<_>, _>>()?;
    for (session, scoped) in sessions.iter().zip(&scopes) {
        let context = json!({"directory":session.directory,"sessionID":session.id,"parentID":session.parent_id});
        scoped
            .hooks
            .run(
                crate::sessions::hooks::SESSION_DELETE_BEFORE,
                &context,
                json!({"info":session}),
                None,
            )
            .await?;
    }
    let id_list: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
    // Hold the whole tree's leases before stopping anything. Stopping local
    // work cancels its queue, so the delete must not be refused afterwards
    // because another instance claimed part of the tree meanwhile.
    app.store.fence(&id_list)?;
    // Keep the fence through runtime cleanup so a recreated ID cannot start
    // using resources being removed. It also ends if the request is dropped
    // while local work stops.
    struct Unfence<'a>(&'a Store, &'a [String]);
    impl Drop for Unfence<'_> {
        fn drop(&mut self) {
            self.0.unfence(self.1);
        }
    }
    let _fence = Unfence(&app.store, &id_list);
    // No session joins a fenced tree. One that joined before the fence
    // would make the delete fail after stopping work, so refuse it now,
    // while nothing has been cancelled.
    let mut fenced: Vec<_> = tree(&app.store, session)?
        .into_iter()
        .map(|session| session.id)
        .collect();
    let mut expected = id_list.clone();
    fenced.sort();
    expected.sort();
    if fenced != expected {
        return Err(OperationError::busy(
            "Session descendants changed during delete hooks; retry deletion",
        ));
    }
    let settled = async {
        // Stopping can outlast a lease. Renew the fence as a drain renews
        // its own lease, so no other instance takes an idle session of the
        // tree after its queued input was cancelled here.
        let stopping = stop(id_list.clone());
        tokio::pin!(stopping);
        let mut renew = tokio::time::interval(std::time::Duration::from_secs(20));
        renew.tick().await;
        loop {
            tokio::select! {
                stopped = &mut stopping => break stopped?,
                _ = renew.tick() => app.store.renew_fence(&id_list)?,
            }
        }
        app.store.renew_fence(&id_list)?;
        if !require_idle_before_hooks {
            for session in &sessions {
                if app.store.is_busy(&session.id)? {
                    return Err(OperationError::busy("Session or a child session is busy"));
                }
            }
        }
        let v2_events = sessions
            .iter()
            .map(|s| app.v2.prepare_delete(s))
            .collect::<Result<Vec<_>, _>>()?;
        if !app.store.delete_session_checked(&session.id, &id_list)? {
            return Err(OperationError::not_found("Session not found"));
        }
        Ok(v2_events)
    }
    .await;
    let v2_events = settled?;
    for (session, frame) in sessions.iter().zip(v2_events) {
        if let Some(frame) = frame {
            app.v2.deleted(&session.id, frame);
        }
    }
    for (session, scoped) in sessions.iter().zip(&scopes) {
        crate::tools::cancel_background_jobs(&session.id);
        app.effects.end(&session.id);
        // Ending a runner waits briefly for it to stop its background jobs.
        #[cfg(feature = "sandbox")]
        crate::blocking::run(|| app.sandbox.end(&session.id));
        let context = json!({"directory":session.directory,"sessionID":session.id,"parentID":session.parent_id});
        scoped
            .hooks
            .emit(event::Session::Deleted { info: session }, &context);
    }
    Ok(())
}

/// True when a title came from the launcher rather than from the user. A fork
/// of a placeholder session is a placeholder too. Naming a session is the only
/// job that looks at this, so it is the whole once-only rule.
pub fn is_placeholder(title: &str) -> bool {
    let title = title.trim_end_matches(" (fork)");
    title.trim().is_empty() || PLACEHOLDER_TITLES.contains(&title)
}

pub fn can_auto_title(session: &Session) -> bool {
    session.title_source.is_none()
        && session.extra.get("ocminiTitleExplicit") != Some(&json!(true))
        && is_placeholder(&session.title)
}

/// The text of a prompt's text parts, in order.
pub fn prompt_text(parts: &[Value]) -> String {
    crate::types::text_parts(parts)
        .collect::<Vec<_>>()
        .join("\n")
}

/// First non-empty trimmed line, shortened to fit a session title.
fn first_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let title: String = line.chars().take(TITLE_MAX).collect();
    Some(title.trim_end().to_string())
}

/// First non-empty line of a prompt, shortened for a session title. `None`
/// when the prompt carries no text, such as an image-only one.
pub fn title_from_prompt(parts: &[Value]) -> Option<String> {
    first_line(&prompt_text(parts))
}

/// Title from a model's reply: its first line, after dropping chat-template
/// control tokens a reasoning model leaked into the text channel. A dangling
/// opener means the reply is the tail of the model's thinking, so the title
/// is what follows the last one. The tokens are built from escapes so this
/// source file never contains them.
pub fn title_from_reply(reply: &str) -> Option<String> {
    const CONTROL: [&str; 2] = ["<\u{5c}im_start\u{5c}>", "<\u{5c}im_end\u{5c}>"];
    let mut text = reply;
    for tag in CONTROL {
        while let Some(index) = text.find(tag) {
            text = &text[index + tag.len()..];
        }
    }
    first_line(text)
}

/// Name a session, keeping a title the user chose (`--title`,
/// `PATCH /session`). Returns the updated session when renamed.
pub fn set_title(store: &Store, id: &str, title: &str) -> Result<Option<Session>, OperationError> {
    store.mutate_session(id, |session| {
        if !can_auto_title(session) {
            return Ok(false);
        }
        session.title = title.to_owned();
        session.title_source = Some(crate::types::TitleSource::Automatic);
        Ok(true)
    })
}

/// Name a freshly launched session after its prompt, so the resume list shows
/// the topic instead of `tui session`.
pub fn auto_title(
    store: &Store,
    id: &str,
    parts: &[Value],
) -> Result<Option<Session>, OperationError> {
    match title_from_prompt(parts) {
        Some(title) => set_title(store, id, &title),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MessageInfo, MessageWithParts};

    #[test]
    fn public_metadata_cannot_replace_authority_or_remove_bookkeeping() {
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        let mut session = store.create_session_owned("initial", "/project");
        session
            .extra
            .insert("revert".into(), json!({"messageID":"saved"}));
        for key in [
            "id",
            "directory",
            "parentID",
            "permission",
            "time",
            "cost",
            "revert",
        ] {
            let original = serde_json::to_value(&session).unwrap();
            assert!(apply_public_fields(
                &mut session,
                &json!({"metadata":{(key):"replacement"}}),
                true
            )
            .is_err());
            assert_eq!(serde_json::to_value(&session).unwrap(), original);
        }
        apply_public_fields(
            &mut session,
            &json!({"title":"requested", "metadata":{"topic":"rust"}}),
            true,
        )
        .unwrap();
        assert_eq!(session.title, "requested");
        assert_eq!(session.extra["topic"], "rust");
        assert_eq!(session.extra["revert"]["messageID"], "saved");
    }

    #[test]
    fn continue_selects_latest_parent_in_the_current_project() {
        let project = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        let older = store.create_session_owned("older", &path);
        let mut latest = store.create_session_owned("latest", &path);
        latest.time.updated = Some(older.time.created + 10);
        store.update_session(&latest).unwrap();
        let mut child = store.create_session_owned("child", &path);
        child.parent_id = Some(latest.id.clone());
        child.time.updated = Some(older.time.created + 20);
        store.update_session(&child).unwrap();
        store.create_session_owned("another project", "/elsewhere");
        assert_eq!(open(&store, Some(&path), None, true).unwrap().id, latest.id);
        assert_ne!(
            store.create_session_owned("tui session", &path).id,
            latest.id
        );
    }

    #[test]
    fn resume_keeps_the_saved_directory_and_transcript_across_restart() {
        let project = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let database = project.path().join("sessions.db");
        let store = Store::open(&database, "first").unwrap();
        let session = store.create_session_owned("tui session", &path);
        store.add_message(&MessageWithParts {
            info: MessageInfo {
                id: "previous".into(), session_id: session.id.clone(), role: "user".into(),
                ..Default::default()
            },
            parts: vec![serde_json::json!({"id": "part", "messageID": "previous", "sessionID": session.id, "type": "text", "text": "remember this"})],
        }).unwrap();
        drop(store);
        let store = Store::open(&database, "second").unwrap();
        let resumed = open(&store, None, Some(&session.id), false).unwrap();
        assert_eq!(resumed.directory, path);
        assert_eq!(
            store.messages(&resumed.id).unwrap()[0].parts[0]["text"],
            "remember this"
        );
        assert_eq!(store.list_sessions(None).unwrap().len(), 1);
    }

    #[test]
    fn resume_reports_missing_busy_and_mismatched_sessions() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        assert!(open(&store, Some(&path), None, true)
            .unwrap_err()
            .contains("No saved sessions"));
        assert!(open(&store, None, Some("missing"), false)
            .unwrap_err()
            .contains("Session not found"));
        let session = store.create_session_owned("tui session", &path);
        assert!(
            open(&store, other.path().to_str(), Some(&session.id), false)
                .unwrap_err()
                .contains("belongs to")
        );
        store.claim(&session.id).unwrap();
        assert!(open(&store, None, Some(&session.id), false)
            .unwrap_err()
            .contains("already busy"));
    }

    #[test]
    fn continue_breaks_equal_timestamps_by_creation_order() {
        let project = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        let mut first = store.create_session_owned("first", &path);
        let mut second = store.create_session_owned("second", &path);
        for session in [&mut first, &mut second] {
            session.time.updated = Some(1);
            store.update_session(session).unwrap();
        }
        assert_eq!(open(&store, Some(&path), None, true).unwrap().id, second.id);
    }

    #[test]
    fn first_prompt_names_the_session_for_the_resume_list() {
        let project = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        let session = store.create_session_owned("tui session", &path);
        assert_eq!(session.title, "tui session");
        let prompt =
            [serde_json::json!({"type":"text","text":"  \nFix the resume picker\nkeep scrolling"})];

        let titled = auto_title(&store, &session.id, &prompt).unwrap().unwrap();
        assert_eq!(titled.title, "Fix the resume picker");
        assert_eq!(
            store.get_session(&session.id).unwrap().unwrap().title,
            "Fix the resume picker"
        );
        // The title summarizes the session, so a later prompt keeps it.
        let later = [serde_json::json!({"type":"text","text":"and the tests?"})];
        assert!(auto_title(&store, &session.id, &later).unwrap().is_none());
    }

    #[test]
    fn titles_come_from_the_first_line_of_the_prompt() {
        let text = |text: &str| vec![serde_json::json!({"type": "text", "text": text})];
        assert_eq!(
            title_from_prompt(&text("Fix the TUI\nsecond line")).as_deref(),
            Some("Fix the TUI")
        );
        assert_eq!(
            title_from_prompt(&text("   \n\t\n  padded  ")).as_deref(),
            Some("padded")
        );
        assert_eq!(title_from_prompt(&text("")).map(|t| t.len()), None);
        // An image-only prompt has nothing to name the session after.
        assert_eq!(
            title_from_prompt(&[
                serde_json::json!({"type":"file","url":"file:///a.png","mime":"image/png"})
            ]),
            None
        );
        let long = title_from_prompt(&text(&"x".repeat(300))).unwrap();
        assert_eq!(long.chars().count(), TITLE_MAX);
    }

    #[test]
    fn a_title_the_user_chose_survives_the_first_prompt() {
        let project = tempfile::tempdir().unwrap();
        let path = directory(project.path().to_str().unwrap()).unwrap();
        let store = Store::open(Path::new(":memory:"), "test").unwrap();
        let prompt = [serde_json::json!({"type":"text","text":"summarize it"})];
        let named = store.create_session_owned("Review the plan", &path);
        assert!(auto_title(&store, &named.id, &prompt).unwrap().is_none());
        // A launcher placeholder, and a fork of one, are both renamed.
        for title in ["run", "New session", "tui session (fork)", "  "] {
            let session = store.create_session_owned(title, &path);
            assert_eq!(
                auto_title(&store, &session.id, &prompt)
                    .unwrap()
                    .unwrap()
                    .title,
                "summarize it",
                "{title}"
            );
        }
        // A prompt with no text leaves the session alone.
        let image = store.create_session_owned("run", &path);
        let image_only =
            [serde_json::json!({"type":"file","url":"file:///a.png","mime":"image/png"})];
        assert!(auto_title(&store, &image.id, &image_only)
            .unwrap()
            .is_none());
        assert_eq!(store.get_session(&image.id).unwrap().unwrap().title, "run");
    }

    #[test]
    fn reply_titles_drop_leaked_control_tokens() {
        // The tokens are built from escapes so this file stays clean.
        let (open, close) = ("<\u{5c}im_start\u{5c}>", "<\u{5c}im_end\u{5c}>");
        assert_eq!(
            title_from_reply("Fix the picker").as_deref(),
            Some("Fix the picker")
        );
        assert_eq!(
            title_from_reply(&format!(
                "{open}thinking words{close}\nFix the picker\nmore"
            ))
            .as_deref(),
            Some("Fix the picker")
        );
        // A dangling opener (closed pair never streamed) keeps the tail.
        assert_eq!(
            title_from_reply(&format!("plan words{open}\nFix the picker")).as_deref(),
            Some("Fix the picker")
        );
        assert_eq!(title_from_reply(&format!("{open}\n{open}  \n")), None);
        assert_eq!(title_from_reply("   \n  "), None);
    }

    #[test]
    fn prompt_text_joins_text_parts() {
        let parts = vec![
            serde_json::json!({"type": "text", "text": "Fix the picker"}),
            serde_json::json!({"type": "file", "url": "file:///a.png", "mime": "image/png"}),
            serde_json::json!({"type": "text", "text": "and keep scrolling"}),
        ];
        assert_eq!(prompt_text(&parts), "Fix the picker\nand keep scrolling");
        assert_eq!(title_from_prompt(&parts).as_deref(), Some("Fix the picker"));
    }
}
