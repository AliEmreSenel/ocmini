//! `/sandbox`: show the session's sandbox, switch its preset, and add or
//! switch its rules. Rules use the dotted keys of `--sandbox-set` and
//! `--sandbox-add`; the engine validates them when they are applied.
use super::{BOLD, DIM, RESET, YELLOW};
use serde_json::{json, Value};

pub(super) const USAGE: &str = "/sandbox [PRESET] · read|write|exec|hide PATH · allow|block HOST[:PORT] [tcp|udp|icmp|any] · network MODE · env NAME · set|add KEY=VALUE · enable|disable|remove N";

/// Words that start a rule command rather than name a preset.
pub(super) const SUBCOMMANDS: &[(&str, &str)] = &[
    ("read", "Add a rule: read PATH"),
    ("write", "Add a rule: read and write PATH"),
    ("exec", "Add a rule: run programs from PATH"),
    ("hide", "Add a rule: hide PATH"),
    ("allow", "Add a rule: allow outbound HOST[:PORT]"),
    ("block", "Add a rule: block outbound HOST[:PORT]"),
    ("network", "Add a rule: network MODE"),
    ("env", "Add a rule: pass environment NAME"),
    ("set", "Add a rule: set KEY=VALUE"),
    ("add", "Add a rule: add KEY=VALUE"),
    ("enable", "Turn rule N on"),
    ("disable", "Turn rule N off"),
    ("remove", "Delete rule N"),
];

const MODES: [&str; 5] = [
    "host",
    "outbound-only",
    "inbound-only",
    "isolated",
    "firewall",
];

#[derive(Debug, PartialEq)]
pub(super) enum Command {
    Show,
    Preset(String),
    Add(Value),
    Switch(usize, bool),
    Remove(usize),
}

pub(super) fn parse(arguments: &str) -> Result<Command, String> {
    let arguments = arguments.trim();
    if arguments.is_empty() {
        return Ok(Command::Show);
    }
    let (word, rest) = match arguments.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim()),
        // A single word names a preset, even one called "read".
        None => return Ok(Command::Preset(arguments.to_owned())),
    };
    let number = || -> Result<usize, String> {
        rest.parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("{word} takes a rule number, as listed by /sandbox"))
    };
    let rule = match word {
        "read" => json!({"add": {"fs.readable": [path(rest)]}}),
        "write" => {
            let path = path(rest);
            json!({"add": {"fs.readable": [path], "fs.writable": [path]}})
        }
        "exec" => {
            let path = path(rest);
            json!({"add": {"fs.readable": [path], "fs.exec": [path]}})
        }
        "hide" => json!({"add": {"fs.hide": [path(rest)]}}),
        "allow" => json!({"add": {"network.outbound.allow": [peer(rest)?]}}),
        "block" => json!({"add": {"network.outbound.deny": [peer(rest)?]}}),
        "network" => {
            if !MODES.contains(&rest) {
                return Err(format!("network takes one of {}", MODES.join(", ")));
            }
            let mut block = json!({"mode": rest});
            if rest == "firewall" {
                block["inbound"] = json!({"default": "deny"});
                block["outbound"] = json!({"default": "deny"});
            }
            json!({"set": {"network": block}})
        }
        "env" => json!({"add": {"env.allow": [rest]}}),
        "set" | "add" => {
            let (key, value) = rest
                .split_once('=')
                .ok_or_else(|| format!("{word} takes KEY=VALUE"))?;
            let value = serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.into()));
            json!({(word): {(key.trim()): value}})
        }
        "enable" => return Ok(Command::Switch(number()?, true)),
        "disable" => return Ok(Command::Switch(number()?, false)),
        "remove" => return Ok(Command::Remove(number()?)),
        _ => return Err(format!("Unknown /sandbox command: {word}")),
    };
    Ok(Command::Add(rule))
}

/// `~` is the home folder and a relative path is inside the workspace, as the
/// preset variables `${home}` and `${workspace}` spell them.
fn path(path: &str) -> String {
    let path = path.trim();
    if path == "~" {
        "${home}".into()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("${{home}}/{rest}")
    } else if path.starts_with('/') || path.starts_with('$') || path.is_empty() {
        path.into()
    } else {
        format!("${{workspace}}/{}", path.trim_start_matches("./"))
    }
}

/// `HOST[:PORT] [PROTOCOL]`. Domain names are matched on TLS connections,
/// so a bare domain means TCP port 443.
fn peer(text: &str) -> Result<Value, String> {
    let mut words = text.split_whitespace();
    let target = words.next().ok_or("Name a host or address")?;
    let protocol = words.next();
    if words.next().is_some() {
        return Err("Expected HOST[:PORT] and an optional protocol".into());
    }
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("Unclosed [ in address")?;
        (host, after.strip_prefix(':'))
    } else if target.matches(':').count() == 1 {
        let (host, port) = target.split_once(':').unwrap();
        (host, Some(port))
    } else {
        (target, None)
    };
    let port = port
        .map(|port| {
            port.parse::<u16>()
                .map_err(|_| format!("Invalid port: {port}"))
        })
        .transpose()?;
    let address = host
        .split_once('/')
        .map_or(host, |(address, _)| address)
        .parse::<std::net::IpAddr>()
        .is_ok();
    let mut rule = json!({"destination": host});
    match protocol {
        Some(protocol @ ("tcp" | "udp" | "icmp")) => rule["protocol"] = json!(protocol),
        Some("any") => {}
        Some(other) => return Err(format!("Unknown protocol: {other}")),
        None if !address || port.is_some() => rule["protocol"] = json!("tcp"),
        None => {}
    }
    match port {
        Some(port) => rule["port"] = json!(port),
        None if !address => rule["port"] = json!(443),
        None => {}
    }
    Ok(rule)
}

/// The rules after `command`, or None when it does not change them.
pub(super) fn rules_after(
    command: &Command,
    rules: &[Value],
) -> Result<Option<Vec<Value>>, String> {
    let mut rules = rules.to_vec();
    let at = |n: usize| {
        (n <= rules.len())
            .then(|| n - 1)
            .ok_or_else(|| format!("There is no rule {n}; /sandbox lists them"))
    };
    match command {
        Command::Add(rule) => {
            let mut rule = rule.clone();
            rule["enabled"] = json!(true);
            rules.push(rule);
        }
        Command::Switch(n, on) => {
            let index = at(*n)?;
            rules[index]["enabled"] = json!(on);
        }
        Command::Remove(n) => {
            let index = at(*n)?;
            rules.remove(index);
        }
        Command::Show | Command::Preset(_) => return Ok(None),
    }
    Ok(Some(rules))
}

/// The listing `/sandbox` prints, from `sessions::sandbox_state`.
pub(super) fn render(state: &Value) -> String {
    let effective = state["effective"].as_str().unwrap_or("off");
    let mut out = format!("\n{BOLD}Sandbox{RESET}: {effective}");
    if let Some(forced) = state["forced"].as_str() {
        out.push_str(&format!(" (forced: {forced})"));
    } else if state["preset"].is_null() {
        out.push_str(" (default until the next turn)");
    }
    out.push('\n');
    if state["root"] == false {
        out.push_str("  Subagent sessions use their parent's sandbox.\n");
    }
    if let Some(error) = state["error"].as_str() {
        out.push_str(&format!("  {YELLOW}{error}{RESET}\n"));
    }
    let rules = state["rules"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if rules.is_empty() {
        out.push_str("  No rules.\n");
    } else {
        out.push_str("  Rules:\n");
        for (index, rule) in rules.iter().enumerate() {
            let summary = state["summaries"][index].as_str().unwrap_or("?");
            let mark = if rule["enabled"] == false {
                "off"
            } else {
                "on "
            };
            out.push_str(&format!("  {:>3}. [{mark}] {summary}\n", index + 1));
        }
        if state["off"] == true {
            out.push_str(&format!(
                "  {DIM}The {effective} preset runs tools without a sandbox, so rules have no effect.{RESET}\n"
            ));
        }
    }
    if let Some(jobs) = state["jobs"].as_u64().filter(|jobs| *jobs > 0) {
        out.push_str(&format!(
            "  {jobs} background job{} running; a change stops {}.\n",
            if jobs == 1 { "" } else { "s" },
            if jobs == 1 { "it" } else { "them" }
        ));
    }
    let presets: Vec<&str> = state["presets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    out.push_str(&format!("  Presets: {}\n", presets.join(", ")));
    out.push_str(&format!("  {DIM}{USAGE}{RESET}\n"));
    out
}

/// Why a change needs confirming, or None when it can go ahead.
pub(super) fn restart_warning(state: &Value) -> Option<String> {
    if state["restartWarning"] == false {
        return None;
    }
    let jobs = state["jobs"].as_u64().unwrap_or(0);
    let mut reasons = Vec::new();
    if jobs > 0 {
        reasons.push(format!(
            "{jobs} background job{} will stop",
            if jobs == 1 { "" } else { "s" }
        ));
    }
    if state["busy"] == true {
        reasons.push("a command running right now will fail".to_owned());
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "\n{YELLOW}This restarts the session's sandbox: {}.{RESET}\n  Press Enter again to apply it. To stop asking, set \"sandbox\": {{\"restart_warning\": false}} in opencode.json.\n",
            reasons.join("; ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_words_are_presets_and_rule_commands_take_arguments() {
        assert_eq!(parse(""), Ok(Command::Show));
        assert_eq!(parse("read-only"), Ok(Command::Preset("read-only".into())));
        assert_eq!(parse("read"), Ok(Command::Preset("read".into())));
        assert_eq!(
            parse("write ~/data"),
            Ok(Command::Add(
                json!({"add": {"fs.readable": ["${home}/data"], "fs.writable": ["${home}/data"]}})
            ))
        );
        assert_eq!(
            parse("exec ./bin"),
            Ok(Command::Add(
                json!({"add": {"fs.readable": ["${workspace}/bin"], "fs.exec": ["${workspace}/bin"]}})
            ))
        );
        assert_eq!(
            parse("read /usr/share"),
            Ok(Command::Add(
                json!({"add": {"fs.readable": ["/usr/share"]}})
            ))
        );
        assert_eq!(
            parse("network firewall"),
            Ok(Command::Add(json!({"set": {"network": {
                "mode": "firewall", "inbound": {"default": "deny"}, "outbound": {"default": "deny"}
            }}})))
        );
        assert!(parse("network open").is_err());
        assert_eq!(
            parse("set process_isolation=full"),
            Ok(Command::Add(json!({"set": {"process_isolation": "full"}})))
        );
        assert_eq!(
            parse("add fs.readable=[\"/a\",\"/b\"]"),
            Ok(Command::Add(json!({"add": {"fs.readable": ["/a", "/b"]}})))
        );
        assert_eq!(parse("disable 2"), Ok(Command::Switch(2, false)));
        assert!(parse("enable 0").is_err());
        assert!(parse("remove x").is_err());
        assert!(parse("frobnicate x").is_err());
    }

    #[test]
    fn hosts_become_firewall_rules() {
        let rule = |text: &str| match parse(text).unwrap() {
            Command::Add(rule) => {
                rule["add"].as_object().unwrap().values().next().unwrap()[0].clone()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            rule("allow *.github.com"),
            json!({"destination": "*.github.com", "protocol": "tcp", "port": 443})
        );
        assert_eq!(
            rule("allow 10.0.0.5:53 udp"),
            json!({"destination": "10.0.0.5", "protocol": "udp", "port": 53})
        );
        assert_eq!(
            rule("block 192.168.0.0/16"),
            json!({"destination": "192.168.0.0/16"})
        );
        assert_eq!(
            rule("allow [::1]:8080"),
            json!({"destination": "::1", "protocol": "tcp", "port": 8080})
        );
        assert_eq!(
            rule("allow fd00::/8 any"),
            json!({"destination": "fd00::/8"})
        );
        assert!(parse("allow host:99999").is_err());
        assert!(parse("allow host tcp extra").is_err());
    }

    #[test]
    fn rule_edits_number_from_one_and_new_rules_start_on() {
        let rules = vec![json!({"enabled": true, "add": {"fs.readable": ["/a"]}})];
        let added = rules_after(&parse("hide /a").unwrap(), &rules)
            .unwrap()
            .unwrap();
        assert_eq!(
            added[1],
            json!({"add": {"fs.hide": ["/a"]}, "enabled": true})
        );
        let off = rules_after(&Command::Switch(1, false), &rules)
            .unwrap()
            .unwrap();
        assert_eq!(off[0]["enabled"], false);
        assert!(rules_after(&Command::Remove(2), &rules).is_err());
        assert_eq!(
            rules_after(&Command::Remove(1), &rules).unwrap(),
            Some(vec![])
        );
        assert_eq!(rules_after(&Command::Show, &rules).unwrap(), None);
    }

    #[test]
    fn warnings_name_what_stops_and_can_be_turned_off() {
        assert_eq!(restart_warning(&json!({"jobs": 0, "busy": false})), None);
        let warning = restart_warning(&json!({"jobs": 2, "busy": true})).unwrap();
        assert!(warning.contains("2 background jobs will stop"), "{warning}");
        assert!(warning.contains("command running right now"), "{warning}");
        assert_eq!(
            restart_warning(&json!({"jobs": 2, "busy": true, "restartWarning": false})),
            None
        );
    }

    #[test]
    fn listing_numbers_rules_and_marks_them() {
        let text = render(&json!({
            "effective": "workspace-write", "preset": "workspace-write", "root": true,
            "rules": [{"enabled": true}, {"enabled": false}],
            "summaries": ["Read /a", "Network: host"],
            "presets": ["off", "workspace-write"], "jobs": 1
        }));
        assert!(text.contains("1. [on ] Read /a"), "{text}");
        assert!(text.contains("2. [off] Network: host"), "{text}");
        assert!(text.contains("1 background job running"), "{text}");
    }
}
