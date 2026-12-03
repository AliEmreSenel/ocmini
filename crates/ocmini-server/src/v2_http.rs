use crate::{config::Config, engine::App, server::AppState, types::*};
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{delete, get, post, put},
    Json, Router,
};
use ocmini_core::v2::{wire, Input};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

pub struct Error {
    status: StatusCode,
    value: Value,
}
type Result<T> = std::result::Result<T, Error>;
impl From<OperationError> for Error {
    fn from(error: OperationError) -> Self {
        let (status, tag) = match error.kind {
            FailureKind::Invalid | FailureKind::SandboxRefused => {
                (StatusCode::BAD_REQUEST, "InvalidRequestError")
            }
            FailureKind::NotFound => (StatusCode::NOT_FOUND, "NotFoundError"),
            FailureKind::Busy => (StatusCode::CONFLICT, "SessionBusyError"),
            FailureKind::Conflict => (StatusCode::CONFLICT, "ConflictError"),
            FailureKind::HookReentry => (StatusCode::CONFLICT, "HookReentryError"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "UnknownError"),
        };
        Self {
            status,
            value: json!({"_tag":tag,"message":error.message}),
        }
    }
}
impl From<crate::error::HttpError> for Error {
    fn from(error: crate::error::HttpError) -> Self {
        OperationError::new(error.kind, error.message).into()
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.status, Json(self.value)).into_response()
    }
}
fn invalid(message: impl Into<String>) -> Error {
    OperationError::invalid(message).into()
}
fn missing(tag: &str, sid: &str, key: &str, id: &str) -> Error {
    Error {
        status: StatusCode::NOT_FOUND,
        value: json!({"_tag":tag,"sessionID":sid,key:id,"message":format!("{tag}: {id}")}),
    }
}
fn required(st: &AppState, id: &str) -> Result<Session> {
    let s = st
        .app
        .store
        .get_session(id)?
        .ok_or_else(|| missing("SessionNotFoundError", id, "sessionID", id))?;
    st.app.v2.enable(id)?;
    Ok(s)
}
fn directory(query: &HashMap<String, String>) -> Result<String> {
    let directory = query
        .get("location[directory]")
        .or_else(|| query.get("directory"))
        .map(String::as_str)
        .unwrap_or(".");
    crate::sessions::directory(directory).map_err(Into::into)
}
fn data(value: Value) -> Json<Value> {
    Json(json!({"data":value}))
}
fn located(directory: &str, value: Value) -> Json<Value> {
    Json(json!({"location":{"directory":directory},"data":value}))
}
/// A JSON request body whose rejections use the tagged v2 error shape that
/// typed clients decode, instead of axum's plain-text responses.
struct Body(Value);
fn body_rejection(rejection: axum::extract::rejection::JsonRejection) -> Error {
    Error {
        status: rejection.status(),
        value: json!({"_tag":"InvalidRequestError","message":rejection.body_text()}),
    }
}
impl<S: Send + Sync> axum::extract::FromRequest<S> for Body {
    type Rejection = Error;
    async fn from_request(
        request: axum::extract::Request,
        state: &S,
    ) -> std::result::Result<Self, Error> {
        <Json<Value> as axum::extract::FromRequest<S>>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(body_rejection)
    }
}
impl<S: Send + Sync> axum::extract::OptionalFromRequest<S> for Body {
    type Rejection = Error;
    async fn from_request(
        request: axum::extract::Request,
        state: &S,
    ) -> std::result::Result<Option<Self>, Error> {
        <Json<Value> as axum::extract::OptionalFromRequest<S>>::from_request(request, state)
            .await
            .map(|value| value.map(|Json(value)| Self(value)))
            .map_err(body_rejection)
    }
}
// The official Effect client encodes omitted optional payload fields as null.
fn optional<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.get(key).filter(|value| !value.is_null())
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/info", get(info))
        .route("/api/event", get(events))
        .route("/api/config", get(config_entries))
        .route("/api/model", get(models))
        .route("/api/model/default", get(default_model))
        .route("/api/provider", get(providers))
        .route("/api/provider/{id}", get(provider_get))
        .route("/api/agent", get(agents))
        .route("/api/agent/{id}", get(agent_get))
        .route("/api/skill", get(skills))
        .route("/api/command", get(commands))
        .route("/api/mcp", get(mcp_list))
        .route("/api/permission/request", get(permission_requests))
        .route("/api/session", get(list).post(create))
        .route("/api/session/active", get(active))
        .route(
            "/api/session/{sid}",
            get(session).patch(update).delete(remove),
        )
        .route("/api/session/{sid}/model", post(select_model))
        .route("/api/session/{sid}/agent", post(select_agent))
        .route("/api/session/{sid}/move", post(relocate))
        .route("/api/session/{sid}/prompt", post(prompt))
        .route("/api/session/{sid}/synthetic", post(synthetic))
        .route("/api/session/{sid}/command", post(command))
        .route("/api/session/{sid}/compact", post(compact))
        .route("/api/session/{sid}/interrupt", post(interrupt))
        .route("/api/session/{sid}/context", get(session_context))
        .route("/api/session/{sid}/message", get(messages))
        .route("/api/session/{sid}/message/{mid}", get(message_get))
        .route("/api/session/{sid}/fork", post(fork))
        .route("/api/session/{sid}/revert/stage", post(revert_stage))
        .route("/api/session/{sid}/revert/commit", post(revert_commit))
        .route("/api/session/{sid}/revert", delete(revert_clear))
        .route("/api/session/{sid}/inbox", get(inbox))
        .route(
            "/api/session/{sid}/inbox/{id}",
            axum::routing::patch(update_input).delete(cancel_input),
        )
        .route("/api/session/{sid}/permission", get(permissions))
        .route(
            "/api/session/{sid}/permission/{id}/reply",
            post(permission_reply),
        )
        .route("/api/session/{sid}/form", get(forms))
        .route("/api/session/{sid}/form/{id}", delete(form_cancel))
        .route("/api/session/{sid}/form/{id}/reply", post(form_reply))
        .route("/api/experimental/session/{sid}/wait", post(wait))
        .route(
            "/api/experimental/session/{sid}/instructions/entries",
            get(instructions),
        )
        .route(
            "/api/experimental/session/{sid}/instructions/entries/{key}",
            put(instruction_put).delete(instruction_remove),
        )
        .route(
            "/api/experimental/mcp/{name}",
            put(mcp_add).delete(mcp_remove),
        )
        .route("/api/experimental/mcp/{name}/connect", post(mcp_connect))
        .route(
            "/api/experimental/mcp/{name}/disconnect",
            post(mcp_disconnect),
        )
}
async fn info(State(st): State<AppState>) -> Json<Value> {
    let urls: Vec<&str> = st.listen_url.as_deref().into_iter().collect();
    Json(
        json!({"version":crate::OPENCODE_COMPAT_VERSION,"pid":std::process::id(),"urls":urls,"paths":{"tmp":std::env::temp_dir()},"capabilities":{"persistentPty":false}}),
    )
}
async fn config_entries(Query(query): Query<HashMap<String, String>>) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let entries = Config::entries_for(&dir).map_err(OperationError::invalid)?;
    Ok(Json(json!(entries)))
}
async fn events(
    State(st): State<AppState>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Response> {
    let mut rx = st.app.v2.subscribe();
    let types: Vec<String> = query
        .into_iter()
        .filter(|(key, _)| key == "types")
        .flat_map(|(_, value)| {
            value
                .split(',')
                .map(|part| part.trim().to_owned())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();
    let stream = async_stream::stream! {
        // Always emit the initial server.connected handshake even when ?types= filters events.
        yield Ok::<Event,std::io::Error>(Event::default().data(json!({"id":hex_id("evt_"),"created":now_ms(),"type":"server.connected","data":{}}).to_string()));
        loop {
            tokio::select! {
                _=st.shutdown.cancelled()=>break,
                value=rx.recv()=>match value {
                    Ok(Ok(frame))=>{
                        let selected=types.is_empty() || types.iter().any(|t| t == &frame.kind);
                        if selected {yield Ok(Event::default().data(frame.json.as_str()));}
                    },
                    Ok(Err(error))=>{yield Err(std::io::Error::other(error.to_string()));break;},
                    Err(error)=>{yield Err(std::io::Error::other(error.to_string()));break;}
                }
            }
        }
    };
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(response)
}
async fn catalog(st: &AppState, dir: &str) -> Result<Config> {
    let config = Config::load_for(dir).map_err(OperationError::invalid)?;
    let (config, errors) = crate::provider::discover_models(&config, &st.app.auth).await;
    if config.catalog().is_empty() && !errors.is_empty() {
        return Err(OperationError::from(errors.join("; ")).into());
    }
    Ok(config)
}
fn connected_models(st: &AppState, cfg: &Config) -> Vec<Value> {
    let connected_list = st.app.auth.connected_for(cfg);
    let connected: std::collections::HashSet<&str> =
        connected_list.iter().map(String::as_str).collect();
    cfg.catalog()
        .into_iter()
        .filter(|m| {
            m["providerID"]
                .as_str()
                .is_some_and(|p| connected.contains(p))
        })
        .map(|m| {
            let variants: Vec<_> = m["variants"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(id, _)| json!({"id":id}))
                .collect();
            let mut model = json!({"id":m["modelID"],"modelID":m["modelID"],"providerID":m["providerID"],"name":m["name"],"variants":variants,"time":{"released":m["time"]["released"].as_i64().unwrap_or(0)},"cost":[],"status":"active","enabled":true,"capabilities":{"tools":m["capabilities"]["tools"].as_bool().unwrap_or(true),"input":m["modalities"]["input"].as_array().cloned().unwrap_or_else(||vec![json!("text")]),"output":["text"]},"limit":{"context":m["limit"]["context"].as_i64().unwrap_or(0),"output":m["limit"]["output"].as_i64().unwrap_or(0)}});
            if let Some(input) = m["limit"].get("input") {
                model["limit"]["input"] = input.clone();
            }
            for key in ["family", "type"] {
                if let Some(v) = m.get(key) {
                    model[key] = v.clone();
                }
            }
            model
        })
        .collect()
}
async fn models(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = catalog(&st, &dir).await?;
    Ok(located(&dir, json!(connected_models(&st, &cfg))))
}
async fn default_model(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = catalog(&st, &dir).await?;
    let list = connected_models(&st, &cfg);
    let selected = ModelRef::parse(&cfg.model)
        .ok()
        .and_then(|wanted| {
            list.iter()
                .find(|m| {
                    m["providerID"] == wanted.provider_id.as_str()
                        && m["id"] == wanted.model_id.as_str()
                })
                .cloned()
        })
        .or_else(|| list.into_iter().next());
    match selected {
        Some(model) => Ok(located(&dir, model)),
        None => Ok(Json(json!({"location":{"directory":dir}}))),
    }
}
fn provider_json(id: &str, p: &crate::config::ProviderCfg) -> Value {
    json!({"id":id,"name":p.name,"package":p.npm,"env":p.env,"models":{},"enabled":true,"activation":"auto","settings":{},"headers":{},"body":{}})
}
fn provider_list_for(st: &AppState, dir: &str) -> Result<Vec<Value>> {
    // Provider metadata does not depend on remote model enumeration.
    let cfg = Config::load_for(dir).map_err(OperationError::invalid)?;
    let mut providers: Vec<Value> = cfg
        .provider
        .iter()
        .filter(|(id, _)| cfg.provider_enabled(id))
        .map(|(id, p)| provider_json(id, p))
        .collect();
    for id in st.app.auth.connected_for(&cfg) {
        if !cfg.provider.contains_key(&id) && cfg.provider_enabled(&id) {
            let p = crate::config::ProviderCfg {
                name: id.clone(),
                ..Default::default()
            };
            providers.push(provider_json(&id, &p));
        }
    }
    Ok(providers)
}
async fn providers(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    Ok(located(&dir, json!(provider_list_for(&st, &dir)?)))
}
async fn provider_get(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = Config::load_for(&dir).map_err(OperationError::invalid)?;
    let provider = if cfg.provider_enabled(&id) {
        if let Some(p) = cfg.provider.get(&id) {
            Some(provider_json(&id, p))
        } else if st.app.auth.connected_for(&cfg).iter().any(|p| p == &id) {
            let p = crate::config::ProviderCfg {
                name: id.clone(),
                ..Default::default()
            };
            Some(provider_json(&id, &p))
        } else {
            None
        }
    } else {
        None
    }
    .ok_or_else(|| Error {
        status: StatusCode::NOT_FOUND,
        value: json!({"_tag":"ProviderNotFoundError","providerID":id,"message":format!("ProviderNotFoundError: {id}")}),
    })?;
    Ok(located(&dir, provider))
}
fn agent_wire(cfg: &Config, a: &Value) -> Value {
    json!({"id":a["name"],"name":a["name"],"mode":a["mode"],"hidden":a["hidden"].as_bool().unwrap_or(false),"description":a["description"].as_str().unwrap_or_default(),"request":{"settings":{},"headers":{},"body":{}},"permissions":wire::rules_out(&cfg.agent_permission_rules(a["name"].as_str().unwrap_or_default()))})
}
fn agent_list_for(dir: &str) -> Result<Vec<Value>> {
    let cfg = Config::load_for(dir).map_err(OperationError::invalid)?;
    Ok(crate::inventory::agents_json(&cfg)
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| agent_wire(&cfg, a))
        .collect())
}
async fn agents(Query(query): Query<HashMap<String, String>>) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    Ok(located(&dir, json!(agent_list_for(&dir)?)))
}
async fn agent_get(
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = Config::load_for(&dir).map_err(OperationError::invalid)?;
    let agent = crate::inventory::agent_json(&cfg, &id)
        .map(|a| agent_wire(&cfg, &a))
        .ok_or_else(|| Error {
            status: StatusCode::NOT_FOUND,
            value: json!({"_tag":"AgentNotFoundError","agentID":id,"message":format!("AgentNotFoundError: {id}")}),
        })?;
    Ok(located(&dir, agent))
}
async fn skills(Query(query): Query<HashMap<String, String>>) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = Config::load_for(&dir).map_err(OperationError::invalid)?;
    let mut list = Vec::new();
    for skill in crate::inventory::skills_json_for(&dir, &cfg)
        .as_array()
        .into_iter()
        .flatten()
    {
        let path = skill["location"]
            .as_str()
            .ok_or_else(|| invalid("Skill location missing"))?;
        let content = match tokio::fs::read_to_string(path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(OperationError::from(error.to_string()).into()),
        };
        list.push(json!({"id":skill["name"],"name":skill["name"],"description":skill["description"].as_str().unwrap_or_default(),"path":path,"content":content}));
    }
    Ok(located(&dir, json!(list)))
}
async fn commands(Query(query): Query<HashMap<String, String>>) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let cfg = Config::load_for(&dir).map_err(OperationError::invalid)?;
    Ok(located(&dir, crate::inventory::commands_json(&cfg)))
}
async fn list(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let cursor = query
        .get("cursor")
        .map(|v| {
            crate::v2::list::Cursor::decode(v).map_err(|e| Error {
                status: StatusCode::BAD_REQUEST,
                value: json!({"_tag":"InvalidCursorError","message":e.message}),
            })
        })
        .transpose()?;
    let filter = match &cursor {
        Some(cursor) => cursor.filter.clone(),
        None => crate::v2::list::filter(&query)?,
    };
    let limit = query
        .get("limit")
        .map(|v| {
            v.parse::<usize>()
                .ok()
                .filter(|n| *n > 0 && *n <= i64::MAX as usize)
                .ok_or_else(|| invalid("limit must be a positive integer"))
        })
        .transpose()?
        .unwrap_or(50);
    let mut rows = st
        .app
        .store
        .v2_sessions_page(&filter, cursor.as_ref(), limit)?;
    let more = rows.len() > limit;
    if more {
        rows.pop();
    }
    if cursor.as_ref().is_some_and(|c| c.previous) {
        rows.reverse();
    }
    let mut cursors = json!({});
    let make = |row: &(Session, Value), previous| {
        crate::v2::list::Cursor {
            filter: filter.clone(),
            time: row.0.time.updated.unwrap_or(row.0.time.created),
            id: row.0.id.clone(),
            previous,
        }
        .encode()
    };
    if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
        let backwards = cursor.as_ref().is_some_and(|c| c.previous);
        if (backwards && more) || (!backwards && cursor.is_some()) {
            cursors["previous"] = json!(make(first, true));
        }
        if (!backwards && more) || (backwards && cursor.is_some()) {
            cursors["next"] = json!(make(last, false));
        }
    }
    let data: Vec<_> = rows
        .into_iter()
        .map(|(s, state)| wire::session(&s, &state))
        .collect();
    Ok(Json(json!({"data":data,"cursor":cursors})))
}
fn agent_available(cfg: &Config, agent: &str) -> bool {
    if cfg.agent.get(agent).is_some_and(|a| a["disable"] == true) {
        return false;
    }
    ["build", "plan", "general", "explore"].contains(&agent) || cfg.agent.contains_key(agent)
}

async fn create(State(st): State<AppState>, Body(body): Body) -> Result<Json<Value>> {
    if !body.is_object() {
        return Err(invalid("Session body must be an object"));
    }
    let parent = optional(&body, "parentID")
        .map(|v| {
            v.as_str()
                .ok_or_else(|| invalid("parentID must be a string"))
        })
        .transpose()?;
    let dir = if let Some(parent) = parent {
        required(&st, parent)?.directory
    } else {
        let directory = match optional(&body, "location") {
            None => None,
            Some(location) if location.is_object() => optional(location, "directory")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| invalid("location.directory must be a string"))
                })
                .transpose()?,
            Some(_) => return Err(invalid("location must be an object")),
        };
        crate::sessions::directory(directory.unwrap_or("."))?
    };
    let title = optional(&body, "title")
        .map(|v| v.as_str().ok_or_else(|| invalid("title must be a string")))
        .transpose()?;
    let agent = optional(&body, "agent")
        .map(|v| v.as_str().ok_or_else(|| invalid("agent must be a string")))
        .transpose()?;
    let cfg = Config::load_for(&dir).map_err(OperationError::invalid)?;
    if let Some(agent) = agent {
        if !agent_available(&cfg, agent) {
            return Err(invalid("Unknown agent"));
        }
    }
    // Without an explicit choice the session starts on the directory's
    // configured default agent, as a prompt without a selection would.
    let agent = agent
        .or_else(|| cfg.extra.get("default_agent").and_then(Value::as_str))
        .unwrap_or("build")
        .to_owned();
    let mut s = Session::new(title.unwrap_or("New session"), &dir);
    s.parent_id = parent.map(str::to_owned);
    // The session's initial selections, for a new session and for a retry
    // that completes one whose creation stopped before they were stored.
    let mut initial = json!({"agent": agent});
    if let Some(model) = optional(&body, "model") {
        wire::model_in(model)?;
        initial["model"] = model.clone();
    }
    if let Some(id) = optional(&body, "id") {
        let id = id
            .as_str()
            .filter(|s| s.starts_with("ses_"))
            .ok_or_else(|| invalid("Invalid session id"))?;
        if let Some(existing) = st.app.store.get_session(id)? {
            let mut state = st.app.store.v2_state(id)?;
            if state.get("agent").is_none() {
                state = st.app.store.v2_update(id, &initial)?;
            }
            return Ok(data(wire::session(&existing, &state)));
        }
        s.id = id.into();
    }
    if title.is_some() {
        s.title_source = Some(TitleSource::Explicit);
    }
    // ocmini extension: choose the root session's sandbox preset at creation.
    if let Some(preset) = optional(&body, "sandbox") {
        if parent.is_some() {
            return Err(invalid("A subagent session uses its parent's sandbox"));
        }
        let preset = preset
            .as_str()
            .ok_or_else(|| invalid("sandbox must be a preset name"))?;
        s.sandbox = Some(crate::sessions::sandbox_settings(&st.app, &dir, preset)?);
    }
    s.permission = optional(&body, "permissions")
        .map(wire::rules)
        .transpose()?;
    let s = crate::sessions::create(&st.app, s, optional(&body, "metadata")).await?;
    let state = st.app.store.v2_update(&s.id, &initial)?;
    let mut event = json!({"sessionID":s.id,"projectID":s.project_id,"slug":s.slug,"version":crate::OPENCODE_COMPAT_VERSION,"location":{"directory":s.directory},"title":s.title,"agent":state["agent"]});
    if let Some(model) = state.get("model") {
        event["model"] = model.clone();
    }
    if let Some(parent) = &s.parent_id {
        event["parentID"] = json!(parent);
    }
    // Child creation is already announced by the shared session event bridge.
    if s.parent_id.is_none() {
        st.app.v2.emit(&s.id, "session.created", event, true);
    }
    Ok(data(wire::session(&s, &state)))
}
async fn session(State(st): State<AppState>, Path(sid): Path<String>) -> Result<Json<Value>> {
    let s = required(&st, &sid)?;
    Ok(data(wire::session(&s, &st.app.store.v2_state(&sid)?)))
}
async fn active(State(st): State<AppState>) -> Json<Value> {
    let statuses = st.app.statuses.lock().unwrap_or_else(|e| e.into_inner());
    let active: serde_json::Map<_, _> = statuses
        .keys()
        .map(|s| (s.clone(), json!({"type":"running"})))
        .collect();
    data(json!(active))
}
async fn update(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<StatusCode> {
    if !body.is_object() {
        return Err(invalid("Session patch must be an object"));
    }
    let s = required(&st, &sid)?;
    if body.as_object().is_some_and(|b| {
        b.iter()
            .all(|(key, value)| key == "archived" || value.is_null())
    }) && body
        .get("archived")
        .and_then(Value::as_bool)
        .is_some_and(|archived| archived == s.time.extra.contains_key("archived"))
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    let mut patch = json!({});
    for key in ["title", "metadata", "archived"] {
        if let Some(v) = optional(&body, key) {
            patch[key] = v.clone();
        }
    }
    if let Some(rules) = optional(&body, "permissions") {
        patch["permission"] = json!(wire::rules(rules)?);
    }
    crate::sessions::update(&st.app, &s, patch).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn remove(State(st): State<AppState>, Path(sid): Path<String>) -> Result<StatusCode> {
    let session = required(&st, &sid)?;
    let st_stop = st.clone();
    crate::sessions::delete_stopping(&st.app, &session, move |ids| async move {
        // The tree's leases are already held (see sessions::delete), so no
        // other instance can start work in it while this stops local work.
        for id in &ids {
            st_stop.engine.abort(id);
        }
        // Runtime cancellation owns tool cleanup; do not erase active effects.
        for id in ids.iter().rev() {
            st_stop.engine.wait_idle(id).await;
        }
        // Work still running belongs to another instance. Refuse before
        // touching any of the tree's queued input, so a rejected delete
        // leaves every acknowledged prompt in place.
        for id in &ids {
            if st_stop.app.store.is_busy(id)? {
                return Err(OperationError::busy("Session or a child session is busy"));
            }
        }
        for id in ids.iter().rev() {
            for pending in st_stop.app.store.v2_inbox(id)? {
                if let Some(mid) = pending["id"].as_str() {
                    st_stop.app.store.v2_cancel_input(id, mid)?;
                }
            }
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn select_model(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<StatusCode> {
    required(&st, &sid)?;
    wire::model_in(&body["model"])?;
    st.app.store.v2_transition(
        &sid,
        &json!({"model":body["model"]}),
        json!({"type":"model-switched","model":body["model"]}),
    )?;
    st.app.v2.emit(
        &sid,
        "session.model.selected",
        json!({"sessionID":sid,"model":body["model"]}),
        true,
    );
    Ok(StatusCode::NO_CONTENT)
}
async fn select_agent(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<StatusCode> {
    let s = required(&st, &sid)?;
    let agent = wire::string(&body, "agent")?;
    let cfg = Config::load_for(&s.directory).map_err(OperationError::invalid)?;
    if !agent_available(&cfg, agent) {
        return Err(invalid("Unknown agent"));
    }
    st.app.store.v2_transition(
        &sid,
        &json!({"agent":agent}),
        json!({"type":"agent-switched","agent":agent}),
    )?;
    st.app.v2.emit(
        &sid,
        "session.agent.selected",
        json!({"sessionID":sid,"agent":agent}),
        true,
    );
    Ok(StatusCode::NO_CONTENT)
}
fn input(body: &Value, kind: &str, payload: Value) -> Result<Input> {
    let delivery = optional(body, "delivery")
        .map(|v| {
            v.as_str()
                .filter(|s| matches!(*s, "steer" | "queue"))
                .ok_or_else(|| invalid("delivery must be steer or queue"))
        })
        .transpose()?
        .unwrap_or("steer");
    let resume = optional(body, "resume")
        .map(|v| v.as_bool().ok_or_else(|| invalid("resume must be boolean")))
        .transpose()?
        .unwrap_or(true);
    Ok(Input {
        delivery: delivery.into(),
        resume,
        kind: kind.into(),
        payload,
    })
}
async fn submit(st: &AppState, sid: &str, body: &Value, kind: &str) -> Result<Json<Value>> {
    if !body.is_object() {
        return Err(invalid("Prompt body must be an object"));
    }
    let s = required(st, sid)?;
    let requested_id = optional(body, "id")
        .map(|v| v.as_str().ok_or_else(|| invalid("id must be a string")))
        .transpose()?;
    if let Some(id) = requested_id {
        if let Some(existing) = st.app.store.message(sid, id)? {
            if existing.info.role != "user"
                || existing
                    .info
                    .extra
                    .get("ocminiV2Input")
                    .is_some_and(|v| v["kind"] != kind)
            {
                return Err(Error {
                    status: StatusCode::CONFLICT,
                    value: json!({"_tag":"ConflictError","message":"Inbox id belongs to another message type"}),
                });
            }
            return Ok(data(wire::receipt(sid, &existing)?));
        }
    }
    let text = wire::string(body, "text")?;
    let mut parts = vec![json!({"type":"text","text":text})];
    if let Some(files) = optional(body, "files") {
        for file in files
            .as_array()
            .ok_or_else(|| invalid("files must be an array"))?
        {
            let uri = wire::string(file, "uri")?;
            let name = file["name"].as_str().unwrap_or("attachment");
            let mut part = if uri.starts_with("file:") {
                let path = reqwest::Url::parse(uri)
                    .map_err(|_| invalid("Invalid attachment URI"))?
                    .to_file_path()
                    .map_err(|_| invalid("Invalid local file URI"))?;
                crate::blocking::run(|| crate::attachments::from_file(&path))
                    .map_err(OperationError::invalid)?
                    .part()
            } else if uri.starts_with("data:") {
                let (mime, url) =
                    crate::attachments::base64_data_url(uri).map_err(OperationError::invalid)?;
                json!({"type":"file","url":url,"filename":name,"mime":mime})
            } else {
                // A v2 receipt carries every file inline; a remote URI has no
                // bytes to carry, so it is refused rather than dropped later.
                return Err(invalid("Attachment URI must use file: or data:"));
            };
            part["filename"] = json!(name);
            parts.push(part);
        }
    }
    if let Some(skills) = optional(body, "skills") {
        let cfg = Config::load_for(&s.directory).map_err(OperationError::invalid)?;
        let available = crate::inventory::skills_json_for(&s.directory, &cfg);
        for skill in skills
            .as_array()
            .ok_or_else(|| invalid("skills must be an array"))?
        {
            let id = wire::string(skill, "id")?;
            let selected = available
                .as_array()
                .into_iter()
                .flatten()
                .find(|v| v["name"] == id)
                .ok_or_else(|| missing("SkillNotFoundError", sid, "skillID", id))?;
            let content = tokio::fs::read_to_string(
                selected["location"]
                    .as_str()
                    .ok_or_else(|| invalid("Skill path missing"))?,
            )
            .await
            .map_err(|e| OperationError::from(e.to_string()))?;
            parts.push(json!({"type":"ocmini_skill","skill":id,"text":content,"synthetic":true}));
        }
    }
    let id = requested_id
        .map(str::to_owned)
        .unwrap_or_else(|| hex_id("msg_"));
    let request = PromptRequest {
        message_id: Some(id.clone()),
        parts,
        v2: Some(input(
            body,
            kind,
            json!({"text":text,"metadata":optional(body,"metadata").cloned().unwrap_or_else(||json!({}))}),
        )?),
        revert: staged_revert(st, sid)?,
        ..Default::default()
    };
    let receiver = st.engine.admit(st.app.clone(), sid.into(), request).await?;
    drop(receiver);
    let message = st
        .app
        .store
        .message(sid, &id)?
        .ok_or_else(|| invalid("Prompt receipt missing"))?;
    Ok(data(wire::receipt(sid, &message)?))
}
/// The staged revert a new prompt commits. Admission applies it atomically
/// with storing the prompt, so a rejected prompt keeps the history.
fn staged_revert(st: &AppState, sid: &str) -> Result<Option<String>> {
    Ok(st.app.store.v2_state(sid)?["revert"]["messageID"]
        .as_str()
        .map(str::to_owned))
}
async fn prompt(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<Json<Value>> {
    submit(&st, &sid, &body, "user").await
}
async fn synthetic(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<Json<Value>> {
    submit(&st, &sid, &body, "synthetic").await
}
async fn command(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<StatusCode> {
    if !body.is_object() {
        return Err(invalid("Command body must be an object"));
    }
    let s = required(&st, &sid)?;
    let cfg = Config::load_for(&s.directory).map_err(OperationError::invalid)?;
    let name = wire::string(&body, "name")?;
    let text = optional(&body, "text")
        .map(|v| v.as_str().ok_or_else(|| invalid("text must be a string")))
        .transpose()?
        .unwrap_or("");
    if !cfg.command.contains_key(name) {
        return Err(missing("CommandNotFoundError", &sid, "command", name));
    }
    let mut request = crate::commands::prepare(
        &cfg,
        name,
        text,
        PromptRequest {
            v2: Some(input(&body, "user", json!({"text": text}))?),
            ..Default::default()
        },
        None,
    )
    .map_err(OperationError::invalid)?;
    if let Some(expanded) = request.parts.first().and_then(|part| part["text"].as_str()) {
        let expanded = expanded.to_owned();
        if let Some(v2) = request.v2.as_mut() {
            v2.payload["text"] = json!(expanded);
        }
    }
    request.revert = staged_revert(&st, &sid)?;
    drop(st.engine.admit(st.app.clone(), sid, request).await?);
    Ok(StatusCode::NO_CONTENT)
}
async fn control(
    st: &AppState,
    sid: &str,
    body: &Value,
    kind: &str,
    payload: Value,
) -> Result<Json<Value>> {
    required(st, sid)?;
    let id = optional(body, "id")
        .map(|v| v.as_str().ok_or_else(|| invalid("id must be a string")))
        .transpose()?
        .map(str::to_owned)
        .unwrap_or_else(|| hex_id("msg_"));
    // A retried control returns its own receipt; an ID that belongs to any
    // other input is a conflict, not a successful duplicate.
    if let Some(existing) = st.app.store.message(sid, &id)? {
        if existing.info.role != "user"
            || existing
                .info
                .extra
                .get("ocminiV2Input")
                .is_none_or(|v| v["kind"] != kind)
        {
            return Err(Error {
                status: StatusCode::CONFLICT,
                value: json!({"_tag":"ConflictError","message":"Inbox id belongs to another message type"}),
            });
        }
        return Ok(data(wire::receipt(sid, &existing)?));
    }
    let request = PromptRequest {
        message_id: Some(id.clone()),
        parts: vec![match body["ocminiFocus"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            Some(focus) => json!({"type":"compaction","auto":false,"ocminiFocus":focus}),
            None => json!({"type":"compaction","auto":false}),
        }],
        command: Some("__ocmini_compact".into()),
        v2: Some(input(body, kind, payload)?),
        ..Default::default()
    };
    drop(st.engine.admit(st.app.clone(), sid.into(), request).await?);
    let m = st
        .app
        .store
        .message(sid, &id)?
        .ok_or_else(|| invalid("Control receipt missing"))?;
    Ok(data(wire::receipt(sid, &m)?))
}
async fn compact(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    body: Option<Body>,
) -> Result<Json<Value>> {
    let body = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    if optional(&body, "ocminiFocus").is_some_and(|v| !v.is_string()) {
        return Err(invalid("ocminiFocus must be a string"));
    }
    control(&st, &sid, &body, "compaction", json!({})).await
}
async fn relocate(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<StatusCode> {
    let dir = crate::sessions::directory(wire::string(&body, "directory")?)?;
    let _ = control(
        &st,
        &sid,
        &body,
        "move",
        json!({"location":{"directory":dir},"projectID":"global"}),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn interrupt(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let session = required(&st, &sid)?;
    let resume = query
        .get("resume")
        .map(|v| match v.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(invalid("resume must be true or false")),
        })
        .transpose()?
        .unwrap_or(false);
    let interrupted = st.engine.interrupt(&sid);
    if resume {
        if interrupted {
            st.engine.wait_idle(&sid).await;
        }
        if st.app.store.has_steering(&sid)? {
            st.engine
                .resume(st.app.for_directory(&session.directory)?, sid)?;
        }
    }
    Ok(Json(json!({"interrupted":interrupted})))
}
async fn wait(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    let session = required(&st, &sid)?;
    crate::server::reject_hook_reentry(&st, &session, &headers)?;
    st.engine.wait_idle(&sid).await;
    Ok(StatusCode::NO_CONTENT)
}
async fn inbox(State(st): State<AppState>, Path(sid): Path<String>) -> Result<Json<Value>> {
    required(&st, &sid)?;
    Ok(data(json!(st.app.store.v2_inbox(&sid)?)))
}
async fn update_input(
    State(st): State<AppState>,
    Path((sid, id)): Path<(String, String)>,
    Body(body): Body,
) -> Result<StatusCode> {
    let session = required(&st, &sid)?;
    let delivery = wire::string(&body, "delivery")?;
    if !matches!(delivery, "steer" | "queue") {
        return Err(invalid("delivery must be steer or queue"));
    }
    if !st.app.store.v2_update_inbox_delivery(&sid, &id, delivery)? {
        return Err(Error {
            status: StatusCode::CONFLICT,
            value: json!({"_tag":"ConflictError","message":"Pending inbox item is no longer available"}),
        });
    }
    if delivery == "steer" {
        st.engine
            .resume(st.app.for_directory(&session.directory)?, sid)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn cancel_input(
    State(st): State<AppState>,
    Path((sid, id)): Path<(String, String)>,
) -> Result<StatusCode> {
    required(&st, &sid)?;
    st.app.store.v2_cancel_input(&sid, &id)?;
    st.app.v2.emit(
        &sid,
        "session.inbox.cancelled",
        json!({"sessionID":sid,"inboxID":id}),
        true,
    );
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize, serde::Serialize)]
struct Cursor {
    session: String,
    after: i64,
    descending: bool,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    filter_type: Option<String>,
}
const MESSAGE_TYPES: &[&str] = &[
    "agent-switched",
    "model-switched",
    "location-switched",
    "user",
    "synthetic",
    "system",
    "skill",
    "shell",
    "assistant",
    "compaction",
    "idle",
];
async fn messages(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    use base64::Engine;
    required(&st, &sid)?;
    let mut descending = query.get("order").is_some_and(|v| v == "desc");
    if let Some(order) = query.get("order") {
        if !matches!(order.as_str(), "asc" | "desc") {
            return Err(invalid("order must be asc or desc"));
        }
    }
    let mut filter_type = query
        .get("type")
        .map(|kind| {
            if MESSAGE_TYPES.contains(&kind.as_str()) {
                Ok(kind.clone())
            } else {
                Err(invalid("Invalid message type filter"))
            }
        })
        .transpose()?;
    let mut after = None;
    if let Some(cursor) = query.get("cursor") {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cursor)
            .map_err(|_| Error {
                status: StatusCode::BAD_REQUEST,
                value: json!({"_tag":"InvalidCursorError","message":"Invalid message cursor"}),
            })?;
        let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| Error {
            status: StatusCode::BAD_REQUEST,
            value: json!({"_tag":"InvalidCursorError","message":"Invalid message cursor"}),
        })?;
        if cursor.session != sid {
            return Err(Error {
                status: StatusCode::BAD_REQUEST,
                value: json!({"_tag":"InvalidCursorError","message":"Cursor belongs to another session"}),
            });
        }
        if let Some(kind) = cursor.filter_type.as_deref() {
            if !MESSAGE_TYPES.contains(&kind) {
                return Err(Error {
                    status: StatusCode::BAD_REQUEST,
                    value: json!({"_tag":"InvalidCursorError","message":"Invalid message cursor"}),
                });
            }
        }
        after = Some(cursor.after);
        descending = cursor.descending;
        filter_type = cursor.filter_type;
    }
    let limit = query
        .get("limit")
        .map(|v| {
            v.parse::<usize>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| invalid("Invalid limit"))
        })
        .transpose()?
        .unwrap_or(50);
    let mut values = Vec::new();
    let mut last_seq = None;
    let mut more = false;
    let mut scan_after = after;
    loop {
        let rows =
            st.app
                .store
                .v2_page_of(&sid, scan_after, descending, limit, filter_type.as_deref())?;
        let fetched_more = rows.len() > limit;
        let page_len = rows.len();
        for (seq, m) in rows {
            scan_after = Some(seq);
            let Some(projected) = wire::message(&m) else {
                continue;
            };
            if let Some(kind) = filter_type.as_deref() {
                if projected["type"].as_str() != Some(kind) {
                    continue;
                }
            }
            if values.len() == limit {
                more = true;
                break;
            }
            last_seq = Some(seq);
            values.push(projected);
        }
        if more || !fetched_more || page_len == 0 {
            break;
        }
    }
    let next = if more {
        last_seq.map(|after| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&Cursor {
                    session: sid,
                    after,
                    descending,
                    filter_type,
                })
                .expect("cursor JSON"),
            )
        })
    } else {
        None
    };
    let mut cursor = json!({});
    if let Some(next) = next {
        cursor["next"] = json!(next);
    }
    Ok(Json(json!({"data":values,"cursor":cursor})))
}
async fn message_get(
    State(st): State<AppState>,
    Path((sid, mid)): Path<(String, String)>,
) -> Result<Json<Value>> {
    required(&st, &sid)?;
    // Pending input is excluded from history until execution takes it.
    if st.app.store.is_undelivered(&mid)? {
        return Err(missing("MessageNotFoundError", &sid, "messageID", &mid));
    }
    let projected = st
        .app
        .store
        .message(&sid, &mid)?
        .and_then(|m| wire::message(&m))
        .ok_or_else(|| missing("MessageNotFoundError", &sid, "messageID", &mid))?;
    Ok(data(projected))
}
async fn session_context(
    State(st): State<AppState>,
    Path(sid): Path<String>,
) -> Result<Json<Value>> {
    required(&st, &sid)?;
    let last = st.app.store.messages_limited(&sid, Some(1))?;
    let all = match last.last() {
        Some(last) => st.app.store.context_messages(&sid, &last.info.id)?,
        None => Vec::new(),
    };
    let pending: std::collections::HashSet<String> = st
        .app
        .store
        .v2_inbox(&sid)?
        .into_iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    let projected: Vec<_> = all
        .into_iter()
        .filter(|m| !pending.contains(&m.info.id))
        .filter_map(|m| wire::message(&m))
        .collect();
    Ok(data(json!(projected)))
}
/// Whether `id` is a message of `sid` that public history shows.
fn public_message(st: &AppState, sid: &str, id: &str) -> Result<bool> {
    Ok(!st.app.store.is_undelivered(id)?
        && st
            .app
            .store
            .message(sid, id)?
            .and_then(|m| wire::message(&m))
            .is_some())
}
async fn fork(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    body: Option<Body>,
) -> Result<Json<Value>> {
    let s = required(&st, &sid)?;
    let body = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    if !body.is_object() {
        return Err(invalid("Fork body must be an object"));
    }
    let before = optional(&body, "before")
        .map(|v| v.as_str().ok_or_else(|| invalid("before must be a string")))
        .transpose()?;
    // The boundary must be a message the copied history shows: not pending
    // input, and not retracted input either.
    if let Some(id) = before {
        if !public_message(&st, &sid, id)? {
            return Err(missing("MessageNotFoundError", &sid, "messageID", id));
        }
    }
    let fork = crate::sessions::fork_v2(&st.app, &s, before).await?;
    let state = st.app.store.v2_state(&fork.id)?;
    // A fork of a session without settled history has no cut to record; its
    // creation was already announced.
    if state["fork"].is_object() {
        st.app.v2.emit(
            &fork.id,
            "session.forked",
            json!({"sessionID":fork.id,"parentID":sid,"boundary":state["fork"]["boundary"]}),
            true,
        );
    }
    Ok(data(wire::session(&fork, &state)))
}
async fn revert_stage(
    State(st): State<AppState>,
    Path(sid): Path<String>,
    Body(body): Body,
) -> Result<Json<Value>> {
    required(&st, &sid)?;
    if st.app.store.is_busy(&sid)? {
        return Err(OperationError::busy("Session is working").into());
    }
    if body["files"] != false {
        return Err(invalid(
            "File-restoring revert is not supported; set files:false",
        ));
    }
    let id = wire::string(&body, "messageID")?;
    if !public_message(&st, &sid, id)? {
        return Err(missing("MessageNotFoundError", &sid, "messageID", id));
    }
    let revert = json!({"messageID":id,"files":[]});
    st.app.store.v2_update(&sid, &json!({"revert":revert}))?;
    st.app.v2.emit(
        &sid,
        "session.revert.staged",
        json!({"sessionID":sid,"revert":revert}),
        true,
    );
    Ok(data(revert))
}
async fn revert_commit(State(st): State<AppState>, Path(sid): Path<String>) -> Result<StatusCode> {
    required(&st, &sid)?;
    if st.app.store.is_busy(&sid)? {
        return Err(OperationError::busy("Session is working").into());
    }
    let state = st.app.store.v2_state(&sid)?;
    let boundary = state["revert"]["messageID"].as_str();
    st.app.store.v2_revert(&sid, boundary)?;
    if let Some(to) = boundary {
        st.app.v2.emit(
            &sid,
            "session.revert.committed",
            json!({"sessionID":sid,"to":to}),
            true,
        );
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn revert_clear(State(st): State<AppState>, Path(sid): Path<String>) -> Result<StatusCode> {
    let session = required(&st, &sid)?;
    if st.app.store.is_busy(&sid)? {
        return Err(OperationError::busy("Session is working").into());
    }
    st.app.store.v2_revert(&sid, None)?;
    st.app.v2.emit(
        &sid,
        "session.revert.cleared",
        json!({"sessionID":sid}),
        true,
    );
    // Upstream wakes execution even when there was no staged revert.
    st.engine
        .resume(st.app.for_directory(&session.directory)?, sid)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn permission_requests(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let target = crate::config::directory_identity(std::path::Path::new(&dir));
    let list: Vec<_> = st
        .app
        .perms
        .list()
        .into_iter()
        .filter(|p| {
            st.app
                .store
                .directory_of(&p.session_id)
                .is_some_and(|session_dir| {
                    crate::config::directory_identity(std::path::Path::new(&session_dir)) == target
                })
        })
        .map(|p| wire::permission(&p))
        .collect();
    Ok(located(&dir, json!(list)))
}
async fn permissions(State(st): State<AppState>, Path(sid): Path<String>) -> Result<Json<Value>> {
    required(&st, &sid)?;
    Ok(data(json!(st
        .app
        .perms
        .list()
        .iter()
        .filter(|p| p.session_id == sid)
        .map(wire::permission)
        .collect::<Vec<_>>())))
}
async fn permission_reply(
    State(st): State<AppState>,
    Path((sid, id)): Path<(String, String)>,
    Body(body): Body,
) -> Result<StatusCode> {
    required(&st, &sid)?;
    let decision = wire::string(&body, "decision")?;
    if !matches!(decision, "once" | "always" | "reject") {
        return Err(invalid("Invalid decision"));
    }
    if !st
        .app
        .perms
        .reply_v2(&sid, &id, decision, body["message"].as_str())
    {
        return Err(missing("PermissionNotFoundError", &sid, "requestID", &id));
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn forms(State(st): State<AppState>, Path(sid): Path<String>) -> Result<Json<Value>> {
    required(&st, &sid)?;
    Ok(data(json!(st
        .app
        .questions
        .list()
        .iter()
        .filter(|p| p.session_id == sid)
        .map(wire::form)
        .collect::<Vec<_>>())))
}
fn question(st: &AppState, sid: &str, id: &str) -> Result<QuestionRequest> {
    required(st, sid)?;
    let legacy = format!("que_{}", id.strip_prefix("frm_").unwrap_or(id));
    st.app
        .questions
        .list()
        .into_iter()
        .find(|p| p.session_id == sid && p.id == legacy)
        .ok_or_else(|| missing("FormNotFoundError", sid, "formID", id))
}
async fn form_reply(
    State(st): State<AppState>,
    Path((sid, id)): Path<(String, String)>,
    Body(body): Body,
) -> Result<StatusCode> {
    let q = question(&st, &sid, &id)?;
    let answer = body["answer"]
        .as_object()
        .ok_or_else(|| invalid("answer must be an object"))?;
    let answers = q
        .questions
        .iter()
        .enumerate()
        .map(|(n, _)| {
            let v = answer
                .get(&n.to_string())
                .ok_or_else(|| invalid("Missing form field"))?;
            if let Some(s) = v.as_str() {
                Ok(vec![s.into()])
            } else {
                v.as_array()
                    .ok_or_else(|| invalid("Invalid answer"))?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| invalid("Invalid answer"))
                    })
                    .collect()
            }
        })
        .collect::<Result<Vec<Vec<String>>>>()?;
    q.validate_answers(&answers)
        .map_err(OperationError::invalid)?;
    // Hold each answer to the field the form advertised: every field is
    // required, and a field without custom input accepts only its options.
    for (question, values) in q.questions.iter().zip(&answers) {
        if values.iter().all(|value| value.trim().is_empty()) {
            return Err(invalid("Every form field requires an answer"));
        }
        let options: Vec<&str> = question["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| option["label"].as_str())
            .collect();
        let custom = question["multiple"] != true && question["custom"].as_bool().unwrap_or(true);
        if !custom
            && !options.is_empty()
            && values
                .iter()
                .any(|value| !options.contains(&value.as_str()))
        {
            return Err(invalid("Answer is not one of the field's options"));
        }
    }
    if !st.app.questions.reply(&q.id, answers) {
        return Err(Error {
            status: StatusCode::CONFLICT,
            value: json!({"_tag":"FormAlreadySettledError","sessionID":sid,"formID":id,"message":format!("FormAlreadySettledError: {id}")}),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn form_cancel(
    State(st): State<AppState>,
    Path((sid, id)): Path<(String, String)>,
    Query(_query): Query<HashMap<String, String>>,
) -> Result<StatusCode> {
    let q = question(&st, &sid, &id)?;
    if !st.app.questions.reject(&q.id) {
        return Err(Error {
            status: StatusCode::CONFLICT,
            value: json!({"_tag":"FormAlreadySettledError","sessionID":sid,"formID":id,"message":format!("FormAlreadySettledError: {id}")}),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn instructions(State(st): State<AppState>, Path(sid): Path<String>) -> Result<Json<Value>> {
    required(&st, &sid)?;
    let state = st.app.store.v2_state(&sid)?;
    Ok(data(json!(state["instructions"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| json!({"key":key,"value":value}))
        .collect::<Vec<_>>())))
}
async fn instruction_put(
    State(st): State<AppState>,
    Path((sid, key)): Path<(String, String)>,
    Body(body): Body,
) -> Result<StatusCode> {
    required(&st, &sid)?;
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    {
        return Err(invalid("Invalid instruction key"));
    }
    let value = body
        .get("value")
        .ok_or_else(|| invalid("value is required"))?;
    st.app.store.v2_instruction(&sid, &key, Some(value))?;
    Ok(StatusCode::NO_CONTENT)
}
async fn instruction_remove(
    State(st): State<AppState>,
    Path((sid, key)): Path<(String, String)>,
) -> Result<StatusCode> {
    required(&st, &sid)?;
    st.app.store.v2_instruction(&sid, &key, None)?;
    Ok(StatusCode::NO_CONTENT)
}
fn mcp_not_found(name: &str, error: OperationError) -> Error {
    if error.kind == FailureKind::NotFound {
        Error {
            status: StatusCode::NOT_FOUND,
            value: json!({"_tag":"McpServerNotFoundError","server":name,"message":error.message}),
        }
    } else {
        error.into()
    }
}
fn mcp_status_v2(value: &Value) -> Value {
    let error = value["error"].as_str();
    match value["status"].as_str().unwrap_or("disabled") {
        "connected" => json!({"status":"connected"}),
        "connecting" => json!({"status":"pending"}),
        "failed" => json!({"status":"failed","error":error.unwrap_or("MCP connection failed")}),
        "needs_auth" => {
            json!({"status":"needs_auth","error":error.unwrap_or("Authentication required")})
        }
        _ => json!({"status":"disabled"}),
    }
}
async fn mcp(st: &AppState, query: &HashMap<String, String>) -> Result<App> {
    let app = st.app.for_directory(&directory(query)?)?;
    app.wait_mcp_ready().await;
    Ok(app)
}
async fn mcp_list(
    State(st): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let dir = directory(&query)?;
    let app = st.app.for_directory(&dir)?;
    app.wait_mcp_ready().await;
    let mut servers: Vec<_> = app
        .mcp()
        .status()
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, status)| json!({"name":name,"status":mcp_status_v2(status)}))
        .collect();
    servers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(located(&dir, json!(servers)))
}
async fn mcp_add(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    Body(body): Body,
) -> Result<StatusCode> {
    let app = mcp(&st, &query).await?;
    let status = app
        .mcp()
        .add_async(
            &name,
            body.get("config")
                .cloned()
                .ok_or_else(|| invalid("config is required"))?,
        )
        .await?;
    if status["status"] != "connected" {
        return Err(OperationError::from(
            status["error"].as_str().unwrap_or("MCP connection failed"),
        )
        .into());
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn mcp_remove(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<StatusCode> {
    mcp(&st, &query)
        .await?
        .mcp()
        .remove(&name)
        .map_err(|e| mcp_not_found(&name, e))?;
    Ok(StatusCode::NO_CONTENT)
}
async fn mcp_connect(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<StatusCode> {
    let status = mcp(&st, &query)
        .await?
        .mcp()
        .connect_async(&name)
        .await
        .map_err(|e| mcp_not_found(&name, e))?;
    if status["status"] != "connected" {
        return Err(OperationError::from(
            status["error"].as_str().unwrap_or("MCP connection failed"),
        )
        .into());
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn mcp_disconnect(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<StatusCode> {
    mcp(&st, &query)
        .await?
        .mcp()
        .disconnect(&name)
        .map_err(|e| mcp_not_found(&name, e))?;
    Ok(StatusCode::NO_CONTENT)
}
