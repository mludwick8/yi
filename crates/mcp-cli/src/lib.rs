#![forbid(unsafe_code)]
#![deny(clippy::string_slice)]

pub mod args;
pub mod callargs;
pub mod client;
pub mod config;
pub mod edit;
pub mod grep;
pub mod http;
pub mod oauth;
pub mod output;
pub mod profiles;
pub mod sessions;
pub mod stdio;
pub mod tokens;

use std::path::PathBuf;

use serde_json::{Map, Value, json};
use yi_types::mcp::{McpServerSpec, McpSessionState};

use args::{Command, Flags, SchemaMode, SessionOp};
use client::Op;
use profiles::ProfilesStore;
use sessions::SessionsStore;
use tokens::{TokenStore, Tokens};

pub const SKILL: &str = include_str!("SKILL.md");

const HELP: &str = "yi mcp — MCP client (stateless: each command connects, runs, exits)

Commands:
  connect <server> [@session]   connect and snapshot tools (<server>: config
                                entry name, <file>:<entry>, config path, or URL)
                                [--profile <name> | --no-profile]
                                (a stdio server starts in ~/.yi: its command is an
                                absolute path or on PATH)
  login <server-url>            OAuth 2.1 + PKCE login; tokens go to the OS
                                keychain (mcp.tokenStore config: keychain|file)
                                [--profile <name>] [--scopes a,b] [--client-id id] [--no-browser]
  logout <server-url>           delete stored tokens [--profile <name>] [--purge]
  close @session                mark a session disconnected
  restart @session              reconnect and refresh the snapshot
  grep <pattern> [-m <n>]       search cached tools/instructions, all sessions
  @session tools-list           list tools
  @session tools-get <name> [--schema <file>] [--schema-mode strict|compatible]
  @session tools-call <name> [key:=value ... | '<json>' | <stdin]
  @session resources-read <uri>  read one resource
  @session resources-list | prompts-list | prompt <name> [key=value | positional]
  @session ping | close | restart | grep <pattern>
  list                          sessions in ~/.yi/mcp
  reload                        restart every stored session
  help --skill                  print the agent-facing skill document

Options: --json (MCP-spec JSON on stdout), --max-chars <n> (truncate non-JSON)
Exit codes: 0 ok, 1 grep-no-match, 2 usage, 3 server failure";

pub type Arguments = Result<Map<String, Value>, String>;
pub type Outcome = Result<Value, String>;

/// What runs around one `tools-call`; yi-cli implements it with Yi's Claude Code hooks.
pub trait CallHooks {
    fn before(&self, server: &str, tool: &str, arguments: Map<String, Value>) -> Arguments;
    fn after(&self, call: (&str, &str, &Map<String, Value>), outcome: Outcome) -> Outcome;
}

fn prompt_text(value: &Value) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut skipped = Vec::new();
    let Some(messages) = value.get("messages").and_then(Value::as_array) else {
        return (String::new(), skipped);
    };
    for message in messages {
        let items: Vec<&Value> = match message.get("content") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(item) => vec![item],
            None => continue,
        };
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some("resource") => match item.pointer("/resource/text").and_then(Value::as_str) {
                    Some(text) => parts.push(text.to_owned()),
                    None => skipped.push("resource".to_owned()),
                },
                Some(kind) => skipped.push(kind.to_owned()),
                None => skipped.push("unknown".to_owned()),
            }
        }
    }
    (parts.join("\n\n"), skipped)
}

fn fail(message: &str, code: i32) -> i32 {
    eprintln!("error: {message}");
    code
}

fn show(flags: &Flags, value: &Value, human: String) {
    if flags.json {
        output::emit(value, true, flags.max_chars);
    } else {
        println!("{human}");
    }
}

pub(crate) fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// Invariant: `run` fills this before dispatch. yi-cli owns the one strict config read (§17.1),
/// so this crate never opens the file; a second reader could disagree with the first.
static TOKEN_STORE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn token_store() -> Tokens {
    let configured = TOKEN_STORE.get().and_then(Option::as_deref);
    Tokens::new(
        TokenStore::from_config(configured),
        sessions::mcp_root(&home_dir()),
    )
}

/// Bearer token for an HTTP spec via its OAuth profile; stdio needs none. Never triggers a
/// login: a missing or dead credential is an error that names the login command.
fn auth_for(spec: &McpServerSpec, profile_name: Option<&str>) -> Result<Option<String>, String> {
    let McpServerSpec::Http { url } = spec else {
        return Ok(None);
    };
    let profiles = ProfilesStore::open(sessions::mcp_root(&home_dir()));
    let name = profile_name.unwrap_or("default");
    let Some(profile) = profiles.get(name, url) else {
        return Ok(None);
    };
    let agent = ureq::AgentBuilder::new().build();
    oauth::access_token(&agent, &profile, &token_store()).map(Some)
}

fn snapshot_from(connected: &Value) -> Value {
    json!({
        "tools": connected.get("tools").cloned().unwrap_or(Value::Array(Vec::new())),
        "instructions": connected.get("instructions").cloned().unwrap_or(Value::Null),
    })
}

fn do_connect(
    store: &mut SessionsStore,
    server: &str,
    session: Option<String>,
    profile: Option<&str>,
    no_profile: bool,
    flags: &Flags,
    version: &str,
) -> i32 {
    let (entry_name, spec) = match config::resolve_server(server, &home_dir()) {
        Ok(found) => found,
        Err(error) => return fail(&error, 2),
    };
    let auth = if no_profile {
        None
    } else {
        match auth_for(&spec, profile) {
            Ok(token) => token,
            Err(error) => return fail(&error, 3),
        }
    };
    let name = session.unwrap_or_else(|| sessions::default_session_name(&entry_name));
    let mut record = sessions::new_record(&name, spec.clone());
    record
        .extra
        .insert("server".to_owned(), Value::String(entry_name.clone()));
    if let Some(profile) = profile {
        record
            .extra
            .insert("profile".to_owned(), Value::String(profile.to_owned()));
    }
    if no_profile {
        record
            .extra
            .insert("noProfile".to_owned(), Value::Bool(true));
    }
    let _ = store.upsert(&record);
    match client::one_shot_with_auth(&spec, Op::Discover, auth, version) {
        Ok(connected) => {
            record.state = McpSessionState::Live;
            record.protocol_version = connected
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned);
            record.server_name = connected
                .pointer("/serverInfo/name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            record.instructions = connected
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::to_owned);
            record.updated_at = sessions::now_ms();
            if let Err(error) = store.upsert(&record) {
                return fail(&error, 3);
            }
            let _ = store.write_snapshot(&name, &snapshot_from(&connected));
            let shown = if flags.json {
                json!({"session": format!("@{name}"), "state": "live", "server": connected})
            } else {
                let tools = connected
                    .get("tools")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let noun = if tools == 1 { "tool" } else { "tools" };
                let server =
                    (record.server_name.as_deref()).map_or_else(String::new, |n| format!(" · {n}"));
                let capabilities = (connected.get("capabilities").and_then(Value::as_object))
                    .map(|found| found.keys().cloned().collect::<Vec<_>>().join(", "));
                let facts = [
                    ("capabilities", capabilities),
                    ("instructions", record.instructions.clone()),
                ]
                .into_iter()
                .filter_map(|(label, text)| {
                    text.filter(|text| !text.is_empty())
                        .map(|text| format!("\n{label}: {text}"))
                })
                .collect::<String>();
                let cut = match tools {
                    0 if connected.pointer("/capabilities/tools").is_none() => None,
                    0 => Some("the server offers tools; connect listed none".to_owned()),
                    n => Some(format!("{n} {noun} not printed")),
                }
                .map_or_else(String::new, |what| {
                    format!("\n[…] {what} · list them: yi mcp @{name} tools-list")
                });
                Value::String(format!("@{name} live{server}{facts}{cut}"))
            };
            output::emit(&shown, flags.json, flags.max_chars);
            0
        }
        Err(error) => {
            let state = if error.contains(http::UNAUTHORIZED_MARKER) {
                McpSessionState::Unauthorized
            } else {
                McpSessionState::Disconnected
            };
            let unauthorized = state == McpSessionState::Unauthorized;
            let _ = store.set_state(&name, state);
            if unauthorized {
                return fail(
                    &format!("@{name}: unauthorized. Run: yi mcp login {server}"),
                    3,
                );
            }
            fail(&format!("@{name}: {error}"), 3)
        }
    }
}

fn compare_schema(
    actual_tool: Option<&Value>,
    schema: &std::path::Path,
    mode: SchemaMode,
) -> Result<(), String> {
    let Some(actual) = actual_tool else {
        return Err("tool not found".to_owned());
    };
    let expected_text = std::fs::read_to_string(schema)
        .map_err(|error| format!("cannot read {}: {error}", schema.display()))?;
    let expected: Value = serde_json::from_str(&expected_text)
        .map_err(|error| format!("bad JSON in {}: {error}", schema.display()))?;
    output::schema_compatible(&expected, actual, mode == SchemaMode::Strict)
}

fn find_tool(listing: &Value, name: &str) -> Option<Value> {
    listing
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
                .cloned()
        })
}

fn do_session_op(
    store: &mut SessionsStore,
    session: &str,
    op: SessionOp,
    flags: &Flags,
    hooks: Option<&dyn CallHooks>,
    version: &str,
) -> i32 {
    let record = match store.get(session) {
        Some(record) => record,
        None => {
            return fail(
                &format!("unknown session @{session} (yi mcp connect <server> @{session})"),
                2,
            );
        }
    };
    let spec = record.spec.clone();
    let profile_name = record
        .extra
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let skip_auth = record
        .extra
        .get("noProfile")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auth = if skip_auth {
        None
    } else {
        match auth_for(&spec, profile_name.as_deref()) {
            Ok(token) => token,
            Err(error) => return fail(&error, 3),
        }
    };
    let run = |store: &mut SessionsStore, client_op: Op| -> Result<Value, String> {
        let result = client::one_shot_with_auth(&spec, client_op, auth.clone(), version);
        let state = match &result {
            Ok(_) => McpSessionState::Live,
            Err(error) if error.contains(http::UNAUTHORIZED_MARKER) => {
                McpSessionState::Unauthorized
            }
            Err(_) => McpSessionState::Disconnected,
        };
        let _ = store.set_state(session, state);
        result
    };
    let outcome = match op {
        SessionOp::ToolsList => run(store, Op::ToolsList).inspect(|listing| {
            let _ = store.write_snapshot(
                session,
                &json!({"tools": listing.get("tools").cloned().unwrap_or_default()}),
            );
        }),
        SessionOp::ToolsGet { name, schema, mode } => {
            run(store, Op::ToolsList).and_then(|listing| {
                let tool = find_tool(&listing, &name);
                if let Some(schema) = schema {
                    compare_schema(tool.as_ref(), &schema, mode)?;
                }
                tool.ok_or_else(|| format!("tool {name} not found"))
            })
        }
        SessionOp::ToolsCall { name, args } => match callargs::resolve(&args) {
            Ok(arguments) => match hooks {
                None => run(store, Op::ToolsCall { name, arguments }),
                Some(hooks) => {
                    let server = record.extra.get("server").and_then(Value::as_str);
                    let server = server.unwrap_or(&record.name).to_owned();
                    (hooks.before(&server, &name, arguments)).and_then(|sent| {
                        let (tool, arguments) = (name.clone(), sent.clone());
                        let outcome = run(
                            store,
                            Op::ToolsCall {
                                name: tool,
                                arguments,
                            },
                        );
                        hooks.after((&server, &name, &sent), outcome)
                    })
                }
            },
            Err(error) => return fail(&error, 2),
        },
        SessionOp::ResourcesList => run(store, Op::ResourcesList),
        SessionOp::ResourcesRead { uri } => run(store, Op::ResourcesRead { uri }),
        SessionOp::PromptsList => run(store, Op::PromptsList),
        SessionOp::Prompt { name, tokens } => {
            return match run(store, Op::PromptsGet { name, tokens }) {
                Ok(value) => {
                    if flags.json {
                        output::emit(&value, true, flags.max_chars);
                    } else {
                        let (text, skipped) = prompt_text(&value);
                        if skipped.is_empty() {
                            println!("{text}");
                        } else {
                            println!("{text}\nskipped: {}", skipped.join(", "));
                        }
                    }
                    0
                }
                Err(error) if error.starts_with("missing ") => {
                    fail(&format!("@{session}: {error}"), 2)
                }
                Err(error) => fail(&format!("@{session}: {error}"), 3),
            };
        }
        SessionOp::Ping => run(store, Op::Ping),
        SessionOp::Grep { pattern } => {
            return do_grep(store, &[session.to_owned()], &pattern, None, flags);
        }
        SessionOp::Close | SessionOp::Restart => return fail("unreachable", 2),
    };
    match outcome {
        Ok(value) => {
            if !flags.json
                && let Some(text) = speak(session, &value)
            {
                println!("{text}");
            } else {
                output::emit(&value, flags.json, flags.max_chars);
            }
            0
        }
        Err(error) => fail(&format!("@{session}: {error}"), 3),
    }
}

fn speak(session: &str, value: &Value) -> Option<String> {
    if let Some(tools) = value.get("tools").and_then(Value::as_array) {
        return Some(named_lines("tool", tools, "name", ""));
    }
    if value.get("resources").is_some() || value.get("resourceTemplates").is_some() {
        return Some(resource_lines(value));
    }
    if let Some(prompts) = value.get("prompts").and_then(Value::as_array) {
        return Some(prompt_lines(session, prompts));
    }
    if value.get("ok").and_then(Value::as_bool) == Some(true)
        && value.get("protocolVersion").is_some()
    {
        let protocol = value
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Some(format!("ok · protocol {protocol}"));
    }
    if let Some(content) = value.get("content").and_then(Value::as_array) {
        return Some(content_lines(
            content,
            value.get("isError").and_then(Value::as_bool) == Some(true),
        ));
    }
    if let Some(contents) = value.get("contents").and_then(Value::as_array) {
        return Some(content_lines(contents, false));
    }
    None
}

fn named_lines(kind: &str, rows: &[Value], name: &str, detail: &str) -> String {
    if rows.is_empty() {
        return format!("no {kind}s");
    }
    let mut lines = vec![count_word(rows.len(), kind)];
    for row in rows {
        let label = row.get(name).and_then(Value::as_str).unwrap_or("");
        if label.is_empty() {
            continue;
        }
        match row.get(detail).and_then(Value::as_str) {
            Some(detail) if !detail.is_empty() => lines.push(format!("• {label} — {detail}")),
            _ => lines.push(format!("• {label}")),
        }
    }
    lines.join("\n")
}

fn count_word(count: usize, kind: &str) -> String {
    if count == 1 {
        format!("1 {kind}")
    } else {
        format!("{count} {kind}s")
    }
}

fn resource_lines(value: &Value) -> String {
    let resources = value
        .get("resources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = named_lines("resource", resources, "uri", "description");
    let templates = value
        .get("resourceTemplates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !templates.is_empty() {
        if lines == "no resources" {
            lines.clear();
        } else {
            lines.push('\n');
        }
        lines.push_str(&named_lines(
            "template",
            &templates,
            "uriTemplate",
            "description",
        ));
    }
    lines
}

fn prompt_lines(session: &str, prompts: &[Value]) -> String {
    if prompts.is_empty() {
        return "no prompts".to_owned();
    }
    let mut lines = vec![count_word(prompts.len(), "prompt")];
    for prompt in prompts {
        let name = prompt.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let description = prompt
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if description.is_empty() {
            lines.push(format!("• /{session}:{name}"));
        } else {
            lines.push(format!("• /{session}:{name} — {description}"));
        }
        let arguments = prompt
            .get("arguments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for argument in arguments {
            let label = argument.get("name").and_then(Value::as_str).unwrap_or("");
            if label.is_empty() {
                continue;
            }
            let required = argument.get("required").and_then(Value::as_bool) == Some(true);
            let mark = if required { " *" } else { "" };
            lines.push(format!("  {label}{mark}"));
        }
    }
    lines.join("\n")
}

fn content_lines(rows: &[Value], error: bool) -> String {
    let mut parts = Vec::new();
    let mut skipped = Vec::new();
    for item in rows {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => match item.get("text").and_then(Value::as_str) {
                Some(text) => parts.push(text.to_owned()),
                None => skipped.push("text".to_owned()),
            },
            Some(kind) => skipped.push(kind.to_owned()),
            None => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parts.push(text.to_owned());
                }
            }
        }
    }
    let mut text = parts.join("\n\n");
    if error && !text.is_empty() {
        text = format!("error: {text}");
    }
    if !skipped.is_empty() {
        let note = format!("skipped: {}", skipped.join(", "));
        if text.is_empty() {
            text = note;
        } else {
            text = format!("{text}\n{note}");
        }
    }
    if text.is_empty() {
        "empty result".to_owned()
    } else {
        text
    }
}

fn state_name(state: &McpSessionState) -> String {
    match serde_json::to_value(state) {
        Ok(Value::String(text)) => text,
        _ => "unknown".to_owned(),
    }
}

fn list_sessions(store: &SessionsStore, flags: &Flags) -> i32 {
    let mut names = store.names();
    names.sort();
    if names.is_empty() {
        if flags.json {
            println!("[]");
        } else {
            println!("no sessions");
        }
        return 0;
    }
    let rows: Vec<Value> = names
        .iter()
        .map(|name| {
            let state = store
                .get(name)
                .map(|record| state_name(&record.state))
                .unwrap_or_else(|| "unknown".to_owned());
            json!({"session": format!("@{name}"), "state": state})
        })
        .collect();
    if flags.json {
        output::emit(&Value::Array(rows), true, flags.max_chars);
        return 0;
    }
    for row in &rows {
        let session = row.get("session").and_then(Value::as_str).unwrap_or("");
        let state = row.get("state").and_then(Value::as_str).unwrap_or("");
        println!("{session} {state}");
    }
    0
}

fn restart_session(
    store: &mut SessionsStore,
    session: &str,
    version: &str,
) -> Result<Value, String> {
    let record = store
        .get(session)
        .ok_or_else(|| format!("unknown session @{session}"))?;
    let _ = store.set_state(session, McpSessionState::Connecting);
    match client::one_shot(&record.spec, Op::Discover, version) {
        Ok(connected) => {
            let _ = store.set_state(session, McpSessionState::Live);
            let _ = store.write_snapshot(session, &snapshot_from(&connected));
            Ok(json!({"session": format!("@{session}"), "state": "live"}))
        }
        Err(error) => {
            let _ = store.set_state(session, McpSessionState::Expired);
            Err(format!("@{session}: {error}"))
        }
    }
}

fn reload_sessions(store: &mut SessionsStore, flags: &Flags, version: &str) -> i32 {
    let mut names = store.names();
    names.sort();
    if names.is_empty() {
        println!("no sessions");
        return 0;
    }
    let mut rows = Vec::new();
    let mut failed = None;
    for name in names {
        match restart_session(store, &name, version) {
            Ok(value) => rows.push(value),
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    if flags.json {
        output::emit(&Value::Array(rows), true, flags.max_chars);
    } else {
        for row in &rows {
            let session = row.get("session").and_then(Value::as_str).unwrap_or("");
            let state = row.get("state").and_then(Value::as_str).unwrap_or("");
            println!("{session} {state}");
        }
    }
    match failed {
        Some(error) => fail(&error, 3),
        None => 0,
    }
}

fn do_grep(
    store: &SessionsStore,
    sessions: &[String],
    pattern: &str,
    max_results: Option<usize>,
    flags: &Flags,
) -> i32 {
    match grep::grep_sessions(store, sessions, pattern, max_results) {
        Some(results) => {
            output::emit(&results, flags.json, flags.max_chars);
            0
        }
        None => {
            if flags.json {
                println!("[]");
            } else {
                println!("no matches");
            }
            1
        }
    }
}

/// Entry point for the `yi mcp` subcommand. The `mcp.enabled` gate lives in
/// the caller (yi-cli) — this crate assumes it was consulted.
pub fn run(
    raw_args: &[String],
    configured_token_store: Option<&str>,
    hooks: Option<&dyn CallHooks>,
    version: &str,
) -> i32 {
    let _already_set = TOKEN_STORE.set(configured_token_store.map(str::to_owned));
    let parsed = match args::parse(raw_args) {
        Ok(parsed) => parsed,
        Err(error) => return fail(&format!("{error} · run: yi mcp help"), 2),
    };
    let mut store = SessionsStore::open(sessions::mcp_root(&home_dir()));
    match parsed.command {
        Command::Help => {
            println!("{HELP}");
            0
        }
        Command::Servers => {
            output::emit(
                &config::list_servers(&home_dir(), &store),
                parsed.flags.json,
                parsed.flags.max_chars,
            );
            0
        }
        Command::Add {
            name,
            target,
            project,
        } => {
            let path = edit::scope_path(project, &home_dir());
            let done = edit::entry_from(&target).and_then(|entry| edit::add(&path, &name, entry));
            match done {
                Ok(()) => {
                    output::emit(
                        &json!({"server": name, "path": path.display().to_string(), "state": "added"}),
                        parsed.flags.json,
                        parsed.flags.max_chars,
                    );
                    0
                }
                Err(error) => fail(&error, 2),
            }
        }
        Command::Remove { name } => {
            let done = edit::owner(&name, &home_dir()).and_then(|path| {
                edit::remove(&path, &name)?;
                Ok(path)
            });
            match done {
                Ok(path) => {
                    output::emit(
                        &json!({"server": name, "path": path.display().to_string(), "state": "removed"}),
                        parsed.flags.json,
                        parsed.flags.max_chars,
                    );
                    0
                }
                Err(error) => fail(&error, 2),
            }
        }
        Command::SetDisabled { name, disabled } => {
            let done = edit::owner(&name, &home_dir()).and_then(|path| {
                edit::set_disabled(&path, &name, disabled)?;
                Ok(path)
            });
            match done {
                Ok(path) => {
                    let state = if disabled { "disabled" } else { "enabled" };
                    output::emit(
                        &json!({"server": name, "path": path.display().to_string(), "state": state}),
                        parsed.flags.json,
                        parsed.flags.max_chars,
                    );
                    0
                }
                Err(error) => fail(&error, 2),
            }
        }
        Command::Skill => {
            println!("{SKILL}");
            0
        }
        Command::Connect {
            server,
            session,
            profile,
            no_profile,
        } => do_connect(
            &mut store,
            &server,
            session,
            profile.as_deref(),
            no_profile,
            &parsed.flags,
            version,
        ),
        Command::Login {
            server,
            profile,
            scopes,
            client_id,
            no_browser,
        } => {
            let agent = ureq::AgentBuilder::new().build();
            let options = oauth::LoginOptions {
                profile: profile.clone(),
                scopes,
                client_id,
                no_browser,
            };
            match oauth::login(&agent, &server, &options) {
                Ok((record, credential)) => {
                    let key = oauth::profile_key(&record.name, &record.server_url);
                    let mut profiles = ProfilesStore::open(sessions::mcp_root(&home_dir()));
                    if let Err(error) = profiles
                        .upsert(&record)
                        .and_then(|()| token_store().save(&key, &credential))
                    {
                        return fail(&error, 3);
                    }
                    show(
                        &parsed.flags,
                        &json!({
                            "profile": record.name,
                            "server": record.server_url,
                            "issuer": record.issuer,
                            "state": "authorized",
                        }),
                        format!("logged in to {}", record.server_url),
                    );
                    0
                }
                Err(error) => fail(&error, 3),
            }
        }
        Command::Logout {
            server,
            profile,
            purge,
        } => {
            let key = oauth::profile_key(&profile, &server);
            if let Err(error) = token_store().delete(&key) {
                return fail(&error, 3);
            }
            if purge {
                let mut profiles = ProfilesStore::open(sessions::mcp_root(&home_dir()));
                if let Err(error) = profiles.remove(&profile, &server) {
                    return fail(&error, 3);
                }
            }
            show(
                &parsed.flags,
                &json!({"profile": profile, "server": server, "state": "logged_out"}),
                format!("logged out of {server}"),
            );
            0
        }
        Command::Close { session } => {
            match store.set_state(&session, McpSessionState::Disconnected) {
                Ok(()) => {
                    show(
                        &parsed.flags,
                        &json!({"session": format!("@{session}"), "state": "disconnected"}),
                        format!("closed @{session}"),
                    );
                    0
                }
                Err(error) => fail(&error, 2),
            }
        }
        Command::Restart { session } => match restart_session(&mut store, &session, version) {
            Ok(value) => {
                let session_name = value.get("session").and_then(Value::as_str).unwrap_or("");
                let state = value.get("state").and_then(Value::as_str).unwrap_or("");
                show(
                    &parsed.flags,
                    &value,
                    format!("reconnected {session_name} · {state}"),
                );
                0
            }
            Err(error) => fail(
                &error,
                if error.starts_with("unknown session") {
                    2
                } else {
                    3
                },
            ),
        },
        Command::List => list_sessions(&store, &parsed.flags),
        Command::Reload => reload_sessions(&mut store, &parsed.flags, version),
        Command::Grep {
            pattern,
            max_results,
        } => {
            let names = store.names();
            do_grep(&store, &names, &pattern, max_results, &parsed.flags)
        }
        Command::Session { session, op } => {
            do_session_op(&mut store, &session, op, &parsed.flags, hooks, version)
        }
    }
}

#[cfg(test)]
mod speak_tests {
    use super::speak;
    use serde_json::json;

    #[test]
    fn lists_and_calls_speak_names_and_text() {
        let tools = speak(
            "fixture",
            &json!({"tools": [{"name": "echo", "description": "Repeats."}]}),
        )
        .expect("tools");
        assert_eq!(tools, "1 tool\n• echo");
        let prompts = speak(
            "fixture",
            &json!({"prompts": [{"name": "echo", "description": "Repeats path.", "arguments": [{"name": "path", "required": true}]}]}),
        )
        .expect("prompts");
        assert_eq!(
            prompts,
            "1 prompt\n• /fixture:echo — Repeats path.\n  path *"
        );
        let called = speak(
            "fixture",
            &json!({"content": [{"type": "text", "text": "hi"}], "isError": false}),
        )
        .expect("call");
        assert_eq!(called, "hi");
        let ping = speak(
            "fixture",
            &json!({"ok": true, "protocolVersion": "2025-11-25"}),
        )
        .expect("ping");
        assert_eq!(ping, "ok · protocol 2025-11-25");
    }
}
