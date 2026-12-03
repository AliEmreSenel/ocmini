//! Session ownership and the binary's tool handler for the sandbox transport.
use crate::{
    config::Config,
    types::{OperationError, Session},
};
use ocmini_sandbox::config::{Overrides, Policy, SessionRule, Settings};
#[cfg(target_os = "linux")]
use ocmini_sandbox::wire::{self, Control};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
#[derive(Clone)]
struct Entry {
    parent: Option<String>,
    settings: Arc<Value>,
    policy: Option<Policy>,
    runner: Option<Arc<Runner>>,
    /// Identifies `runner`, so a file handle can tell whether the runner that
    /// created it is still the one serving the session.
    generation: u64,
    /// Which registration owns cleanup until a fork commits.
    pending_fork: Option<u64>,
    /// Cancelled when the session's execution environment changes. A
    /// snapshot holding it uncancelled still describes the current entry.
    host: CancellationToken,
    /// Tokens of the calls the host is running for the session outside any
    /// runner, by key; see [`Registry::bind_host`].
    calls: HashMap<u64, CancellationToken>,
}
impl Entry {
    fn require_created(&self) -> Result<(), OperationError> {
        if self.pending_fork.is_some() {
            return Err(OperationError::busy("Session is being created"));
        }
        Ok(())
    }
    /// Cancels the host work of the environment being replaced, and every
    /// snapshot of it, so work started from a stale snapshot stops too.
    fn end_host_work(&mut self) {
        self.host.cancel();
        for (_, call) in self.calls.drain() {
            call.cancel();
        }
    }
}
/// Each started runner gets a new generation.
fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
/// A host call bound by [`Registry::bind_host`]; dropping it unbinds the call.
pub struct HostCall {
    registry: std::sync::Weak<Registry>,
    id: String,
    key: u64,
}
impl Drop for HostCall {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            if let Some(entry) = registry.entries.lock().unwrap().get_mut(&self.id) {
                entry.calls.remove(&self.key);
            }
        }
    }
}
/// A session's execution environment at one moment; see [`Registry::environment`].
pub struct Environment {
    sandboxed: bool,
    runner: Option<(Arc<Runner>, u64)>,
    /// Cancelled when the environment changes, ending host work started in it.
    pub host: Option<CancellationToken>,
}
impl Environment {
    /// The generation of this snapshot's runner, if it has one.
    pub fn runner_generation(&self) -> Option<u64> {
        self.runner.as_ref().map(|(_, generation)| *generation)
    }
    /// The runner generation when the session is sandboxed: 0 if its runner
    /// has not started. `None` when tools run on the host.
    pub fn generation(&self) -> Option<u64> {
        self.sandboxed.then(|| {
            self.runner
                .as_ref()
                .map_or(0, |(_, generation)| *generation)
        })
    }
    /// Sends a request to this snapshot's runner. A runner replaced since the
    /// snapshot was taken fails the request instead of a newer one serving it.
    pub async fn request(
        &self,
        id: &str,
        method: &str,
        mut args: Value,
        cancel: CancellationToken,
        lease: Option<Box<dyn Send>>,
        directory: Option<&str>,
    ) -> Result<Value, OperationError> {
        let (runner, _) = self.runner.as_ref().ok_or("Runner is unavailable")?;
        if let Some(object) = args.as_object_mut() {
            object.insert("_ocmini_session".into(), id.into());
        }
        runner
            .request(method, args, cancel, lease, directory.map(str::to_owned))
            .await
    }
}
pub struct Registry {
    entries: Mutex<HashMap<String, Entry>>,
    /// Serializes settings changes so each merges against the saved row.
    updates: Mutex<()>,
    folder: PathBuf,
    overrides: Overrides,
    preset: Option<String>,
}
impl Registry {
    pub fn new(config: &Config) -> Result<Self, OperationError> {
        Self::new_with_overrides(config, Overrides::default())
    }

    pub fn new_with_overrides(
        config: &Config,
        overrides: Overrides,
    ) -> Result<Self, OperationError> {
        let folder = PathBuf::from(crate::config::config_home()).join("opencode/sandbox/presets");
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        ocmini_sandbox::config::initialize(&folder)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        let registry = Self {
            entries: Default::default(),
            updates: Default::default(),
            folder,
            overrides,
            preset: std::env::var("OCMINI_SANDBOX_PRESET")
                .ok()
                .filter(|value| !value.is_empty()),
        };
        config
            .sandbox_preset()
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        // Both defaults and explicit CLI additions need the thread's saved
        // settings before selection. Validate the library now, then validate
        // the effective policy when the selected session is known.
        let context = ocmini_sandbox::config::PathContext::current(&cwd)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        ocmini_sandbox::config::validate_folder(&registry.folder, &context)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        Ok(registry)
    }
    /// A server's process-wide CLI policy must also work for new sessions.
    pub fn validate_cli_defaults(&self, config: &Config) -> Result<(), OperationError> {
        if self.preset.is_some() || !self.overrides.is_empty() {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            self.settings(config, &cwd, None, &self.overrides)?;
        }
        Ok(())
    }
    fn settings(
        &self,
        config: &Config,
        directory: &std::path::Path,
        saved: Option<&Value>,
        overrides: &Overrides,
    ) -> Result<(Arc<Value>, Option<Policy>), OperationError> {
        let configured = config
            .sandbox_preset()
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        let saved: Option<Settings> = saved
            .filter(|saved| {
                self.preset
                    .as_deref()
                    .is_none_or(|name| saved["preset"].as_str() == Some(name))
            })
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| {
                OperationError::sandbox_refused(ocmini_sandbox::refusal(format!(
                    "Invalid saved sandbox settings: {e}"
                )))
            })?;
        let context = ocmini_sandbox::config::PathContext::current(directory)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        let (settings, policy) = match saved {
            Some(mut saved) => {
                let policy = saved
                    .apply(&context, overrides)
                    .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
                (saved, policy)
            }
            _ => ocmini_sandbox::config::load_settings(
                &self.folder,
                self.preset.as_deref().unwrap_or(configured),
                &context,
                overrides,
            )
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?,
        };
        launchable(&policy)?;
        let saved = serde_json::to_value(settings)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e.to_string())))?;
        Ok((Arc::new(saved), policy))
    }
    /// Preset files available for selection, by name.
    pub fn presets(&self) -> Result<Vec<String>, String> {
        let mut names = Vec::new();
        let entries = std::fs::read_dir(&self.folder)
            .map_err(|e| format!("{}: {e}", self.folder.display()))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(name.to_owned());
                }
            }
        }
        names.sort();
        Ok(names)
    }
    /// Where preset files live.
    pub fn folder(&self) -> &std::path::Path {
        &self.folder
    }
    /// A process-wide `--sandbox-preset` that every session must use.
    pub fn forced(&self) -> Option<&str> {
        self.preset.as_deref()
    }
    /// The preset a session without saved settings starts with.
    pub fn default_preset<'a>(&'a self, config: &'a Config) -> Result<&'a str, String> {
        match self.preset.as_deref() {
            Some(preset) => Ok(preset),
            None => config.sandbox_preset(),
        }
    }
    /// Saved settings for a root session in `directory` using `preset`,
    /// validated (including process overrides and the kernel probe) as a
    /// launch would. Saving them before the first turn avoids starting a jail
    /// under the default policy only to replace it.
    pub fn settings_for(&self, directory: &str, preset: &str) -> Result<Value, OperationError> {
        if let Some(forced) = self.preset.as_deref().filter(|forced| *forced != preset) {
            return Err(OperationError::invalid(format!(
                "This server was started with --sandbox-preset {forced}"
            )));
        }
        let context = ocmini_sandbox::config::PathContext::current(std::path::Path::new(directory))
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        let (settings, _) = ocmini_sandbox::config::load_settings(
            &self.folder,
            preset,
            &context,
            &Overrides::default(),
        )
        .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e)))?;
        let saved = serde_json::to_value(&settings)
            .map_err(|e| OperationError::sandbox_refused(ocmini_sandbox::refusal(e.to_string())))?;
        let policy = settings
            .clone()
            .apply(&context, &self.overrides)
            .map_err(refused)?;
        launchable(&policy)?;
        Ok(saved)
    }
    /// The settings a root session launches with: its saved settings, or the
    /// default preset's for a session that has not run yet.
    fn current(&self, session: &Session) -> Result<Settings, OperationError> {
        let saved = session.sandbox.as_ref().filter(|saved| {
            self.preset
                .as_deref()
                .is_none_or(|name| saved["preset"].as_str() == Some(name))
        });
        if let Some(saved) = saved {
            return serde_json::from_value(saved.clone())
                .map_err(|e| refused(format!("Invalid saved sandbox settings: {e}")));
        }
        let config = Config::load_for(&session.directory).map_err(OperationError::invalid)?;
        let preset = self.default_preset(&config).map_err(refused)?;
        self.preset_settings(&session.directory, preset)
    }
    fn preset_settings(&self, directory: &str, preset: &str) -> Result<Settings, OperationError> {
        if let Some(forced) = self.preset.as_deref().filter(|forced| *forced != preset) {
            return Err(OperationError::invalid(format!(
                "This server was started with --sandbox-preset {forced}"
            )));
        }
        let context = ocmini_sandbox::config::PathContext::current(std::path::Path::new(directory))
            .map_err(refused)?;
        ocmini_sandbox::config::load_settings(&self.folder, preset, &context, &Overrides::default())
            .map(|(settings, _)| settings)
            .map_err(refused)
    }
    /// The saved settings a root session launches with now.
    pub fn effective(&self, session: &Session) -> Result<Value, OperationError> {
        serde_json::to_value(self.current(session)?).map_err(|e| refused(e.to_string()))
    }
    /// Changes a root session's preset, its switchable rules, or both. A new
    /// preset keeps the session's rules unless `rules` replaces them.
    pub fn update(
        &self,
        session: &Session,
        preset: Option<&str>,
        rules: Option<Value>,
        app: &crate::engine::App,
    ) -> Result<Value, OperationError> {
        let rules = rules
            .map(|rules| {
                serde_json::from_value::<Vec<SessionRule>>(rules)
                    .map_err(|e| OperationError::invalid(format!("Invalid sandbox rules: {e}")))
            })
            .transpose()?;
        // A preset-only and a rules-only change must not each replace the
        // other's field from an older snapshot. Each change merges against
        // the saved row and saves only if that row is still current; another
        // process's change in between means merging again.
        let _update = self.updates.lock().unwrap();
        for _ in 0..8 {
            let session = &app
                .store
                .get_session(&session.id)?
                .ok_or_else(|| OperationError::not_found("Session not found"))?;
            let mut settings = match preset {
                Some(preset) => {
                    let mut settings = self.preset_settings(&session.directory, preset)?;
                    // Selecting a preset also recovers from unreadable saved settings.
                    settings.rules = self.current(session).map(|s| s.rules).unwrap_or_default();
                    settings
                }
                None => self.current(session)?,
            };
            if let Some(rules) = &rules {
                settings.rules = rules.clone();
            }
            if let Some(saved) = self.replace(session, settings, app)? {
                return Ok(saved);
            }
        }
        Err(OperationError::busy(
            "The sandbox settings kept changing; try again",
        ))
    }
    /// Saves a root session's new settings after checking them as a launch
    /// would, and moves its tree onto them at once. Runners under the old
    /// policy stop with their background jobs; a busy session gets a new
    /// runner immediately, an idle one when its next turn starts. A command
    /// running at that moment fails rather than finishing under old grants.
    /// `None` means the saved settings no longer match `session`.
    fn replace(
        &self,
        session: &Session,
        mut settings: Settings,
        app: &crate::engine::App,
    ) -> Result<Option<Value>, OperationError> {
        if session.parent_id.is_some() {
            return Err(OperationError::invalid(
                "A subagent session uses its parent's sandbox",
            ));
        }
        let rejected =
            |e: String| OperationError::invalid(format!("The sandbox change was not saved: {e}"));
        let context =
            ocmini_sandbox::config::PathContext::current(std::path::Path::new(&session.directory))
                .map_err(rejected)?;
        let policy = settings
            .apply(&context, &self.overrides)
            .map_err(rejected)?;
        launchable(&policy).map_err(|e| rejected(e.message))?;
        if let Some(policy) = &policy {
            policy.check_paths().map_err(rejected)?;
        }
        let saved = Arc::new(serde_json::to_value(&settings).map_err(|e| refused(e.to_string()))?);
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(&session.id) {
            entry.require_created()?;
        }
        // Compare and set within the write transaction.
        let (mut found, mut current_row) = (false, true);
        app.store.mutate_session(&session.id, |current| {
            found = true;
            if current.sandbox != session.sandbox || current.directory != session.directory {
                current_row = false;
                return Ok(false);
            }
            if current.sandbox.as_ref() == Some(saved.as_ref()) {
                return Ok(false);
            }
            current.sandbox = Some((*saved).clone());
            Ok(true)
        })?;
        if !found {
            return Err(OperationError::not_found("Session not found"));
        }
        if !current_row {
            return Ok(None);
        }
        let tree = tree(&entries, &session.id);
        let mut moved = Vec::new();
        let mut stopped = Vec::new();
        for id in &tree {
            let entry = entries.get_mut(id).expect("tree entry");
            if entry.settings == saved {
                continue;
            }
            entry.settings = saved.clone();
            entry.policy = policy.clone();
            stopped.extend(entry.runner.take());
            // A command the host is running for the session, outside any
            // runner, must not keep its old grants either. Its call is
            // cancelled here, before the sweep below, so a job it registers
            // after the sweep sees the cancellation and stops itself.
            entry.end_host_work();
            entry.host = CancellationToken::new();
            // Jobs started without a sandbox must not outlive a new one, and
            // file changes prepared for the old environment cannot commit in
            // the new one; their path reservations end here.
            crate::tools::cancel_background_jobs(id);
            app.effects.end(id);
            moved.push(id.clone());
        }
        let mut restart = || -> Result<(), OperationError> {
            let Some(policy) = &policy else {
                return Ok(());
            };
            for id in &moved {
                if !app.store.is_busy(id)? {
                    continue;
                }
                let Some(current) = app.store.get_session(id)? else {
                    continue;
                };
                let runner = Runner::start(&current, policy.clone()).map_err(|e| {
                    OperationError::sandbox_refused(format!(
                        "The sandbox settings were saved, but its runner did not restart: {}",
                        e.message
                    ))
                })?;
                let entry = entries.get_mut(id).expect("tree entry");
                entry.runner = Some(runner);
                entry.generation = next_generation();
            }
            Ok(())
        };
        let restarted = restart();
        drop(entries);
        // New runners serve the tree from here on. Stopping an old one waits
        // for it to end its jobs; tool dispatch in other sessions must not
        // wait behind it.
        for runner in stopped {
            runner.stop("Sandbox settings changed");
        }
        restarted?;
        Ok(Some((*saved).clone()))
    }
    /// Background jobs still running in a root session tree's runners. A
    /// sandbox change stops them.
    pub async fn running_jobs(&self, root: &str) -> usize {
        let ids = {
            let entries = self.entries.lock().unwrap();
            tree(&entries, root)
                .into_iter()
                .filter(|id| entries[id].runner.is_some())
                .collect::<Vec<_>>()
        };
        let mut count = 0;
        for id in ids {
            if let Ok(value) = self
                .request(
                    &id,
                    "running_jobs",
                    serde_json::json!({}),
                    CancellationToken::new(),
                )
                .await
            {
                count += value.as_u64().unwrap_or(0) as usize;
            }
        }
        count
    }
    pub fn start(&self, session: &Session, app: &crate::engine::App) -> Result<(), OperationError> {
        let mut entries = self.entries.lock().unwrap();
        // A caller can have loaded the session before a delete removed its
        // runner. Check that snapshot before creating a new registry entry.
        let current;
        let session = if entries.contains_key(&session.id) {
            session
        } else {
            current = app
                .store
                .get_session(&session.id)?
                .filter(|s| s.slug == session.slug && s.time.created == session.time.created)
                .ok_or_else(|| OperationError::not_found("Session not found"))?;
            if current.directory != session.directory {
                return Err(OperationError::busy("Session directory changed; retry"));
            }
            &current
        };
        self.start_inner(&mut entries, session, app, true)
            .map(|_| ())
    }
    pub fn create_session(
        &self,
        session: &mut Session,
        app: &crate::engine::App,
    ) -> Result<(), OperationError> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(&session.id) {
            entry.require_created()?;
        }
        let existing = entries.contains_key(&session.id);
        session.sandbox = Some((*self.start_inner(&mut entries, session, app, false)?).clone());
        let result = app.store.create_session(session);
        // Keep preparation and insertion together in this registry. If the
        // insert is refused, another attempt for the same ID must be able to
        // prepare its own runner. An existing session still owns its entry.
        let discarded = if result.is_err() && !existing {
            entries.remove(&session.id)
        } else {
            None
        };
        drop(entries);
        if let Some(runner) = discarded.and_then(|entry| entry.runner) {
            runner.stop("Session creation failed");
        }
        result
    }
    /// Start a fork's fresh root runner before publishing the session. The
    /// registry entry is ready when the database commits, with the registry
    /// unlocked while the transcript is copied.
    pub(crate) fn save_fork(
        &self,
        mut session: Session,
        app: &crate::engine::App,
        save: impl FnOnce(Session) -> Result<Session, OperationError>,
    ) -> Result<Session, OperationError> {
        struct Registration<'a> {
            registry: &'a Registry,
            id: String,
            generation: u64,
            committed: bool,
        }
        impl Drop for Registration<'_> {
            fn drop(&mut self) {
                let mut entries = self.registry.entries.lock().unwrap();
                let Some(entry) = entries
                    .get_mut(&self.id)
                    .filter(|entry| entry.pending_fork == Some(self.generation))
                else {
                    return;
                };
                if self.committed {
                    entry.pending_fork = None;
                    return;
                }
                let discarded = entries.remove(&self.id);
                drop(entries);
                if let Some(mut entry) = discarded {
                    entry.end_host_work();
                    if let Some(runner) = entry.runner {
                        runner.stop("Fork creation failed");
                    }
                }
            }
        }
        let mut registration = {
            let mut entries = self.entries.lock().unwrap();
            if entries.contains_key(&session.id) || app.store.get_session(&session.id)?.is_some() {
                return Err(OperationError::busy("Session ID is already in use"));
            }
            session.sandbox =
                Some((*self.start_inner(&mut entries, &session, app, false)?).clone());
            let entry = entries.get_mut(&session.id).expect("new fork entry");
            entry.pending_fork = Some(entry.generation);
            Registration {
                registry: self,
                id: session.id.clone(),
                generation: entry.generation,
                committed: false,
            }
        };
        let result = save(session);
        registration.committed = result.is_ok();
        result
    }
    fn verify_saved(
        entries: &HashMap<String, Entry>,
        id: &str,
        session: Option<&Session>,
        app: &crate::engine::App,
    ) -> Result<(), OperationError> {
        let mut root_id = id;
        let mut root = entries.get(root_id).ok_or("Sandbox entry is unavailable")?;
        loop {
            root.require_created()?;
            let Some(parent) = &root.parent else {
                break;
            };
            root_id = parent;
            root = entries
                .get(root_id)
                .ok_or("Sandbox ancestor is unavailable")?;
        }
        // The caller already loaded a root session. Descendants check the
        // authoritative root record rather than their older copied snapshot.
        if session
            .is_some_and(|s| s.id == root_id && s.sandbox.as_ref() == Some(root.settings.as_ref()))
        {
            return Ok(());
        }
        let current = app.store.get_session(root_id)?;
        if current.as_ref().and_then(|s| s.sandbox.as_ref()) != Some(root.settings.as_ref()) {
            return Err(OperationError::sandbox_refused(ocmini_sandbox::refusal(
                "Saved sandbox settings changed; restart ocmini before resuming this session",
            )));
        }
        Ok(())
    }
    fn start_inner(
        &self,
        entries: &mut HashMap<String, Entry>,
        session: &Session,
        app: &crate::engine::App,
        persist: bool,
    ) -> Result<Arc<Value>, OperationError> {
        if entries.contains_key(&session.id) {
            Self::verify_saved(entries, &session.id, Some(session), app)?;
            let entry = entries.get_mut(&session.id).unwrap();
            // An ancestor can have a frozen policy without having run yet.
            // Failed runners remain present and are never respawned.
            if entry.runner.is_none() {
                if let Some(policy) = &entry.policy {
                    entry.runner = Some(Runner::start(session, policy.clone())?);
                    entry.generation = next_generation();
                }
            }
            return Ok(entry.settings.clone());
        }
        let mut ancestors = Vec::new();
        let mut next = session.parent_id.clone();
        let mut seen = HashSet::new();
        let inherited = loop {
            let Some(parent) = next else {
                break None;
            };
            if let Some(entry) = entries.get(&parent) {
                Self::verify_saved(entries, &parent, None, app)?;
                break Some((entry.settings.clone(), entry.policy.clone()));
            }
            if parent == session.id || !seen.insert(parent.clone()) {
                return Err(OperationError::invalid("Session ancestry contains a cycle"));
            }
            let ancestor = app
                .store
                .get_session(&parent)?
                .ok_or_else(|| OperationError::not_found("Parent session not found"))?;
            next = ancestor.parent_id.clone();
            ancestors.push(ancestor);
        };
        let (settings, policy) = match inherited {
            Some(inherited) => inherited,
            None => {
                let root = ancestors.last().unwrap_or(session);
                let config = if root.directory == session.directory {
                    None
                } else {
                    Some(Config::load_for(&root.directory).map_err(OperationError::invalid)?)
                };
                self.settings(
                    config.as_ref().unwrap_or(&app.config),
                    std::path::Path::new(&root.directory),
                    root.sandbox.as_ref(),
                    &self.overrides,
                )?
            }
        };
        let runner = match &policy {
            Some(policy) => Some(Runner::start(session, policy.clone())?),
            None => None,
        };
        let save = || -> Result<(), OperationError> {
            for saved in ancestors.iter().chain(persist.then_some(session)) {
                if saved.sandbox.as_ref() != Some(settings.as_ref()) {
                    if saved.sandbox.is_some() && app.store.is_busy(&saved.id)? {
                        return Err(OperationError::busy(
                            "Cannot change sandbox settings while the session tree is busy",
                        ));
                    }
                    app.store.mutate_session(&saved.id, |current| {
                        if current.sandbox.as_ref() == Some(settings.as_ref()) {
                            return Ok(false);
                        }
                        current.sandbox = Some((*settings).clone());
                        Ok(true)
                    })?;
                }
            }
            Ok(())
        };
        if let Err(error) = save() {
            if let Some(runner) = &runner {
                runner.fail("Cannot save sandbox settings");
            }
            return Err(error);
        }
        // Restore ancestry before starting a child, without spawning unused
        // parent runners or letting later preset edits split the tree's policy.
        for ancestor in ancestors.iter().rev() {
            entries.insert(
                ancestor.id.clone(),
                Entry {
                    parent: ancestor.parent_id.clone(),
                    settings: settings.clone(),
                    policy: policy.clone(),
                    runner: None,
                    generation: 0,
                    pending_fork: None,
                    host: CancellationToken::new(),
                    calls: HashMap::new(),
                },
            );
        }
        entries.insert(
            session.id.clone(),
            Entry {
                parent: session.parent_id.clone(),
                settings: settings.clone(),
                policy,
                runner,
                generation: next_generation(),
                pending_fork: None,
                host: CancellationToken::new(),
                calls: HashMap::new(),
            },
        );
        Ok(settings)
    }
    /// How the session's tools run right now, read in one step: work bound to
    /// this snapshot goes to its runner, or stops with its host token, even
    /// if the sandbox changes while the work waits.
    pub fn environment(&self, id: &str) -> Environment {
        match self.entries.lock().unwrap().get(id) {
            // Until the fork commits, dispatch finds no runner and cannot
            // fall back to running work on the host.
            Some(entry) if entry.pending_fork.is_some() => Environment {
                sandboxed: true,
                runner: None,
                host: None,
            },
            Some(entry) => Environment {
                sandboxed: entry.policy.is_some(),
                runner: entry
                    .runner
                    .clone()
                    .map(|runner| (runner, entry.generation)),
                host: Some(entry.host.clone()),
            },
            None => Environment {
                sandboxed: false,
                runner: None,
                host: None,
            },
        }
    }
    /// Ties a host call's `cancel` to the environment `host` was read from:
    /// it is cancelled now if that environment has already changed, otherwise
    /// in the same step as the change, before the session's background jobs
    /// are swept. The tie ends when the returned guard drops.
    pub fn bind_host(
        self: &Arc<Self>,
        id: &str,
        host: &CancellationToken,
        cancel: &CancellationToken,
    ) -> HostCall {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let key = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut entries = self.entries.lock().unwrap();
        // A change replaces and cancels the entry's token under this lock,
        // so an uncancelled `host` is still the entry's own.
        match entries.get_mut(id) {
            Some(entry) if entry.pending_fork.is_none() && !host.is_cancelled() => {
                entry.calls.insert(key, cancel.clone());
            }
            _ => cancel.cancel(),
        }
        HostCall {
            registry: Arc::downgrade(self),
            id: id.to_owned(),
            key,
        }
    }
    pub fn enabled(&self, id: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|e| e.policy.is_some())
    }
    pub async fn request(
        &self,
        id: &str,
        method: &str,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<Value, OperationError> {
        self.request_retained(id, method, args, cancel, None, None)
            .await
    }
    pub async fn request_retained(
        &self,
        id: &str,
        method: &str,
        args: Value,
        cancel: CancellationToken,
        lease: Option<Box<dyn Send>>,
        directory: Option<&str>,
    ) -> Result<Value, OperationError> {
        self.environment(id)
            .request(id, method, args, cancel, lease, directory)
            .await
    }
    pub fn stop_jobs(&self, id: &str) {
        let entries = self.entries.lock().unwrap();
        for id in descendants(&entries, id) {
            let Some(runner) = entries
                .get(&id)
                .filter(|entry| entry.pending_fork.is_none())
                .and_then(|entry| entry.runner.clone())
            else {
                continue;
            };
            // A sandbox update may replace this runner before the stop runs.
            tokio::spawn(async move {
                let _ = runner
                    .request(
                        "stop_jobs",
                        serde_json::json!({"_ocmini_session":id}),
                        CancellationToken::new(),
                        None,
                        None,
                    )
                    .await;
            });
        }
    }
    pub fn end(&self, id: &str) {
        let mut entries = self.entries.lock().unwrap();
        for id in descendants(&entries, id) {
            if let Some(mut entry) = entries.remove(&id) {
                entry.end_host_work();
                if let Some(runner) = entry.runner {
                    runner.stop("Session ended");
                }
            }
        }
    }
}
/// One description per rule in a saved `rules` list.
pub fn describe(rules: &Value) -> Vec<String> {
    rules
        .as_array()
        .into_iter()
        .flatten()
        .map(
            |rule| match serde_json::from_value::<SessionRule>(rule.clone()) {
                Ok(rule) => rule.describe(),
                Err(error) => format!("Unreadable rule: {error}"),
            },
        )
        .collect()
}
fn refused(error: impl std::fmt::Display) -> OperationError {
    OperationError::sandbox_refused(ocmini_sandbox::refusal(error))
}
/// Whether this host can run `policy`, as a launch checks it.
fn launchable(policy: &Option<Policy>) -> Result<(), OperationError> {
    #[cfg(not(target_os = "linux"))]
    if policy.is_some() {
        return Err(refused("sandbox requires Linux"));
    }
    #[cfg(target_os = "linux")]
    if let Some(policy) = policy {
        ocmini_sandbox::jail::probe(policy).map_err(refused)?;
    }
    Ok(())
}
/// `id` and every entry below it, parents first.
fn descendants(entries: &HashMap<String, Entry>, id: &str) -> Vec<String> {
    let mut ids = vec![id.to_owned()];
    let mut at = 0;
    while at < ids.len() {
        let children: Vec<_> = entries
            .iter()
            .filter(|(_, e)| e.parent.as_deref() == Some(ids[at].as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        ids.extend(children);
        at += 1;
    }
    ids
}
/// The entries of a root's tree in this process; empty when it has not run.
fn tree(entries: &HashMap<String, Entry>, root: &str) -> Vec<String> {
    if entries.contains_key(root) {
        descendants(entries, root)
    } else {
        Vec::new()
    }
}
impl Drop for Registry {
    fn drop(&mut self) {
        for entry in self.entries.get_mut().unwrap().values() {
            if let Some(runner) = &entry.runner {
                runner.fail("Runtime ended");
            }
        }
    }
}
#[cfg(target_os = "linux")]
struct Pending {
    tx: tokio::sync::oneshot::Sender<Result<Value, OperationError>>,
    _lease: Option<Box<dyn Send>>,
}
#[cfg(target_os = "linux")]
struct Runner {
    #[cfg(target_os = "linux")]
    child: Mutex<Option<ocmini_sandbox::jail::Child>>,
    writer: Arc<tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>>,
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    failure: Mutex<Option<String>>,
    cancel: CancellationToken,
    spill: wire::Spill,
}
#[cfg(target_os = "linux")]
struct PendingGuard {
    runner: Arc<Runner>,
    id: u64,
    complete: bool,
}
#[cfg(target_os = "linux")]
impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.complete {
            let state = self.runner.clone();
            let id = self.id;
            tokio::spawn(async move {
                let mut writer = state.writer.lock().await;
                if let Err(e) = wire::write_control(&mut *writer, &Control::Cancel { id }).await {
                    state.fail(&format!("Runner failed: {e}"));
                }
            });
        }
    }
}

#[cfg(target_os = "linux")]
impl Runner {
    #[cfg(target_os = "linux")]
    fn start(session: &Session, policy: Policy) -> Result<Arc<Self>, OperationError> {
        // v2 accepts caller-supplied IDs. They must not become path traversal
        // when selecting the session's private scratch and spill directories.
        if session.id.is_empty()
            || session.id.contains(['/', '\\', '\0'])
            || !matches!(
                std::path::Path::new(&session.id).components().next(),
                Some(std::path::Component::Normal(_))
            )
        {
            return Err(OperationError::sandbox_refused(ocmini_sandbox::refusal(
                "session ID must be a single path component",
            )));
        }
        let data = PathBuf::from(crate::config::data_home()).join("ocmini");
        let spill = data.join("tool-output").join(&session.id);
        let scratch = data.join("sandbox").join(&session.id);
        std::fs::create_dir_all(&spill).map_err(|e| e.to_string())?;
        let wire_spill = wire::Spill::new(spill.clone()).map_err(|e| e.to_string())?;
        let child = ocmini_sandbox::jail::spawn(ocmini_sandbox::jail::RuntimeSpec {
            policy: policy.clone(),
            scratch,
            spill: spill.clone(),
            directory: session.directory.clone().into(),
        })
        .map_err(OperationError::sandbox_refused)?;
        let socket = child.control.try_clone().map_err(|e| e.to_string())?;
        socket.set_nonblocking(true).map_err(|e| e.to_string())?;
        let socket = tokio::net::UnixStream::from_std(socket).map_err(|e| e.to_string())?;
        let (mut reader, writer) = socket.into_split();
        let packets = child
            .packets
            .as_ref()
            .map(|s| s.try_clone())
            .transpose()
            .map_err(|e| e.to_string())?;
        let host_pid = child.pid;
        let runner = Arc::new(Self {
            child: Mutex::new(Some(child)),
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            pending: Default::default(),
            next: AtomicU64::new(1),
            failure: Default::default(),
            cancel: CancellationToken::new(),
            spill: wire_spill,
        });
        let state = runner.clone();
        tokio::spawn(async move {
            loop {
                let result = tokio::select! {r=wire::read_control(&mut reader)=>r,_=state.cancel.cancelled()=>break};
                match result {
                    Ok(Control::Result { id, value }) => {
                        let result = state
                            .spill
                            .unpack_async(value)
                            .await
                            .map_err(|e| OperationError::from(e.to_string()));
                        let pending = state.pending.lock().unwrap().remove(&id);
                        if let Some(pending) = pending {
                            if let Err(Ok(value)) = pending.tx.send(result) {
                                if let Some(handle) = value["handle"].as_u64() {
                                    let state = state.clone();
                                    tokio::spawn(async move {
                                        let _ = state
                                            .request(
                                                "discard",
                                                serde_json::json!({"handle":handle}),
                                                CancellationToken::new(),
                                                None,
                                                None,
                                            )
                                            .await;
                                    });
                                }
                            }
                        }
                    }
                    Ok(Control::Error { id, message }) => {
                        let message =
                            match state.spill.unpack_async(message).await.and_then(|value| {
                                serde_json::from_value::<String>(value)
                                    .map_err(std::io::Error::other)
                            }) {
                                Ok(message) => message,
                                Err(error) => {
                                    state.fail(&format!("Invalid runner error: {error}"));
                                    break;
                                }
                            };
                        if let Some(pending) = state.pending.lock().unwrap().remove(&id) {
                            let _ = pending.tx.send(Err(message.into()));
                        }
                    }
                    Ok(_) => {
                        state.fail("Invalid runner response");
                        break;
                    }
                    Err(e) => {
                        state.fail(&format!("Runner failed: {e}"));
                        break;
                    }
                }
            }
        });
        if let Some(packets) = packets {
            let state = runner.clone();
            tokio::spawn(async move {
                use futures::FutureExt;
                let result = std::panic::AssertUnwindSafe(ocmini_sandbox::broker::run(
                    packets,
                    host_pid,
                    policy,
                    state.cancel.clone(),
                ))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("network broker stopped")));
                if let Err(e) = result {
                    state.fail(&format!("Network broker failed: {e}"));
                }
            });
        }
        Ok(runner)
    }
    #[cfg(not(target_os = "linux"))]
    fn start(_session: &Session, _policy: Policy) -> Result<Arc<Self>, OperationError> {
        Err(OperationError::sandbox_refused(ocmini_sandbox::refusal(
            "sandbox requires Linux",
        )))
    }
    /// Ends a runner on purpose: it stops its background jobs first, then
    /// pending requests fail with `message`.
    fn stop(&self, message: &str) {
        let child = self.child.lock().unwrap().take();
        if let Some(child) = child {
            child.terminate(std::time::Duration::from_secs(1));
        }
        self.fail(message);
    }
    fn fail(&self, message: &str) {
        let mut failure = self.failure.lock().unwrap();
        if failure.is_some() {
            return;
        }
        *failure = Some(message.into());
        self.cancel.cancel();
        // File transaction leases outlive callers and release only after the
        // runner's work is terminal, including cancellation and runner death.
        drop(self.child.lock().unwrap().take());
        for (_, pending) in self.pending.lock().unwrap().drain() {
            let _ = pending.tx.send(Err(message.into()));
        }
    }
    async fn request(
        self: &Arc<Self>,
        method: &str,
        args: Value,
        cancel: CancellationToken,
        lease: Option<Box<dyn Send>>,
        directory: Option<String>,
    ) -> Result<Value, OperationError> {
        if cancel.is_cancelled() {
            return Err("Tool cancelled".into());
        }
        // Reserve the serialized writer before spawning so concurrent file
        // preparations retain their original order. The owned guard also
        // makes partial frame writes independent of the caller's lifetime.
        let writer = self.writer.clone();
        let mut writer = tokio::select! {writer=writer.lock_owned()=>writer,_=cancel.cancelled()=>return Err("Tool cancelled".into())};
        if let Some(error) = self.failure.lock().unwrap().as_ref() {
            return Err(error.clone().into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(id, Pending { tx, _lease: lease });
        let state = self.clone();
        let method = method.to_owned();
        tokio::spawn(async move {
            let args = match state.spill.pack_async(args).await {
                Ok(args) => args,
                Err(error) => {
                    if let Some(pending) = state.pending.lock().unwrap().remove(&id) {
                        let _ = pending.tx.send(Err(error.to_string().into()));
                    }
                    return;
                }
            };
            if let Err(error) = wire::write_control(
                &mut *writer,
                &Control::Request {
                    id,
                    method,
                    args,
                    directory,
                },
            )
            .await
            {
                state.fail(&format!("Runner failed: {error}"));
            }
        });
        let mut guard = PendingGuard {
            runner: self.clone(),
            id,
            complete: false,
        };
        tokio::select! {result=rx=>{guard.complete=true;result.map_err(|_|OperationError::from("Runner ended without a result"))?},_=cancel.cancelled()=>Err("Tool cancelled".into())}
    }
}

#[cfg(target_os = "linux")]
pub fn runner_main() -> Result<(), String> {
    use std::os::fd::FromRawFd;
    let spec = ocmini_sandbox::jail::inherited_spec().map_err(|e| e.to_string())?;
    ocmini_tools::output::set_directory(spec.spill.clone())
        .map_err(|_| "Runner output already initialized")?;
    let control = unsafe { std::os::unix::net::UnixStream::from_raw_fd(3) };
    control.set_nonblocking(true).map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    {
        let _entered = runtime.enter();
        let _child = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
            .map_err(|e| e.to_string())?;
        let _term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|e| e.to_string())?;
    }
    ocmini_sandbox::jail::finish_runtime(&spec.policy).map_err(|e| e.to_string())?;
    runtime.block_on(tokio::task::LocalSet::new().run_until(async move{
        let socket=tokio::net::UnixStream::from_std(control).map_err(|e|e.to_string())?;
        let relay=if spec.policy.network.mode.mediated(){Some(ocmini_sandbox::broker::relay_inherited().map_err(|e|e.to_string())?)}else{None};
        if spec.policy.process_isolation==ocmini_sandbox::config::ProcessIsolation::Full {
            let mut children=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).map_err(|e|e.to_string())?;
            let mut table=unsafe{std::fs::File::from_raw_fd(0)};
            tokio::task::spawn_local(async move{use std::io::{Read,Seek,SeekFrom};while children.recv().await.is_some(){
                let mut list=String::new();
                if table.seek(SeekFrom::Start(0)).and_then(|_|table.read_to_string(&mut list)).is_ok(){for pid in list.split_whitespace().filter_map(|s|s.parse::<u32>().ok()){
                    if !ocmini_tools::process_group::tracked(pid) && !ocmini_tools::shell::tracked_background(pid){unsafe{libc::waitpid(pid as i32,std::ptr::null_mut(),libc::WNOHANG);}}
                }}
            }});
        }
        let effects=Arc::new(ocmini_tools::effects::Effects::default());let directory=spec.directory.to_string_lossy().into_owned();let spill=wire::Spill::new(spec.spill).map_err(|e|e.to_string())?;
        let mut term=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e|e.to_string())?;
        let relay_end=async move{match relay{Some(mut relay)=>relay.wait().await,None=>std::future::pending().await}};
        tokio::select!{r=wire::serve(socket,spill,move|method,mut args,requested_directory,cancel|{let effects=effects.clone();let directory=requested_directory.unwrap_or_else(||directory.clone());async move{
            if method == "check_directory" {
                std::fs::read_dir(&directory).map_err(|e|format!("Sandbox cannot enter directory {directory}: {e}"))?;
                return Ok(Value::Null);
            }
            let session = args
                .as_object_mut()
                .and_then(|object| object.remove("_ocmini_session"))
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "runner".into());
            effects.dispatch(&directory,&session,&method,args,cancel).await.and_then(ocmini_tools::effects::EffectResult::json).map_err(String::from)
        }})=>r.map_err(|e|e.to_string()),r=relay_end=>r.map_err(|e|e.to_string()),_=term.recv()=>{ocmini_tools::stop_background_jobs();Ok(())}}
    }))
}

#[cfg(not(target_os = "linux"))]
struct Runner;
#[cfg(not(target_os = "linux"))]
impl Runner {
    fn start(_: &Session, _: Policy) -> Result<Arc<Self>, OperationError> {
        Err(OperationError::sandbox_refused(ocmini_sandbox::refusal(
            "sandbox requires Linux",
        )))
    }
    fn fail(&self, _: &str) {}
    fn stop(&self, _: &str) {}
    async fn request(
        &self,
        _: &str,
        _: Value,
        _: CancellationToken,
        _: Option<Box<dyn Send>>,
        _: Option<String>,
    ) -> Result<Value, OperationError> {
        Err(OperationError::sandbox_refused(ocmini_sandbox::refusal(
            "sandbox requires Linux",
        )))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_call_is_cancelled_in_the_step_that_changes_its_environment() {
        let registry = Arc::new(Registry {
            entries: Mutex::new(HashMap::new()),
            updates: Mutex::new(()),
            folder: PathBuf::new(),
            overrides: Overrides::default(),
            preset: None,
        });
        registry.entries.lock().unwrap().insert(
            "ses".into(),
            Entry {
                parent: None,
                settings: Arc::new(Value::Null),
                policy: None,
                runner: None,
                generation: 0,
                pending_fork: None,
                host: CancellationToken::new(),
                calls: HashMap::new(),
            },
        );
        let host = registry.environment("ses").host.unwrap();
        let call = CancellationToken::new();
        let bound = registry.bind_host("ses", &host, &call);
        assert!(!call.is_cancelled());
        {
            let mut entries = registry.entries.lock().unwrap();
            let entry = entries.get_mut("ses").unwrap();
            entry.end_host_work();
            entry.host = CancellationToken::new();
        }
        // No task has to run first: the call already reads as cancelled.
        assert!(call.is_cancelled());
        drop(bound);
        // A call bound from the stale snapshot is cancelled at once.
        let late = CancellationToken::new();
        let _late = registry.bind_host("ses", &host, &late);
        assert!(late.is_cancelled());
        // A finished call leaves nothing bound.
        let current = registry.environment("ses").host.unwrap();
        drop(registry.bind_host("ses", &current, &CancellationToken::new()));
        assert!(registry.entries.lock().unwrap()["ses"].calls.is_empty());
    }
}
