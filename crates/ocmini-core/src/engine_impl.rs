use crate::events as event;
use tokio_util::sync::CancellationToken;
mod admission;
mod compaction;
mod history;
pub mod hooks;
mod image_recovery;
mod instructions;
mod model_step;
mod tool_execution;
mod turn;
use crate::config::{CompactionCfg, Config};
use crate::engine::{bus, App, EngineApi};
use crate::provider::{self, ChatRequest};
use crate::store::Store;
use crate::title;
use crate::tools::{self, PreparedTool};
pub use turn::inspect_context;
type ToolCtx = ocmini_tools::ToolCtx<App>;
use crate::types::*;
use compaction::*;
#[cfg(test)]
use history::build_messages;
use instructions::system_prompt;
use model_step::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use tokio::sync::oneshot;
use tool_execution::*;
use turn::run_turn;

pub(super) fn json_byte_len<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

enum SessionSlot {
    Active(Running),
    Finishing(CancellationToken),
}

impl SessionSlot {
    fn active(&self) -> Option<&Running> {
        match self {
            Self::Active(running) => Some(running),
            Self::Finishing(_) => None,
        }
    }
    fn active_mut(&mut self) -> Option<&mut Running> {
        match self {
            Self::Active(running) => Some(running),
            Self::Finishing(_) => None,
        }
    }
    fn done(&self) -> CancellationToken {
        match self {
            Self::Active(running) => running.done.clone(),
            Self::Finishing(done) => done.clone(),
        }
    }
}

struct Running {
    preserve_pending: bool,
    /// Another instance took over the session's lease. Its inbox and hook
    /// state belong to the new owner, so cleanup must not touch them.
    lease_lost: bool,
    app: App,
    cancel: CancellationToken,
    done: CancellationToken,
    waiters: HashMap<String, Vec<oneshot::Sender<TurnResult>>>,
    end_gate: Option<CancellationToken>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.done.cancel();
    }
}
struct EndGateGuard {
    engine: Arc<dyn EngineApi>,
    session_id: String,
    token: CancellationToken,
}
impl Drop for EndGateGuard {
    fn drop(&mut self) {
        self.engine.finish_end_gate(&self.session_id, &self.token);
    }
}

struct Admitting {
    app: App,
    session_id: String,
    cancel: CancellationToken,
}

struct AdmissionGuard {
    admissions: Arc<Mutex<HashMap<String, Admitting>>>,
    app: App,
    mid: String,
    token: String,
    cancel: CancellationToken,
}
impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.admissions.lock().unwrap().remove(&self.mid);
        let _ = self.app.store.reject_hook_admission(
            &self.mid,
            &self.token,
            "Prompt admission interrupted",
        );
    }
}

#[derive(Clone, Default)]
pub struct Engine {
    /// The sandbox registries this engine has served, normally one per
    /// runtime, so an abort can stop runner jobs without a key per session.
    #[cfg(feature = "sandbox")]
    sandboxes: Arc<Mutex<Vec<std::sync::Weak<crate::sandbox::Registry>>>>,
    running: Arc<(Mutex<HashMap<String, SessionSlot>>, Condvar)>,
    admissions: Arc<Mutex<HashMap<String, Admitting>>>,
}

impl Engine {
    #[cfg(feature = "sandbox")]
    fn remember_sandbox(&self, registry: &Arc<crate::sandbox::Registry>) {
        let mut registries = self.sandboxes.lock().unwrap();
        registries.retain(|known| known.strong_count() > 0);
        if !registries
            .iter()
            .any(|known| std::ptr::eq(known.as_ptr(), Arc::as_ptr(registry)))
        {
            registries.push(Arc::downgrade(registry));
        }
    }
    fn lock_running(&self) -> MutexGuard<'_, HashMap<String, SessionSlot>> {
        self.running.0.lock().unwrap()
    }

    /// Wait until any in-flight `finish_running` for `sid` has emitted `Idle`
    /// and released its SQLite lease, without blocking unrelated sessions.
    fn lock_settled(&self, sid: &str) -> MutexGuard<'_, HashMap<String, SessionSlot>> {
        let mut running = self.running.0.lock().unwrap();
        while matches!(running.get(sid), Some(SessionSlot::Finishing(_))) {
            running = self.running.1.wait(running).unwrap();
        }
        running
    }

    fn begin_finishing(running: &mut HashMap<String, SessionSlot>, sid: &str) -> Option<Running> {
        match running.remove(sid) {
            Some(SessionSlot::Active(state)) => {
                running.insert(sid.to_owned(), SessionSlot::Finishing(state.done.clone()));
                Some(state)
            }
            Some(slot @ SessionSlot::Finishing(_)) => {
                running.insert(sid.to_owned(), slot);
                None
            }
            None => None,
        }
    }

    fn complete_finishing(
        &self,
        app: &App,
        sid: &str,
        running: Option<Running>,
        error: Option<&str>,
    ) {
        let state = finish_running(app, sid, running, error);
        {
            let mut map = self.lock_running();
            if matches!(map.get(sid), Some(SessionSlot::Finishing(_))) {
                map.remove(sid);
            }
            self.running.1.notify_all();
        }
        // Drop `Running` after removing `Finishing` so `wait_for_idle` wakes
        // with the slot already absent.
        drop(state);
    }

    fn recover_once(&self, app: &App) {
        if let Err(error) = crate::hooks::recover(app.store.backend()) {
            emit_error(app, "", &error, false);
            return;
        }
        crate::blocking::run(|| {
            for sid in app.store.pending_sessions().unwrap_or_default() {
                if let Some(session) = app.store.get_session(&sid).unwrap_or_default() {
                    match app.for_directory(&session.directory) {
                        Ok(scoped) => {
                            if let Err(error) = self.wake(scoped, sid.clone()) {
                                emit_error(app, &sid, &error, false);
                            }
                        }
                        Err(error) => emit_error(app, &sid, &error, false),
                    }
                }
            }
        })
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub async fn abort_and_wait(&self, sid: &str) {
        self.abort(sid);
        self.wait_for_idle(sid).await;
    }

    pub async fn wait_for_idle(&self, sid: &str) {
        loop {
            let done = self.lock_running().get(sid).map(SessionSlot::done);
            match done {
                Some(done) => done.cancelled().await,
                None => return,
            }
        }
    }

    fn wake(&self, app: App, sid: String) -> Result<(), OperationError> {
        crate::blocking::run(|| {
            let mut running = self.lock_settled(&sid);
            if running.contains_key(&sid) {
                return Ok(());
            }
            let session = app
                .store
                .get_session(&sid)?
                .ok_or_else(|| OperationError::not_found("Session not found"))?;
            crate::sessions::start_sandbox(&app, &session)?;
            let cancel = self.claim(&mut running, &app, &sid, None)?;
            drop(running);
            crate::sessions::set_status(&app, &sid, event::SessionStatus::Busy);
            let engine = self.clone();
            tokio::spawn(async move {
                engine.drain(app, sid, cancel).await;
            });
            Ok(())
        })
    }

    fn claim(
        &self,
        running: &mut HashMap<String, SessionSlot>,
        app: &App,
        sid: &str,
        waiter: Option<(String, oneshot::Sender<TurnResult>)>,
    ) -> Result<CancellationToken, OperationError> {
        app.store.claim(sid)?;
        Ok(Self::install(running, app, sid, waiter))
    }

    /// Registers local execution for a session whose lease is already held.
    fn install(
        running: &mut HashMap<String, SessionSlot>,
        app: &App,
        sid: &str,
        waiter: Option<(String, oneshot::Sender<TurnResult>)>,
    ) -> CancellationToken {
        let cancel = CancellationToken::new();
        running.insert(
            sid.into(),
            SessionSlot::Active(Running {
                preserve_pending: false,
                lease_lost: false,
                end_gate: None,
                done: CancellationToken::new(),
                app: app.clone(),
                cancel: cancel.clone(),
                waiters: waiter
                    .into_iter()
                    .map(|(mid, tx)| (mid, vec![tx]))
                    .collect(),
            }),
        );
        cancel
    }

    async fn drain(&self, app: App, sid: String, cancel: CancellationToken) {
        #[cfg(feature = "sandbox")]
        self.remember_sandbox(&app.sandbox);
        // Keep the ownership lease fresh while this instance owns the session,
        // so a sibling instance's restart recovery ignores its live work.
        let heartbeat = {
            let (engine, app, sid, cancel) =
                (self.clone(), app.clone(), sid.clone(), cancel.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    if !matches!(app.store.heartbeat(&sid), Ok(true)) {
                        if let Some(state) = engine
                            .lock_running()
                            .get_mut(&sid)
                            .and_then(SessionSlot::active_mut)
                        {
                            state.lease_lost = true;
                        }
                        cancel.cancel();
                        app.perms.reject_all(&sid);
                        app.questions.reject_all(&sid);
                        break;
                    }
                }
            })
        };
        // The lease renewal ends with this task, even if it unwinds.
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _heartbeat = AbortOnDrop(heartbeat);
        self.drain_inner(&app, &sid, &cancel).await;
    }

    async fn drain_inner(&self, app: &App, sid: &str, cancel: &CancellationToken) {
        let sid = sid.to_string();
        let app = app.clone();
        let cancel = cancel.clone();
        loop {
            let (preserve_pending, lease_lost) = self
                .lock_running()
                .get(&sid)
                .and_then(SessionSlot::active)
                .map_or((false, false), |s| (s.preserve_pending, s.lease_lost));
            if cancel.is_cancelled() && !preserve_pending && !lease_lost {
                // Local admissions are fenced by Running.cancel under the
                // running lock; the owner lease fences sibling instances.
                // Keep both fences until every queued finalizer has settled.
                let queued = app.store.queued_hook_prompts(&sid).unwrap_or_default();
                for request in queued {
                    let mid = request.message_id.as_deref().unwrap_or_default();
                    let value = Err("Aborted".into());
                    let mut scoped = app.clone();
                    if let Ok(Some(snapshot)) = app.store.turn_snapshot(mid) {
                        let directory = app.store.directory_of(&sid).unwrap_or_default();
                        scoped.hooks = app
                            .hook_runtime
                            .restore_snapshot(snapshot, &directory)
                            .or_else(|_| app.hook_runtime.disabled(&directory))
                            .unwrap_or_else(|_| app.hooks.clone());
                    }
                    let _ =
                        finalize_turn(&scoped, &sid, &request, &value, "cancelled", false).await;
                    if let Some(waiters) = self
                        .lock_running()
                        .get_mut(&sid)
                        .and_then(SessionSlot::active_mut)
                        .and_then(|s| s.waiters.remove(mid))
                    {
                        for waiter in waiters {
                            let _ = waiter.send(value.clone());
                        }
                    }
                }
            }
            // Admission and the idle transition share this lock. A prompt cannot
            // land between the final inbox check and releasing session ownership.
            struct FinishStep {
                removed: Option<Running>,
                emit: Option<OperationError>,
                waiter_error: Option<String>,
            }
            let step: Result<Box<PromptRequest>, Box<FinishStep>> = crate::blocking::run(|| {
                let mut running = self.lock_running();
                if cancel.is_cancelled() {
                    let state = running.get(&sid).and_then(SessionSlot::active);
                    let emit = if state.is_some_and(|s| s.lease_lost) {
                        // The successor owns the pending input now.
                        None
                    } else if state.is_some_and(|s| s.preserve_pending) {
                        app.store.pause_pending(&sid).err()
                    } else {
                        app.store.cancel_pending(&sid).err()
                    };
                    return Err(Box::new(FinishStep {
                        removed: Self::begin_finishing(&mut running, &sid),
                        emit,
                        waiter_error: Some("Aborted".into()),
                    }));
                }
                match app.store.next_prompt(&sid) {
                    Ok(Some(request)) => Ok(Box::new(request)),
                    Ok(None) => Err(Box::new(FinishStep {
                        removed: Self::begin_finishing(&mut running, &sid),
                        emit: None,
                        waiter_error: None,
                    })),
                    Err(error) => {
                        let waiter_error = error.to_string();
                        Err(Box::new(FinishStep {
                            removed: Self::begin_finishing(&mut running, &sid),
                            emit: Some(error),
                            waiter_error: Some(waiter_error),
                        }))
                    }
                }
            });
            let request = match step {
                Ok(request) => *request,
                Err(finish) => {
                    crate::blocking::run(|| {
                        if let Some(error) = &finish.emit {
                            emit_error(&app, &sid, error, false);
                        }
                        self.complete_finishing(
                            &app,
                            &sid,
                            finish.removed,
                            finish.waiter_error.as_deref(),
                        );
                    });
                    return;
                }
            };
            let mid = request.message_id.clone().unwrap_or_default();
            let mut scoped = app.clone();
            let directory = app.store.directory_of(&sid).unwrap_or_default();
            let snapshot_error = match app.store.turn_snapshot(&mid) {
                Ok(Some(snapshot)) => match app.hook_runtime.restore_snapshot(snapshot, &directory)
                {
                    Ok(hooks) => {
                        scoped.hooks = hooks;
                        None
                    }
                    Err(error) => Some(error.to_string()),
                },
                Ok(None) => None,
                Err(error) => Some(error.to_string()),
            };
            let result = if let Some(error) = snapshot_error {
                scoped.hooks = app
                    .hook_runtime
                    .disabled(&directory)
                    .unwrap_or_else(|_| app.hooks.clone());
                Err(error.into())
            } else {
                let engine: Arc<dyn EngineApi> = Arc::new(self.clone());
                // A defect in one turn must not strand the session: settle it
                // as a failure so the normal cleanup below still runs.
                futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(run_turn(
                    scoped.clone(),
                    engine,
                    &sid,
                    request.clone(),
                    cancel.clone(),
                )))
                .await
                .unwrap_or_else(|_| {
                    Err("ocmini internal error: the turn stopped unexpectedly".into())
                })
            };
            let value = result;
            if let Err(error) = &value {
                emit_error(&app, &sid, error, cancel.is_cancelled());
            }
            let is_move = request
                .v2
                .as_ref()
                .is_some_and(|input| input.kind == "move");
            if request.command.as_deref() == Some("__ocmini_compact") && !is_move {
                if let Err(error) = &value {
                    scoped.hooks.emit(
                        event::Compaction::Failed {
                            error: &error.message,
                        },
                        &turn_context(&scoped, &sid, &request),
                    );
                }
            }
            let reason = if cancel.is_cancelled() {
                "cancelled"
            } else if let Err(error) = &value {
                error.kind.as_str()
            } else if app.store.has_steering(&sid).unwrap_or(false) {
                "steered"
            } else {
                "completed"
            };
            if let Err(error) = finalize_turn(&scoped, &sid, &request, &value, reason, true).await {
                let _ = app.store.finish_prompt(&mid);
                emit_error(&app, &sid, &error, false);
            }
            let idle = crate::blocking::run(|| {
                let (waiters, finishing) = {
                    let mut running = self.lock_running();
                    let waiters = running
                        .get_mut(&sid)
                        .and_then(SessionSlot::active_mut)
                        .and_then(|state| state.waiters.remove(&mid))
                        .unwrap_or_default();
                    let finishing = match app.store.has_waiting(&sid) {
                        Ok(true) => None,
                        Ok(false) => Some((Self::begin_finishing(&mut running, &sid), None)),
                        Err(error) => {
                            Some((Self::begin_finishing(&mut running, &sid), Some(error)))
                        }
                    };
                    (waiters, finishing)
                };
                let idle = finishing.is_some();
                if let Some((removed, error)) = finishing {
                    // A completed synchronous response promises resumable work.
                    // Release ownership before waking its client, which may exit
                    // or restart the server as soon as it receives the response.
                    if let Some(error) = &error {
                        emit_error(&app, &sid, error, false);
                    }
                    let message = error.as_ref().map(|e| e.to_string());
                    self.complete_finishing(&app, &sid, removed, message.as_deref());
                }
                for waiter in waiters {
                    let _ = waiter.send(value.clone());
                }
                idle
            });
            if idle {
                return;
            }
        }
    }
}

fn finish_running(
    app: &App,
    sid: &str,
    mut running: Option<Running>,
    error: Option<&str>,
) -> Option<Running> {
    app.perms.reject_all(sid);
    app.questions.reject_all(sid);
    if let Some(running) = &mut running {
        let value = Err(error.unwrap_or("Prompt is no longer pending").into());
        for waiters in std::mem::take(&mut running.waiters).into_values() {
            for waiter in waiters {
                let _ = waiter.send(value.clone());
            }
        }
    }
    crate::sessions::set_status(app, sid, event::SessionStatus::Idle);
    app.hooks.emit(
        event::Session::Idle { session_id: sid },
        &app.session_context(sid, json!({})),
    );
    app.store.release(sid);
    running
}

async fn wait_for_finalization(
    store: Arc<Store>,
    mid: String,
    mut waiter: oneshot::Sender<TurnResult>,
) {
    loop {
        if waiter.is_closed() {
            return;
        }
        // Poll only the state column while a sibling finalizes. Do not rebuild
        // a potentially large stored response on every wakeup.
        match store.hook_turn_finalizing(&mid) {
            Ok(true) => {}
            Ok(false) => {
                let value = match store.turn_result(&mid) {
                    Ok(Some((value, _))) => value,
                    Ok(None) => Err("Recorded turn result not found".into()),
                    Err(error) => Err(error),
                };
                let _ = waiter.send(value);
                return;
            }
            Err(error) => {
                let _ = waiter.send(Err(error));
                return;
            }
        }
        tokio::select! {
            _ = waiter.closed() => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    }
}

fn validate_message_id(mid: &str, native: bool) -> Result<(), OperationError> {
    if native {
        // V2 IDs are opaque strings with a msg_ prefix. T3 includes encoded
        // run-attempt IDs, which can contain percent signs and exceed 256 bytes.
        return if mid.starts_with("msg_") {
            Ok(())
        } else {
            Err(OperationError::invalid("messageID must start with msg_"))
        };
    }
    if mid.is_empty()
        || mid.len() > 256
        || !mid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b))
    {
        return Err(OperationError::invalid(
            "messageID must contain 1–256 ASCII letters, digits, underscores, hyphens or colons",
        ));
    }
    Ok(())
}

fn turn_context(app: &App, sid: &str, request: &PromptRequest) -> Value {
    app.session_context(sid, json!({"turnID":request.message_id,"turnKind":if request.command.as_deref()==Some("__ocmini_compact"){"compaction"}else{"primary"},"agent":request.agent.as_deref().unwrap_or("build"),"model":request.model,"configFingerprint":app.hooks.fingerprint()}))
}

async fn finalize_turn(
    app: &App,
    sid: &str,
    request: &PromptRequest,
    value: &TurnResult,
    reason: &str,
    started: bool,
) -> Result<(), String> {
    let mid = request
        .message_id
        .as_deref()
        .ok_or("Missing turn identity")?;
    let mut context = turn_context(app, sid, request);
    context["outcome"] = json!(reason);
    let response_id = value.as_ref().ok().map(|message| message.info.id.as_str());
    let error = value.as_ref().err().map(|error| error.message.as_str());
    let mut events = Vec::new();
    if started && value.is_ok() {
        if let Some(command) = request
            .command
            .as_deref()
            .filter(|s| *s != "__ocmini_compact")
        {
            events.push(app.hooks.event(
                event::Command::Executed {
                    name: command,
                    arguments: request.command_arguments.as_deref().unwrap_or_default(),
                    message_id: response_id,
                },
                &context,
            ));
        }
    }
    events.push(app.hooks.event(
        event::Turn::Ended {
            reason,
            started,
            response_id,
            error,
            finalizer_error: None,
        },
        &context,
    ));
    for event in &mut events {
        Arc::make_mut(event).id = format!("evt_{}_{}", mid, event.kind.as_str().replace('.', "_"));
    }
    app.store
        .settle_hook_turn(mid, sid, value, reason, started, &events)?;
    let mut diagnostic = None;
    if app
        .hooks
        .matches(crate::engine_impl::hooks::TURN_END_AFTER, &context)
    {
        app.store.finalizer_started(mid)?;
        let input =
            json!({"reason":reason,"started":started,"responseID":response_id,"error":error});
        let hooks = app.hooks.run(
            crate::engine_impl::hooks::TURN_END_AFTER,
            &context,
            input,
            None,
        );
        if let Err(error) = hooks.await {
            diagnostic = Some(error);
        }
    }
    for event in &mut events {
        if event.kind == event::EventKind::Turn(event::TurnKind::Ended) {
            Arc::make_mut(event).properties["finalizerError"] = json!(diagnostic);
        }
    }
    let delivery_failures = app.store.finish_hook_turn(
        mid,
        diagnostic.as_deref(),
        &app.hooks.prepare_deliveries(&events)?,
    )?;
    for event in events {
        bus().publish(event);
    }
    for error in delivery_failures {
        app.hooks.emit(
            event::Hook::Overflow {
                data: event::Overflow::Durable {
                    diagnostic: &(error.chars().take(512).collect::<String>()),
                },
            },
            &context,
        );
    }
    Ok(())
}

fn error_value(error: &str, aborted: bool) -> Value {
    json!({"name":if aborted {"MessageAbortedError"} else {"UnknownError"},"data":{"message":error}})
}
fn emit_error(app: &App, sid: &str, error: &str, aborted: bool) {
    app.hooks.emit(
        event::Session::Error {
            session_id: sid,
            error: &(error_value(error, aborted)),
        },
        &app.session_context(sid, json!({})),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn two_step_turn_store() -> (Store, String) {
        let store = Store::open(std::path::Path::new(":memory:"), "test").unwrap();
        let session = store.create_session_owned("steps", "/tmp");
        store
            .add_message(&MessageWithParts {
                info: MessageInfo {
                    id: "prompt".into(),
                    session_id: session.id.clone(),
                    role: "user".into(),
                    ..Default::default()
                },
                parts: vec![
                    json!({"id":"p1","messageID":"prompt","sessionID":session.id,
                                   "type":"text","text":"do the work"}),
                ],
            })
            .unwrap();
        // Step 1 answers with a tool call and its own chain of thought.
        store
            .add_message(&MessageWithParts {
                info: MessageInfo {
                    id: "step-1".into(),
                    session_id: session.id.clone(),
                    role: "assistant".into(),
                    ..Default::default()
                },
                parts: vec![
                    json!({"id":"t1","messageID":"step-1","sessionID":session.id,
                           "type":"tool","tool":"read","callID":"call_1",
                           "state":{"status":"completed","input":{"filePath":"note.txt"},
                                    "output":"the note"}}),
                    json!({"id":"f1","messageID":"step-1","sessionID":session.id,
                           "type":"step-finish",
                           "providerMetadata":{"provider":"openai-chat","message":{
                               "role":"assistant","content":null,
                               "reasoning_content":"first thinking",
                               "reasoning_details":[{"id":"rs_1","data":"one"}]}}}),
                ],
            })
            .unwrap();
        // Step 2 answers with the final text and its own chain of thought.
        store
            .add_message(&MessageWithParts {
                info: MessageInfo {
                    id: "step-2".into(),
                    session_id: session.id.clone(),
                    role: "assistant".into(),
                    ..Default::default()
                },
                parts: vec![
                    json!({"id":"x2","messageID":"step-2","sessionID":session.id,
                           "type":"text","text":"done"}),
                    json!({"id":"f2","messageID":"step-2","sessionID":session.id,
                           "type":"step-finish",
                           "providerMetadata":{"provider":"openai-chat","message":{
                               "role":"assistant","content":"done",
                               "reasoning_content":"second thinking",
                               "reasoning_details":[{"id":"rs_2","data":"two"}]}}}),
                ],
            })
            .unwrap();
        (store, session.id)
    }

    #[test]
    fn chat_requests_keep_reasoning_and_tool_results_in_step_order() {
        let (store, sid) = two_step_turn_store();
        let (messages, _) = build_messages(&store, &sid, "prompt", true, None).unwrap();
        let assistants: Vec<&Value> = messages
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 2, "each step follows its tool results");
        let assistant = assistants[0];
        assert!(assistant.get("content").is_none());
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(
            assistant["providerMetadata"]["message"]["reasoning_content"],
            "first thinking"
        );
        assert_eq!(
            assistant["providerMetadata"]["message"]["reasoning_details"],
            json!([{"id":"rs_1","data":"one"}])
        );
        assert_eq!(assistants[1]["content"], "done");
        assert_eq!(
            assistants[1]["providerMetadata"]["message"]["reasoning_content"],
            "second thinking"
        );
        assert_eq!(
            assistants[1]["providerMetadata"]["message"]["reasoning_details"],
            json!([{"id":"rs_2","data":"two"}])
        );
        let assistant_index = messages
            .iter()
            .position(|m| m["role"] == "assistant")
            .unwrap();
        let tool_index = messages.iter().position(|m| m["role"] == "tool").unwrap();
        assert!(
            assistant_index < tool_index,
            "tool results follow the step that requested them"
        );
        assert_eq!(messages[tool_index]["tool_call_id"], "call_1");
        assert_eq!(messages[tool_index + 1]["content"], "done");
    }

    #[test]
    fn chat_reasoning_replay_respects_model_provenance_and_legacy_turns() {
        let (store, sid) = two_step_turn_store();
        let target = ModelRef {
            provider_id: "provider".into(),
            model_id: "model".into(),
        };
        // Old records without provenance retain their existing replay behavior.
        let (legacy, _) = build_messages(&store, &sid, "prompt", true, Some(&target)).unwrap();
        assert_eq!(
            legacy[1]["providerMetadata"]["message"]["reasoning_content"],
            "first thinking"
        );
        let mut prompt = store.message(&sid, "prompt").unwrap().unwrap();
        prompt.info.provider_id = Some("provider".into());
        prompt.info.model_id = Some("old-model".into());
        store.add_message(&prompt).unwrap();
        let (inferred, _) = build_messages(&store, &sid, "prompt", true, Some(&target)).unwrap();
        assert!(inferred[1].get("providerMetadata").is_none());
        let mut first = store.message(&sid, "step-1").unwrap().unwrap();
        first.info.provider_id = Some("provider".into());
        first.info.model_id = Some("old-model".into());
        store.add_message(&first).unwrap();
        let mut second = store.message(&sid, "step-2").unwrap().unwrap();
        second.info.provider_id = Some("other-provider".into());
        second.info.model_id = Some("model".into());
        store.add_message(&second).unwrap();
        let (switched, _) = build_messages(&store, &sid, "prompt", true, Some(&target)).unwrap();
        assert!(switched[1].get("providerMetadata").is_none());
        assert!(switched[3].get("providerMetadata").is_none());
        assert_eq!(switched[3]["content"], "done");
        assert_eq!(switched[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(switched[2]["tool_call_id"], "call_1");
        first.info.model_id = Some("model".into());
        store.add_message(&first).unwrap();
        let (same, _) = build_messages(&store, &sid, "prompt", true, Some(&target)).unwrap();
        assert_eq!(
            same[1]["providerMetadata"]["message"]["reasoning_details"][0]["id"],
            "rs_1"
        );
    }

    #[test]
    fn responses_history_keeps_one_assistant_message_per_step() {
        let (store, sid) = two_step_turn_store();
        let (messages, _) = build_messages(&store, &sid, "prompt", false, None).unwrap();
        let assistants: Vec<&Value> = messages
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 2, "one message per step is kept");
        assert_eq!(
            assistants[0]["providerMetadata"]["message"]["reasoning_content"],
            "first thinking"
        );
        assert_eq!(
            assistants[1]["providerMetadata"]["message"]["reasoning_content"],
            "second thinking"
        );
        assert_eq!(assistants[1]["content"], "done");
    }

    #[test]
    fn legacy_steps_inherit_the_typed_user_model() {
        let (store, sid) = two_step_turn_store();
        let source = ModelRef {
            provider_id: "source".into(),
            model_id: "old-model".into(),
        };
        let mut prompt = store.message(&sid, "prompt").unwrap().unwrap();
        prompt.info.model = Some(source.clone());
        store.add_message(&prompt).unwrap();
        let target = ModelRef {
            model_id: "new-model".into(),
            ..source.clone()
        };
        let (same, _) = build_messages(&store, &sid, "prompt", true, Some(&source)).unwrap();
        assert!(same[1].get("providerMetadata").is_some());
        let (switched, _) = build_messages(&store, &sid, "prompt", true, Some(&target)).unwrap();
        assert!(switched[1].get("providerMetadata").is_none());
        assert!(switched[3].get("providerMetadata").is_none());
        assert_eq!(switched[2]["tool_call_id"], "call_1");
    }

    #[test]
    fn compacted_native_replay_respects_checkpoint_model_provenance() {
        let source = ModelRef {
            provider_id: "source".into(),
            model_id: "same-api-model".into(),
        };
        for protocol in ["anthropic", "openai-responses", "openai-chat"] {
            let native = json!({"provider":protocol,"model":"same-api-model",
                "content":[{"type":"thinking","thinking":"private","signature":"signed"}],
                "output":[{"type":"reasoning","encrypted_content":"encrypted"}],
                "message":{"reasoning_content":"private"}});
            let mut info = MessageInfo::assistant("session", None, &source, "compaction");
            info.summary = Some(true);
            info.time.completed = Some(now_ms());
            let history = vec![MessageWithParts {
                info,
                parts: vec![
                    json!({"type":"text","text":"checkpoint","compactionRecent":[
                        {"role":"assistant","content":"public answer","providerMetadata":native}
                    ]}),
                ],
            }];
            let (same, _) =
                history::project_messages(history.clone(), false, Some(&source)).unwrap();
            assert_eq!(same[1]["providerMetadata"], native);
            for target in [
                ModelRef {
                    provider_id: "other".into(),
                    ..source.clone()
                },
                ModelRef {
                    model_id: "other-model".into(),
                    ..source.clone()
                },
            ] {
                let (switched, _) =
                    history::project_messages(history.clone(), false, Some(&target)).unwrap();
                assert!(
                    switched[1].get("providerMetadata").is_none(),
                    "{protocol} must not replay foreign native state"
                );
                assert_eq!(switched[1]["content"], "public answer");
            }
        }
    }

    #[test]
    fn compaction_keeps_real_user_turns_across_injected_context() {
        let (store, sid) = two_step_turn_store();
        let mut first = store.message(&sid, "step-1").unwrap().unwrap();
        first.parts.push(json!({"id":"instruction","messageID":"step-1","sessionID":sid,
            "type":"ocmini_instruction","ocminiInstructionPath":"nested/AGENTS.md","text":"nested rules"}));
        first.parts[0]["state"]["metadata"]["attachments"] = json!([
            {"type":"image","mimeType":"image/png","data":"YQ=="}
        ]);
        first
            .info
            .extra
            .insert("ocminiHookFeedback".into(), json!(["Continue checking"]));
        store.add_message(&first).unwrap();
        for chat in [true, false] {
            let (messages, _) = build_messages(&store, &sid, "prompt", chat, None).unwrap();
            let mut policy = retention(8000);
            policy.settings.tail_turns = Some(1);
            let (_, recent) = compaction_messages(messages.clone(), false, &policy);
            assert_eq!(
                recent, messages,
                "injected instructions and media are part of the original turn"
            );
        }
    }

    fn retention(bytes: u64) -> CompactionPolicy {
        CompactionPolicy {
            context: Some(bytes),
            settings: CompactionCfg {
                preserve_recent_tokens: Some(bytes / 4),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn summarizer_caps_tool_outputs_at_the_upstream_length() {
        assert_eq!(truncate_tool_output("short"), "short");
        let long = "x".repeat(TOOL_OUTPUT_MAX_CHARS + 10);
        assert_eq!(
            truncate_tool_output(&long),
            format!("{}\n[truncated]", "x".repeat(TOOL_OUTPUT_MAX_CHARS))
        );
        // Counts scalar characters, so a cap boundary never splits an escape.
        let unicode = "é".repeat(TOOL_OUTPUT_MAX_CHARS + 5);
        assert_eq!(
            truncate_tool_output(&unicode).chars().count(),
            TOOL_OUTPUT_MAX_CHARS + "\n[truncated]".chars().count()
        );
    }

    #[test]
    fn compaction_retention_honors_turn_limits_and_explicit_zero_budgets() {
        let messages = vec![
            json!({"role":"user","content":"first user"}),
            json!({"role":"assistant","content":"first response"}),
            json!({"role":"user","content":"latest user"}),
            json!({"role":"assistant","tool_calls":[{"id":"latest_call","function":{"name":"read","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"latest_call","content":"latest tool result"}),
        ];
        let mut policy = retention(4000);
        policy.settings.tail_turns = Some(1);
        let (older, recent) = compaction_messages(messages.clone(), false, &policy);
        assert_eq!(recent, messages[2..]);
        assert_eq!(older, messages[..2]);
        policy.settings.tail_turns = Some(0);
        assert!(compaction_messages(messages.clone(), false, &policy)
            .1
            .is_empty());
        policy.settings.tail_turns = None;
        policy.settings.preserve_recent_tokens = Some(0);
        let (older, recent) = compaction_messages(messages.clone(), false, &policy);
        assert!(recent.is_empty());
        assert_eq!(older, messages);
    }

    #[test]
    fn compaction_preserves_recent_messages_and_tool_pairs_exactly() {
        let checkpoint = json!({"role":"user","content":"previous checkpoint"});
        let archived = json!({"role":"assistant","content":"old output".repeat(1000)});
        let recent = vec![
            json!({"role":"user","content":"Keep this exact task: café 中文\nDo not change the API."}),
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"filePath\":\"file.txt\"}"}}],"providerMetadata":{"opaque":"keep"}}),
            json!({"role":"tool","tool_call_id":"call_1","content":"1: exact output\n","is_error":false}),
            json!({"role":"assistant","content":"Next: verify the existing API."}),
        ];
        let mut messages = vec![
            checkpoint.clone(),
            json!({"role":"user","content":"old task"}),
            archived.clone(),
        ];
        messages.extend(recent.clone());
        let (older, kept) = compaction_messages(messages, true, &retention(4096));
        assert_eq!(kept, recent);
        assert_eq!(older.first(), Some(&checkpoint));
        assert!(older.contains(&archived));
    }

    #[test]
    fn a_long_tool_turn_keeps_the_latest_user_and_complete_recent_steps() {
        let user =
            json!({"role":"user","content":"Finish the migration; preserve all public names."});
        let expensive = json!({"role":"assistant","content":null,"tool_calls":[{"id":"old_call","type":"function","function":{"name":"apply_patch","arguments":"x".repeat(20_000)}}]});
        let tool = json!({"role":"tool","tool_call_id":"old_call","content":"Done"});
        let tail = vec![
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"new_call","type":"function","function":{"name":"read","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"new_call","content":"recent result"}),
            json!({"role":"assistant","content":"One test remains."}),
        ];
        let mut messages = vec![user.clone(), expensive.clone(), tool.clone()];
        messages.extend(tail.clone());
        let (older, recent) = compaction_messages(messages, false, &retention(2048));
        assert_eq!(recent, [vec![user], tail].concat());
        assert!(older.contains(&expensive));
        assert!(older.contains(&tool));
        assert_ne!(older.first().unwrap()["role"], "tool");
    }

    #[test]
    fn repeated_compactions_bound_the_tail_and_prioritize_the_latest_user() {
        let mut recent = Vec::new();
        for turn in 0..50 {
            let user = json!({"role":"user","content":format!("exact instruction {turn}: {}", "é".repeat(50))});
            let mut messages = vec![json!({"role":"user","content":"prior checkpoint"})];
            messages.append(&mut recent);
            messages.extend([
                user.clone(),
                json!({"role":"assistant","content":"reply".repeat(30)}),
            ]);
            let (_, kept) = compaction_messages(messages, true, &retention(2048));
            assert!(kept.contains(&user));
            assert!(!kept.iter().any(|m| m["content"] == "prior checkpoint"));
            assert!(kept.iter().map(|m| m.to_string().len()).sum::<usize>() <= 2048);
            recent = kept;
        }
        let user = json!({"role":"user","content":"important".repeat(1000)});
        let (_, kept) = compaction_messages(
            vec![user.clone(), json!({"role":"assistant","content":"reply"})],
            false,
            &retention(1024),
        );
        assert_eq!(kept, vec![user]);
    }

    #[test]
    fn text_attachment_preserves_unicode_and_decodes_content() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("caffè ☕");
        let part = json!({"type":"file","mime":"text/plain","filename":"notes.txt","url":format!("data:text/plain;base64,{encoded}")});
        assert_eq!(
            crate::attachments::content(&part).unwrap()["text"],
            "Attachment notes.txt:\ncaffè ☕"
        );
    }
    #[test]
    fn image_attachment_is_not_flattened_to_text() {
        let part = json!({"type":"file","mime":"image/png","url":"data:image/png;base64,YQ=="});
        assert_eq!(
            crate::attachments::content(&part).unwrap()["image_url"]["url"],
            part["url"]
        );
    }
    #[test]
    fn plan_does_not_offer_opaque_execution() {
        for name in [
            "bash",
            "write",
            "edit",
            "apply_patch",
            "task",
            "mcp_custom_write",
        ] {
            assert!(execution_tool(name));
        }
        assert!(!execution_tool("read"));
        assert!(!execution_tool("grep"));
    }

    #[test]
    fn json_byte_len_matches_serialized_length_exactly() {
        for value in [
            json!(null),
            json!(true),
            json!(42),
            json!("café \"quoted\"\nline\\slash"),
            json!({"role":"assistant","content":"hello","nested":[1,2,{"k":"v"}]}),
        ] {
            assert_eq!(json_byte_len(&value), value.to_string().len());
        }
    }
}
