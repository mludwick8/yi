//! The slash verbs the solo TUI and the ACP worker both route here.

use crate::fetch::McpEdit;
use crate::subagent::SubagentHost;
use crate::{AgentSession, PermissionMode};

/// The verbs a host advertises; `/pr` and `/base` still answer, as pointers to `/land`.
pub const SESSION_VERBS: [&str; 17] = [
    "advisor",
    "plan",
    "goal",
    "permissions",
    "compact",
    "lanes",
    "land",
    "discard",
    "heartbeat",
    "watch",
    "todo",
    "learn",
    "queue",
    "quota",
    "plugins",
    "mcp",
    "local",
];

pub fn split(line: &str) -> (&str, &str) {
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(head, rest)| (head, rest.trim()))
}

pub fn undo(session: &AgentSession, cwd: &std::path::Path) -> String {
    if let Err(error) = crate::ensure_idle(session) {
        return format!("/undo: {error}; stop it first");
    }
    let Some(store) = session.store() else {
        return "/undo: this session has no store to read checkpoints from".to_owned();
    };
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    match crate::undo(&store, cwd, &home) {
        crate::UndoOutcome::Restored { changes, scoped } => {
            format!("/undo: {}", crate::describe_undo(&changes, scoped))
        }
        // Scoped to this session on purpose: undoing a turn the reader never saw is not what
        // the word means. An earlier session's turns stay reachable, just not from here.
        crate::UndoOutcome::NoCheckpoint => {
            "/undo: this session has taken no turn yet — `yi undo` restores an earlier session"
                .to_owned()
        }
        crate::UndoOutcome::Failed(error) => format!("/undo failed: {error}"),
    }
}

pub fn sessions_listing(listed: &[yi_types::wire::SessionMetadata]) -> String {
    if listed.is_empty() {
        return "no sessions for this directory".to_owned();
    }
    let now = yi_session::now_ms();
    listed
        .iter()
        .map(|metadata| {
            format!(
                "{}  {:>8}  {}",
                metadata.id,
                yi_session::age_label(now.saturating_sub(metadata.created_at)),
                metadata.name.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn run(session: &AgentSession, command: &str, args: &str) -> Option<String> {
    Some(match command {
        "quota" => crate::quota_view::verb(session, args),
        "advisor" => advisor(session, args),
        "plan" => plan(session),
        "goal" => goal(session),
        "permissions" => permissions(session, args),
        "lanes" => lane_verb(session, "lanes", args),
        "land" => lane_verb(session, "land", args),
        "pr" => lane_verb(session, "pr", args),
        "base" => lane_verb(session, "base", args),
        "discard" => lane_verb(session, "discard", args),
        "heartbeat" => heartbeat(session, args),
        "watch" => watch(session, args),
        "todo" => todo(session, args),
        "learn" => learn(session, args),
        "queue" => queue(session, args),
        "plugins" | "mcp" => match std::env::var_os("HOME") {
            Some(home) => crate::manage::verb(std::path::Path::new(&home), command, args),
            None => format!("/{command}: HOME is not set"),
        },
        "local" => match yi_tools::plugin::home() {
            Some(home) => format!("/local\n{}", crate::local::verb(&home, args)),
            None => "/local: HOME is not set".to_owned(),
        },
        _ => return None,
    })
}

/// Invariant: the verb writes nothing itself; the turn it starts follows the learn skill, which
/// writes memory and the refine queue only, never a prompt, rule or skill.
pub const LEARN: &str = "/learn: read(\"yi://skills/learn\") and follow it over this session: save what should outlive it as memory, and queue at most three refine variants, each quoting the line of this session that backs it.";

/// A follow-up, not a steer: it waits for the running turn to finish, and starts one when idle.
fn queue(session: &AgentSession, args: &str) -> String {
    let text = args.trim();
    if text.is_empty() {
        return "/queue needs the message to run next".to_owned();
    }
    if session.follow_up_message(crate::session::task(text)) {
        "/queue: queued to run after this turn".to_owned()
    } else {
        "/queue: started".to_owned()
    }
}

fn learn(session: &AgentSession, args: &str) -> String {
    let text = format!("{LEARN} {args}");
    if session.status() == crate::Status::Idle && session.prompt(&text).is_ok() {
        return "/learn: reading this session for memories and refine variants".to_owned();
    }
    session.follow_up(&text);
    "/learn: queued to run after this turn".to_owned()
}

fn todo(session: &AgentSession, args: &str) -> String {
    use crate::todo::{Op, Target, TodoError, text};
    let Some(todos) = session.todos() else {
        return "/todo: no todo list is attached to this session".to_owned();
    };
    match args {
        "" => {
            todos.resync();
            text::render(&todos.list())
        }
        "clear" => {
            todos.resync();
            let total = todos.list().progress().total;
            if total == 0 {
                return "no todos to clear".to_owned();
            }
            match todos.apply_as(
                Op::Rm {
                    target: Target::All,
                },
                None,
                "user",
            ) {
                Ok(_) => format!("cleared {total} todos"),
                Err(TodoError::Mirrored { plan }) => format!(
                    "/todo clear: the list is plan {plan}'s view and stays until the plan closes (/plan shows it)"
                ),
                Err(error) => format!("/todo clear: {error}"),
            }
        }
        _ => "/todo [clear]".to_owned(),
    }
}

fn heartbeat(session: &AgentSession, args: &str) -> String {
    let Some(service) = session.heartbeat_service() else {
        return "/heartbeat: no scheduler is attached to this session".to_owned();
    };
    service
        .run(args)
        .unwrap_or_else(|error| format!("/heartbeat: {error}"))
}

fn watch(session: &AgentSession, args: &str) -> String {
    let Some(service) = session.heartbeat_service() else {
        return "/watch: no scheduler is attached to this session".to_owned();
    };
    let now_ms = yi_session::now_ms();
    let (verb, rest) = split(args.trim());
    match verb {
        "" | "list" => {
            let jobs = service.watch_jobs();
            let refs: Vec<&yi_types::schedule::Job> = jobs.iter().collect();
            crate::schedule::watcher::render_list(&refs, now_ms)
        }
        "show" if !rest.is_empty() => {
            let jobs = service.watch_jobs();
            match jobs.iter().find(|job| job.id == rest) {
                Some(job) => crate::schedule::watcher::render_detail(job, now_ms),
                None => format!("/watch: no watcher with id {rest:?} in this session"),
            }
        }
        "check" if !rest.is_empty() => {
            let todos = session.todos();
            let checker = session.checker(std::path::Path::new(&service.cwd));
            service
                .check_watcher_now(rest, todos.as_deref(), &checker, now_ms)
                .unwrap_or_else(|error| format!("/watch: {error}"))
        }
        "cancel" if !rest.is_empty() => service
            .cancel_watcher(rest, now_ms)
            .unwrap_or_else(|error| format!("/watch: {error}")),
        _ => "/watch [list | show <id> | check <id> | cancel <id>]".to_owned(),
    }
}

/// Invariant: advice promotion has no host request behind it, so this command is
/// the only writer.
fn advisor(session: &AgentSession, args: &str) -> String {
    let Some(advisor) = session.advisor() else {
        return "/advisor: no advisor is attached to this session".to_owned();
    };
    match args.split_once(char::is_whitespace) {
        Some(("promote", id)) => match crate::advisor::promote_advice(session, id.trim()) {
            Ok(path) => format!(
                "/advisor promote {}: armed now and standing in {}",
                id.trim(),
                path.display()
            ),
            Err(error) => format!("/advisor promote: {error}"),
        },
        _ if args == "promote" => {
            "/advisor promote <advice-id> — the id is in the advisory's details".to_owned()
        }
        _ => {
            let promotable = advisor.promotable();
            let listed = if promotable.is_empty() {
                "nothing to promote yet".to_owned()
            } else {
                promotable
                    .iter()
                    .rev()
                    .take(5)
                    .map(|(id, advice)| format!("  {id}  {advice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            format!("{}\npromotable:\n{listed}", advisor.stats())
        }
    }
}

/// Invariant: the canonical plan file has one writer; this command only renders.
fn plan(session: &AgentSession) -> String {
    use crate::plan::{CanonicalPlanError, frontier_text, summary_line};
    let Some(service) = session.plan_service() else {
        return "/plan: no plan service is attached to this session".to_owned();
    };
    match service.read_plan() {
        Err(CanonicalPlanError::NoPlanOpen { .. }) => "/plan: no plan is open".to_owned(),
        Err(error) => format!("/plan: {error}"),
        Ok(plan) => match frontier_text(&plan) {
            frontier if frontier.is_empty() => summary_line(&plan),
            frontier => format!("{}\n{frontier}", summary_line(&plan)),
        },
    }
}

/// Invariant: a goal is explicit-only (§15.1), so a keystroke may read one and
/// never create one.
fn goal(session: &AgentSession) -> String {
    let Some(service) = session.goal_service() else {
        return "/goal: no goal service is attached to this session".to_owned();
    };
    match service.get() {
        Err(error) => format!("/goal: {error}"),
        Ok(goal) => {
            let field = |key: &str| {
                goal.get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let number = |key: &str| goal.get(key).and_then(serde_json::Value::as_u64);
            let budget = match (number("tokensUsed"), number("tokenBudget")) {
                (Some(used), Some(budget)) => format!(" · {used}/{budget} tokens"),
                (Some(used), None) => format!(" · {used} tokens"),
                _ => String::new(),
            };
            let check = goal
                .get("check")
                .and_then(serde_json::Value::as_str)
                .map(|check| format!("\ncheck: {check}"))
                .unwrap_or_default();
            let failure = goal
                .get("checkFailure")
                .and_then(serde_json::Value::as_str)
                .map(|tail| format!("\nlast check failure:\n{tail}"))
                .unwrap_or_default();
            format!(
                "goal [{}]{budget}\n{}{check}{failure}",
                field("status"),
                field("objective")
            )
        }
    }
}

pub fn parse_mode(text: &str) -> Result<PermissionMode, &'static str> {
    match text {
        "ask" => Ok(PermissionMode::Ask),
        "auto" => Ok(PermissionMode::Auto),
        "yolo" => Ok(PermissionMode::Yolo),
        _ => Err("ask, auto, or yolo"),
    }
}

fn permissions(session: &AgentSession, args: &str) -> String {
    let Some(broker) = session.permission_broker() else {
        return "/permissions: no permission broker is attached to this session".to_owned();
    };
    if args.is_empty() {
        let kept: String = (broker.kept_rules().iter())
            .map(|rule| format!("\nkept: {rule}"))
            .collect();
        return format!(
            "permission mode: {}{kept}",
            crate::gate::mode_label(broker.mode())
        );
    }
    match parse_mode(args) {
        Ok(mode) => {
            broker.set_mode_and_fragment(mode, session);
            format!("permission mode: {}", crate::gate::mode_label(mode))
        }
        Err(want) => format!("/permissions [{want}]"),
    }
}

pub async fn compact(session: &AgentSession, args: &str) -> String {
    let Some(compactor) = session.compactor() else {
        return "/compact: compaction is not attached to this session".to_owned();
    };
    if !args.is_empty() {
        compactor.schedule_with_instructions(Some(args.to_owned()));
    }
    if session.status() == crate::Status::Running {
        compactor.schedule();
        return if args.is_empty() {
            "compaction scheduled for the end of this turn".to_owned()
        } else {
            format!("compaction scheduled for the end of this turn · {args}")
        };
    }
    match session.compact_now().await {
        Ok(crate::compaction::CompactOutcome::Summarized) => "compacted".to_owned(),
        Ok(crate::compaction::CompactOutcome::Elided(elision)) => elision.to_string(),
        Ok(crate::compaction::CompactOutcome::Busy) => {
            "compaction already in progress; queued next".to_owned()
        }
        Ok(crate::compaction::CompactOutcome::NotApplied) => "nothing to compact".to_owned(),
        Err(error) => format!("/compact: {error}"),
    }
}

/// Two verbs: `/land` ships (and with no title, reports), `/discard` throws away.
/// `/lanes` reads the pool from a lane or the trunk; `/pr` and `/base` point at `/land`.
fn lane_verb(session: &AgentSession, verb: &str, args: &str) -> String {
    let Some(lane) = session.lane() else {
        return format!("/{verb}: not inside a git repository");
    };
    let title = args.trim().trim_matches('"');
    let result = match verb {
        "lanes" => lane.lanes(),
        "land" if title.is_empty() => lane.refresh().map(|landing| landing_line(&landing)),
        "land" => lane.land(title),
        "pr" => return "/pr: `/land` with no title shows the landing".to_owned(),
        "base" => return "/base: `/land` merges main in before it pushes".to_owned(),
        _ => lane.discard(),
    };
    match result {
        Ok(text) => text,
        Err(error) => format!("/{verb}: {error}"),
    }
}

pub fn landing_line(landing: &yi_types::lane::Landing) -> String {
    use yi_types::lane::Landing;
    match landing {
        Landing::Unlanded => "unlanded".to_owned(),
        Landing::Pushed { branch } => format!("pushed {branch}, no pull request yet"),
        Landing::Open { pr, jobs, behind } => {
            let jobs = jobs
                .iter()
                .map(|job| format!("{} {}", job.name, job.state.glyph()))
                .collect::<Vec<_>>()
                .join(" · ");
            let behind = match behind {
                0 => String::new(),
                n => format!(" · main +{n}"),
            };
            format!("PR {pr} open · {jobs}{behind}")
        }
        Landing::Merged { pr } => format!("PR {pr} merged"),
    }
}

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
    let base = server
        .rsplit_once(':')
        .map_or(server, |(_, entry)| entry)
        .trim_end_matches('/');
    let host = base
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let candidate = host.split('/').next().unwrap_or(host);
    let candidate = candidate.split('.').next().unwrap_or(candidate);
    let cleaned: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "session".to_owned()
    } else {
        cleaned
    }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use yi_ai::faux::{faux_assistant_message, faux_model, faux_text};
    use yi_types::message::StopReason;

    use crate::provider::ProviderStream;
    use crate::session::{AgentSession, SessionConfig};

    fn idle_session() -> AgentSession {
        let provider = Arc::new(ProviderStream::new(None));
        provider.queue_faux(vec![faux_assistant_message(
            vec![faux_text("taken")],
            StopReason::Stop,
        )]);
        AgentSession::new(
            SessionConfig {
                system_prompt: String::new(),
                model: faux_model(),
                thinking_level: None,
                tool_execution: yi_loop::ExecutionMode::Sequential,
            },
            provider,
        )
    }

    #[tokio::test]
    async fn queue_on_an_idle_session_starts_that_message() -> Result<(), Box<dyn std::error::Error>>
    {
        let session = idle_session();
        let said = super::run(&session, "queue", "one more thing").ok_or("queue is a verb")?;
        assert_eq!(said, "/queue: started");
        session.wait_idle().await;
        let asked = format!("{:?}", session.messages());
        assert!(asked.contains("one more thing"), "{asked}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn queue_during_a_turn_waits_until_that_turn_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = Arc::new(ProviderStream::new(None));
        let reply = |text: &str| faux_assistant_message(vec![faux_text(text)], StopReason::Stop);
        provider.queue_faux_timed(vec![
            (reply("first"), std::time::Duration::from_millis(200)),
            (reply("second"), std::time::Duration::from_millis(0)),
        ]);
        let session = AgentSession::new(
            SessionConfig {
                system_prompt: String::new(),
                model: faux_model(),
                thinking_level: None,
                tool_execution: yi_loop::ExecutionMode::Sequential,
            },
            provider,
        );
        session.prompt("start")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while session.status() != crate::Status::Running {
            assert!(
                std::time::Instant::now() < deadline,
                "the turn never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let said = super::run(&session, "queue", "after this").ok_or("queue is a verb")?;
        assert_eq!(said, "/queue: queued to run after this turn");
        session.wait_idle().await;
        let asked = format!("{:?}", session.messages());
        let at = |needle: &str| {
            asked
                .find(needle)
                .ok_or(format!("{needle} missing: {asked}"))
        };
        assert!(at("first")? < at("after this")?, "{asked}");
        assert!(at("after this")? < at("second")?, "{asked}");
        Ok(())
    }

    #[tokio::test]
    async fn queue_with_no_message_starts_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let session = idle_session();
        let said = super::run(&session, "queue", "  ").ok_or("queue is a verb")?;
        assert_eq!(said, "/queue needs the message to run next");
        assert!(
            !format!("{:?}", session.messages()).contains("one more thing"),
            "{:?}",
            session.messages()
        );
        assert_eq!(session.status(), crate::Status::Idle);
        Ok(())
    }

    fn compactable_session(provider: Arc<ProviderStream>, keep_recent_tokens: u64) -> AgentSession {
        let mut session = AgentSession::new(
            SessionConfig {
                system_prompt: String::new(),
                model: faux_model(),
                thinking_level: None,
                tool_execution: yi_loop::ExecutionMode::Sequential,
            },
            provider,
        );
        session.enable_compaction_with(yi_context::Settings {
            enabled: true,
            reserve_tokens: yi_context::Tokens(16_384),
            keep_recent_tokens: yi_context::Tokens(keep_recent_tokens),
        });
        session
    }

    #[tokio::test]
    async fn compact_on_an_idle_session_compacts_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = Arc::new(ProviderStream::new(None));
        provider.queue_faux(vec![
            faux_assistant_message(vec![faux_text(&"x".repeat(400))], StopReason::Stop),
            faux_assistant_message(vec![faux_text("## Goal\nCompacted now")], StopReason::Stop),
        ]);
        let session = compactable_session(provider, 10);
        session.prompt("first turn with enough content to trigger compaction")?;
        session.wait_idle().await;

        let said = super::compact(&session, "keep the API details").await;
        assert_eq!(said, "compacted");
        assert!(matches!(
            session.messages().first(),
            Some(yi_types::message::AgentMessage::CompactionSummary { summary, .. })
                if summary.contains("Compacted now")
        ));
        assert!(
            !session.compactor().ok_or("missing compactor")?.scheduled(),
            "an applied /compact must not leave compaction scheduled"
        );
        Ok(())
    }

    #[tokio::test]
    async fn compact_with_nothing_to_compact_does_not_schedule()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = Arc::new(ProviderStream::new(None));
        let session = compactable_session(provider, 20_000);
        let said = super::compact(&session, "").await;
        assert_eq!(said, "nothing to compact");
        assert!(
            !session.compactor().ok_or("missing compactor")?.scheduled(),
            "nothing to compact must not stay scheduled"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn compact_during_a_turn_schedules_for_turn_end() -> Result<(), Box<dyn std::error::Error>>
    {
        let provider = Arc::new(ProviderStream::new(None));
        let reply = |text: &str| faux_assistant_message(vec![faux_text(text)], StopReason::Stop);
        provider.queue_faux_timed(vec![(
            reply("working"),
            std::time::Duration::from_millis(200),
        )]);
        let session = compactable_session(provider, 20_000);
        session.prompt("start")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while session.status() != crate::Status::Running {
            assert!(
                std::time::Instant::now() < deadline,
                "the turn never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let said = super::compact(&session, "focus on errors").await;
        assert_eq!(
            said,
            "compaction scheduled for the end of this turn · focus on errors"
        );
        assert!(session.compactor().ok_or("missing compactor")?.scheduled());
        session.wait_idle().await;
        Ok(())
    }
}
