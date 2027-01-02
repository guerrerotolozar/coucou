//! coucou-hook — the relay Claude Code (and every other agent) runs on each hook
//! event.
//!
//! Reads the hook JSON on stdin, maps the agent's event and field names onto
//! Claude Code's (normalize.rs), adds a little terminal context, and hands it to
//! Coucou over the named pipe `\\.\pipe\coucou-<sid>` (Windows) or the Unix
//! socket `$XDG_RUNTIME_DIR/coucou.sock` (Linux).
//!
//! Hard rule (docs/CLAUDE.md): **never block the agent.**
//! * If the pipe does not exist — Coucou is closed — we exit 0 immediately, with
//!   only the "no opinion" reply the agent expects (reply.rs), and the session
//!   carries on untouched.
//! * Every step runs under a deadline enforced by the main thread, so a pipe that
//!   accepts the connection and then stops reading cannot wedge the session
//!   either: we abandon the worker and exit.
//! * Only `PermissionRequest` waits for an answer, because approving from the
//!   island is the whole point. No answer means no decision, and the agent asks
//!   in its terminal exactly as if Coucou were not installed.
//! * Antigravity's `PreToolUse` is the one exception: Antigravity has no
//!   permission request and waits for this hook's decision instead. Coucou
//!   answers `ask` at once, or `pending` when the island shows the command
//!   (Approve commands from the notch) and then the click. 3 s for the first
//!   line, 115 s for the click; anything else prints "ask" (reply.rs).
//!
//! Usage: `coucou-hook [--agent <name>] [<EventName>]` (the event name is also
//! read from the JSON; `--agent` is absent for Claude Code), or
//! `coucou-hook --statusline` as Claude Code's status line command (plan usage,
//! see statusline.rs): it passes the plan limits on and runs the status line the
//! user had before, so that keeps working.

use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

mod normalize;
mod reply;

/// Budget for getting a pipe connection. Beyond this the agent wins, always.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// Whole-run budget for an event nobody waits on: connect and write, no more.
const FIRE_AND_FORGET_BUDGET: Duration = Duration::from_secs(2);
/// How long a permission prompt may stay on screen before the terminal takes over.
const DECISION_BUDGET: Duration = Duration::from_secs(110);
/// Antigravity's PreToolUse: how long Coucou has to say `ask` or `pending`, and how
/// long a card may then wait for a click (Coucou gives up first, at 110 s; the hook
/// is installed with 120 s). The Mac relay's numbers.
const AGY_FIRST_LINE_BUDGET: Duration = Duration::from_secs(3);
const AGY_DECISION_BUDGET: Duration = Duration::from_secs(115);
/// What Coucou writes once the card is up.
const PENDING: &str = "pending";
/// How often a waiting relay checks that the process that ran it is still there.
const PARENT_POLL: Duration = Duration::from_millis(100);

/// Fields that are pointless to forward and can be enormous (a whole file read,
/// a full command output). The island never shows them.
const DROPPED_FIELDS: &[&str] = &["tool_response", "tool_output", "transcript_path", "transcriptPath"];
/// Tail window read from Antigravity's transcript.jsonl on Stop to extract the
/// final assistant response.
const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;
/// Longest string forwarded for any single field; the island truncates to far
/// less than this anyway.
const MAX_FIELD_LEN: usize = 2_000;

mod statusline;

/// The live diff needs the whole text of a file edit, once it has happened:
/// PostToolUse of these tools keeps its edit strings far longer than the rest.
const DIFF_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write"];
/// The `tool_input` keys holding the text being replaced or written.
const DIFF_FIELDS: &[&str] = &["old_string", "new_string", "content"];
/// Per edit string. The island stops diffing at 200 KB anyway (DiffEngine).
const MAX_DIFF_FIELD_LEN: usize = 256 * 1024;
/// For all edit strings of one event together, so the line stays well under the
/// 1 MiB the app reads from the pipe even once JSON-escaped.
const MAX_DIFF_TOTAL: usize = 512 * 1024;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win::{connect, parent};

#[cfg(target_os = "linux")]
mod unix;
#[cfg(target_os = "linux")]
use unix::{connect, parent};

/// What the command line says: `--agent <name>` and the event name.
struct Args {
    agent: String,
    event: String,
}

fn args() -> Args {
    let mut agent = String::new();
    let mut event = String::new();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if arg == "--agent" {
            agent = it.next().unwrap_or_default();
        } else if event.is_empty() {
            event = arg;
        }
    }
    Args { agent, event }
}

/// One event, ready to forward.
struct Event {
    /// The payload as one line of JSON.
    line: String,
    /// The canonical event name.
    name: String,
    /// For Claude Code's AskUserQuestion, the question as it was asked.
    question: Option<Value>,
}

fn main() {
    if std::env::args().skip(1).any(|a| a == "--statusline") {
        statusline::run();
    }
    let args = args();
    let mut raw = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut raw);
    let env = |key: &str| std::env::var(key).ok();
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();

    let Some(event) = prepare(&raw, &args, &env, &cwd) else {
        // Nothing we could forward. An agent that needs JSON still gets its
        // "no opinion" — Copilot is fail-closed and would deny without it.
        let name = normalize::event(&args.event);
        print(reply::stdout(&args.agent, name, None, None));
        std::process::exit(0);
    };

    // Internal Antigravity model rounds (`PreInvocation` with invocationNum > 0
    // and `PostInvocation`) and subagent/worker sessions carry no user-facing
    // turn completion signal: answer immediately with no IPC.
    if matches!(event.name.as_str(), "InvocationContinue" | "PostInvocation" | "SubagentIgnored") {
        let reply_event = if event.name == "SubagentIgnored" {
            normalize::event(&args.event)
        } else {
            &event.name
        };
        print(reply::stdout(&args.agent, reply_event, None, None));
        std::process::exit(0);
    }

    // Only an agent whose decisions the island can give waits for one; any other
    // would be held for nothing, its decision being thrown away (reply.rs).
    // Antigravity's PreToolUse always waits: briefly, or for the click once the
    // card is up.
    let agy = reply::waits_on_pre_tool(&args.agent, &event.name);
    let waits_for_answer = agy || (event.name == "PermissionRequest" && reply::takes_decisions(&args.agent));
    let (budget, extended) = match (agy, waits_for_answer) {
        (true, _) => (AGY_FIRST_LINE_BUDGET, AGY_DECISION_BUDGET),
        (false, true) => (DECISION_BUDGET, DECISION_BUDGET),
        (false, false) => (FIRE_AND_FORGET_BUDGET, FIRE_AND_FORGET_BUDGET),
    };

    // The worker owns every blocking call. If it overruns the budget we simply
    // stop listening and exit: the process dying takes the pipe handle with it.
    // (No catch_unwind here — the release profile is panic = "abort", so it would
    // be dead code. `talk` is written to have nothing to panic on instead.)
    let (tx, rx) = mpsc::channel::<Msg>();
    let line = event.line.clone();
    std::thread::spawn(move || {
        // Only Antigravity's card is ever `pending`; a permission request keeps its budget.
        let pending = tx.clone();
        let answer = talk(&line, waits_for_answer, &|| {
            if agy {
                let _ = pending.send(Msg::Pending);
            }
        });
        let _ = tx.send(Msg::Answer(answer));
    });

    // Claude Code ends the relay when its prompt is answered in the terminal,
    // and the app sees the pipe close at once. A shell between them (Git Bash,
    // cmd) can be the one ended, leaving us orphaned: its going ends us too.
    let parent = if waits_for_answer { parent() } else { None };
    let decision = wait(&rx, budget, extended, || parent.as_ref().is_some_and(|p| p.gone()));
    print(reply::stdout(&args.agent, &event.name, decision.as_deref(), event.question.as_ref()));
    std::process::exit(0);
}

/// What the worker tells the main thread.
enum Msg {
    /// Coucou shows a card: wait for the click (Antigravity).
    Pending,
    /// The worker is done: Coucou's answer, if any.
    Answer(Option<String>),
}

/// The worker's answer, or None once the budget runs out or `gone()` says the
/// process that ran us has gone. The budget is `budget`, or `extended` from the
/// moment the worker says a card is up.
fn wait(rx: &mpsc::Receiver<Msg>, budget: Duration, extended: Duration, gone: impl Fn() -> bool) -> Option<String> {
    let mut deadline = Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match rx.recv_timeout(left.min(PARENT_POLL)) {
            Ok(Msg::Answer(decision)) => return decision,
            Ok(Msg::Pending) => deadline = Instant::now() + extended,
            Err(mpsc::RecvTimeoutError::Timeout) if gone() => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn print(line: Option<String>) {
    if let Some(line) = line {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// The payload to forward, from the raw stdin bytes. `env` reads an environment
/// variable and `cwd` is the working directory, so tests stay pure.
fn prepare(raw: &[u8], args: &Args, env: &dyn Fn(&str) -> Option<String>, cwd: &str) -> Option<Event> {
    // Some shells hand us a UTF-8 BOM; serde_json would choke on it.
    let raw = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let mut payload = serde_json::from_slice::<Value>(raw).ok()?;
    let map = payload.as_object_mut()?;

    // Which agent this hook was installed for, so the app routes it to the right
    // pill. Absent means Claude Code, so existing hook commands keep working
    // unchanged; invalid names are discarded by the app, not here. A Claude Code
    // session started from the Claude desktop app is tagged `claude-desktop`.
    if let Some(tag) = agent_tag(&args.agent, env) {
        map.insert("coucou_agent".into(), Value::String(tag));
    }
    // Claude Code in Cursor's terminal goes on the Cursor pill (Mac #120).
    if !map.contains_key("term_editor") {
        if let Some(editor) = term_editor(env) {
            map.insert("term_editor".into(), Value::String(editor.into()));
        }
    }

    let raw_event = map
        .get("hook_event_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| args.event.clone());
    normalize::fields(map, env);
    let name = normalize::refine(normalize::event(&raw_event), map);
    map.insert("hook_event_name".into(), Value::String(name.clone()));

    // For Antigravity, inspect `~/.gemini/antigravity/agyhub_summaries_proto.pb`:
    //   * Subagent / swarm-worker conversations have a parentConversationId /
    //     subagentMetadata in field 17 and must NEVER fire false "finished"
    //     alerts while the parent chat is still working.
    //   * Root conversations provide their human-readable title (e.g. "Coucou").
    if args.agent.eq_ignore_ascii_case("antigravity") {
        if let Some(sid) = map.get("session_id").and_then(Value::as_str) {
            if let Some(meta) = extract_antigravity_session_meta(sid, env) {
                if meta.is_subagent {
                    return Some(Event {
                        line: String::new(),
                        name: "SubagentIgnored".into(),
                        question: None,
                    });
                }
                if map
                    .get("session_title")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    if let Some(title) = meta.title {
                        map.insert("session_title".into(), Value::String(title));
                    }
                }
            }
        }
    }

    // Antigravity's Stop payload omits `last_assistant_message`, but provides
    // `transcriptPath`. Read the last PLANNER_RESPONSE text before dropping it.
    if name == "Stop"
        && map
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    {
        if let Some(path) = map.get("transcriptPath").and_then(Value::as_str) {
            if let Some(reply) = extract_antigravity_reply(path) {
                map.insert("last_assistant_message".into(), Value::String(reply));
            }
        }
    }

    for field in DROPPED_FIELDS {
        map.remove(*field);
    }

    if map.get("cwd").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) && !cwd.is_empty() {
        map.insert("cwd".into(), Value::String(cwd.to_string()));
    }

    add_terminal_context(map, env);

    // Antigravity's PreToolUse waits for Coucou (reply.rs): tagged so the app knows
    // this relay reads its answer. A command too long to forward whole is flagged,
    // so the island never asks about one nobody could read in full.
    if reply::waits_on_pre_tool(&args.agent, &name) {
        map.insert("coucou_kind".into(), Value::String("agy_pre_tool".into()));
        let long = map
            .get("tool_input")
            .and_then(|i| i.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.len() > MAX_FIELD_LEN);
        if long {
            map.insert("coucou_command_cut".into(), Value::Bool(true));
        }
    }

    // Kept whole: what goes back to Claude Code must be its own input, not the
    // shortened copy the island is shown.
    let question = (map.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion"))
        .then(|| map.get("tool_input").cloned())
        .flatten();

    // Every string is capped, except the edit text of a finished Edit /
    // MultiEdit / Write, which the live diff needs whole (within its own limits).
    truncate_payload(&mut payload, &name);

    let mut line = payload.to_string();
    line.push('\n');
    Some(Event { line, name, question })
}

/// Reads a protobuf varint starting at `i`, returning `(value, next_index)`.
fn read_varint(buf: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let mut val: usize = 0;
    let mut shift: u32 = 0;
    while i < buf.len() {
        let byte = buf[i];
        i += 1;
        val |= ((byte & 0x7f) as usize) << shift;
        if (byte & 0x80) == 0 {
            return Some((val, i));
        }
        shift += 7;
        if shift >= 63 {
            return None;
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgySessionMeta {
    title: Option<String>,
    is_subagent: bool,
}

/// Skips one protobuf field value at `i` for wire type `wtype`.
fn skip_proto_field(buf: &[u8], i: usize, wtype: usize) -> Option<usize> {
    match wtype {
        0 => read_varint(buf, i).map(|(_, next)| next),
        1 => (i + 8 <= buf.len()).then_some(i + 8),
        2 => {
            let (len, next) = read_varint(buf, i)?;
            (next + len <= buf.len()).then_some(next + len)
        }
        5 => (i + 4 <= buf.len()).then_some(i + 4),
        _ => None,
    }
}

/// Inspects field 17 of Antigravity's `ConversationSummary` to tell root chats
/// apart from subagents / swarm workers (which carry field 5 = parentConversationId,
/// field 8 = subagentMetadata, or field 6 = rootConversationId != session_id).
fn field17_is_subagent(buf: &[u8], session_id: &str) -> bool {
    let mut p = 0;
    while p < buf.len() {
        let Some((tag, next)) = read_varint(buf, p) else { break };
        let fnum = tag >> 3;
        let wtype = tag & 7;
        if wtype == 2 {
            let Some((len, start)) = read_varint(buf, next) else { break };
            if start + len > buf.len() {
                break;
            }
            if fnum == 5 || fnum == 8 {
                return true;
            }
            if fnum == 6 {
                let root_id = std::str::from_utf8(&buf[start..start + len]).unwrap_or("");
                if !root_id.is_empty() && root_id != session_id {
                    return true;
                }
            }
            p = start + len;
        } else {
            let Some(after) = skip_proto_field(buf, next, wtype) else { break };
            p = after;
        }
    }
    false
}

/// Parses Antigravity's `agyhub_summaries_proto.pb` map entry for `session_id`:
/// field 1 (`0x0a`, key = uuid) followed by field 2 (`0x12`, summary message)
/// whose field 1 is the UTF-8 conversation title and field 17 carries parent/subagent metadata.
fn parse_agyhub_meta(buf: &[u8], session_id: &str) -> Option<AgySessionMeta> {
    let id_bytes = session_id.as_bytes();
    if id_bytes.is_empty() || id_bytes.len() > 127 {
        return None;
    }
    let mut needle = Vec::with_capacity(2 + id_bytes.len());
    needle.push(0x0a);
    needle.push(id_bytes.len() as u8);
    needle.extend_from_slice(id_bytes);

    let mut pos = 0;
    while pos + needle.len() < buf.len() {
        let rel = buf[pos..].windows(needle.len()).position(|w| w == needle.as_slice())?;
        let j = pos + rel + needle.len();
        if j < buf.len() && buf[j] == 0x12 {
            if let Some((mlen, start)) = read_varint(buf, j + 1) {
                if mlen > 0 && start + mlen <= buf.len() {
                    let msg = &buf[start..start + mlen];
                    let mut p = 0;
                    let mut title: Option<String> = None;
                    let mut is_subagent = false;
                    while p < msg.len() {
                        let Some((tag, next)) = read_varint(msg, p) else { break };
                        let fnum = tag >> 3;
                        let wtype = tag & 7;
                        if wtype == 2 {
                            let Some((len, fstart)) = read_varint(msg, next) else { break };
                            if fstart + len > msg.len() {
                                break;
                            }
                            let slice = &msg[fstart..fstart + len];
                            if fnum == 1 && title.is_none() {
                                let t = String::from_utf8_lossy(slice).trim().to_string();
                                if !t.is_empty() {
                                    title = Some(t);
                                }
                            } else if fnum == 17 && field17_is_subagent(slice, session_id) {
                                is_subagent = true;
                            }
                            p = fstart + len;
                        } else {
                            let Some(after) = skip_proto_field(msg, next, wtype) else { break };
                            p = after;
                        }
                    }
                    return Some(AgySessionMeta { title, is_subagent });
                }
            }
        }
        pos = pos + rel + 1;
    }
    None
}

fn extract_antigravity_session_meta(session_id: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<AgySessionMeta> {
    let home = env("USERPROFILE").or_else(|| env("HOME"))?;
    let path = std::path::Path::new(&home)
        .join(".gemini")
        .join("antigravity")
        .join("agyhub_summaries_proto.pb");
    let buf = std::fs::read(path).ok()?;
    parse_agyhub_meta(&buf, session_id)
}

/// Reads the tail of an Antigravity `transcript.jsonl` and returns the content
/// of the most recent `PLANNER_RESPONSE` entry that carries user-facing text.
fn extract_antigravity_reply(path: &str) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        if !line.contains("PLANNER_RESPONSE") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        if let Some(content) = v.get("content").and_then(Value::as_str) {
            let trimmed = content.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("Created At:") {
                return Some(trimmed.chars().take(MAX_FIELD_LEN).collect());
            }
        }
    }
    None
}

/// Which terminal the session runs in. Unlike macOS, Coucou here accepts events
/// from every terminal, so this is context only — never a filter.
fn add_terminal_context(map: &mut Map<String, Value>, env: &dyn Fn(&str) -> Option<String>) {
    for (key, var) in [
        ("term_program", "TERM_PROGRAM"),
        ("wt_session", "WT_SESSION"),
        ("term_session_id", "TERM_SESSION_ID"),
        ("vscode_pid", "VSCODE_PID"),
        ("session_pid", "CLAUDE_CODE_SSE_PORT"),
        // In WSL these reach the relay only when WSLENV names them.
        ("herdr_pane", "HERDR_PANE_ID"),
        ("herdr_bin", "HERDR_BIN_PATH"),
        ("wsl_distro", "WSL_DISTRO_NAME"),
    ] {
        if !map.contains_key(key) {
            map.insert(key.into(), Value::String(env(var).unwrap_or_default()));
        }
    }
}

/// The `coucou_agent` tag: `--agent` when given, otherwise `claude-desktop` for
/// a Claude Code session started from the Claude desktop app, which says so in
/// CLAUDE_CODE_ENTRYPOINT — the same rule as the Mac's relay (#191). Nothing
/// for a plain Claude Code session.
fn agent_tag(arg: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if !arg.is_empty() {
        return Some(arg.to_string());
    }
    (env("CLAUDE_CODE_ENTRYPOINT").as_deref() == Some("claude-desktop"))
        .then(|| "claude-desktop".to_string())
}

/// `cursor` when the session runs in Cursor's integrated terminal. Cursor sets
/// TERM_PROGRAM=vscode like VS Code does, so it is told apart by its own trace
/// variable, or by its executable behind VS Code's git helper.
fn term_editor(env: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    if env("CURSOR_TRACE_ID").is_some_and(|v| !v.is_empty()) {
        return Some("cursor");
    }
    let helper = env("VSCODE_GIT_ASKPASS_NODE").unwrap_or_default();
    let exe = helper.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
    exe.starts_with("cursor").then_some("cursor")
}

/// Caps the strings of a payload: every field to MAX_FIELD_LEN, except the edit
/// strings of a finished Edit / MultiEdit / Write, which the live diff needs
/// whole. If even those had to be cut, `coucou_diff_truncated` tells the island
/// not to show counts it cannot trust.
fn truncate_payload(payload: &mut serde_json::Value, event: &str) {
    let keeps_diff = event == "PostToolUse"
        && payload
            .get("tool_name")
            .and_then(|v| v.as_str())
            .is_some_and(|tool| DIFF_TOOLS.contains(&tool));
    let input = if keeps_diff {
        payload.as_object_mut().and_then(|map| map.remove("tool_input"))
    } else {
        None
    };

    truncate_strings(payload);

    if let Some(mut input) = input {
        let mut budget = MAX_DIFF_TOTAL;
        let mut cut_any = false;
        cap_diff_strings(&mut input, &mut budget, &mut cut_any);
        if let Some(map) = payload.as_object_mut() {
            map.insert("tool_input".into(), input);
            if cut_any {
                map.insert("coucou_diff_truncated".into(), serde_json::Value::Bool(true));
            }
        }
    }
}

/// `tool_input` of a diff tool: edit strings share MAX_DIFF_TOTAL, each capped at
/// MAX_DIFF_FIELD_LEN; any other string gets the ordinary cap.
fn cap_diff_strings(value: &mut serde_json::Value, budget: &mut usize, cut_any: &mut bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                match v {
                    serde_json::Value::String(s) if DIFF_FIELDS.contains(&key.as_str()) => {
                        let limit = MAX_DIFF_FIELD_LEN.min(*budget);
                        if cut(s, limit) {
                            *cut_any = true;
                        }
                        *budget = budget.saturating_sub(s.len());
                    }
                    _ => cap_diff_strings(v, budget, cut_any),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                cap_diff_strings(item, budget, cut_any);
            }
        }
        serde_json::Value::String(s) => {
            cut(s, MAX_FIELD_LEN);
        }
        _ => {}
    }
}

/// Caps every string in the payload. A single Write can carry a whole file.
fn truncate_strings(value: &mut Value) {
    match value {
        Value::String(s) => {
            cut(s, MAX_FIELD_LEN);
        }
        Value::Array(items) => items.iter_mut().for_each(truncate_strings),
        Value::Object(map) => map.values_mut().for_each(truncate_strings),
        _ => {}
    }
}

/// Shortens `s` to at most `max` bytes plus an ellipsis; true if it was cut.
fn cut(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    // Cut on a char boundary; a lone byte index can split UTF-8.
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push('…');
    true
}

/// Connect, send, and — for a permission request or Antigravity's PreToolUse —
/// wait for the island's word. `pending()` is called for each `pending` line
/// (Antigravity's card is up), which is never the answer itself.
fn talk(payload: &str, waits_for_answer: bool, pending: &dyn Fn()) -> Option<String> {
    let mut pipe = connect()?;

    if pipe.write_all(payload.as_bytes()).is_err() {
        return None;
    }
    let _ = pipe.flush();

    if !waits_for_answer {
        return None;
    }
    read_answer(&mut pipe, pending)
}

/// The first line from Coucou that is not `pending`, trimmed; None when the
/// connection ends without one.
fn read_answer(pipe: &mut impl Read, pending: &dyn Fn()) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        while let Some(end) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=end).collect();
            let answer = String::from_utf8_lossy(&line).trim().to_string();
            if answer == PENDING {
                pending();
                continue;
            }
            return (!answer.is_empty()).then_some(answer);
        }
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let answer = String::from_utf8_lossy(&buf).trim().to_string();
    (!answer.is_empty() && answer != PENDING).then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(raw: &str, agent: &str, event: &str) -> (Value, Event) {
        let args = Args { agent: agent.into(), event: event.into() };
        let ev = prepare(raw.as_bytes(), &args, &|_| None, "/home/me/here").expect("forwarded");
        let v = serde_json::from_str(ev.line.trim_end()).unwrap();
        (v, ev)
    }

    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    #[test]
    fn claude_desktop_sessions_are_tagged_and_an_explicit_agent_wins() {
        let desktop = env_of(&[("CLAUDE_CODE_ENTRYPOINT", "claude-desktop")]);
        assert_eq!(agent_tag("", &desktop).as_deref(), Some("claude-desktop"));
        assert_eq!(agent_tag("gemini", &desktop).as_deref(), Some("gemini"));
        assert_eq!(agent_tag("", &env_of(&[("CLAUDE_CODE_ENTRYPOINT", "cli")])), None);
        assert_eq!(agent_tag("", &env_of(&[])), None);
    }

    #[test]
    fn cursor_is_told_apart_from_vs_code() {
        assert_eq!(term_editor(&env_of(&[("CURSOR_TRACE_ID", "abc")])), Some("cursor"));
        assert_eq!(
            term_editor(&env_of(&[(
                "VSCODE_GIT_ASKPASS_NODE",
                r"C:\Users\me\AppData\Local\Programs\cursor\Cursor.exe"
            )])),
            Some("cursor")
        );
        assert_eq!(
            term_editor(&env_of(&[(
                "VSCODE_GIT_ASKPASS_NODE",
                r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe"
            )])),
            None
        );
        assert_eq!(term_editor(&env_of(&[("CURSOR_TRACE_ID", "")])), None);
        assert_eq!(term_editor(&env_of(&[("TERM_PROGRAM", "vscode")])), None);
    }

    #[test]
    fn a_herdr_pane_is_forwarded_with_its_binary_and_distro() {
        let raw = r#"{"hook_event_name":"UserPromptSubmit","session_id":"s1"}"#;
        let args = Args { agent: String::new(), event: String::new() };
        let env = env_of(&[
            ("HERDR_PANE_ID", "w1:pA"),
            ("HERDR_BIN_PATH", "/usr/bin/herdr"),
            ("WSL_DISTRO_NAME", "Ubuntu"),
        ]);
        let ev = prepare(raw.as_bytes(), &args, &env, "/").expect("forwarded");
        let v: Value = serde_json::from_str(ev.line.trim_end()).unwrap();
        assert_eq!(v["herdr_pane"], "w1:pA");
        assert_eq!(v["herdr_bin"], "/usr/bin/herdr");
        assert_eq!(v["wsl_distro"], "Ubuntu");
        let (plain, _) = run(raw, "", "");
        assert_eq!(plain["herdr_pane"], "");
    }

    #[test]
    fn long_strings_are_cut_on_a_char_boundary() {
        let mut v = serde_json::json!({ "tool_input": { "content": "é".repeat(4000) } });
        truncate_strings(&mut v);
        let s = v["tool_input"]["content"].as_str().unwrap();
        assert!(s.len() <= MAX_FIELD_LEN + 4);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn claude_code_payloads_are_forwarded_as_they_are() {
        let (v, ev) = run(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","cwd":"/p"}"#, "", "PreToolUse");
        assert_eq!(ev.name, "PreToolUse");
        assert!(v.get("coucou_agent").is_none());
        assert_eq!(v["cwd"], "/p");
        assert_eq!(v["tool_name"], "Bash");
    }

    #[test]
    fn an_agents_event_is_tagged_and_renamed() {
        // Gemini CLI: its own name in the payload, ours on the command line.
        let (v, ev) = run(r#"{"hook_event_name":"BeforeTool","toolCall":{"name":"shell","args":{"CommandLine":"ls"}}}"#, "gemini", "PreToolUse");
        assert_eq!(ev.name, "PreToolUse");
        assert_eq!(v["hook_event_name"], "PreToolUse");
        assert_eq!(v["coucou_agent"], "gemini");
        assert_eq!(v["tool_input"]["command"], "ls");
        assert_eq!(v["cwd"], "/home/me/here");

        // Copilot CLI sends no event name: the command line's camelCase one is used.
        let (_, ev) = run(r#"{"toolName":"bash"}"#, "copilot", "permissionRequest");
        assert_eq!(ev.name, "PermissionRequest");

        // Cursor: a stop that failed, and its tool output left behind.
        let (v, ev) = run(r#"{"hook_event_name":"stop","status":"error","tool_output":"huge"}"#, "cursor", "");
        assert_eq!(ev.name, "StopFailure");
        assert!(v.get("tool_output").is_none());
    }

    #[test]
    fn a_question_is_kept_whole_and_only_for_ask_user_question() {
        let long = "x".repeat(3000);
        let raw = format!(r#"{{"hook_event_name":"PermissionRequest","tool_name":"AskUserQuestion","tool_input":{{"questions":[{{"question":"{long}"}}]}}}}"#);
        let (v, ev) = run(&raw, "", "");
        assert_eq!(ev.question.unwrap()["questions"][0]["question"].as_str().unwrap().len(), 3000);
        assert!(v["tool_input"]["questions"][0]["question"].as_str().unwrap().ends_with('…'));
        let (_, ev) = run(r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"ls"}}"#, "", "");
        assert!(ev.question.is_none());
    }

    #[test]
    fn what_cannot_be_read_is_not_forwarded() {
        let args = Args { agent: "copilot".into(), event: "preToolUse".into() };
        for raw in ["", "not json", "[1,2]"] {
            assert!(prepare(raw.as_bytes(), &args, &|_| None, "/").is_none());
        }
        // A BOM is not a reason to drop the event.
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(br#"{"hook_event_name":"Stop"}"#);
        assert!(prepare(&bom, &args, &|_| None, "/").is_some());
    }

    #[test]
    fn the_live_diff_rule_holds_through_the_normalised_relay() {
        let big = "z".repeat(10_000);
        // Claude Code's finished Edit: kept whole.
        let raw = format!(r#"{{"hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{{"old_string":"{big}","new_string":"a"}}}}"#);
        let (v, _) = run(&raw, "", "");
        assert_eq!(v["tool_input"]["old_string"].as_str().unwrap().len(), big.len());
        // The same edit before it happens, or an agent's event renamed onto
        // PreToolUse: the ordinary cap.
        let raw = format!(r#"{{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{{"old_string":"{big}"}}}}"#);
        let (v, _) = run(&raw, "", "");
        assert!(v["tool_input"]["old_string"].as_str().unwrap().len() <= MAX_FIELD_LEN + 4);
        let raw = format!(r#"{{"hook_event_name":"BeforeTool","tool_name":"Edit","tool_input":{{"content":"{big}"}}}}"#);
        let (v, ev) = run(&raw, "gemini", "");
        assert_eq!(ev.name, "PreToolUse");
        assert!(v["tool_input"]["content"].as_str().unwrap().len() <= MAX_FIELD_LEN + 4);
    }

    #[test]
    fn a_finished_edit_keeps_its_text_whole_for_the_live_diff() {
        let big = "line\n".repeat(4_000); // 20 KB, well past MAX_FIELD_LEN
        let mut v = serde_json::json!({
            "tool_name": "Edit",
            "tool_input": { "file_path": "/p/a.ts", "old_string": big, "new_string": big },
            "cwd": "x".repeat(4_000),
        });
        truncate_payload(&mut v, "PostToolUse");
        assert_eq!(v["tool_input"]["old_string"].as_str().unwrap().len(), big.len());
        assert_eq!(v["tool_input"]["new_string"].as_str().unwrap().len(), big.len());
        // Everything else keeps the ordinary cap, and nothing says "cut".
        assert!(v["cwd"].as_str().unwrap().len() <= MAX_FIELD_LEN + 4);
        assert!(v.get("coucou_diff_truncated").is_none());

        let mut multi = serde_json::json!({
            "tool_name": "MultiEdit",
            "tool_input": { "edits": [{ "old_string": big, "new_string": "x" }] },
        });
        truncate_payload(&mut multi, "PostToolUse");
        assert_eq!(multi["tool_input"]["edits"][0]["old_string"].as_str().unwrap().len(), big.len());
    }

    #[test]
    fn edits_are_still_capped_before_they_happen_and_for_other_tools() {
        let big = "é".repeat(4_000);
        for (event, tool) in [("PreToolUse", "Edit"), ("PermissionRequest", "Write"), ("PostToolUse", "Bash")] {
            let mut v = serde_json::json!({ "tool_name": tool, "tool_input": { "content": big } });
            truncate_payload(&mut v, event);
            assert!(v["tool_input"]["content"].as_str().unwrap().len() <= MAX_FIELD_LEN + 4, "{event} {tool}");
        }
    }

    #[test]
    fn an_edit_beyond_the_budget_is_cut_and_flagged() {
        let huge = "x".repeat(MAX_DIFF_FIELD_LEN + 10);
        let mut v = serde_json::json!({
            "tool_name": "Write",
            "tool_input": { "file_path": "/p/big.txt", "content": huge },
        });
        truncate_payload(&mut v, "PostToolUse");
        assert!(v["tool_input"]["content"].as_str().unwrap().len() <= MAX_DIFF_FIELD_LEN + 4);
        assert_eq!(v["coucou_diff_truncated"], serde_json::Value::Bool(true));

        // Together, the edit strings never pass the shared budget.
        let half = "y".repeat(MAX_DIFF_FIELD_LEN - 1);
        let edits: Vec<_> = (0..4)
            .map(|_| serde_json::json!({ "old_string": half, "new_string": half }))
            .collect();
        let mut multi = serde_json::json!({ "tool_name": "MultiEdit", "tool_input": { "edits": edits } });
        truncate_payload(&mut multi, "PostToolUse");
        assert!(multi.to_string().len() < MAX_DIFF_TOTAL + 64 * 1024);
        assert_eq!(multi["coucou_diff_truncated"], serde_json::Value::Bool(true));
    }

    #[test]
    fn a_waiting_relay_gives_up_as_soon_as_its_parent_is_gone() {
        let (tx, rx) = mpsc::channel::<Msg>();
        let started = Instant::now();
        let checks = std::cell::Cell::new(0);
        let gone = || {
            checks.set(checks.get() + 1);
            checks.get() >= 2
        };
        let five = Duration::from_secs(5);
        assert_eq!(wait(&rx, five, five, gone), None);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        // An answer still wins while the parent is there.
        tx.send(Msg::Answer(Some("allow".into()))).unwrap();
        assert_eq!(wait(&rx, five, five, || false).as_deref(), Some("allow"));
        // And the budget still ends a wait nobody answers.
        let started = Instant::now();
        let short = Duration::from_millis(150);
        assert_eq!(wait(&rx, short, short, || false), None);
        assert!(started.elapsed() >= Duration::from_millis(150));
        drop(tx);
    }

    #[test]
    fn a_card_on_screen_extends_the_wait_once_it_is_up() {
        // No line within the short budget: Antigravity is answered at once.
        let (_tx, rx) = mpsc::channel::<Msg>();
        let started = Instant::now();
        assert_eq!(wait(&rx, Duration::from_millis(100), Duration::from_secs(5), || false), None);
        assert!(started.elapsed() < Duration::from_secs(1));
        // "pending" moves the deadline: an answer after the short budget still counts.
        let (tx, rx) = mpsc::channel::<Msg>();
        std::thread::spawn(move || {
            tx.send(Msg::Pending).unwrap();
            std::thread::sleep(Duration::from_millis(250));
            tx.send(Msg::Answer(Some("deny".into()))).unwrap();
        });
        assert_eq!(wait(&rx, Duration::from_millis(100), Duration::from_secs(5), || false).as_deref(), Some("deny"));
        // And the longer budget still ends a card nobody answers.
        let (tx, rx) = mpsc::channel::<Msg>();
        tx.send(Msg::Pending).unwrap();
        let started = Instant::now();
        assert_eq!(wait(&rx, Duration::from_millis(50), Duration::from_millis(200), || false), None);
        assert!(started.elapsed() >= Duration::from_millis(200));
        drop(tx);
    }

    #[test]
    fn pending_lines_are_never_the_answer() {
        let count = std::cell::Cell::new(0);
        let pending = || count.set(count.get() + 1);
        let read = |bytes: &[u8]| read_answer(&mut std::io::Cursor::new(bytes.to_vec()), &pending);
        assert_eq!(read(b"ask\n").as_deref(), Some("ask"));
        assert_eq!(read(b"pending\nallow\n").as_deref(), Some("allow"));
        assert_eq!(count.get(), 1);
        // The card was up, then Coucou went: no answer, Antigravity asks.
        assert_eq!(read(b"pending\n"), None);
        assert_eq!(read(b"pending"), None);
        assert_eq!(read(b""), None);
        // A permission request's answer reads as before.
        assert_eq!(read(b"deny\n").as_deref(), Some("deny"));
        assert_eq!(read(b"{\"answers\":{}}").as_deref(), Some("{\"answers\":{}}"));
    }

    #[test]
    fn antigravitys_pre_tool_use_is_tagged_for_the_app() {
        let raw = r#"{"hook_event_name":"PreToolUse","toolCall":{"name":"run_command","args":{"CommandLine":"npm i"}}}"#;
        let (v, ev) = run(raw, "antigravity", "PreToolUse");
        assert_eq!(ev.name, "PreToolUse");
        assert_eq!(v["coucou_kind"], "agy_pre_tool");
        assert_eq!(v["tool_input"]["command"], "npm i");
        assert!(v.get("coucou_command_cut").is_none());
        // A command too long to forward whole is flagged, so no card asks about it.
        let long = format!(
            r#"{{"hook_event_name":"PreToolUse","toolCall":{{"name":"run_command","args":{{"CommandLine":"{}"}}}}}}"#,
            "x".repeat(MAX_FIELD_LEN + 1)
        );
        let (v, _) = run(&long, "antigravity", "PreToolUse");
        assert_eq!(v["coucou_command_cut"], true);
        // Other events and agents are not tagged.
        for (agent, event) in [("antigravity", "PostToolUse"), ("gemini", "PreToolUse"), ("", "PreToolUse")] {
            let (v, _) = run(r#"{"tool_name":"run_command"}"#, agent, event);
            assert!(v.get("coucou_kind").is_none(), "{agent} {event}");
        }
    }

    #[test]
    fn parses_agyhub_root_and_subagent_entries() {
        // Minimal protobuf map entry for a root chat ("Coucou") with field 17 carrying root_id == uuid.
        let root_id = "d96ee30c-39f7-4404-a565-ab23bb9f1b4a";
        let mut f17_root = Vec::new();
        f17_root.push(0x32); // field 6 (rootConversationId)
        f17_root.push(root_id.len() as u8);
        f17_root.extend_from_slice(root_id.as_bytes());
        let mut msg_root = Vec::new();
        msg_root.extend_from_slice(b"\x0a\x06Coucou");
        msg_root.extend_from_slice(&[0x8a, 0x01, f17_root.len() as u8]);
        msg_root.extend_from_slice(&f17_root);
        let mut buf = Vec::new();
        buf.push(0x0a);
        buf.push(root_id.len() as u8);
        buf.extend_from_slice(root_id.as_bytes());
        buf.push(0x12);
        buf.push(msg_root.len() as u8);
        buf.extend_from_slice(&msg_root);

        let meta_root = parse_agyhub_meta(&buf, root_id).unwrap();
        assert_eq!(meta_root, AgySessionMeta { title: Some("Coucou".into()), is_subagent: false });

        // Minimal protobuf map entry for a subagent (no title, field 17 carries field 5 parent_id + field 8 subagent meta).
        let sub_id = "c68617da-c2ac-4841-9ef5-50b2616f019c";
        let mut f17_sub = Vec::new();
        f17_sub.push(0x2a); // field 5 (parentConversationId)
        f17_sub.push(root_id.len() as u8);
        f17_sub.extend_from_slice(root_id.as_bytes());
        f17_sub.extend_from_slice(b"\x42\x06\x0a\x04self"); // field 8 (subagentMetadata)
        let mut msg_sub = Vec::new();
        msg_sub.extend_from_slice(&[0x8a, 0x01, f17_sub.len() as u8]);
        msg_sub.extend_from_slice(&f17_sub);
        buf.push(0x0a);
        buf.push(sub_id.len() as u8);
        buf.extend_from_slice(sub_id.as_bytes());
        buf.push(0x12);
        buf.push(msg_sub.len() as u8);
        buf.extend_from_slice(&msg_sub);

        let meta_sub = parse_agyhub_meta(&buf, sub_id).unwrap();
        assert_eq!(meta_sub, AgySessionMeta { title: None, is_subagent: true });
    }
}
