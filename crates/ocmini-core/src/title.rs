use crate::events as event;
use tokio_util::sync::CancellationToken;
// Session titles from the first prompt: deterministic, model-written, with
// the deterministic form as the safety net.
use crate::config::Config;
use crate::engine::App;
use crate::provider::{self, ChatRequest};
use crate::sessions;
use crate::types::{hex_id, ModelRef, Session};
use serde_json::{json, Value};

/// Ask for a title, not an answer: the framing keeps small models from
/// replying to the request. The first line of the reply becomes the title.
const TITLE_PROMPT: &str = "Name this conversation for a session list. Reply with one short line of at most 80 characters: no quotes, no trailing punctuation, nothing else.";

/// A title request carries the prompt, not the transcript.
const MAX_PROMPT_CHARS: usize = 2000;

/// Models to try, in order: `title_model`, `small_model`, the session's model.
/// An unset `title_model` means deterministic titles only; `small` starts at
/// the small model.
fn chain(cfg: &Config, session_model: &ModelRef) -> Vec<(ModelRef, Option<String>)> {
    let parse = |spec: &str| {
        let (model, variant) = spec
            .split_once('#')
            .map_or((spec, None), |(m, v)| (m, Some(v)));
        if variant.is_some_and(|v| v.is_empty() || v.contains('#')) {
            return None;
        }
        Some((ModelRef::parse(model).ok()?, variant.map(str::to_owned)))
    };
    let wanted = match cfg.title_model.trim() {
        "" => return Vec::new(),
        "small" => None,
        spec => parse(spec),
    };
    let mut chain = wanted.into_iter().collect::<Vec<_>>();
    for model in parse(&cfg.small_model)
        .into_iter()
        .chain([(session_model.clone(), None)])
    {
        if !chain.contains(&model) {
            chain.push(model);
        }
    }
    chain
}

/// Name a session after its first prompt. Without `title_model` this renames
/// from the prompt text on the spot; with it, the model writes the title on a
/// background task. Every failure (unavailable model, provider error, useless
/// reply) moves to the next model, and the last resort is the prompt's first
/// line: a session is never left wearing its launcher title.
pub fn launch(app: App, sid: String, parts: &[Value], session_model: &ModelRef) {
    // Admission calls this for every prompt; naming is a first-prompt job. A
    // session that already has a real title needs no rename, so a later prompt
    // starts neither a title request nor the "generating title…" line that
    // `set_title` would refuse and `apply` would never answer.
    let Ok(Some(session)) = app.store.get_session(&sid) else {
        return;
    };
    if !sessions::can_auto_title(&session) {
        return;
    }
    let chain = chain(&app.config, session_model);
    if chain.is_empty() {
        apply(&app, sessions::auto_title(&app.store, &sid, parts), &sid);
        return;
    }
    let prompt: String = sessions::prompt_text(parts)
        .chars()
        .take(MAX_PROMPT_CHARS)
        .collect();
    if prompt.trim().is_empty() {
        return; // An image-only prompt has nothing to name the session after.
    }
    // A second early prompt must not pay for another title request; the
    // claim ends with the task, whether or not it produced a title.
    let Some(claim) = TitleClaim::take(&sid) else {
        return;
    };
    let parts = parts.to_vec();
    tokio::spawn(async move {
        let _claim = claim;
        app.hooks.emit(
            event::Session::Title {
                session_id: &sid,
                state: event::Title::Start,
            },
            &app.session_context(&sid, json!({})),
        );
        let mut generated = None;
        for (model, variant) in chain {
            let cfg = app.config.as_ref().clone();
            if !cfg.model_available(&model.provider_id, &model.model_id) {
                eprintln!("ocmini: title model {model} is unavailable, trying the next");
                continue;
            }
            match request(&app, &sid, &cfg, &model, variant.as_deref(), &prompt).await {
                Ok(reply) => {
                    generated = sessions::title_from_reply(&reply);
                    if generated.is_some() {
                        break;
                    }
                    eprintln!("ocmini: title model {model} returned no usable title");
                }
                Err(error) => eprintln!("ocmini: title request to {model} failed: {error}"),
            }
        }
        // The deterministic title is the safety net: a dead side request
        // cannot leave "tui session" in the resume list.
        apply(
            &app,
            match generated {
                Some(title) => sessions::set_title(&app.store, &sid, &title),
                None => sessions::auto_title(&app.store, &sid, &parts),
            },
            &sid,
        );
    });
}

/// One model-written title in flight per session in this process.
struct TitleClaim(String);
impl TitleClaim {
    fn active() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
        static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        ACTIVE.get_or_init(Default::default)
    }
    fn take(sid: &str) -> Option<Self> {
        Self::active()
            .lock()
            .unwrap()
            .insert(sid.to_owned())
            .then(|| Self(sid.to_owned()))
    }
}
impl Drop for TitleClaim {
    fn drop(&mut self) {
        Self::active().lock().unwrap().remove(&self.0);
    }
}

fn apply(app: &App, result: Result<Option<Session>, crate::types::OperationError>, sid: &str) {
    if let Ok(Some(session)) = result {
        app.hooks.emit(
            event::Session::Title {
                session_id: sid,
                state: event::Title::Done {
                    title: &session.title,
                },
            },
            &app.session_context(sid, json!({})),
        );
        if app.v2.enabled(sid) {
            app.v2.emit(
                sid,
                "session.renamed",
                json!({"sessionID":sid,"title":session.title}),
                true,
            );
        }
        app.hooks.emit(
            event::Session::Updated { info: &session },
            &app.session_context(sid, json!({})),
        );
    }
}

/// A tool-free title request uses only the title model's own configured variant.
async fn request(
    app: &App,
    sid: &str,
    cfg: &Config,
    model: &ModelRef,
    variant: Option<&str>,
    prompt: &str,
) -> Result<String, String> {
    let adapter = provider::build(
        &model.provider_id,
        cfg.provider(&model.provider_id),
        &app.auth,
    );
    let context = app.session_context(
        sid,
        json!({
            "requestID":hex_id("req_"),
            "requestKind":"title",
            "turnKind":"primary",
            "attempt":1,
            "model":{"providerID":model.provider_id,"modelID":model.model_id}
        }),
    );
    let mut chat = ChatRequest {
        model: model.model_id.clone(),
        variant: variant.map(str::to_owned),
        system: TITLE_PROMPT.into(),
        messages: vec![json!({"role": "user", "content": prompt})],
        session_id: Some(sid.into()),
        ..Default::default()
    };
    provider::prepare_hooks(app, &context, &mut chat, None).await?;
    let cancel = CancellationToken::new();
    let completion = provider::request_text(app, adapter.as_ref(), &context, &chat, &cancel)
        .await
        .map_err(|e| e.message)?;
    crate::usage_db::record(
        app,
        cfg,
        model,
        sid,
        context["requestID"].as_str().unwrap(),
        &completion.usage,
        crate::types::now_ms(),
    )?;
    provider::complete_text(app, &context, completion.text, None)
        .await
        .map_err(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(title_model: &str, small_model: &str) -> Config {
        serde_json::from_value(json!({"title_model": title_model, "small_model": small_model}))
            .unwrap()
    }

    #[test]
    fn unset_title_model_means_deterministic_titles() {
        let session = ModelRef::parse("anthropic/opus").unwrap();
        assert!(chain(&cfg("", ""), &session).is_empty());
    }

    #[test]
    fn small_model_inline_variant_is_used_for_title_requests() {
        let session = ModelRef::parse("other/model").unwrap();
        assert_eq!(
            chain(&cfg("small", "anthropic/haiku#low"), &session)[0],
            (
                ModelRef::parse("anthropic/haiku").unwrap(),
                Some("low".into())
            )
        );
    }

    #[test]
    fn chain_orders_title_small_and_session_models() {
        let session = ModelRef::parse("anthropic/opus").unwrap();
        assert_eq!(
            chain(&cfg("openai/gpt-mini", "anthropic/haiku"), &session),
            [
                (ModelRef::parse("openai/gpt-mini").unwrap(), None),
                (ModelRef::parse("anthropic/haiku").unwrap(), None),
                (session.clone(), None)
            ]
        );
        // "small" starts at the small model; duplicates appear once, and the
        // session model is always the last stop.
        assert_eq!(
            chain(&cfg("small", "anthropic/haiku"), &session),
            [
                (ModelRef::parse("anthropic/haiku").unwrap(), None),
                (session.clone(), None)
            ]
        );
        assert_eq!(
            chain(&cfg("anthropic/opus", ""), &session),
            [(session.clone(), None)]
        );
        // A malformed model name falls through to the rest of the chain.
        assert_eq!(
            chain(&cfg("broken", "anthropic/haiku"), &session),
            [
                (ModelRef::parse("anthropic/haiku").unwrap(), None),
                (session.clone(), None)
            ]
        );
    }
}
