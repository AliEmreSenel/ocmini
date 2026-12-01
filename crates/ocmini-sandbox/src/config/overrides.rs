//! Trusted process-local changes, applied after preset inheritance and before
//! path expansion and validation. They never change preset files.
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug)]
enum Change {
    Merge(Value),
    Set(String, Value),
    Add(String, Value),
}

#[derive(Debug, Default)]
pub struct Overrides {
    changes: Vec<Change>,
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn merge(&mut self, value: Value) -> Result<(), String> {
        let object = value
            .as_object()
            .ok_or("Sandbox overlay must be a JSON object")?;
        for key in object.keys() {
            policy_key(key)?;
        }
        self.changes.push(Change::Merge(value));
        Ok(())
    }

    pub fn set(&mut self, key: &str, value: Value) -> Result<(), String> {
        policy_key(key)?;
        self.changes.push(Change::Set(key.into(), value));
        Ok(())
    }

    pub fn add(&mut self, key: &str, value: Value) -> Result<(), String> {
        policy_key(key)?;
        self.changes.push(Change::Add(key.into(), value));
        Ok(())
    }

    pub(super) fn apply(&self, policy: &mut Value) -> Result<(), String> {
        for change in &self.changes {
            match change {
                Change::Merge(value) => merge(policy, value),
                Change::Set(key, value) => *field(policy, key)? = value.clone(),
                Change::Add(key, value) => append(policy, key, value)?,
            }
        }
        Ok(())
    }
}

/// The network block `--sandbox-network MODE` selects. A firewall starts with
/// both directions denied, so its rules say what is allowed.
pub fn network_block(mode: &str) -> Value {
    let mut network = json!({"mode": mode});
    if mode == "firewall" {
        network["inbound"] = json!({"default": "deny"});
        network["outbound"] = json!({"default": "deny"});
    }
    network
}

/// A switchable change to one session's sandbox. Rules are saved with the
/// session beside the preset's settings and applied after them in order, so
/// switching one off restores what the preset allows.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRule {
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Fields replaced, by dotted key, as `--sandbox-set` does.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub set: Map<String, Value>,
    /// Values appended to list fields, by dotted key, as `--sandbox-add` does.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub add: Map<String, Value>,
}

fn enabled() -> bool {
    true
}

impl SessionRule {
    /// Keys are checked when a rule is saved; values are checked with the
    /// whole policy, because their meaning depends on the preset.
    pub fn check(&self) -> Result<(), String> {
        if self.set.is_empty() && self.add.is_empty() {
            return Err("A sandbox rule must change at least one setting".into());
        }
        for key in self.set.keys().chain(self.add.keys()) {
            policy_key(key)?;
        }
        Ok(())
    }

    pub(super) fn apply(&self, policy: &mut Value) -> Result<(), String> {
        for (key, value) in &self.set {
            *field(policy, key)? = value.clone();
        }
        for (key, value) in &self.add {
            append(policy, key, value)?;
        }
        Ok(())
    }

    /// A one-line description for people choosing which rules to keep on.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for (key, value) in &self.set {
            parts.push(match (key.as_str(), value) {
                ("network", Value::Object(block))
                    if block.get("mode").is_some_and(Value::is_string) =>
                {
                    format!("Network: {}", block["mode"].as_str().unwrap_or_default())
                }
                ("network.mode", Value::String(mode)) => format!("Network: {mode}"),
                ("process_isolation", Value::String(mode)) => format!("Process isolation: {mode}"),
                ("tmp", Value::Bool(on)) => {
                    format!("Private /tmp: {}", if *on { "on" } else { "off" })
                }
                _ => format!("Set {key} to {}", short(value)),
            });
        }
        // Paths granted together read as one phrase: "Read and write /data".
        let mut paths: Vec<(&str, Vec<&str>)> = Vec::new();
        for (key, value) in &self.add {
            let grant = match key.as_str() {
                "fs.readable" => "read",
                "fs.writable" => "write",
                "fs.exec" => "run programs from",
                "fs.hide" => "hide",
                _ => {
                    for item in items(value) {
                        parts.push(match (key.as_str(), item) {
                            (rules, Value::Object(rule)) if rules.starts_with("network.") => {
                                network_rule(rules, rule)
                            }
                            ("env.allow", Value::String(name)) => {
                                format!("Pass environment {name}")
                            }
                            ("env.deny", Value::String(name)) => {
                                format!("Remove environment {name}")
                            }
                            _ => format!("Add {} to {key}", short(item)),
                        });
                    }
                    continue;
                }
            };
            for item in items(value) {
                let Some(path) = item.as_str() else {
                    parts.push(format!("Add {} to {key}", short(item)));
                    continue;
                };
                match paths.iter_mut().find(|(known, _)| *known == path) {
                    Some((_, grants)) => grants.push(grant),
                    None => paths.push((path, vec![grant])),
                }
            }
        }
        const ORDER: [&str; 4] = ["read", "write", "run programs from", "hide"];
        for (path, mut grants) in paths {
            grants.sort_by_key(|grant| ORDER.iter().position(|known| known == grant));
            grants.dedup();
            let phrase = if grants == ["read", "run programs from"] {
                "run programs from".to_owned()
            } else {
                match grants.split_last() {
                    Some((last, [])) => (*last).to_owned(),
                    Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
                    None => continue,
                }
            };
            let mut phrase = phrase + " " + path;
            phrase[..1].make_ascii_uppercase();
            parts.push(phrase);
        }
        parts.join("; ")
    }
}

fn items(value: &Value) -> &[Value] {
    value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(value))
}

fn short(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn network_rule(key: &str, rule: &Map<String, Value>) -> String {
    let (direction, action) = match key {
        "network.outbound.allow" => ("outbound", "Allow"),
        "network.outbound.deny" => ("outbound", "Block"),
        "network.inbound.allow" => ("inbound", "Allow"),
        "network.inbound.deny" => ("inbound", "Block"),
        _ => return format!("Add {} to {key}", Value::Object(rule.clone())),
    };
    let protocol = rule
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("any");
    let peer = rule
        .get("destination")
        .or(rule.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("any address");
    let port = rule
        .get("port")
        .map(|port| format!(" port {port}"))
        .unwrap_or_default();
    let protocol = if protocol == "any" {
        String::new()
    } else {
        format!(" {protocol}")
    };
    let preposition = if direction == "outbound" {
        "to"
    } else {
        "from"
    };
    format!("{action} {direction}{protocol} {preposition} {peer}{port}")
}

fn policy_key(key: &str) -> Result<(), String> {
    if matches!(key.split('.').next(), Some("off" | "extends")) {
        return Err(
            "Sandbox overrides cannot change off or extends; select a preset with --sandbox-preset"
                .into(),
        );
    }
    if !key.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    }) {
        return Err(format!("Invalid sandbox override key: {key}"));
    }
    Ok(())
}

fn field<'a>(mut value: &'a mut Value, key: &str) -> Result<&'a mut Value, String> {
    for part in key.split('.') {
        if value.is_null() {
            *value = json!({});
        }
        value = value
            .as_object_mut()
            .ok_or_else(|| format!("Sandbox override {key} crosses a non-object value"))?
            .entry(part)
            .or_insert(Value::Null);
    }
    Ok(value)
}

fn append(policy: &mut Value, key: &str, value: &Value) -> Result<(), String> {
    let target = field(policy, key)?;
    if target.is_null() {
        *target = json!([]);
    }
    let list = target
        .as_array_mut()
        .ok_or_else(|| format!("Sandbox override {key} is not a list"))?;
    for item in items(value) {
        if !list.contains(item) {
            list.push(item.clone());
        }
    }
    Ok(())
}

fn merge(target: &mut Value, overlay: &Value) {
    if let (Some(target), Some(overlay)) = (target.as_object_mut(), overlay.as_object()) {
        for (key, value) in overlay {
            merge(target.entry(key).or_insert(Value::Null), value);
        }
    } else {
        *target = overlay.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(value: Value) -> SessionRule {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn rules_apply_set_before_add_and_skip_duplicates() {
        let mut policy = json!({"fs": {"readable": ["/usr"]}, "network": {"mode": "isolated"}});
        rule(json!({
            "set": {"network": network_block("firewall")},
            "add": {"fs.readable": ["/usr", "/data"], "network.outbound.allow": {"protocol": "tcp", "destination": "example.com", "port": 443}}
        }))
        .apply(&mut policy)
        .unwrap();
        assert_eq!(
            policy,
            json!({
                "fs": {"readable": ["/usr", "/data"]},
                "network": {
                    "mode": "firewall",
                    "inbound": {"default": "deny"},
                    "outbound": {"default": "deny", "allow": [{"protocol": "tcp", "destination": "example.com", "port": 443}]}
                }
            })
        );
    }

    #[test]
    fn rules_are_enabled_by_default_and_refuse_empty_or_reserved_changes() {
        let parsed = rule(json!({"add": {"fs.readable": "/data"}}));
        assert!(parsed.enabled);
        assert!(parsed.check().is_ok());
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!({"enabled": true, "add": {"fs.readable": "/data"}})
        );
        assert!(rule(json!({"enabled": false})).check().is_err());
        assert!(rule(json!({"set": {"off": true}})).check().is_err());
        assert!(rule(json!({"set": {"extends": "off"}})).check().is_err());
        assert!(rule(json!({"set": {"fs..readable": []}})).check().is_err());
        assert!(serde_json::from_value::<SessionRule>(json!({"other": 1})).is_err());
    }

    #[test]
    fn descriptions_name_what_a_rule_allows() {
        for (value, expected) in [
            (
                json!({"add": {"fs.readable": ["${home}/data"], "fs.writable": ["${home}/data"]}}),
                "Read and write ${home}/data",
            ),
            (
                json!({"add": {"fs.readable": "/opt/tool", "fs.exec": "/opt/tool"}}),
                "Run programs from /opt/tool",
            ),
            (json!({"add": {"fs.hide": "/secret"}}), "Hide /secret"),
            (
                json!({"set": {"network": network_block("host")}}),
                "Network: host",
            ),
            (
                json!({"add": {"network.outbound.allow": {"protocol": "tcp", "destination": "*.github.com", "port": 443}}}),
                "Allow outbound tcp to *.github.com port 443",
            ),
            (
                json!({"add": {"network.inbound.deny": {"source": "10.0.0.0/8"}}}),
                "Block inbound from 10.0.0.0/8",
            ),
            (
                json!({"add": {"env.allow": ["GOPATH"]}}),
                "Pass environment GOPATH",
            ),
            (
                json!({"set": {"process_isolation": "full"}, "add": {"fs.readable": "/a"}}),
                "Process isolation: full; Read /a",
            ),
            (
                json!({"set": {"buffers.udp_ring": 8}}),
                "Set buffers.udp_ring to 8",
            ),
        ] {
            assert_eq!(rule(value.clone()).describe(), expected, "{value}");
        }
    }
}
