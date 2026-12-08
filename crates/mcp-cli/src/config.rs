use std::path::{Path, PathBuf};

use serde_json::Value;
use yi_types::mcp::McpServerSpec;

fn disabled(entry: &Value) -> bool {
    entry.get("disabled").and_then(Value::as_bool) == Some(true)
}

fn spec_from_entry(entry: &Value) -> Result<McpServerSpec, String> {
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        return Ok(McpServerSpec::Http {
            url: url.to_owned(),
        });
    }
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return Err("config entry has neither \"command\" nor \"url\"".to_owned());
    };
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let env = entry
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(McpServerSpec::Stdio {
        command: command.to_owned(),
        args,
        env,
    })
}

fn lookup_entry(path: &Path, name: &str) -> Result<Option<(String, McpServerSpec)>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    match from_file(path, Some(name)) {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.ends_with("is disabled") => Err(error),
        Err(_) => Ok(None),
    }
}

pub(crate) fn entries_key(config: &Value) -> &'static str {
    if config.get("mcpServers").is_none() && config.get("servers").is_some() {
        "servers"
    } else {
        "mcpServers"
    }
}

pub(crate) fn entries_of(config: &Value) -> Option<&serde_json::Map<String, Value>> {
    config
        .get("mcpServers")
        .or_else(|| config.get("servers"))
        .and_then(Value::as_object)
}

pub(crate) fn load_config(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("bad JSON in {}: {error}", path.display()))
}

fn from_file(path: &Path, entry: Option<&str>) -> Result<(String, McpServerSpec), String> {
    let config = load_config(path)?;
    let entries = entries_of(&config).ok_or_else(|| {
        format!(
            "{}: no \"mcpServers\" (or \"servers\") object",
            path.display()
        )
    })?;
    match entry {
        Some(name) => {
            let value = entries
                .get(name)
                .ok_or_else(|| format!("{}: no entry {name}", path.display()))?;
            if disabled(value) {
                return Err(format!("{name} is disabled"));
            }
            Ok((name.to_owned(), spec_from_entry(value)?))
        }
        None => {
            let mut names: Vec<&String> = entries.keys().collect();
            names.sort();
            if let [only] = names.as_slice() {
                let value = entries
                    .get(only.as_str())
                    .ok_or_else(|| format!("{}: entry vanished", path.display()))?;
                if disabled(value) {
                    return Err(format!("{only} is disabled"));
                }
                return Ok(((*only).clone(), spec_from_entry(value)?));
            }
            Err(format!(
                "{}: multiple entries ({}); pick one with {}:<entry>",
                path.display(),
                names
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                path.display()
            ))
        }
    }
}

/// Resolves `connect <server>` (design §7.6): a URL, a `<config-file>:<entry>`
/// reference, a config-file path, or a bare name looked up in `~/.yi/mcp.json`.
pub fn resolve_server(server: &str, home: &Path) -> Result<(String, McpServerSpec), String> {
    if server.contains("://") {
        return Ok((
            crate::sessions::default_session_name(server),
            McpServerSpec::Http {
                url: server.to_owned(),
            },
        ));
    }
    if let Some((path_part, entry)) = server.rsplit_once(':') {
        let path = Path::new(path_part);
        if path.is_file() {
            return from_file(path, Some(entry));
        }
    }
    if Path::new(server).is_file() {
        return from_file(Path::new(server), None);
    }
    let default_config = home.join(".yi").join("mcp.json");
    if let Some(found) = lookup_entry(&default_config, server)? {
        return Ok(found);
    }
    for candidate in [".mcp.json", ".vscode/mcp.json", ".cursor/mcp.json"] {
        if let Some(found) = lookup_entry(Path::new(candidate), server)? {
            return Ok(found);
        }
    }
    Err(format!(
        "cannot resolve server {server}: not a URL, config path, or entry in ~/.yi/mcp.json / .mcp.json / .vscode/mcp.json / .cursor/mcp.json"
    ))
}

pub enum UserEdit {
    AddUrl {
        name: String,
        url: String,
    },
    AddCommand {
        name: String,
        command: String,
        args: Vec<String>,
    },
    Remove {
        name: String,
    },
    SetDisabled {
        name: String,
        disabled: bool,
    },
}

fn entry_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch))
}

fn user_config_path(home: &Path) -> std::path::PathBuf {
    home.join(".yi").join("mcp.json")
}

fn servers_mut(document: &mut Value) -> Result<&mut serde_json::Map<String, Value>, String> {
    if !document.is_object() {
        *document = serde_json::json!({});
    }
    let object = document
        .as_object_mut()
        .ok_or_else(|| "mcp.json is not an object".to_owned())?;
    if !object.contains_key("mcpServers") {
        object.insert("mcpServers".to_owned(), serde_json::json!({}));
    }
    object
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "mcp.json mcpServers is not an object".to_owned())
}

fn save_user_config(path: &Path, document: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(document).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, format!("{text}\n")).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

/// Invariant: the CLI parser has no add verb, so a cell's `yi mcp` cannot reach this write.
pub fn edit_user_config(home: &Path, edit: UserEdit) -> Result<String, String> {
    let path = user_config_path(home);
    let mut document = if path.is_file() {
        load_config(&path)?
    } else {
        serde_json::json!({"mcpServers": {}})
    };
    let message = {
        let servers = servers_mut(&mut document)?;
        match edit {
            UserEdit::AddUrl { name, url } => {
                if !entry_name_ok(&name) {
                    return Err(format!("bad server name {name}"));
                }
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return Err("url must start with http:// or https://".to_owned());
                }
                if servers.contains_key(&name) {
                    return Err(format!("{name} already exists"));
                }
                servers.insert(name.clone(), serde_json::json!({"url": url}));
                format!("added {name}")
            }
            UserEdit::AddCommand {
                name,
                command,
                args,
            } => {
                if !entry_name_ok(&name) {
                    return Err(format!("bad server name {name}"));
                }
                if command.is_empty() || command.contains('\0') {
                    return Err("command is empty".to_owned());
                }
                if servers.contains_key(&name) {
                    return Err(format!("{name} already exists"));
                }
                servers.insert(
                    name.clone(),
                    serde_json::json!({"command": command, "args": args}),
                );
                format!("added {name}")
            }
            UserEdit::Remove { name } => {
                if servers.remove(&name).is_none() {
                    return Err(format!("no entry {name}"));
                }
                format!("removed {name}")
            }
            UserEdit::SetDisabled { name, disabled } => {
                let entry = servers
                    .get_mut(&name)
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| format!("no entry {name}"))?;
                if disabled {
                    entry.insert("disabled".to_owned(), Value::Bool(true));
                    format!("disabled {name}")
                } else {
                    entry.remove("disabled");
                    format!("enabled {name}")
                }
            }
        }
    };
    save_user_config(&path, &document)?;
    Ok(message)
}

const CONFIG_SOURCES: [&str; 4] = [
    "~/.yi/mcp.json",
    ".mcp.json",
    ".vscode/mcp.json",
    ".cursor/mcp.json",
];

pub(crate) fn config_sources(home: &Path) -> impl Iterator<Item = (&'static str, PathBuf)> {
    CONFIG_SOURCES.into_iter().map(move |source| {
        let path = source
            .strip_prefix("~/")
            .map_or_else(|| Path::new(source).to_path_buf(), |rest| home.join(rest));
        (source, path)
    })
}

pub fn list_servers(home: &Path, store: &crate::sessions::SessionsStore) -> Value {
    let mut rows = Vec::new();
    for (source, path) in config_sources(home) {
        if !path.is_file() {
            continue;
        }
        let Ok(config) = load_config(&path) else {
            rows.push(serde_json::json!({"source": source, "error": "unreadable config"}));
            continue;
        };
        let Some(entries) = entries_of(&config) else {
            continue;
        };
        for (name, entry) in entries {
            let transport = if entry.get("url").is_some() {
                "http"
            } else {
                "stdio"
            };
            let session = crate::sessions::default_session_name(name);
            let state = store
                .get(&session)
                .and_then(|record| serde_json::to_value(record.state).ok())
                .unwrap_or(Value::Null);
            let tools = store.read_snapshot(&session).and_then(|snapshot| {
                snapshot
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(Vec::len)
            });
            rows.push(serde_json::json!({
                "name": name,
                "source": source,
                "path": path.display().to_string(),
                "transport": transport,
                "target": entry.get("url").or_else(|| entry.get("command")).cloned().unwrap_or(Value::Null),
                "enabled": entry.get("disabled").and_then(Value::as_bool) != Some(true),
                "session": session,
                "state": state,
                "tools": tools,
            }));
        }
    }
    Value::Array(rows)
}

#[cfg(test)]
mod tests {
    use super::{UserEdit, edit_user_config, resolve_server};

    #[test]
    fn disable_makes_the_loader_skip_the_entry() {
        let root = std::env::temp_dir().join(format!("yi-mcp-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".yi")).expect("dir");
        edit_user_config(
            &root,
            UserEdit::AddCommand {
                name: "fixture".to_owned(),
                command: "python3".to_owned(),
                args: Vec::new(),
            },
        )
        .expect("add");
        assert!(resolve_server("fixture", &root).is_ok());
        edit_user_config(
            &root,
            UserEdit::SetDisabled {
                name: "fixture".to_owned(),
                disabled: true,
            },
        )
        .expect("disable");
        let error = resolve_server("fixture", &root).expect_err("skipped");
        assert!(error.contains("disabled"), "{error}");
        edit_user_config(
            &root,
            UserEdit::SetDisabled {
                name: "fixture".to_owned(),
                disabled: false,
            },
        )
        .expect("enable");
        assert!(resolve_server("fixture", &root).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
