use crate::events as event;
// One-shot prompt: `ocmini run [MESSAGE..]`, modeled on `opencode run`.
// The turn runs on the same in-process engine as the TUI; events from the
// bus are rendered as text (agent header, tool lines, streamed answer) or
// as JSONL (`--format json`).

use crate::client::{parse_answer, TextKind, TextState};
use crate::engine::{bus, App, EngineApi};
use crate::engine_impl::Engine;
use crate::sessions;
use crate::tui;
use crate::types::{self, BusEvent, OperationError, PromptRequest, TurnResult};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Lazy detached OS-thread stdin line reader so Tokio runtime teardown never
/// blocks waiting on an unanswered stdin read after Ctrl+C or turn completion.
/// The thread reads a line only when one is requested, so no read is left
/// outstanding to take input meant for the full TUI after a handoff.
#[derive(Default)]
struct StdinLines {
    channel: Option<(
        std::sync::mpsc::Sender<()>,
        mpsc::UnboundedReceiver<std::io::Result<String>>,
    )>,
    requested: bool,
}

impl StdinLines {
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let (request, rx) = self.channel.get_or_insert_with(|| {
            let (request, requests) = std::sync::mpsc::channel::<()>();
            let (tx, rx) = mpsc::unbounded_channel();
            std::thread::spawn(move || {
                let stdin = std::io::stdin();
                let mut reader = std::io::BufReader::new(stdin.lock());
                while requests.recv().is_ok() {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if line.ends_with('\n') {
                                line.pop();
                                if line.ends_with('\r') {
                                    line.pop();
                                }
                            }
                            if tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error));
                            break;
                        }
                    }
                }
            });
            (request, rx)
        });
        // A cancelled wait leaves its read in flight; the next call takes that
        // line instead of asking for another.
        if !self.requested {
            if request.send(()).is_err() {
                return Ok(None);
            }
            self.requested = true;
        }
        let line = rx.recv().await;
        self.requested = false;
        match line {
            Some(Ok(line)) => Ok(Some(line)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }
}

enum Pending {
    Permission(String),
    Question {
        id: String,
        questions: Vec<Value>,
        answers: Vec<Vec<String>>,
    },
}
pub async fn run(app: App, args: crate::RunArgs) -> Result<(), OperationError> {
    if args.fork && args.session.is_none() && !args.continue_last && !args.resume {
        return Err("--fork requires --session, --continue, or --resume".into());
    }
    let existing = if args.resume {
        Some(tui::pick_session(&app, args.dir.as_deref()).await?)
    } else if args.session.is_some() || args.continue_last {
        Some(
            sessions::open_for_app(
                &app,
                args.dir.as_deref(),
                args.session.as_deref(),
                args.continue_last,
            )
            .await?,
        )
    } else {
        None
    };
    let directory = existing
        .as_ref()
        .map(|s| Ok(s.directory.clone()))
        .unwrap_or_else(|| sessions::directory(args.dir.as_deref().unwrap_or(".")))?;
    let app = app.for_directory(&directory)?;
    let mut lines = StdinLines::default();
    let mut text = args.message.join(" ");
    if !std::io::stdin().is_terminal() && args.interactive {
        // Piped interactive input is a line loop: without a message argument
        // the first line is the first prompt, and each later line follows it.
        if text.is_empty() {
            while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
                if matches!(line.trim(), "/exit" | "/quit") {
                    return Ok(());
                }
                if !line.trim().is_empty() {
                    text = line;
                    break;
                }
            }
        }
    } else if !std::io::stdin().is_terminal() {
        let mut piped = String::new();
        std::io::stdin()
            .read_to_string(&mut piped)
            .map_err(|error| format!("Cannot read stdin: {error}"))?;
        let piped = piped.trim();
        if !piped.is_empty() {
            text = if text.is_empty() {
                piped.to_owned()
            } else {
                format!("{text}\n\n{piped}")
            };
        }
    }
    let mut parts: Vec<Value> = Vec::new();
    if !text.trim().is_empty() {
        parts.push(json!({"type":"text","text":text}));
    }
    for path in &args.file {
        parts.push(crate::attachments::from_file(std::path::Path::new(path))?.part());
    }
    if parts.is_empty() && args.command.is_none() {
        return Err("No prompt: pass a message, pipe stdin, or attach a file".into());
    }

    let mut user_mid = types::hex_id("msg_");
    let mut request = PromptRequest {
        message_id: Some(user_mid.clone()),
        model: args.model.clone(),
        parts,
        agent: args.agent.clone(),
        variant: args.variant.clone(),
        ..Default::default()
    };
    if let Some(command) = &args.command {
        let argv = if text == args.message.join(" ")
            && !(args.message.len() == 1 && text.contains(['\'', '"']))
        {
            Some(args.message.as_slice())
        } else {
            None
        };
        request = crate::commands::prepare(&app.config, command, &text, request, argv)?;
    }
    let mut session = match existing {
        Some(session) => session,
        None => {
            let mut session =
                types::Session::new(args.title.as_deref().unwrap_or("run"), &directory);
            if args.title.is_some() {
                session.title_source = Some(types::TitleSource::Explicit);
            }
            sessions::create(&app, session, None).await?
        }
    };
    if args.fork {
        session = sessions::fork(&app, &session, None).await?;
    }
    let app = crate::client::enter(&app, &session, &mut request)?;
    let json = args.format == "json";
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let deny_unattended_tools = !tty && !args.auto;
    request.deny_unattended_tools = deny_unattended_tools;
    if !json {
        let agent = request.agent.as_deref().unwrap_or("build");
        let model = tui::display_model(request.model.as_ref(), &app.config.model);
        println!("> {} · {}", terminal_text(agent), terminal_text(&model));
    }
    let selection = (
        request.model.clone(),
        request.agent.clone(),
        request.variant.clone(),
    );
    let engine = Engine::new();
    let mut events = bus().subscribe();
    let shutdown = crate::client::shutdown_signal().map_err(|e| e.to_string())?;
    tokio::pin!(shutdown);
    loop {
        let result = pump(
            &app,
            &args,
            json,
            tty,
            &session.id,
            &user_mid,
            engine
                .admit(app.clone(), session.id.clone(), request)
                .await?,
            &mut events,
            &mut lines,
            &mut shutdown,
        )
        .await;
        match result {
            Ok(true) if !json => println!(),
            Ok(_) => {}
            Err(error) => {
                engine.abort_and_wait(&session.id).await;
                return Err(error);
            }
        }
        if !args.interactive {
            return Ok(());
        }
        if tty && !json {
            drop(lines);
            drop(events);
            let selected = PromptRequest {
                model: selection.0.clone(),
                agent: selection.1.clone(),
                variant: selection.2.clone(),
                ..Default::default()
            };
            return tui::run_session(app, session, selected, args.model, Vec::new()).await;
        }
        // Non-TTY / JSON fallback: keep prompting via line loop.
        let line = loop {
            let next = tokio::select! {
                biased;
                _ = &mut shutdown => return Err("Aborted".into()),
                line = lines.next_line() => line.map_err(|e| e.to_string())?,
            };
            let Some(line) = next else {
                return Ok(());
            };
            if matches!(line.trim(), "/exit" | "/quit") {
                return Ok(());
            }
            if !line.trim().is_empty() {
                break line;
            }
        };
        user_mid = types::hex_id("msg_");
        request = PromptRequest {
            message_id: Some(user_mid.clone()),
            parts: vec![json!({"type":"text","text":line})],
            model: selection.0.clone(),
            agent: selection.1.clone(),
            variant: selection.2.clone(),
            deny_unattended_tools,
            ..Default::default()
        };
    }
}

/// Streams one turn: renders bus events, answers permission prompts, and
/// resolves when the turn's completion receiver fires. The bus is drained
/// eagerly each iteration (a finished turn can queue events faster than any
/// poll cadence), so rendering never lags the completion signal.
#[derive(Default)]
struct State {
    interactions: crate::client::Interactions,
    text: TextState,
    headered: HashSet<String>,
    need_newline: bool,
    turn_error: Option<String>,
    pending: Option<Pending>,
}

fn ensure_newline(st: &mut State, json: bool) {
    if !json && st.need_newline {
        println!();
        st.need_newline = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn on_event(
    st: &mut State,
    app: &App,
    args: &crate::RunArgs,
    json: bool,
    tty: bool,
    session_id: &str,
    user_mid: &str,
    event: Arc<BusEvent>,
) {
    if !crate::client::accepts(&app.store, session_id, &event) {
        return;
    }
    if st.interactions.apply(&event) {
        st.pending = None;
        if let Some(request) = st.interactions.current().cloned() {
            show_interaction(st, app, args, json, tty, &request);
        }
    }
    // JSON reads accepted final parts from storage; it needs no live text buffer.
    let update = if json { None } else { st.text.apply(&event) };
    if let Some(update) = update {
        if update.kind == TextKind::Text || args.thinking {
            if update.reset {
                if update.text.is_empty() {
                    println!("\n[partial response discarded; retrying]");
                } else {
                    println!("\n[response updated]");
                }
                st.need_newline = false;
            }
            let rendered = terminal_text(&update.text);
            if !rendered.is_empty() {
                print!("{rendered}");
                st.need_newline = !rendered.ends_with('\n');
                let _ = std::io::stdout().flush();
            }
        }
    }
    match event.kind {
        event::EventKind::Part(event::PartKind::Updated) => {
            let part = &event.properties["part"];
            if part["messageID"].as_str() == Some(user_mid) {
                return;
            }
            let id = part["id"].as_str().unwrap_or_default().to_string();
            match part["type"].as_str() {
                Some("step-start") if json => {
                    println!("{}", json!({"type": "step_start"}));
                }
                Some("step-finish") if json => {
                    println!(
                        "{}",
                        json!({"type": "step_finish", "sessionID": session_id})
                    );
                }
                Some("tool") => {
                    if !json {
                        if st.headered.insert(id) {
                            ensure_newline(st, false);
                            println!(
                                "\u{2192} {} {}",
                                terminal_text(part["tool"].as_str().unwrap_or("tool")),
                                terminal_text(&tui::summarize_input(&part["state"]["input"]))
                            );
                        }
                    } else if matches!(
                        part["state"]["status"].as_str(),
                        Some("completed" | "error")
                    ) && !part["state"]["input"].is_null()
                        && st.headered.insert(id.clone())
                    {
                        let mut record = json!({
                            "type": "tool_use",
                            "tool": part["tool"],
                            "id": id,
                            "status": part["state"]["status"],
                            "input": part["state"]["input"]
                        });
                        if let Some(error) = part["state"]["error"].as_str() {
                            record["error"] = json!(error);
                        }
                        println!("{record}");
                    }
                }
                _ => {}
            }
        }
        event::EventKind::Message(event::MessageKind::Updated)
            if json
                && event.properties["info"]["role"] == "assistant"
                && event.properties["info"]["time"]["completed"].is_number()
                && event.properties["info"]["error"].is_null() =>
        {
            let id = event.properties["info"]["id"].as_str().unwrap_or_default();
            if st.headered.insert(format!("{id}:complete")) {
                if let Ok(Some(message)) = app.store.message(session_id, id) {
                    for part in message.parts {
                        let kind = part["type"].as_str().unwrap_or_default();
                        if (kind == "text" || kind == "reasoning" && args.thinking)
                            && part["text"].as_str().is_some_and(|text| !text.is_empty())
                        {
                            println!("{}", json!({"type":kind,"text":part["text"]}));
                        }
                    }
                }
            }
        }
        event::EventKind::Session(event::SessionKind::Error) => {
            st.turn_error = Some(
                event.properties["error"]["data"]["message"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_string(),
            );
        }
        _ => {}
    }
}

fn emit_prompt_line(json: bool, line: &str) {
    if json {
        eprintln!("{line}");
        let _ = std::io::stderr().flush();
    } else {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }
}

fn show_interaction(
    st: &mut State,
    app: &App,
    args: &crate::RunArgs,
    json: bool,
    tty: bool,
    event: &BusEvent,
) {
    match event.kind {
        event::EventKind::Permission(event::PermissionKind::Asked) => {
            let id = event.properties["id"].as_str().unwrap_or_default();
            if args.auto {
                app.perms.reply(id, "once");
            } else if tty {
                ensure_newline(st, json);
                emit_prompt_line(
                    json,
                    &format!(
                        "\u{26a0} allow {}: {}? [y] once [a]lways [n]o",
                        terminal_text(event.properties["permission"].as_str().unwrap_or("tool")),
                        terminal_text(
                            &event.properties["patterns"]
                                .as_array()
                                .map(|list| list
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", "))
                                .unwrap_or_default()
                        )
                    ),
                );
                st.pending = Some(Pending::Permission(id.to_string()));
            } else {
                // Non-interactive: refuse rather than hang.
                app.perms.reply(id, "reject");
            }
        }
        event::EventKind::Question(event::QuestionKind::Asked) => {
            let id = event.properties["id"].as_str().unwrap_or_default();
            if tty {
                let questions = event.properties["questions"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if let Some(question) = questions.first() {
                    ensure_newline(st, json);
                    show_question(question, json);
                    st.pending = Some(Pending::Question {
                        id: id.to_owned(),
                        questions,
                        answers: Vec::new(),
                    });
                } else {
                    let _ = app.questions.reply(id, Vec::new());
                }
            } else {
                app.questions.reject(id);
            }
        }
        _ => {}
    }
}

/// Applies every event already queued; events emitted synchronously before
/// the completion receiver fires are processed before pump reports done.
#[allow(clippy::too_many_arguments)]
fn drain(
    st: &mut State,
    app: &App,
    args: &crate::RunArgs,
    json: bool,
    tty: bool,
    session_id: &str,
    user_mid: &str,
    events: &mut broadcast::Receiver<Arc<BusEvent>>,
) -> Result<(), OperationError> {
    loop {
        match events.try_recv() {
            Ok(event) => on_event(st, app, args, json, tty, session_id, user_mid, event),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                return Err("Event stream lagged; output may be incomplete".into())
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                return Err("Event bus closed".into());
            }
            Err(broadcast::error::TryRecvError::Empty) => return Ok(()),
        }
    }
}

/// Streams one turn: renders bus events, answers permission prompts, and
/// resolves when the turn's completion receiver fires.
#[allow(clippy::too_many_arguments)]
async fn pump<S: std::future::Future<Output = ()> + Unpin>(
    app: &App,
    args: &crate::RunArgs,
    json: bool,
    tty: bool,
    session_id: &str,
    user_mid: &str,
    done: oneshot::Receiver<TurnResult>,
    events: &mut broadcast::Receiver<Arc<BusEvent>>,
    lines: &mut StdinLines,
    shutdown: &mut S,
) -> Result<bool, OperationError> {
    let mut st = State::default();
    let mut done = Box::pin(done);
    loop {
        drain(&mut st, app, args, json, tty, session_id, user_mid, events)?;
        tokio::select! {
            biased;
            _ = &mut *shutdown => {
                reject_pending(app, st.pending.take());
                return Err("Aborted".into());
            }
            response = &mut done => {
                drain(&mut st, app, args, json, tty, session_id, user_mid, events)?;
                let value = response.map_err(|_| {
                    OperationError::from(
                        st.turn_error
                            .take()
                            .unwrap_or_else(|| "Turn ended without a result".to_string()),
                    )
                })?;
                value?;
                if let Some(error) = st.turn_error.take() {
                    return Err(OperationError::from(if json { error } else { terminal_text(&error).into_owned() }));
                }
                return Ok(st.need_newline);
            }
            event = events.recv() => {
                match event {
                    Ok(event) => on_event(&mut st, app, args, json, tty, session_id, user_mid, event),
                    Err(broadcast::error::RecvError::Lagged(_)) => return Err("Event stream lagged; output may be incomplete".into()),
                    Err(_) => return Err("Event bus closed".into()),
                }
            }
            line = lines.next_line(), if st.pending.is_some() => {
                match line.map_err(|error| error.to_string())? {
                    Some(line) => {
                        match st.pending.take() {
                            Some(Pending::Permission(id)) => {
                                let reply = match line.trim().to_ascii_lowercase().as_str() {
                                    "y" | "yes" | "o" | "once" => "once",
                                    "a" | "always" => "always",
                                    _ => "reject",
                                };
                                app.perms.reply(&id, reply);
                            }
                            Some(Pending::Question { id, questions, mut answers }) => {
                                if let Some(question) = questions.get(answers.len()) {
                                    let labels: Vec<String> = question["options"].as_array().map(|options| options.iter()
                                        .filter_map(|o| o["label"].as_str().map(str::to_owned)).collect()).unwrap_or_default();
                                    let answer = parse_answer(&line, &labels);
                                    if answer.is_empty() {
                                        emit_prompt_line(json, "Enter an answer.");
                                    } else if crate::types::validate_answer(question, &answer).is_err() {
                                        emit_prompt_line(json, "Choose one answer.");
                                    } else {
                                        answers.push(answer);
                                    }
                                }
                                if answers.len() >= questions.len() {
                                    let _ = app.questions.reply(&id, answers);
                                } else {
                                    if let Some(question) = questions.get(answers.len()) {
                                        show_question(question, json);
                                    }
                                    st.pending = Some(Pending::Question { id, questions, answers });
                                }
                            }
                            None => {}
                        }
                    }
                    None => {
                        reject_pending(app, st.pending.take());
                        return Err("Prompt cancelled".into());
                    }
                }
            }
        }
    }
}

fn reject_pending(app: &App, pending: Option<Pending>) {
    match pending {
        Some(Pending::Permission(id)) => {
            app.perms.reply(&id, "reject");
        }
        Some(Pending::Question { id, .. }) => {
            app.questions.reject(&id);
        }
        None => {}
    }
}

// Removing control introducers from every delta also neutralizes escapes
// split across stream chunks, without delaying ordinary text.
fn terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    let unsafe_control = |ch: char| ch.is_control() && !matches!(ch, '\n' | '\t');
    if text.contains(unsafe_control) {
        text.chars()
            .filter(|&ch| !unsafe_control(ch))
            .collect::<String>()
            .into()
    } else {
        text.into()
    }
}

fn show_question(question: &Value, json: bool) {
    let labels = question["options"]
        .as_array()
        .map(|options| {
            options
                .iter()
                .enumerate()
                .map(|(i, o)| format!("{}: {}", i + 1, o["label"].as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .unwrap_or_default();
    emit_prompt_line(
        json,
        &format!(
            "? {} ({})",
            terminal_text(question["question"].as_str().unwrap_or_default()),
            terminal_text(&labels)
        ),
    );
}
