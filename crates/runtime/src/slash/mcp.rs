use crate::AgentSession;
use crate::fetch::McpEdit;
use crate::subagent::SubagentHost;

pub const MCP_VERBS: &[(&str, &str)] = &[
    ("list", "sessions"),
    ("test", "connect and list tools"),
    ("reconnect", "restart the session"),
    ("reload", "restart every session"),
    ("tools", "list tools"),
    ("call", "call a tool"),
    ("resources", "list resources"),
    ("read", "read a resource"),
    ("prompts", "list prompts"),
    ("close", "close the session"),
    ("login", "sign in"),
    ("logout", "sign out"),
    ("add", "add a server"),
    ("remove", "remove a server"),
    ("disable", "skip a server"),
    ("enable", "use a server"),
];

pub fn mcp_verb_takes_name(verb: &str) -> bool {
    matches!(
        verb,
        "test"
            | "reconnect"
            | "tools"
            | "call"
            | "resources"
            | "read"
            | "prompts"
            | "close"
            | "remove"
            | "disable"
            | "enable"
    )
}

pub fn mcp_config_entries(home: &std::path::Path) -> Vec<(String, bool, String)> {
    let path = home.join(".yi").join("mcp.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(servers) = value
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut names: Vec<(String, bool, String)> = servers
        .iter()
        .map(|(name, entry)| {
            let disabled = entry.get("disabled").and_then(serde_json::Value::as_bool) == Some(true);
            let target = entry
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| command_target(entry))
                .unwrap_or_default();
            (name.clone(), disabled, target)
        })
        .collect();
    names.sort();
    names
}

fn command_target(entry: &serde_json::Value) -> Option<String> {
    let command = entry.get("command")?.as_str()?;
    let args = entry
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if args.is_empty() {
        Some(command.to_owned())
    } else {
        Some(format!("{command} {args}"))
    }
}

const MCP_HELP: &str = "\
MCP
/mcp list
/mcp test <name>
/mcp reconnect <name>
/mcp reload
/mcp tools <name>
/mcp call <name> <tool> key:=value
/mcp resources <name>
/mcp read <name> <uri>
/mcp prompts <name>
/mcp close <name>
/mcp login <url>
/mcp logout <url>
/mcp add <name> --url <https-url>
/mcp add <name> -- <command> [args]
/mcp remove <name>
/mcp disable <name>
/mcp enable <name>
/<server>:<prompt> [key=value]";

enum McpAction {
    Notice(String),
    Calls(Vec<Vec<String>>),
    List,
    Prompt {
        server: String,
        name: String,
        tokens: Vec<String>,
    },
    Edit {
        edit: McpEdit,
        follow: Vec<Vec<String>>,
    },
}

pub fn mcp_line(
    session: &AgentSession,
    host: &SubagentHost,
    command: &str,
    args: &str,
) -> Option<String> {
    Some(run_mcp(session, host, classify(command, args)?))
}

fn classify(command: &str, args: &str) -> Option<McpAction> {
    if command == "mcp" {
        return Some(classify_mcp(args));
    }
    let (server, name) = command.split_once(':')?;
    if !entry_ok(server) || !entry_ok(name) {
        return None;
    }
    let tokens = args
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    Some(McpAction::Prompt {
        server: server.to_owned(),
        name: name.to_owned(),
        tokens,
    })
}

fn classify_mcp(args: &str) -> McpAction {
    let words: Vec<&str> = args.split_whitespace().collect();
    let verb = words.first().copied().unwrap_or("help");
    let rest = if words.is_empty() {
        &[][..]
    } else {
        &words[1..]
    };
    match verb {
        "help" => McpAction::Notice(MCP_HELP.to_owned()),
        "list" => McpAction::List,
        "reload" => McpAction::Calls(vec![vec!["reload".to_owned()]]),
        "test" => one_name(rest, "test").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec!["--json".to_owned(), "connect".to_owned(), name]])
        }),
        "reconnect" => one_name(rest, "reconnect").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec![
                "restart".to_owned(),
                format!("@{}", session_of(&name)),
            ]])
        }),
        "close" => one_name(rest, "close").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec![
                "close".to_owned(),
                format!("@{}", session_of(&name)),
            ]])
        }),
        "tools" => one_name(rest, "tools").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec![
                format!("@{}", session_of(&name)),
                "tools-list".to_owned(),
            ]])
        }),
        "resources" => one_name(rest, "resources").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec![
                format!("@{}", session_of(&name)),
                "resources-list".to_owned(),
            ]])
        }),
        "prompts" => one_name(rest, "prompts").map_or_else(McpAction::Notice, |name| {
            McpAction::Calls(vec![vec![
                format!("@{}", session_of(&name)),
                "prompts-list".to_owned(),
            ]])
        }),
        "read" => read_call(rest),
        "call" => call_call(rest),
        "login" | "logout" => auth_call(verb, rest),
        "add" => add_call(rest),
        "remove" => edit_name(rest, "remove", true, |name| McpEdit::Remove { name }),
        "disable" => edit_name(rest, "disable", false, |name| McpEdit::SetDisabled {
            name,
            disabled: true,
        }),
        "enable" => edit_name(rest, "enable", false, |name| McpEdit::SetDisabled {
            name,
            disabled: false,
        }),
        _ => McpAction::Notice(format!("unknown /mcp {verb}\n{MCP_HELP}")),
    }
}

fn one_name(rest: &[&str], verb: &str) -> Result<String, String> {
    match rest {
        [name] if entry_ok(name) => Ok((*name).to_owned()),
        _ => Err(format!("/mcp {verb} requires a server name")),
    }
}

fn read_call(rest: &[&str]) -> McpAction {
    let Some(name) = rest.first() else {
        return McpAction::Notice("/mcp read requires a server name and a uri".to_owned());
    };
    if !entry_ok(name) || rest.len() < 2 {
        return McpAction::Notice("/mcp read requires a server name and a uri".to_owned());
    }
    McpAction::Calls(vec![vec![
        format!("@{}", session_of(name)),
        "resources-read".to_owned(),
        rest[1..].join(" "),
    ]])
}

fn call_call(rest: &[&str]) -> McpAction {
    let Some((name, tool)) = rest.first().zip(rest.get(1)) else {
        return McpAction::Notice("/mcp call requires a server name and a tool".to_owned());
    };
    if !entry_ok(name) {
        return McpAction::Notice(format!("bad server name {name}"));
    }
    let mut argv = vec![
        format!("@{}", session_of(name)),
        "tools-call".to_owned(),
        (*tool).to_owned(),
    ];
    argv.extend(rest[2..].iter().map(|token| (*token).to_owned()));
    McpAction::Calls(vec![argv])
}

fn auth_call(verb: &str, rest: &[&str]) -> McpAction {
    let Some(url) = rest.first() else {
        return McpAction::Notice(format!("/mcp {verb} requires a url"));
    };
    if rest.len() != 1 {
        return McpAction::Notice(format!("/mcp {verb} takes one url"));
    }
    McpAction::Calls(vec![vec![verb.to_owned(), (*url).to_owned()]])
}

fn add_call(rest: &[&str]) -> McpAction {
    let Some(name) = rest.first() else {
        return McpAction::Notice("/mcp add requires a name".to_owned());
    };
    if !entry_ok(name) {
        return McpAction::Notice(format!("bad server name {name}"));
    }
    let edit = if rest.get(1) == Some(&"--url") && rest.len() == 3 {
        McpEdit::AddUrl {
            name: (*name).to_owned(),
            url: rest[2].to_owned(),
        }
    } else if rest.get(1) == Some(&"--") && rest.len() >= 3 {
        McpEdit::AddCommand {
            name: (*name).to_owned(),
            command: rest[2].to_owned(),
            args: rest[3..].iter().map(|token| (*token).to_owned()).collect(),
        }
    } else {
        return McpAction::Notice(
            "/mcp add <name> --url <url> or /mcp add <name> -- <command>".to_owned(),
        );
    };
    let server = (*name).to_owned();
    McpAction::Edit {
        edit,
        follow: vec![
            vec!["connect".to_owned(), server.clone()],
            vec![format!("@{}", session_of(&server)), "ping".to_owned()],
        ],
    }
}

fn edit_name(
    rest: &[&str],
    verb: &str,
    close: bool,
    edit: impl FnOnce(String) -> McpEdit,
) -> McpAction {
    let Ok(name) = one_name(rest, verb) else {
        return McpAction::Notice(format!("/mcp {verb} requires a server name"));
    };
    let follow = if close {
        vec![vec!["close".to_owned(), format!("@{}", session_of(&name))]]
    } else {
        Vec::new()
    };
    McpAction::Edit {
        edit: edit(name),
        follow,
    }
}

fn entry_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch))
}

fn session_of(server: &str) -> String {
    yi_types::mcp::session_name(server)
}

fn run_mcp(session: &AgentSession, host: &SubagentHost, action: McpAction) -> String {
    match action {
        McpAction::Notice(text) => text,
        McpAction::Calls(calls) => run_calls(host, calls),
        McpAction::List => list_notice(host),
        McpAction::Prompt {
            server,
            name,
            tokens,
        } => run_prompt(session, host, server, name, tokens),
        McpAction::Edit { edit, follow } => match host.mcp_edit(edit) {
            Ok(text) => {
                let rest = run_calls(host, follow);
                let head = format!("MCP\n{text}");
                if rest.is_empty() || rest.contains("unknown session") {
                    head
                } else {
                    format!("{head}\n{rest}")
                }
            }
            Err(error) => error,
        },
    }
}

fn run_calls(host: &SubagentHost, calls: Vec<Vec<String>>) -> String {
    let mut last = String::new();
    for call in calls {
        match host.mcp_invoke(&call) {
            Ok(text) => last = present(&call, &text),
            Err(error) => return error,
        }
    }
    last
}

fn list_notice(host: &SubagentHost) -> String {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let rows = mcp_config_entries(&home);
    let listed = match host.mcp_invoke(&["list".to_owned()]) {
        Ok(text) => text,
        Err(error) => return format!("MCP\n{error}"),
    };
    let states = session_states(&listed);
    if rows.is_empty() && states.is_empty() {
        return "MCP\nno servers in ~/.yi/mcp.json".to_owned();
    }
    let mut lines = vec!["MCP ~/.yi/mcp.json".to_owned()];
    for (name, disabled, target) in &rows {
        let state = states
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, state)| state.as_str());
        lines.push(server_line(name, *disabled, target, state));
    }
    for (name, state) in &states {
        if rows.iter().any(|(known, _, _)| known == name) {
            continue;
        }
        lines.push(server_line(name, false, "", Some(state)));
    }
    lines.join("\n")
}

fn session_states(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?.strip_prefix('@')?;
            let state = parts.next()?;
            Some((name.to_owned(), state.to_owned()))
        })
        .collect()
}

fn server_line(name: &str, disabled: bool, target: &str, state: Option<&str>) -> String {
    let kind = if target.starts_with("http://") || target.starts_with("https://") {
        "http"
    } else if target.is_empty() {
        ""
    } else {
        "stdio"
    };
    let (mark, label) = if disabled {
        ("◌", "disabled")
    } else {
        match state {
            Some("live") => ("●", "live"),
            Some(state @ ("unauthorized" | "expired")) => ("◌", state),
            Some("connecting") => ("◌", "connecting"),
            Some(other) => ("○", other),
            None => ("○", "not connected"),
        }
    };
    if kind.is_empty() {
        format!("{name}  {mark} {label}")
    } else {
        format!("{name}  {mark} {label}  {kind}")
    }
}

fn present(argv: &[String], text: &str) -> String {
    if argv.first().map(String::as_str) == Some("--json")
        && argv.get(1).map(String::as_str) == Some("connect")
    {
        return match connect_body(argv.get(2).map(String::as_str).unwrap_or(""), text) {
            Some(body) => {
                let name = argv.get(2).map(String::as_str).unwrap_or("");
                if name.is_empty() {
                    format!("MCP\n{body}")
                } else {
                    format!("MCP {name}\n{body}")
                }
            }
            None => text.to_owned(),
        };
    }
    format!("MCP {}\n{text}", card_title(argv))
}

fn card_title(argv: &[String]) -> String {
    let head = argv.first().map(String::as_str).unwrap_or("");
    if let Some(session) = head.strip_prefix('@') {
        return session.to_owned();
    }
    match head {
        "restart" | "close" => argv
            .get(1)
            .map(|name| name.trim_start_matches('@').to_owned())
            .unwrap_or_default(),
        "reload" => "reload".to_owned(),
        "login" | "logout" => head.to_owned(),
        other => other.to_owned(),
    }
}

fn connect_body(name: &str, text: &str) -> Option<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return None;
    };
    let server = value.get("server");
    let info = server
        .and_then(|item| item.pointer("/serverInfo/name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let version = server
        .and_then(|item| item.pointer("/serverInfo/version"))
        .and_then(serde_json::Value::as_str);
    let protocol = server
        .and_then(|item| item.get("protocolVersion"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let tools = server
        .and_then(|item| item.get("tools"))
        .and_then(serde_json::Value::as_array);
    let count = tools.map(Vec::len).unwrap_or(0);
    let mut lines = vec!["● connected".to_owned()];
    if !info.is_empty() {
        match version {
            Some(version) => lines.push(format!("{info} {version}")),
            None => lines.push(info.to_owned()),
        }
    }
    if !protocol.is_empty() {
        lines.push(format!("protocol {protocol}"));
    }
    lines.push(format!("tools {count}"));
    if let Some(tools) = tools {
        for tool in tools.iter().take(10) {
            let name = tool
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if !name.is_empty() {
                lines.push(format!("• {name}"));
            }
        }
        if count > 10 {
            lines.push(format!(
                "[…] 10 of {count} tools · cap 10 · /mcp tools {name}"
            ));
        }
    }
    Some(lines.join("\n"))
}

fn run_prompt(
    session: &AgentSession,
    host: &SubagentHost,
    server: String,
    name: String,
    tokens: Vec<String>,
) -> String {
    let mut argv = vec![
        "--json".to_owned(),
        format!("@{}", session_of(&server)),
        "prompt".to_owned(),
        name.clone(),
    ];
    argv.extend(tokens.iter().cloned());
    let fetched = match host.mcp_invoke(&argv) {
        Ok(text) => text,
        Err(error) if error.contains("unknown session") => {
            if let Err(error) = host.mcp_invoke(&["connect".to_owned(), server.clone()]) {
                return error;
            }
            match host.mcp_invoke(&argv) {
                Ok(text) => text,
                Err(error) => return error,
            }
        }
        Err(error) => return error,
    };
    let (body, skipped) = match prompt_body(&fetched) {
        Ok(parts) => parts,
        Err(error) => return error,
    };
    let slash = if tokens.is_empty() {
        format!("/{server}:{name}")
    } else {
        format!("/{server}:{name} {}", tokens.join(" "))
    };
    let skipped = if skipped.is_empty() {
        String::new()
    } else {
        format!("skipped: {}", skipped.join(", "))
    };
    if body.is_empty() {
        return if skipped.is_empty() {
            "prompt returned no text".to_owned()
        } else {
            skipped
        };
    }
    match session.prompt_mcp(&slash, &format!("mcp:{server}"), &body) {
        Ok(()) => {
            if skipped.is_empty() {
                slash
            } else {
                format!("{slash}\n{skipped}")
            }
        }
        Err(error) => format!("/{server}:{name}: {error}"),
    }
}

fn prompt_body(json: &str) -> Result<(String, Vec<String>), String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| format!("prompt reply: {error}"))?;
    let mut parts = Vec::new();
    let mut skipped = Vec::new();
    let Some(messages) = value.get("messages").and_then(serde_json::Value::as_array) else {
        return Ok((String::new(), skipped));
    };
    for message in messages {
        let items: Vec<&serde_json::Value> = match message.get("content") {
            Some(serde_json::Value::Array(items)) => items.iter().collect(),
            Some(item) => vec![item],
            None => continue,
        };
        for item in items {
            match item.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(serde_json::Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some("resource") => {
                    match item
                        .pointer("/resource/text")
                        .and_then(serde_json::Value::as_str)
                    {
                        Some(text) => parts.push(text.to_owned()),
                        None => skipped.push("resource".to_owned()),
                    }
                }
                Some(kind) => skipped.push(kind.to_owned()),
                None => skipped.push("unknown".to_owned()),
            }
        }
    }
    Ok((parts.join("\n\n"), skipped))
}
