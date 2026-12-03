use crate::types::PermissionRule;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modalities: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct ProviderCfg {
    pub npm: String,
    pub name: String,
    pub options: ProviderOptions,
    pub models: HashMap<String, ModelInfo>,
    pub env: Vec<String>,
    pub headers: HashMap<String, String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct ProviderOptions {
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "apiKey")]
    pub api_key: String,
    pub headers: HashMap<String, String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct McpLocal {
    pub r#type: String,
    pub command: Vec<String>,
    pub enabled: Option<bool>,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub environment: HashMap<String, String>,
    pub cwd: Option<String>,
    pub timeout: Option<u64>,
    pub oauth: Value,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct CompactionCfg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<CompactionBuffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<CompactionKeep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prune: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_recent_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_turns: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct CompactionKeep {
    pub tokens: Option<u64>,
}
#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(try_from = "Value", into = "Value")]
pub struct CompactionBuffer(Value);
impl TryFrom<Value> for CompactionBuffer {
    type Error = String;
    fn try_from(value: Value) -> Result<Self, String> {
        let valid = value.as_u64().is_some()
            || value
                .as_str()
                .and_then(|s| s.strip_suffix('%'))
                .and_then(|s| s.parse::<f64>().ok())
                .is_some_and(|v| (1.0..100.0).contains(&v));
        if !valid {
            return Err("compaction.buffer must be a nonnegative token count or percentage from 1% to below 100%".into());
        }
        Ok(Self(value))
    }
}
impl From<CompactionBuffer> for Value {
    fn from(buffer: CompactionBuffer) -> Self {
        buffer.0
    }
}

impl CompactionCfg {
    pub fn automatic(&self) -> bool {
        self.auto.unwrap_or(true)
    }

    /// Tokens a request may use before proactive compaction. `None` when the
    /// window is unknown or the reserve leaves no room, so compaction waits for
    /// overflow recovery instead of running after every step.
    pub fn usable(&self, context: Option<u64>, input: Option<u64>, output: u64) -> Option<u64> {
        self.headroom(context, input, output)
            .filter(|usable| *usable > 0)
    }

    /// Tokens a request may use in a known window, which can be 0 when the
    /// reserve takes all of it; `None` only when the window is unknown. A
    /// compaction sizes its own request from this: a full small window
    /// still calls for a small summary request, not an unknown window's.
    pub fn headroom(&self, context: Option<u64>, input: Option<u64>, output: u64) -> Option<u64> {
        context.filter(|context| *context > 0).map(|context| {
            let window = input.filter(|i| *i > 0).map_or(context, |i| i.min(context));
            if let Some(buffer) = &self.buffer {
                let reserve = buffer.0.as_u64().unwrap_or_else(|| {
                    (window as f64
                        * buffer
                            .0
                            .as_str()
                            .and_then(|s| s.strip_suffix('%'))
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0)
                        / 100.0)
                        .round() as u64
                });
                if reserve < window {
                    return window - reserve;
                }
            }
            if let Some(input) = input.filter(|input| *input > 0) {
                input
                    .min(context)
                    .saturating_sub(self.reserved.unwrap_or(output.min(20_000)))
            } else {
                context.saturating_sub(output)
            }
        })
    }

    pub fn recent_bytes(&self, usable: Option<u64>) -> usize {
        let tokens = self
            .keep
            .as_ref()
            .and_then(|keep| keep.tokens)
            .or(self.preserve_recent_tokens)
            .unwrap_or_else(|| {
                usable
                    .map(|usable| (usable / 4).clamp(2_000, 15_000))
                    .unwrap_or(15_000)
            });
        usize::try_from(tokens.saturating_mul(4)).unwrap_or(usize::MAX)
    }
}

/// How the terminal chat scrolls its transcript.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScrollMode {
    /// Transcript rows commit to the terminal's own scrollback and only the
    /// draft is redrawn; the mouse wheel scrolls with the terminal.
    #[default]
    Native,
    /// Repaint the whole screen on the alternate screen and scroll the
    /// transcript in-app: PageUp/PageDown, Ctrl+Home/Ctrl+End and the wheel.
    Fullscreen,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct UiCfg {
    /// Terminal transcript scrolling: `native` (default) or `fullscreen`.
    #[serde(default)]
    pub scroll_mode: ScrollMode,
}

#[derive(Clone, Debug)]
pub struct HookConfigSource {
    pub value: Value,
    pub source: String,
    pub base: PathBuf,
    pub trusted: bool,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Config {
    /// Source-preserving hooks are kept outside the generic config merge.
    #[serde(skip)]
    pub hook_sources: Option<std::sync::Arc<Vec<HookConfigSource>>>,
    pub provider: HashMap<String, ProviderCfg>,
    pub model: String,
    pub small_model: String,
    /// Model that writes session titles: `provider/model`, `small`, or empty
    /// (default) to name sessions from the first prompt line with no model.
    pub title_model: String,
    pub permission: Value,
    pub instructions: Vec<String>,
    pub mcp: HashMap<String, McpLocal>,
    pub agent: HashMap<String, Value>,
    pub command: HashMap<String, Value>,
    pub skills: Value,
    pub compaction: CompactionCfg,
    pub ui: UiCfg,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_depth: Option<u64>,
    pub disabled_providers: Vec<String>,
    pub enabled_providers: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Config {
    pub(crate) fn sandbox_preset(&self) -> Result<&str, String> {
        let invalid = || {
            "sandbox must be a preset name or an object with a string preset and a boolean restart_warning"
                .to_owned()
        };
        match self.extra.get("sandbox") {
            None => Ok("off"),
            Some(Value::String(name)) => Ok(name),
            Some(value) => {
                let object = value.as_object().ok_or_else(invalid)?;
                if object.iter().any(|(key, value)| match key.as_str() {
                    "preset" => false,
                    "restart_warning" => !value.is_boolean(),
                    _ => true,
                }) {
                    return Err(invalid());
                }
                match object.get("preset") {
                    Some(value) => value.as_str().ok_or_else(invalid),
                    None => Ok("off"),
                }
            }
        }
    }

    /// Whether to confirm sandbox changes that would stop running work.
    pub fn sandbox_restart_warning(&self) -> bool {
        self.extra
            .get("sandbox")
            .and_then(|sandbox| sandbox.get("restart_warning"))
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    #[cfg(not(feature = "sandbox"))]
    pub(crate) fn check_sandbox_support(&self) -> Result<(), String> {
        let configured = self
            .sandbox_preset()
            .map_err(|e| format!("Sandbox startup refused: {e}"))?;
        let selected = std::env::var("OCMINI_SANDBOX_PRESET").ok();
        if selected.as_deref().unwrap_or(configured) != "off" {
            return Err(
                "Sandbox startup refused: this binary was built without the sandbox feature".into(),
            );
        }
        Ok(())
    }

    pub fn load() -> Result<Config, String> {
        let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::load_for(&directory.to_string_lossy()).map(|config| (*config).clone())
    }

    /// Configs are loaded from disk per request scope. With many concurrent
    /// sessions this is a hot disk path, so entries are cached briefly as shared
    /// `Arc<Config>` handles; T3 config overlays take effect within the TTL.
    pub fn load_for(directory: &str) -> Result<std::sync::Arc<Config>, String> {
        let directory = directory_identity(&absolute_path(
            Path::new(directory),
            &std::env::current_dir().unwrap_or_default(),
        ));
        let directory = directory.to_string_lossy();
        let directory = directory.as_ref();
        type ConfigCache = std::sync::Mutex<
            std::collections::HashMap<String, (std::time::Instant, std::sync::Arc<Config>)>,
        >;
        static CACHE: std::sync::OnceLock<ConfigCache> = std::sync::OnceLock::new();
        let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        if let Some((created, config)) = cache.lock().unwrap().get(directory) {
            if created.elapsed() < std::time::Duration::from_secs(3) {
                return Ok(config.clone());
            }
        }
        let config = std::sync::Arc::new(Self::load_uncached(directory)?);
        let mut cache = cache.lock().unwrap();
        cache.retain(|_, (created, _)| created.elapsed() < std::time::Duration::from_secs(3));
        cache.insert(
            directory.to_owned(),
            (std::time::Instant::now(), config.clone()),
        );
        Ok(config)
    }

    /// Reads configuration from disk, bypassing the short-lived cache, so a
    /// settings editor sees (and validates) the file it just wrote.
    pub fn load_fresh(directory: &str) -> Result<Config, String> {
        Self::load_uncached(directory)
    }

    /// Reads configuration from disk while substituting `override_text` for
    /// `override_path` in memory, allowing callers to validate edits before
    /// writing to disk.
    pub fn load_with_override(
        directory: &str,
        override_path: &Path,
        override_text: &str,
    ) -> Result<Config, String> {
        Self::load_raw(directory, None, Some((override_path, override_text)))
    }

    /// Returns configuration documents discovered for `directory`, ordered from
    /// lowest to highest priority, matching OpenCode v2 `GET /api/config`.
    pub fn entries_for(directory: &str) -> Result<Vec<Value>, String> {
        let mut entries = Vec::new();
        let _ = Self::load_raw(directory, Some(&mut entries), None)?;
        Ok(entries)
    }

    fn load_uncached(directory: &str) -> Result<Config, String> {
        Self::load_raw(directory, None, None)
    }

    fn load_raw(
        directory: &str,
        mut entries: Option<&mut Vec<Value>>,
        file_override: Option<(&Path, &str)>,
    ) -> Result<Config, String> {
        let directory = absolute_path(
            Path::new(directory),
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        );
        let global = PathBuf::from(config_home()).join("opencode");
        let mut value = json!({});
        let mut seen = HashMap::new();
        let mut hook_sources = Vec::new();
        for name in ["opencode.json", "opencode.jsonc"] {
            merge_file(
                &mut value,
                &global.join(name),
                false,
                &mut seen,
                &mut hook_sources,
                true,
                entries.as_deref_mut(),
                file_override,
            )?;
        }
        load_markdown(&mut value, &global, "agent", "prompt")?;
        load_markdown(&mut value, &global, "command", "template")?;
        if let Ok(path) = std::env::var("OPENCODE_CONFIG") {
            if !path.trim().is_empty() {
                merge_file(
                    &mut value,
                    &absolute_path(Path::new(&path), &directory),
                    true,
                    &mut seen,
                    &mut hook_sources,
                    true,
                    entries.as_deref_mut(),
                    file_override,
                )?;
            }
        }
        let mut ancestors: Vec<_> = directory.ancestors().collect();
        ancestors.reverse();
        if std::env::var("OPENCODE_DISABLE_PROJECT_CONFIG")
            .map(|v| v != "1" && v != "true")
            .unwrap_or(true)
        {
            for base in ancestors {
                for name in ["opencode.json", "opencode.jsonc"] {
                    merge_file(
                        &mut value,
                        &base.join(name),
                        false,
                        &mut seen,
                        &mut hook_sources,
                        false,
                        entries.as_deref_mut(),
                        file_override,
                    )?;
                }
                let root = base.join(".opencode");
                if root.is_dir() {
                    for name in ["opencode.json", "opencode.jsonc"] {
                        merge_file(
                            &mut value,
                            &root.join(name),
                            false,
                            &mut seen,
                            &mut hook_sources,
                            false,
                            entries.as_deref_mut(),
                            file_override,
                        )?;
                    }
                    load_markdown(&mut value, &root, "agent", "prompt")?;
                    load_markdown(&mut value, &root, "command", "template")?;
                }
            }
        }
        if let Ok(path) = std::env::var("OPENCODE_CONFIG_DIR") {
            if !path.trim().is_empty() {
                let root = absolute_path(Path::new(&path), &directory);
                for name in ["opencode.json", "opencode.jsonc"] {
                    merge_file(
                        &mut value,
                        &root.join(name),
                        false,
                        &mut seen,
                        &mut hook_sources,
                        true,
                        entries.as_deref_mut(),
                        file_override,
                    )?;
                }
                load_markdown(&mut value, &root, "agent", "prompt")?;
                load_markdown(&mut value, &root, "command", "template")?;
            }
        }
        if let Ok(content) = std::env::var("OPENCODE_CONFIG_CONTENT") {
            if !content.trim().is_empty() {
                let overlay = parse_config(&content, "OPENCODE_CONFIG_CONTENT", &directory)?;
                collect_hook_source(
                    &overlay,
                    "OPENCODE_CONFIG_CONTENT",
                    &directory,
                    true,
                    &mut hook_sources,
                );
                if let Some(entries) = entries {
                    entries.push(json!({"type":"document","info":overlay}));
                }
                deep_merge(&mut value, overlay);
            }
        }
        let mut cfg: Config = serde_json::from_value(value)
            .map_err(|e| format!("invalid OpenCode configuration: {e}"))?;
        cfg.hook_sources = Some(std::sync::Arc::new(hook_sources));
        crate::hooks::validate_config(&cfg, &directory.to_string_lossy())?;
        parse_permission_rules(&cfg.permission)?;
        for agent in cfg.agent.values() {
            if let Some(permission) = agent.get("permission") {
                parse_permission_rules(permission)?;
            }
        }
        for (pid, p) in cfg.provider.iter_mut() {
            if p.name.is_empty() {
                p.name = pid.clone();
            }
            for (mid, m) in p.models.iter_mut() {
                if m.id.is_empty() {
                    m.id = mid.clone();
                }
                if m.name.is_empty() {
                    m.name = mid.clone();
                }
            }
        }
        Ok(cfg)
    }

    pub fn provider_enabled(&self, id: &str) -> bool {
        !self.disabled_providers.iter().any(|item| item == id)
            && self
                .enabled_providers
                .as_ref()
                .map(|items| items.iter().any(|item| item == id))
                .unwrap_or(true)
    }

    /// Inventory, admission and child tools share one model availability policy.
    pub fn model_available(&self, provider_id: &str, model_id: &str) -> bool {
        self.provider_enabled(provider_id)
            && self.provider(provider_id).is_none_or(|provider| {
                let listed = |key: &str| provider.extra.get(key).and_then(Value::as_array);
                !listed("blacklist").is_some_and(|models| models.iter().any(|id| id == model_id))
                    && listed("whitelist")
                        .is_none_or(|models| models.iter().any(|id| id == model_id))
                    && provider
                        .models
                        .get(model_id)
                        .is_none_or(|model| model.extra.get("disabled") != Some(&Value::Bool(true)))
            })
    }

    pub fn catalog(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for (pid, p) in &self.provider {
            if !self.provider_enabled(pid) {
                continue;
            }
            let p = crate::provider::normalize_provider(pid, p);
            for (mid, m) in &p.models {
                if !self.model_available(pid, mid) {
                    continue;
                }
                let mut model = serde_json::to_value(m).unwrap_or_else(|_| json!({}));
                if let Some(variants) = model["variants"].as_object_mut() {
                    variants.retain(|_, value| value["disabled"] != true);
                }
                model["id"] = json!(format!("{pid}/{mid}"));
                model["providerID"] = json!(pid);
                model["modelID"] = json!(mid);
                out.push(model);
            }
        }
        out.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        out
    }

    pub fn provider(&self, id: &str) -> Option<&ProviderCfg> {
        self.provider.get(id)
    }

    pub fn permission_rules(&self) -> Vec<PermissionRule> {
        permission_rules(&self.permission)
    }

    pub fn agent_permission_rules(&self, name: &str) -> Vec<PermissionRule> {
        let mut rules = crate::permission::default_rules();
        rules.extend(self.permission_rules());
        if matches!(name, "plan" | "explore") {
            rules.push(PermissionRule {
                permission: "edit".into(),
                pattern: "*".into(),
                action: crate::types::PermissionAction::Deny,
            });
        }
        if let Some(value) = self.agent.get(name).and_then(|a| a.get("permission")) {
            rules.extend(permission_rules(value));
        }
        rules
    }

    pub fn skill_paths(&self) -> Vec<String> {
        let paths = if self.skills.is_array() {
            Some(&self.skills)
        } else {
            self.skills.get("paths")
        };
        paths
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub fn permission_rules(value: &Value) -> Vec<PermissionRule> {
    parse_permission_rules(value).unwrap_or_default()
}

fn parse_permission_rules(value: &Value) -> Result<Vec<PermissionRule>, String> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let mut rules = Vec::new();
    let mut add = |permission: &str, pattern: &str, action: &Value| -> Result<(), String> {
        rules.push(PermissionRule {
            permission: permission.into(),
            pattern: pattern.into(),
            action: serde_json::from_value(action.clone())
                .map_err(|error| format!("invalid permission action: {error}"))?,
        });
        Ok(())
    };
    match value {
        Value::String(_) => add("*", "*", value)?,
        Value::Array(_) => return crate::permission::parse_rules(value),
        Value::Object(permissions) => {
            for (permission, patterns) in permissions {
                if let Some(patterns) = patterns.as_object() {
                    for (pattern, action) in patterns {
                        add(permission, pattern, action)?;
                    }
                } else {
                    add(permission, "*", patterns)?;
                }
            }
        }
        _ => {
            return Err(
                "permission must be allow, ask, deny, or an object of permission rules".into(),
            )
        }
    }
    if rules.iter().any(|rule| rule.permission.is_empty()) {
        return Err("permission requires a name".into());
    }
    Ok(rules)
}

fn canonical_file_key(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canonical_parent) = parent.canonicalize() {
            return canonical_parent.join(name);
        }
    }
    normalize_path(path)
}

#[allow(clippy::too_many_arguments)]
fn merge_file(
    base: &mut Value,
    path: &Path,
    required: bool,
    seen: &mut HashMap<PathBuf, bool>,
    hook_sources: &mut Vec<HookConfigSource>,
    trusted: bool,
    entries: Option<&mut Vec<Value>>,
    file_override: Option<(&Path, &str)>,
) -> Result<(), String> {
    let key = canonical_file_key(path);
    let previously_read = seen.get(&key).copied();
    if let Some(mcp_loaded) = previously_read {
        if trusted {
            for source in hook_sources.iter_mut() {
                if canonical_file_key(Path::new(&source.source)) == key {
                    source.trusted = true;
                }
            }
        }
        if !trusted || mcp_loaded {
            return Ok(());
        }
    }
    let text = if let Some((override_path, override_text)) = file_override {
        if canonical_file_key(override_path) == key {
            override_text.to_owned()
        } else {
            match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(())
                }
                Err(error) => {
                    return Err(format!("cannot read config {}: {error}", path.display()))
                }
            }
        }
    } else {
        match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(())
            }
            Err(error) => return Err(format!("cannot read config {}: {error}", path.display())),
        }
    };
    let source = path.display().to_string();
    let directory = path.parent().unwrap_or(Path::new("."));
    let mut overlay = parse_config(&text, &source, directory)?;
    // Project overlays can replace pieces of a globally configured MCP command.
    // Only accept the entire project MCP table with explicit launch-time trust.
    let trust_mcp = trusted || std::env::var("OCMINI_TRUST_PROJECT_MCP").as_deref() == Ok("1");
    seen.insert(key, trust_mcp);
    if previously_read.is_some() {
        // The checkout copy was seen first, but an explicit config location
        // also names this file. Restore the MCP settings skipped earlier.
        if let Some(mcp) = overlay.get_mut("mcp") {
            deep_merge(base, json!({"mcp":mcp.take()}));
        }
        return Ok(());
    }
    if !trust_mcp {
        if let Some(config) = overlay.as_object_mut() {
            config.remove("mcp");
        }
    }
    collect_hook_source(&overlay, &source, directory, trusted, hook_sources);
    if let Some(entries) = entries {
        entries.push(json!({"type":"document","path":source,"info":overlay}));
    }
    deep_merge(base, overlay);
    Ok(())
}

fn collect_hook_source(
    value: &Value,
    source: &str,
    base: &Path,
    trusted: bool,
    sources: &mut Vec<HookConfigSource>,
) {
    if let Some(value) = value.get("ocmini").and_then(|v| v.get("hooks")) {
        sources.push(HookConfigSource {
            value: value.clone(),
            source: source.to_string(),
            base: base.to_path_buf(),
            trusted,
        });
    }
}

/// A configuration file's JSONC text as the loader reads it, before its
/// values are normalized.
pub fn parse_jsonc(text: &str) -> Result<Value, String> {
    serde_json_lenient::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

fn parse_config(text: &str, source: &str, base: &Path) -> Result<Value, String> {
    let mut value = parse_jsonc(text).map_err(|e| format!("invalid config {source}: {e}"))?;
    if !value.is_object() {
        return Err(format!("config {source} must be a JSON object"));
    }
    crate::v2::config::normalize(&mut value)?;
    interpolate(&mut value, base).map_err(|e| format!("config {source}: {e}"))?;
    if let Some(paths) = value.get_mut("instructions").and_then(Value::as_array_mut) {
        for path in paths {
            if let Some(text) = path.as_str() {
                if !text.starts_with("http://") && !text.starts_with("https://") {
                    *path = json!(absolute_path(Path::new(text), base).to_string_lossy());
                }
            }
        }
    }
    let paths = if value["skills"].is_array() {
        value.get_mut("skills")
    } else {
        value.get_mut("skills").and_then(|v| v.get_mut("paths"))
    };
    if let Some(paths) = paths.and_then(Value::as_array_mut) {
        for path in paths {
            if let Some(text) = path.as_str() {
                *path = json!(absolute_path(Path::new(text), base).to_string_lossy());
            }
        }
    }
    if let Some(servers) = value.get_mut("mcp").and_then(Value::as_object_mut) {
        for server in servers.values_mut() {
            if let Some(cwd) = server.get("cwd").and_then(Value::as_str) {
                server["cwd"] = json!(absolute_path(Path::new(cwd), base).to_string_lossy());
            }
        }
    }
    Ok(value)
}

pub fn deep_merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                if let Some(previous) = base.get_mut(&key) {
                    if key == "instructions" {
                        if let (Some(a), Some(b)) = (previous.as_array_mut(), value.as_array()) {
                            for item in b {
                                if !a.contains(item) {
                                    a.push(item.clone());
                                }
                            }
                            continue;
                        }
                    }
                    deep_merge(previous, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn interpolate(value: &mut Value, base: &Path) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            let mut output = String::new();
            while let Some(start) = rest.find('{') {
                output.push_str(&rest[..start]);
                rest = &rest[start..];
                let Some(end) = rest.find('}') else {
                    break;
                };
                let token = &rest[1..end];
                if let Some(name) = token.strip_prefix("env:") {
                    output.push_str(&std::env::var(name).unwrap_or_default());
                } else if let Some(path) = token.strip_prefix("file:") {
                    let path = absolute_path(Path::new(path), base);
                    let content = std::fs::read_to_string(&path)
                        .map_err(|e| format!("cannot load {}: {e}", path.display()))?;
                    output.push_str(content.trim_end());
                } else {
                    output.push_str(&rest[..=end]);
                }
                rest = &rest[end + 1..];
            }
            output.push_str(rest);
            *text = output;
        }
        Value::Array(items) => {
            for item in items {
                interpolate(item, base)?;
            }
        }
        Value::Object(items) => {
            for item in items.values_mut() {
                interpolate(item, base)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn load_markdown(value: &mut Value, root: &Path, kind: &str, body_key: &str) -> Result<(), String> {
    for folder in [kind.to_string(), format!("{kind}s")] {
        let directory = root.join(folder);
        if !directory.is_dir() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&directory).into_iter() {
            let entry = entry.map_err(|error| {
                format!(
                    "cannot discover {kind} files in {}: {error}",
                    directory.display()
                )
            })?;
            if !entry.file_type().is_file()
                || entry.path().extension().and_then(|e| e.to_str()) != Some("md")
            {
                continue;
            }
            let content = std::fs::read_to_string(entry.path())
                .map_err(|e| format!("cannot read {}: {e}", entry.path().display()))?;
            let name = entry
                .path()
                .strip_prefix(&directory)
                .unwrap_or(entry.path())
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");
            let (frontmatter, body) = markdown_frontmatter(&content)
                .map_err(|e| format!("invalid frontmatter in {}: {e}", entry.path().display()))?;
            let mut item = Value::Object(frontmatter);
            item[body_key] = json!(body.trim());
            if value.get(kind).is_none() {
                value[kind] = json!({});
            }
            if let Some(map) = value.get_mut(kind).and_then(Value::as_object_mut) {
                if let Some(current) = map.get_mut(&name) {
                    deep_merge(current, item);
                } else {
                    map.insert(name, item);
                }
            }
        }
    }
    Ok(())
}

pub use ocmini_tools::frontmatter::markdown_frontmatter;

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub fn config_home() -> String {
    env_non_empty("XDG_CONFIG_HOME").unwrap_or_else(|| format!("{}/.config", home()))
}
fn home() -> String {
    env_non_empty("HOME")
        .or_else(|| env_non_empty("USERPROFILE"))
        .unwrap_or_else(|| ".".into())
}
pub fn data_home() -> String {
    env_non_empty("XDG_DATA_HOME").unwrap_or_else(|| format!("{}/.local/share", home()))
}
pub fn store_path() -> PathBuf {
    Path::new(&data_home()).join("ocmini").join("ocmini.db")
}

/// Collapse lexical components without resolving symlinks or requiring existence.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Stable scope identity, including paths whose final components do not exist yet.
pub fn directory_identity(path: &Path) -> PathBuf {
    let path = normalize_path(path);
    path.canonicalize().unwrap_or(path)
}

pub fn absolute_path(path: &Path, base: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return PathBuf::from(home());
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        return PathBuf::from(home()).join(rest);
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_preset_accepts_names_and_legacy_objects() {
        for (value, expected) in [
            (json!({}), "off"),
            (json!({"sandbox":"off"}), "off"),
            (json!({"sandbox":"locked-read"}), "locked-read"),
            (
                json!({"sandbox":{"preset":"workspace-write"}}),
                "workspace-write",
            ),
            (json!({"sandbox":{}}), "off"),
            (
                json!({"sandbox":{"preset":"read-only","restart_warning":false}}),
                "read-only",
            ),
        ] {
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(config.sandbox_preset().unwrap(), expected);
            assert_eq!(
                config.sandbox_restart_warning(),
                value["sandbox"]["restart_warning"] != false
            );
        }
        for value in [
            json!(null),
            json!(true),
            json!(["locked-read"]),
            json!({"preset":false}),
            json!({"preset":"off","unknown":true}),
            json!({"preset":"off","restart_warning":"no"}),
        ] {
            let config: Config = serde_json::from_value(json!({"sandbox":value})).unwrap();
            assert!(config.sandbox_preset().is_err());
        }
    }
    #[test]
    fn compaction_configuration_controls_headroom_and_retention() {
        let cfg: Config = serde_json::from_value(json!({"compaction": {
            "auto":false,"prune":true,"reserved":500,"tail_turns":1,"preserve_recent_tokens":1000
        },"subagent_depth":12}))
        .unwrap();
        assert!(!cfg.compaction.automatic());
        assert_eq!(cfg.compaction.prune, Some(true));
        assert_eq!(
            cfg.compaction.usable(Some(10_000), Some(9_000), 2_000),
            Some(8_500)
        );
        assert_eq!(
            cfg.compaction.usable(Some(10_000), None, 2_000),
            Some(8_000)
        );
        assert_eq!(cfg.compaction.recent_bytes(Some(8_500)), 4_000);
        assert_eq!(cfg.subagent_depth, Some(12));
        let defaults = Config::default();
        assert!(defaults.compaction.automatic());
        assert_eq!(defaults.compaction.prune, None);
        assert_eq!(defaults.compaction.recent_bytes(Some(128_000)), 60_000);
        assert_eq!(defaults.compaction.recent_bytes(Some(4_000)), 8_000);
        assert_eq!(defaults.compaction.usable(Some(0), None, 2_000), None);
        assert_eq!(defaults.compaction.usable(Some(8_192), None, 32_000), None);
        assert_eq!(
            defaults.compaction.headroom(Some(8_192), None, 32_000),
            Some(0)
        );
        assert_eq!(defaults.compaction.headroom(None, None, 32_000), None);
        for config in [
            json!({"subagent_depth":-1}),
            json!({"compaction":{"reserved":-1}}),
            json!({"compaction":{"auto":"yes"}}),
        ] {
            assert!(serde_json::from_value::<Config>(config).is_err());
        }
    }
    #[test]
    fn scroll_mode_defaults_to_native_and_validates_values() {
        assert_eq!(Config::default().ui.scroll_mode, ScrollMode::Native);
        let cfg: Config =
            serde_json::from_value(json!({"ui": {"scroll_mode": "fullscreen"}})).unwrap();
        assert_eq!(cfg.ui.scroll_mode, ScrollMode::Fullscreen);
        assert_eq!(
            serde_json::to_value(&cfg).unwrap()["ui"]["scroll_mode"],
            json!("fullscreen"),
        );
        assert!(
            serde_json::from_value::<Config>(json!({"ui": {"scroll_mode": "pagewise"}})).is_err()
        );
    }
    #[test]
    fn jsonc_rejects_json5_and_malformed_input() {
        for text in [
            "{key: 1}",
            "{'key': 1}",
            "{\"a\":1 \"b\":2}",
            "{\"a\":0x10}",
            "{} {}",
            "// empty",
            "[]",
        ] {
            assert!(
                parse_config(text, "test", Path::new(".")).is_err(),
                "{text}"
            );
        }
        assert_eq!(
            parse_config(
                "\u{feff}{\"permission\": {\"*\": \"ask\", \"read\": \"allow\",},}",
                "test",
                Path::new(".")
            )
            .unwrap()["permission"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["*", "read"]
        );
    }
    #[test]
    fn jsonc_preserves_unicode_and_string_punctuation() {
        let value: Value = parse_config(
            "{\n// note\n\"text\":\"café 中文 ,} https://x/\\\"\", /* c */ \"array\":[1,2,],\n}",
            "test",
            Path::new("."),
        )
        .unwrap();
        assert_eq!(value["text"], "café 中文 ,} https://x/\"");
        assert_eq!(value["array"], json!([1, 2]));
        assert!(parse_config("{} /* unfinished", "test", Path::new(".")).is_err());
    }
    #[test]
    fn overlays_preserve_provider_models_and_every_config_section() {
        let mut base = json!({"provider":{"local":{"options":{"baseURL":"http://localhost/v1"},"models":{"a":{}}}},"permission":{"*":"ask","edit":"deny"},"instructions":["a"]});
        deep_merge(
            &mut base,
            json!({"provider":{"local":{"options":{"apiKey":"secret"},"models":{"b":{"variants":{"careful":{"reasoningEffort":"high"}}}}}},"permission":{"edit":"allow"},"mcp":{"x":{"enabled":false}},"instructions":["b","a"]}),
        );
        let cfg: Config = serde_json::from_value(base).unwrap();
        assert_eq!(cfg.provider["local"].models.len(), 2);
        assert_eq!(
            cfg.provider["local"].options.base_url,
            "http://localhost/v1"
        );
        assert_eq!(cfg.permission_rules().len(), 2);
        assert_eq!(cfg.instructions, ["a", "b"]);
        assert_eq!(cfg.mcp["x"].enabled, Some(false));
        assert!(
            serde_json::to_value(&cfg.provider["local"].models["b"]).unwrap()["variants"]
                .is_object()
        );
    }
    #[test]
    fn nested_permissions_and_catalog_filtering() {
        let cfg: Config = serde_json::from_value(json!({"permission":{"bash":{"*":"ask","git status":"allow"},"edit":"deny"},"provider":{"x":{"blacklist":["hidden"],"models":{"visible":{"name":"Display","variants":{"high":{}}},"hidden":{}}}}})).unwrap();
        assert_eq!(cfg.permission_rules().len(), 3);
        let models = cfg.catalog();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "x/visible");
        assert!(models[0]["variants"]["high"].is_object());
    }
    #[test]
    fn hook_file_merge_retains_sources_and_explicit_launch_trust() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("global.json");
        let project = root.path().join("project.json");
        std::fs::write(&global,r#"{"ocmini":{"hooks":{"handlers":[{"id":"trusted","on":"turn.start.before","command":["true"]}]}}}"#).unwrap();
        std::fs::write(
            &project,
            r#"{"ocmini":{"hooks":{"handlers":[],"allowProjectHooks":true}}}"#,
        )
        .unwrap();
        let mut value = json!({});
        let mut seen = HashMap::new();
        let mut sources = Vec::new();
        merge_file(
            &mut value,
            &global,
            true,
            &mut seen,
            &mut sources,
            true,
            None,
            None,
        )
        .unwrap();
        merge_file(
            &mut value,
            &project,
            true,
            &mut seen,
            &mut sources,
            false,
            None,
            None,
        )
        .unwrap();
        assert!(value["ocmini"]["hooks"]["handlers"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(sources.len(), 2);
        assert!(sources[0].trusted);
        assert!(!sources[1].trusted);
        let mut cfg: Config = serde_json::from_value(value).unwrap();
        cfg.hook_sources = Some(std::sync::Arc::new(sources.clone()));
        let debug = crate::hooks::debug_config(&cfg, root.path().to_str().unwrap()).unwrap();
        assert_eq!(
            debug["registrations"]["handlers"][0]["registration"]["id"],
            "trusted"
        );
        assert_eq!(
            debug["registrations"]["settings"]["allowProjectHooks"],
            false
        );
        merge_file(
            &mut json!({}),
            &project,
            true,
            &mut seen,
            &mut sources,
            true,
            None,
            None,
        )
        .unwrap();
        assert!(sources[1].trusted);
        assert!(serde_json::to_value(cfg)
            .unwrap()
            .get("hook_sources")
            .is_none());
    }
    #[test]
    fn command_discovery_keeps_deep_paths_and_reports_frontmatter_failures() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("commands/a/b/c/d/e/f/g/h/i/j");
        std::fs::create_dir_all(&nested).unwrap();
        let path = nested.join("review.md");
        std::fs::write(
            &path,
            "---\ndescription: deep command\n---\nReview $ARGUMENTS",
        )
        .unwrap();
        let mut config = json!({});
        load_markdown(&mut config, root.path(), "command", "template").unwrap();
        assert_eq!(
            config["command"]["a/b/c/d/e/f/g/h/i/j/review"]["template"],
            "Review $ARGUMENTS"
        );
        std::fs::write(&path, "---\ninvalid: [\n---\ncontent").unwrap();
        let error = load_markdown(&mut json!({}), root.path(), "command", "template").unwrap_err();
        assert!(error.contains("invalid frontmatter"));
        assert!(error.contains("review.md"));
    }

    #[test]
    fn load_for_returns_shared_arc_on_cache_hit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_str().unwrap();
        let first = Config::load_for(dir).unwrap();
        let second = Config::load_for(dir).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }
}
