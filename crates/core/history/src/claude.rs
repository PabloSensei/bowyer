//! Claude Code: one JSONL file per session in `~/.claude/projects/<folder>/<id>.jsonl`.
//! The folder name is the working folder with separators replaced, which loses
//! information, so the working folder comes from the `cwd` of the lines. Titles are
//! written again and again as the session goes on: the last one counts, and it sits near
//! the end of the file. Files grow to hundreds of megabytes, so a scan reads the head and
//! the tail only.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use envs::{Environment, ReadRange};
use model::{
    Block, Entry, HarnessKind, Role, SessionKey, SessionSummary, SourceStamp, ToolKind,
    ToolResult, Transcript, TurnState, Usage,
};
use serde_json::Value;

use crate::{HistorySource, KnownSummaries, parse_rfc3339_ms, text_of};

pub struct ClaudeSource;

/// The folder Claude Code keeps its config and sessions in on the machine of `env`:
/// `CLAUDE_CONFIG_DIR` when it is set and not empty on this computer, else `<home>/.claude`.
/// A host's own variable is not known here, so a host keeps `~/.claude`.
pub fn claude_config_dir(env: &dyn Environment, home: &str) -> String {
    config_override(env).unwrap_or_else(|| env.join(home, ".claude"))
}

/// The global settings file of Claude Code on the machine of `env` (MCP servers, projects):
/// `.claude.json` in `CLAUDE_CONFIG_DIR` when that is set on this computer, else
/// `<home>/.claude.json`.
pub fn claude_global_config(env: &dyn Environment, home: &str) -> String {
    match config_override(env) {
        Some(dir) => env.join(&dir, ".claude.json"),
        None => env.join(home, ".claude.json"),
    }
}

/// `CLAUDE_CONFIG_DIR` of this computer, when `env` is this computer.
fn config_override(env: &dyn Environment) -> Option<String> {
    let local = env.id().is_local();
    let value = if local { env.var("CLAUDE_CONFIG_DIR") } else { None };
    config_dir(local, value.as_deref())
}

/// The folder `CLAUDE_CONFIG_DIR` names, with its value passed in: only on this computer,
/// and only when it is not empty.
fn config_dir(local: bool, value: Option<&str>) -> Option<String> {
    let dir = value.map(str::trim).filter(|dir| local && !dir.is_empty())?;
    let trimmed = dir.trim_end_matches(['/', '\\']);
    Some(if trimmed.is_empty() { dir.to_owned() } else { trimmed.to_owned() })
}

const HEAD_BYTES: u64 = 96 * 1024;
const TAIL_BYTES: u64 = 256 * 1024;
/// How much of the start is read when the first prompt is not in [`HEAD_BYTES`]: a picture
/// in the first prompt makes its line megabytes long.
const LONG_HEAD_BYTES: u64 = 16 * 1024 * 1024;

/// Lines that hold nothing the window draws. Checked on the raw text, before parsing: some
/// of them are the largest lines in the file. `true` marks a family of types that start so.
const SKIPPED_TYPES: [(&str, bool); 6] = [
    ("api-request", true),
    ("file-history", true),
    ("queue-operation", false),
    ("atis-latch", false),
    ("artifact-", true),
    ("frame-link", false),
];

/// How much of a line is scanned for its own `type`. The type comes near the start; a line
/// whose first value is huge is read as it is, even if it would be skipped.
const TYPE_HEAD: usize = 4 * 1024;

/// The `type` of a history line, from its top-level object. A line may quote another line's
/// type in its text, or hold one in a nested block; only the line's own field says what it is.
fn line_type(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let limit = bytes.len().min(TYPE_HEAD);
    let mut depth = 0usize;
    let mut i = 0;
    while i < limit {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let key_start = i + 1;
                let mut key_end = key_start;
                while key_end < limit && bytes[key_end] != b'"' {
                    if bytes[key_end] == b'\\' {
                        key_end += 1;
                    }
                    key_end += 1;
                }
                if key_end >= limit {
                    return None;
                }
                i = key_end + 1;
                let mut colon = i;
                while colon < limit && matches!(bytes[colon], b' ' | b'\t') {
                    colon += 1;
                }
                if depth == 1 && colon < limit && bytes[colon] == b':' && &line[key_start..key_end] == "type" {
                    let mut value_start = colon + 1;
                    while value_start < limit && matches!(bytes[value_start], b' ' | b'\t') {
                        value_start += 1;
                    }
                    if bytes.get(value_start) != Some(&b'"') {
                        return None;
                    }
                    let value_start = value_start + 1;
                    let mut value_end = value_start;
                    while value_end < limit && bytes[value_end] != b'"' {
                        if bytes[value_end] == b'\\' {
                            value_end += 1;
                        }
                        value_end += 1;
                    }
                    return (value_end < limit).then(|| line.get(value_start..value_end)).flatten();
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skipped(line: &str, files: bool) -> bool {
    let Some(kind) = line_type(line) else { return false };
    SKIPPED_TYPES
        .iter()
        .filter(|(name, _)| !(files && *name == FILE_HISTORY))
        .any(|&(name, family)| if family { kind.starts_with(name) } else { kind == name })
}

/// The file history's lines: a scan skips them, a whole read keeps them for the changes of
/// each turn.
const FILE_HISTORY: &str = "file-history";

/// The notice a compaction leaves in the conversation.
const COMPACTED: &str = "Context compacted";

/// How Claude Code starts the text of a skill it loads, sent as a user line.
const SKILL_BODY: &str = "Base directory for this skill:";

/// The text of a skill Claude Code loaded, from its user line.
fn skill_body(value: &Value) -> Option<String> {
    let text = match value.pointer("/message/content")? {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().find_map(|item| (item.get("type").and_then(Value::as_str) == Some("text")).then(|| item.get("text").and_then(Value::as_str)).flatten())?.to_owned(),
        _ => return None,
    };
    text.trim_start().starts_with(SKILL_BODY).then_some(text)
}

/// What a scan learns from the lines it reads.
#[derive(Default)]
struct Facts {
    custom_title: Option<String>,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    /// The first line of the user is only a picture or a file: no prompt to name it by.
    first_attachment: bool,
    /// The first command the user sent (a skill or a slash command with its arguments): the
    /// prompt of a session that started with one and has no other.
    first_command: Option<String>,
    cwd: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
    turn: Option<TurnState>,
}

impl Facts {
    fn take(&mut self, value: &Value, from_tail: bool) {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "custom-title" => {
                if let Some(title) = value.get("customTitle").and_then(Value::as_str) {
                    self.custom_title = Some(title.to_owned());
                }
                return;
            }
            "ai-title" => {
                if let Some(title) = value.get("aiTitle").and_then(Value::as_str) {
                    self.ai_title = Some(title.to_owned());
                }
                return;
            }
            "summary" => {
                if let Some(title) = value.get("summary").and_then(Value::as_str) {
                    self.ai_title.get_or_insert_with(|| title.to_owned());
                }
                return;
            }
            "user" | "assistant" | "system" | "attachment" => {}
            _ => return,
        }
        let cwd = value.get("cwd").and_then(Value::as_str);
        let branch = value.get("gitBranch").and_then(Value::as_str).filter(|b| !b.is_empty());
        // The session belongs to the folder it began in, as Claude Code files it: a `cd` of
        // its shell changes the `cwd` of the later lines, never the project.
        if self.cwd.is_none() {
            self.cwd = cwd.map(str::to_owned);
        }
        if from_tail {
            if let Some(branch) = branch {
                self.branch = Some(branch.to_owned());
            }
        } else if self.branch.is_none() {
            self.branch = branch.map(str::to_owned);
        }
        if let Some(ms) = value.get("timestamp").and_then(Value::as_str).and_then(parse_rfc3339_ms) {
            self.first_ms = Some(self.first_ms.map_or(ms, |first| first.min(ms)));
            self.last_ms = Some(self.last_ms.map_or(ms, |last| last.max(ms)));
        }
        if from_tail {
            self.turn = turn_after(value).or(self.turn);
        }
        if kind == "assistant" && self.model.is_none() {
            self.model = value
                .pointer("/message/model")
                .and_then(Value::as_str)
                .filter(|model| !model.starts_with('<'))
                .map(str::to_owned);
        }
        if kind == "user"
            && self.first_command.is_none()
            && !from_tail
            && value.get("isMeta").and_then(Value::as_bool) != Some(true)
            && let Some(Value::String(text)) = value.pointer("/message/content")
            && let Some(name) = tag(text.trim_start(), "command-name")
        {
            let args = tag(text.trim_start(), "command-args").unwrap_or("").trim();
            let line = if args.is_empty() { name.trim().to_owned() } else { format!("{} {args}", name.trim()) };
            self.first_command = Some(model::shorten(&line, 500));
        }
        if kind == "user" && self.first_prompt.is_none() && !from_tail && is_human_prompt(value) {
            let text = without_reminders(&text_of(value.pointer("/message/content").unwrap_or(&Value::Null)));
            if !text.is_empty() {
                self.first_prompt = Some(model::shorten(&text, 500));
            }
        }
        if kind == "user" && self.first_prompt.is_none() && !from_tail && attachment_only(value) {
            self.first_attachment = true;
        }
    }
}

/// Where a turn stands after this line of the history, or `None` when the line says nothing
/// about it (a meta line, a system note).
fn turn_after(value: &Value) -> Option<TurnState> {
    let kind = value.get("type").and_then(Value::as_str)?;
    if value.get("isMeta").and_then(Value::as_bool) == Some(true) || value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = value.pointer("/message/content")?;
    let items: Vec<&Value> = match content {
        Value::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    };
    let has = |wanted: &str| items.iter().any(|item| item.get("type").and_then(Value::as_str) == Some(wanted));
    match kind {
        "assistant" if has("tool_use") => Some(TurnState::ToolPending),
        "assistant" if has("text") => Some(TurnState::Idle),
        "assistant" => None, // Thinking alone: the answer is still coming.
        "user" => {
            let text = text_of(content);
            if text.starts_with("[Request interrupted") || text.starts_with("<local-command") || text.starts_with("<command-") {
                Some(TurnState::Idle)
            } else if has("tool_result") || !text.trim().is_empty() || has("image") || has("document") {
                Some(TurnState::Working)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Where the turn stands after the last bytes of a history, as a scan would say: the
/// first line, likely cut, is skipped.
pub fn turn_of_tail(tail: &[u8]) -> Option<TurnState> {
    let text = String::from_utf8_lossy(tail);
    parse_lines(&text, true, false)
        .filter(|value| matches!(value.get("type").and_then(Value::as_str), Some("user" | "assistant")))
        .fold(None, |turn, value| turn_after(&value).or(turn))
}

/// A prompt a person typed, not a tool result, a meta line or a command echo.
fn is_human_prompt(value: &Value) -> bool {
    if meta_or_result(value) {
        return false;
    }
    match value.pointer("/message/content") {
        Some(Value::String(text)) => command_notice(text).is_none(),
        Some(Value::Array(items)) => items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("text")),
        _ => false,
    }
}

/// A line the window does not count as a prompt: the harness's own note, a compaction or a
/// tool's result.
fn meta_or_result(value: &Value) -> bool {
    value.get("isMeta").and_then(Value::as_bool) == Some(true)
        || value.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        || value.get("toolUseResult").is_some()
}

/// A user line of a picture or a file and no text: the session has no prompt to name it by.
fn attachment_only(value: &Value) -> bool {
    if meta_or_result(value) {
        return false;
    }
    let Some(Value::Array(items)) = value.pointer("/message/content") else { return false };
    let has = |kind: &str| items.iter().any(|item| item.get("type").and_then(Value::as_str) == Some(kind));
    !has("text") && (has("image") || has("document") || has("file"))
}

fn parse_lines(text: &str, skip_first: bool, skip_last: bool) -> impl Iterator<Item = Value> + '_ {
    parse_lines_with(text, skip_first, skip_last, false)
}

/// [`parse_lines`], keeping the file history's lines when `files` says so.
fn parse_lines_with(text: &str, skip_first: bool, skip_last: bool, files: bool) -> impl Iterator<Item = Value> + '_ {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if skip_last {
        lines.pop();
    }
    let start = usize::from(skip_first && !lines.is_empty());
    lines
        .into_iter()
        .skip(start)
        .filter(move |line| !line.trim().is_empty() && !skipped(line, files))
        .filter_map(|line| serde_json::from_str(line).ok())
}

/// Text above this size is parsed on several threads.
const PARALLEL_BYTES: usize = 4 << 20;
/// The text parsed at once: its values live together until they are fed.
const BATCH_BYTES: usize = 16 << 20;

/// Every line of a whole read (the file history's lines kept), parsed and handed to `feed`
/// in order. JSON parsing is most of the time of opening a big session, so a big text goes
/// through a pipeline: the threads of the machine parse a batch while the one before is fed,
/// and the values fed are freed on a thread of their own.
fn feed_lines(text: &str, mut feed: impl FnMut(&Value)) {
    let lines: Vec<&str> = text.split('\n').filter(|line| !line.trim().is_empty() && !skipped(line, true)).collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
    if text.len() < PARALLEL_BYTES || threads < 2 {
        for value in lines.iter().filter_map(|line| serde_json::from_str::<Value>(line).ok()) {
            feed(&value);
        }
        return;
    }
    let runs = batches(&lines, BATCH_BYTES);
    std::thread::scope(|scope| {
        let (parsed_tx, parsed_rx) = std::sync::mpsc::sync_channel::<Vec<Vec<Value>>>(2);
        let (spent_tx, spent_rx) = std::sync::mpsc::channel::<Vec<Vec<Value>>>();
        scope.spawn(move || spent_rx.into_iter().for_each(drop));
        scope.spawn(move || {
            for batch in runs {
                let pieces = batches(batch, batch.iter().map(|line| line.len()).sum::<usize>().div_ceil(threads));
                let parsed: Vec<Vec<Value>> = std::thread::scope(|inner| {
                    let handles: Vec<_> = pieces
                        .into_iter()
                        .map(|piece| inner.spawn(move || piece.iter().filter_map(|line| serde_json::from_str(line).ok()).collect::<Vec<Value>>()))
                        .collect();
                    handles.into_iter().map(|handle| handle.join().unwrap_or_default()).collect()
                });
                if parsed_tx.send(parsed).is_err() {
                    return;
                }
            }
        });
        for parsed in parsed_rx {
            parsed.iter().flatten().for_each(&mut feed);
            let _ = spent_tx.send(parsed);
        }
        drop(spent_tx);
    });
}

/// `lines` cut into runs of about `size` bytes each, in order.
fn batches<'a, 'b>(lines: &'b [&'a str], size: usize) -> Vec<&'b [&'a str]> {
    let mut runs = Vec::new();
    let mut from = 0;
    let mut taken = 0;
    for (i, line) in lines.iter().enumerate() {
        taken += line.len();
        if taken >= size.max(1) {
            runs.push(&lines[from..=i]);
            from = i + 1;
            taken = 0;
        }
    }
    if from < lines.len() {
        runs.push(&lines[from..]);
    }
    runs
}

/// The end of a Claude Code session from its last bytes, for a preview. `cut` says the
/// bytes start inside the file: their first line is part of one and is left out, as is a
/// last line still being written.
pub fn claude_tail(text: &str, cut: bool) -> Transcript {
    let mut parser = ClaudeParser::new();
    for value in parse_lines(text, cut, true) {
        parser.feed(&value);
    }
    parser.snapshot()
}

fn stem(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.strip_suffix(".jsonl").unwrap_or(name).to_owned()
}

impl ClaudeSource {
    /// The reads a summary of this file needs: the whole file when it is small, else its
    /// head and its tail.
    fn requests(meta: &envs::FileMeta) -> Vec<(String, ReadRange)> {
        if meta.size <= HEAD_BYTES + TAIL_BYTES {
            vec![(meta.path.clone(), ReadRange::All)]
        } else {
            vec![(meta.path.clone(), ReadRange::Head(HEAD_BYTES)), (meta.path.clone(), ReadRange::Tail(TAIL_BYTES))]
        }
    }

    fn summarize(env: &dyn Environment, meta: &envs::FileMeta, mut parts: Vec<Vec<u8>>) -> SessionSummary {
        let mut facts = Facts::default();
        if parts.len() == 1 {
            let text = String::from_utf8_lossy(&parts.remove(0)).into_owned();
            let values: Vec<Value> = parse_lines(&text, false, false).collect();
            for value in &values {
                facts.take(value, false);
            }
            for value in &values {
                if matches!(value.get("type").and_then(Value::as_str), Some("user" | "assistant")) {
                    facts.take(value, true);
                }
            }
        } else {
            let head = String::from_utf8_lossy(&parts[0]).into_owned();
            for value in parse_lines(&head, false, true) {
                facts.take(&value, false);
            }
            let tail = String::from_utf8_lossy(parts.get(1).map_or(&[][..], Vec::as_slice)).into_owned();
            for value in parse_lines(&tail, true, false) {
                facts.take(&value, true);
            }
        }
        let title = facts.custom_title.or(facts.ai_title).unwrap_or_default();
        SessionSummary {
            key: SessionKey { env: env.id(), harness: HarnessKind::Claude, id: stem(&meta.path) },
            title,
            first_prompt: facts.first_prompt.or(facts.first_command),
            first_attachment: facts.first_attachment,
            cwd: facts.cwd,
            git_branch: facts.branch,
            model: facts.model,
            created_ms: facts.first_ms.unwrap_or(meta.modified_ms),
            updated_ms: facts.last_ms.unwrap_or(meta.modified_ms).max(meta.modified_ms),
            parent: None,
            source: SourceStamp { path: meta.path.clone(), size: meta.size, modified_ms: meta.modified_ms },
            turn: facts.turn,
        }
    }
}

/// Files read per batch: a remote host answers each batch in one round trip.
const BATCH: usize = 64;

impl HistorySource for ClaudeSource {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn scan(&self, env: &dyn Environment, known: &dyn KnownSummaries, _cache: &Path) -> io::Result<Vec<SessionSummary>> {
        let root = env.join(&claude_config_dir(env, &env.home()?), "projects");
        let files = env.find_files(&root, ".jsonl", 2)?;
        let mut sessions = Vec::with_capacity(files.len());
        let mut changed = Vec::new();
        for meta in files {
            match known.known(&meta.path) {
                Some(summary)
                    if summary.source.size == meta.size && summary.source.modified_ms == meta.modified_ms =>
                {
                    sessions.push(summary)
                }
                _ => changed.push(meta),
            }
        }
        let mut again = Vec::new();
        for chunk in changed.chunks(BATCH) {
            let requests: Vec<Vec<(String, ReadRange)>> = chunk.iter().map(Self::requests).collect();
            let flat: Vec<(String, ReadRange)> = requests.iter().flatten().cloned().collect();
            let mut answers = env.read_many(&flat).into_iter();
            for (meta, wanted) in chunk.iter().zip(&requests) {
                let parts: io::Result<Vec<Vec<u8>>> = answers.by_ref().take(wanted.len()).collect();
                match parts {
                    Ok(parts) => {
                        let summary = Self::summarize(env, meta, parts);
                        if summary.first_prompt.is_none() && meta.size > HEAD_BYTES + TAIL_BYTES {
                            again.push((meta.clone(), summary));
                        } else if shown(&summary) {
                            sessions.push(summary);
                        }
                    }
                    Err(error) => {
                        eprintln!("claude history {}: {error}", meta.path);
                        // A file that did not read this time (a connection that dropped on
                        // its batch) keeps what was known of it: a scan without it would
                        // drop its row, its index and its paid digest.
                        if let Some(summary) = known.known(&meta.path) {
                            sessions.push(summary);
                        }
                    }
                }
            }
        }
        // The prompt, the folder and the start were not in the head: a long first line hid
        // them. Those files are read further, one at a time.
        for (meta, short) in again {
            let requests = [(meta.path.clone(), ReadRange::Head(LONG_HEAD_BYTES)), (meta.path.clone(), ReadRange::Tail(TAIL_BYTES))];
            let summary = match env.read_many(&requests).into_iter().collect::<io::Result<Vec<_>>>() {
                Ok(parts) => Self::summarize(env, &meta, parts),
                Err(_) => short,
            };
            if shown(&summary) {
                sessions.push(summary);
            }
        }
        Ok(crate::newest_per_key(sessions))
    }

    fn load(&self, env: &dyn Environment, summary: &SessionSummary, _cache: &Path) -> io::Result<Transcript> {
        let bytes = env.read(&summary.source.path, ReadRange::All)?;
        Ok(parse_transcript(&String::from_utf8_lossy(&bytes)))
    }
}

/// A session without a prompt, a title or a picture has nothing to show.
fn shown(summary: &SessionSummary) -> bool {
    summary.first_prompt.is_some() || !summary.title.is_empty() || summary.first_attachment
}

fn usage_of(value: &Value) -> Option<Usage> {
    let usage = value.pointer("/message/usage")?;
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    Some(Usage {
        input: field("input_tokens"),
        output: field("output_tokens"),
        cache_read: field("cache_read_input_tokens"),
        cache_write: field("cache_creation_input_tokens"),
        cache_write_long: usage
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// Reads Claude Code lines one at a time: the history file and the `stream-json` output
/// of `claude -p` have the same shape, so a live turn uses the same reader.
#[derive(Default, Clone)]
pub struct ClaudeParser {
    transcript: Transcript,
    /// Where each tool call sits, to attach its result when the user line brings it.
    calls: HashMap<String, (usize, usize)>,
    /// One message spans several lines that repeat its usage: count it once, at its last line.
    calls_by_message: HashMap<String, (Option<String>, Usage, i64)>,
    call_order: Vec<String>,
    /// The size of the context after the last compaction, and when it happened.
    post_compact: Option<(i64, u64)>,
    /// The last prompt and what came of it, to tell a turn the model never answered.
    last_prompt: Option<PromptTurn>,
    /// When the last user line (a prompt or a tool's result) was written: the next call
    /// was sent then.
    last_input_ms: i64,
}

/// A prompt, the lines that hang under it, and whether the model answered any of them.
#[derive(Default, Clone)]
struct PromptTurn {
    prompt: String,
    kept: String,
    start: usize,
    lines: HashSet<String>,
    errors: usize,
    answered: bool,
}

impl PromptTurn {
    fn failed(&self) -> bool {
        self.errors > 0 && !self.answered
    }
}

/// A line of a subagent, with only what the main conversation shows of it: its calls and
/// their results stay, its task and its own words go; `None` for a line of the conversation
/// itself. A live turn gets the same treatment before it reaches the parser.
fn without_subagent_words(value: &Value) -> Option<Value> {
    let subagent = value.get("parent_tool_use_id").is_some_and(|id| !id.is_null())
        || value.get("isSidechain").and_then(Value::as_bool) == Some(true);
    if !subagent {
        return None;
    }
    let mut value = value.clone();
    if let Some(content) = value.pointer_mut("/message/content") {
        let calls = match content.take() {
            Value::Array(blocks) => blocks.into_iter().filter(|block| matches!(block.get("type").and_then(Value::as_str), Some("tool_use" | "tool_result"))).collect(),
            _ => Vec::new(),
        };
        *content = Value::Array(calls);
    }
    Some(value)
}

/// A picture of a message: its media type and, when the history keeps it, its bytes.
fn image_block(item: &Value) -> Block {
    Block::Image {
        media_type: item.pointer("/source/media_type").and_then(Value::as_str).unwrap_or("image").to_owned(),
        data: item.pointer("/source/data").and_then(Value::as_str).map(str::to_owned),
    }
}

/// A document a user sent (a PDF, a text file): its name and kind, as one line. The history
/// keeps no text of it that the window could show.
fn document_notice(item: &Value) -> String {
    let media_type = item.pointer("/source/media_type").and_then(Value::as_str).unwrap_or("document");
    let name = ["title", "name", "file_name"]
        .iter()
        .find_map(|key| item.get(*key).and_then(Value::as_str))
        .or_else(|| item.pointer("/source/name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let kind = match media_type {
        "application/pdf" => "PDF".to_owned(),
        other => other.rsplit('/').next().unwrap_or(other).to_uppercase(),
    };
    match name {
        Some(name) => format!("📎 {name} ({kind})"),
        None => format!("📎 {kind}"),
    }
}

/// A prompt the user typed: a user line with text, a picture or a document, not a tool
/// result, a note of the harness or a slash command.
fn is_prompt(value: &Value) -> bool {
    if value.get("type").and_then(Value::as_str) != Some("user")
        || value.get("isMeta").and_then(Value::as_bool) == Some(true)
        || value.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || value.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    match value.pointer("/message/content") {
        Some(Value::String(text)) => command_notice(text).is_none() && !text.trim().is_empty(),
        Some(Value::Array(items)) => {
            let kind = |item: &Value| item.get("type").and_then(Value::as_str).map(str::to_owned);
            !items.iter().any(|item| kind(item).as_deref() == Some("tool_result"))
                && items.iter().any(|item| matches!(kind(item).as_deref(), Some("text") | Some("image") | Some("document")))
        }
        _ => false,
    }
}

impl ClaudeParser {
    /// The last call of the Skill tool since the last prompt, where the text of the skill it
    /// loaded belongs.
    fn last_skill_call(&self) -> Option<(usize, usize)> {
        let prompt = self.transcript.entries.iter().rposition(|entry| entry.role == Role::User).map_or(0, |at| at + 1);
        self.calls
            .values()
            .filter(|&&(entry, _)| entry >= prompt)
            .filter(|&&(entry, block)| matches!(self.transcript.entries.get(entry).and_then(|e| e.blocks.get(block)), Some(Block::ToolCall { name, .. }) if name == "Skill"))
            .max()
            .copied()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, value: &Value) {
    self.follow_prompt(value);
    // A subagent's lines are in the same stream and the same history file: its task would
    // read as a prompt of the user and its words as the answer.
    let filtered = without_subagent_words(value);
    let value = filtered.as_ref().unwrap_or(value);
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    let timestamp_ms = value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms)
        .unwrap_or(0);
    let id = value.get("uuid").and_then(Value::as_str).unwrap_or("").to_owned();
    match kind {
        "assistant" => {
            let message_id = value.pointer("/message/id").and_then(Value::as_str).unwrap_or("").to_owned();
            let model = value.pointer("/message/model").and_then(Value::as_str).map(str::to_owned);
            let fast = value.pointer("/message/usage/speed").and_then(Value::as_str) == Some("fast");
            let usage = usage_of(value);
            if let Some(usage) = usage {
                if !self.calls_by_message.contains_key(&message_id) {
                    self.call_order.push(message_id.clone());
                    // A new call: it went out with the user line before it.
                    if usage.context() > 0 {
                        let sent = if self.last_input_ms > 0 { self.last_input_ms } else { timestamp_ms };
                        self.transcript.last_request_ms = Some(self.transcript.last_request_ms.map_or(sent, |last| last.max(sent)));
                    }
                }
                let priced_model = if fast {
                    model.as_deref().map(|name| {
                        if model::pricing::is_fast_model(name) {
                            name.to_owned()
                        } else {
                            format!("{name}@fast")
                        }
                    })
                } else {
                    model.clone()
                };
                self.calls_by_message.insert(message_id.clone(), (priced_model, usage, timestamp_ms));
            }
            if let Some(model) = &model
                && !model.starts_with('<')
            {
                self.transcript.model = Some(model.clone());
            }
            let blocks = assistant_blocks(value);
            // Claude Code writes one line per content block of the same message.
            let same_message = self.transcript.entries.last().is_some_and(|last| {
                last.role == Role::Assistant && !message_id.is_empty() && last.id == message_id
            });
            if !same_message {
                self.transcript.entries.push(Entry {
                    id: message_id,
                    role: Role::Assistant,
                    timestamp_ms,
                    blocks: Vec::new(),
                    model,
                    usage,
                    compact_summary: false,
                });
            }
            let entry_index = self.transcript.entries.len() - 1;
            let entry = &mut self.transcript.entries[entry_index];
            entry.usage = usage.or(entry.usage);
            for block in blocks {
                if let Block::ToolCall { id, .. } = &block {
                    self.calls.insert(id.clone(), (entry_index, entry.blocks.len()));
                }
                entry.blocks.push(block);
            }
        }
        "user" => {
            if timestamp_ms > 0 && value.get("isSidechain").and_then(Value::as_bool) != Some(true) {
                self.last_input_ms = timestamp_ms;
            }
            // What a hook said to the model is not the user's: one quiet line, the same in a
            // turn that streams and in the history read again.
            if let Some(text) = hook_feedback(value) {
                self.transcript.entries.push(Entry {
                    id,
                    role: Role::System,
                    timestamp_ms,
                    blocks: vec![Block::Notice { text: format!("⚙ {}", model::shorten(&text.split_whitespace().collect::<Vec<_>>().join(" "), 200)) }],
                    model: None,
                    usage: None,
                    compact_summary: false,
                });
                return;
            }
            // The text of a skill Claude Code loaded goes to the call of the skill, folded
            // with it: the history marks it as meta, the stream of `claude -p` does not.
            if let Some(body) = skill_body(value) {
                let source = value.get("sourceToolUseID").or_else(|| value.get("source_tool_use_id")).and_then(Value::as_str);
                let call = source.and_then(|id| self.calls.get(id).copied()).or_else(|| self.last_skill_call());
                if let Some((entry, block)) = call
                    && let Some(Block::ToolCall { result: slot, .. }) = self.transcript.entries[entry].blocks.get_mut(block)
                {
                    match slot {
                        Some(result) => result.text = format!("{}\n\n{body}", result.text),
                        None => *slot = Some(ToolResult { text: body, is_error: false }),
                    }
                } else {
                    // A skill the user called by its command: a line that names it.
                    let first = body.lines().next().unwrap_or_default();
                    let name = first.trim_end().rsplit(['/', '\\']).next().unwrap_or_default();
                    self.transcript.entries.push(Entry {
                        id,
                        role: Role::System,
                        timestamp_ms,
                        blocks: vec![Block::Notice { text: format!("⚙ Skill loaded: {name}") }],
                        model: None,
                        usage: None,
                        compact_summary: false,
                    });
                }
                return;
            }
            if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return;
            }
            // The history marks the summary a compaction leaves; the stream of `claude -p`
            // only sends it right after the boundary as a user line that is no replay.
            let after_boundary = self.transcript.entries.last().is_some_and(|last| {
                last.role == Role::System && matches!(last.blocks.as_slice(), [Block::Notice { text }] if text == COMPACTED)
            });
            let compact = value.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
                || value.get("is_compact_summary").and_then(Value::as_bool) == Some(true)
                || (after_boundary && value.get("isReplay").and_then(Value::as_bool) == Some(false));
            let content = value.pointer("/message/content").cloned().unwrap_or(Value::Null);
            // A slash command and what it printed come as tagged user text: a notice.
            if let Value::String(text) = &content
                && let Some(notice) = command_notice(text)
            {
                if let Some(text) = notice {
                    self.transcript.entries.push(Entry {
                        id,
                        role: Role::System,
                        timestamp_ms,
                        blocks: vec![Block::Notice { text }],
                        model: None,
                        usage: None,
                        compact_summary: false,
                    });
                }
                return;
            }
            let mut blocks = Vec::new();
            match &content {
                Value::String(text) => {
                    let text = without_reminders(text);
                    if !text.is_empty() {
                        blocks.push(Block::Text { text });
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        match item.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                let text = without_reminders(item.get("text").and_then(Value::as_str).unwrap_or(""));
                                if !text.is_empty() {
                                    blocks.push(Block::Text { text });
                                }
                            }
                            Some("image") => blocks.push(image_block(item)),
                            Some("document") => blocks.push(Block::Notice { text: document_notice(item) }),
                            Some("tool_result") => {
                                let tool_id = item.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let content = item.get("content").unwrap_or(&Value::Null);
                                let result = ToolResult {
                                    text: text_of(content),
                                    is_error: item.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                                };
                                if let Some(&(entry, block)) = self.calls.get(tool_id)
                                    && let Some(Block::ToolCall { result: slot, .. }) =
                                        self.transcript.entries[entry].blocks.get_mut(block)
                                {
                                    // A skill's text that came first stays after the result.
                                    *slot = Some(match slot.take() {
                                        Some(body) if body.text.starts_with(SKILL_BODY) => {
                                            ToolResult { text: format!("{}\n\n{}", result.text, body.text), is_error: result.is_error }
                                        }
                                        _ => result,
                                    });
                                    // A picture a tool gave back (a screenshot, a page) goes to
                                    // the answer that made the call, after it: it is not a
                                    // prompt. Appended, so the places of the calls hold.
                                    let pictures = content
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
                                        .map(image_block);
                                    self.transcript.entries[entry].blocks.extend(pictures);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            if !blocks.is_empty() {
                self.transcript.entries.push(Entry {
                    id,
                    role: Role::User,
                    timestamp_ms,
                    blocks,
                    model: None,
                    usage: None,
                    compact_summary: compact,
                });
            }
        }
        "file-history-snapshot" => self.take_snapshot(value),
        "system" => {
            let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
            let text = match subtype {
                "compact_boundary" => {
                    // The history file writes camelCase, the stream of `claude -p` snake_case.
                    let tokens = value
                        .pointer("/compactMetadata/postTokens")
                        .or_else(|| value.pointer("/compact_metadata/post_tokens"))
                        .and_then(Value::as_u64);
                    if let Some(tokens) = tokens {
                        self.post_compact = Some((timestamp_ms, tokens));
                    }
                    Some(COMPACTED.to_owned())
                }
                "api_error" => value.get("content").and_then(Value::as_str).map(str::to_owned),
                _ if value.get("level").and_then(Value::as_str) == Some("error") => {
                    value.get("content").and_then(Value::as_str).map(str::to_owned)
                }
                _ => None,
            };
            if let Some(text) = text {
                self.transcript.entries.push(Entry {
                    id,
                    role: Role::System,
                    timestamp_ms,
                    blocks: vec![Block::Notice { text }],
                    model: None,
                    usage: None,
                    compact_summary: false,
                });
            }
        }
        "result" => {
            // The end of a turn of `claude -p`: the cost of this run.
            if let Some(cost) = value.get("total_cost_usd").and_then(Value::as_f64) {
                *self.transcript.cost_usd.get_or_insert(0.0) += cost;
            }
        }
        "cost-state" => {
            self.transcript.cost_usd = value.get("totalCostUSD").and_then(Value::as_f64);
        }
        "tools-used" => {
            if let Some(tools) = value.get("tools").and_then(Value::as_array) {
                self.transcript.tools_seen =
                    tools.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        _ => {}
    }
    }

    /// Keeps track of the last prompt: the lines under it, whether the model answered, and a
    /// prompt that left it behind. Claude Code resumed before a failed prompt
    /// (`--resume-session-at`) writes the next prompt under the line before it, so the failed
    /// turn stays in the file on a branch no one follows: its entries go.
    fn follow_prompt(&mut self, value: &Value) {
        let Some(uuid) = value.get("uuid").and_then(Value::as_str).filter(|uuid| !uuid.is_empty()) else { return };
        let parent = value.get("parentUuid").and_then(Value::as_str).unwrap_or("");
        let prompt = is_prompt(value);
        if let Some(turn) = &mut self.last_prompt {
            if turn.lines.contains(parent) {
                turn.lines.insert(uuid.to_owned());
                match value.get("type").and_then(Value::as_str) {
                    Some("assistant") if value.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) => turn.errors += 1,
                    Some("assistant") => turn.answered = true,
                    // A tool result means the model had called a tool.
                    Some("user") if !prompt && value.get("isMeta").and_then(Value::as_bool) != Some(true) => turn.answered = true,
                    _ => {}
                }
            } else if prompt && !parent.is_empty() && parent == turn.kept && turn.failed() {
                let start = turn.start;
                self.transcript.entries.truncate(start);
                self.calls.retain(|_, (entry, _)| *entry < start);
            }
        }
        if prompt && !parent.is_empty() {
            self.transcript.branch_points.push((uuid.to_owned(), parent.to_owned()));
        }
        if prompt {
            self.last_prompt = (!parent.is_empty()).then(|| PromptTurn {
                prompt: uuid.to_owned(),
                kept: parent.to_owned(),
                start: self.transcript.entries.len(),
                lines: HashSet::from([uuid.to_owned()]),
                ..Default::default()
            });
        }
    }

    /// A line of Claude Code's file history: the files it tracks when a prompt comes. An
    /// update adds the files first changed during that prompt's turn, as they were before.
    fn take_snapshot(&mut self, value: &Value) {
        let Some(prompt) = value.get("messageId").and_then(Value::as_str).filter(|id| !id.is_empty()) else { return };
        let Some(tracked) = value.pointer("/snapshot/trackedFileBackups").and_then(Value::as_object) else { return };
        let files = tracked.iter().map(|(key, backup)| {
            // The key is the path as Claude named it, often under the session's folder; the
            // folder it really is in comes beside it.
            let name = key.rsplit(['/', '\\']).next().unwrap_or(key);
            let path = match backup.get("realParentDir").and_then(Value::as_str) {
                Some(dir) => format!("{}{}{name}", dir.trim_end_matches(['/', '\\']), if dir.contains('\\') { '\\' } else { '/' }),
                None => key.clone(),
            };
            model::SnapshotFile { path, backup: backup.get("backupFileName").and_then(Value::as_str).map(str::to_owned) }
        });
        let snapshots = &mut self.transcript.file_snapshots;
        match snapshots.iter_mut().find(|snapshot| snapshot.prompt == prompt) {
            Some(snapshot) => {
                for file in files {
                    match snapshot.files.iter_mut().find(|known| known.path == file.path) {
                        Some(known) => *known = file,
                        None => snapshot.files.push(file),
                    }
                }
            }
            None => snapshots.push(model::FileSnapshot { prompt: prompt.to_owned(), files: files.collect() }),
        }
    }

    /// The transcript so far, with every model call counted.
    pub fn snapshot(&self) -> Transcript {
        self.clone().finish()
    }

    pub fn finish(mut self) -> Transcript {
        self.transcript.failed_turn = self
            .last_prompt
            .as_ref()
            .filter(|turn| turn.failed())
            .map(|turn| model::FailedTurn { prompt: turn.prompt.clone(), kept: turn.kept.clone(), start: turn.start });
        for id in std::mem::take(&mut self.call_order) {
            if let Some((model, usage, timestamp_ms)) = self.calls_by_message.remove(&id) {
                self.transcript.add_named_call(&id, model.as_deref().filter(|m| !m.starts_with('<')), usage, timestamp_ms);
            }
        }
        // A compaction after the last call: the context is its summary until the next call.
        if let Some((at, tokens)) = self.post_compact
            && self.transcript.last_call_ms.is_none_or(|last| at >= last)
        {
            self.transcript.last_usage = Some(Usage { input: tokens, ..Usage::default() });
        }
        self.transcript
    }
}

/// A session file read up to its last whole line, which reads on from there when the file
/// grows: a session that runs in a terminal while it is open costs the new lines, not the
/// whole file again.
#[derive(Clone)]
pub struct ClaudeFollower {
    path: String,
    parser: ClaudeParser,
    /// The bytes read and fed, always up to the end of a line.
    offset: u64,
    /// Where the turn stands after the last line that tells.
    turn: Option<TurnState>,
}

impl ClaudeFollower {
    /// Reads the whole file.
    pub fn open(env: &dyn Environment, path: &str) -> io::Result<Self> {
        let mut follower = Self { path: path.to_owned(), parser: ClaudeParser::new(), offset: 0, turn: None };
        follower.feed(&env.read(path, ReadRange::All)?);
        Ok(follower)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// The bytes read so far.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Reads what was written since the last time. A file that got shorter was written
    /// anew and is read from the start. Returns whether anything new came.
    pub fn read_on(&mut self, env: &dyn Environment) -> io::Result<bool> {
        if env.stat(&self.path)?.size < self.offset {
            *self = Self::open(env, &self.path)?;
            return Ok(true);
        }
        let before = self.offset;
        self.feed(&env.read(&self.path, ReadRange::From(self.offset))?);
        Ok(self.offset > before)
    }

    /// Feeds the whole lines of `bytes`; a line still being written waits for its end.
    fn feed(&mut self, bytes: &[u8]) {
        let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else { return };
        let text = String::from_utf8_lossy(&bytes[..=end]);
        feed_lines(&text, |value| {
            self.turn = turn_after(value).or(self.turn);
            self.parser.feed(value);
        });
        self.offset += end as u64 + 1;
    }

    /// Where the turn stands, as a scan of the file would say.
    pub fn turn(&self) -> Option<TurnState> {
        self.turn
    }

    /// The transcript so far.
    pub fn transcript(&self) -> Transcript {
        self.parser.snapshot()
    }
}

/// A user's text without the `<system-reminder>` blocks the harness adds to it for the model
/// (where a worktree is, what changed in a file): they are not what the user wrote.
fn without_reminders(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    if !text.contains(OPEN) {
        return text.trim().to_owned();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        match rest[start..].find(CLOSE) {
            Some(end) => rest = &rest[start + end + CLOSE.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// The text between `<name>` and `</name>`.
fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let start = text.find(&format!("<{name}>"))? + name.len() + 2;
    let end = start + text[start..].find(&format!("</{name}>"))?;
    Some(&text[start..end])
}

/// What a line of a slash command shows: `Some(Some(notice))` for the command and its
/// output, `Some(None)` for a line to leave out, `None` for an ordinary message.
/// The text of a `user` line that a hook wrote for the model (a Stop hook that asks for more,
/// a blocking error): marked `rowSource: "hook"` or `hookText` by Claude Code 2.1.332, known
/// by its first words in an older history or in a streamed turn.
pub fn hook_feedback(value: &Value) -> Option<String> {
    let text = match value.pointer("/message/content")? {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => return None,
    };
    let marked = value.get("rowSource").and_then(Value::as_str) == Some("hook") || value.get("hookText").and_then(Value::as_bool) == Some(true);
    let lead = text.trim_start();
    let known = ["Stop hook feedback", "Stop hook blocking error", "SubagentStop hook feedback", "SubagentStop hook blocking error"].iter().any(|start| lead.starts_with(start));
    (marked || known).then(|| lead.trim_end().to_owned()).filter(|text| !text.is_empty())
}

fn command_notice(text: &str) -> Option<Option<String>> {
    let text = text.trim_start();
    if let Some(name) = tag(text, "command-name") {
        let args = tag(text, "command-args").unwrap_or("").trim();
        let line = if args.is_empty() { name.trim().to_owned() } else { format!("{} {args}", name.trim()) };
        return Some(Some(format!("⌘ {line}")));
    }
    for name in ["local-command-stdout", "local-command-stderr"] {
        if text.starts_with(&format!("<{name}>")) {
            let output = tag(text, name).unwrap_or("").trim();
            return Some((!output.is_empty()).then(|| output.to_owned()));
        }
    }
    // The harness tells the model that a background command or agent finished: one line.
    if text.starts_with("<task-notification>") {
        let summary = tag(text, "summary").map(unescape_xml).map(|summary| task_line(&summary)).filter(|summary| !summary.is_empty());
        let status = tag(text, "status").map(str::trim).unwrap_or_default();
        return Some(Some(match summary {
            Some(summary) => format!("◷ {summary}"),
            None => format!("◷ task {status}").trim_end().to_owned(),
        }));
    }
    text.starts_with("<local-command-caveat>").then_some(None)
}

/// The text of an XML element as written: `&lt;`, `&gt;`, `&quot;`, `&apos;` and `&amp;`
/// read back (`&amp;` last, so `&amp;gt;` stays `&gt;`).
fn unescape_xml(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&")
}

/// A task's summary as one line that says how it ended first: `Background command "<a long
/// command>" completed (exit code 0)` becomes `Background command completed (exit code 0):
/// <the command>`, so cutting the line short cuts the command, not the outcome.
fn task_line(summary: &str) -> String {
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let (Some(open), Some(close)) = (summary.find('"'), summary.rfind('"')) else { return summary };
    let (kind, what, outcome) = (summary[..open].trim(), &summary[open + 1..close], summary[close + 1..].trim());
    if close <= open || kind.is_empty() || outcome.is_empty() || what.is_empty() {
        return summary;
    }
    format!("{kind} {outcome}: {what}")
}

/// The whole transcript of a session file.
pub fn parse_transcript(text: &str) -> Transcript {
    let mut parser = ClaudeParser::new();
    feed_lines(text, |value| parser.feed(value));
    parser.finish()
}

fn assistant_blocks(value: &Value) -> Vec<Block> {
    let Some(items) = value.pointer("/message/content").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let text = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
            match item.get("type").and_then(Value::as_str)? {
                "text" => Some(Block::Text { text: text("text") }),
                "thinking" => {
                    let thinking = text("thinking");
                    (!thinking.is_empty()).then_some(Block::Thinking { text: thinking })
                }
                "tool_use" | "server_tool_use" => {
                    let name = text("name");
                    Some(Block::ToolCall {
                        id: text("id"),
                        kind: ToolKind::classify(&name),
                        name,
                        input: item.get("input").cloned().unwrap_or(Value::Null),
                        result: None,
                    })
                }
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {

    /// Claude Code keeps its folder where `CLAUDE_CONFIG_DIR` says when it is set and not
    /// empty, and in the home folder otherwise. Passed in, so no test changes the process
    /// environment.
    #[test]
    fn the_claude_folder_follows_the_config_variable() {
        assert_eq!(super::config_dir(true, None), None);
        assert_eq!(super::config_dir(true, Some("")), None);
        assert_eq!(super::config_dir(true, Some("  ")), None);
        assert_eq!(super::config_dir(true, Some("/srv/claude/")).as_deref(), Some("/srv/claude"));
        assert_eq!(super::config_dir(true, Some("C:\\cfg\\")).as_deref(), Some("C:\\cfg"));
        assert_eq!(super::config_dir(false, Some("/srv/claude")), None, "a host keeps ~/.claude");
    }

    /// The text of a skill Claude Code loads folds into the call of the skill, from the
    /// stream (no meta mark) and from the history (meta, after the result).
    #[test]
    fn a_skill_text_folds_into_its_call() {
        let lines = [
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"find earbuds"}}"#,
            r#"{"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"toolu_s","name":"Skill","input":{"skill":"shop"}}]}}"#,
            r#"{"type":"user","uuid":"u2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_s","content":"Launching skill: shop"}]}}"#,
            r#"{"type":"user","uuid":"u3","message":{"role":"user","content":[{"type":"text","text":"Base directory for this skill: /home/u/.claude/skills/shop\n\n# Shop\nLong rules."}]}}"#,
        ];
        let mut parser = ClaudeParser::default();
        for line in lines {
            parser.feed(&serde_json::from_str(line).unwrap());
        }
        let transcript = parser.snapshot();
        let users = transcript.entries.iter().filter(|entry| entry.role == Role::User).count();
        assert_eq!(users, 1, "only the prompt is the user's");
        let result = transcript.entries.iter().flat_map(|entry| &entry.blocks).find_map(|block| match block {
            Block::ToolCall { name, result, .. } if name == "Skill" => result.clone(),
            _ => None,
        });
        let text = result.unwrap().text;
        assert!(text.starts_with("Launching skill: shop") && text.contains("Long rules."), "{text}");

        // A skill called by its command has no call: a short line names it.
        let mut parser = ClaudeParser::default();
        parser.feed(&serde_json::from_str(r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hi"}}"#).unwrap());
        parser.feed(&serde_json::from_str(r#"{"type":"user","uuid":"u2","isMeta":true,"message":{"role":"user","content":"Base directory for this skill: C:\\Users\\u\\.claude\\skills\\shop\n\n# Shop"}}"#).unwrap());
        let last = parser.snapshot().entries.last().cloned().unwrap();
        assert!(matches!(last.blocks.as_slice(), [Block::Notice { text }] if text == "⚙ Skill loaded: shop"), "{last:?}");
    }

    /// A document a user sent is a line with its name and kind; a picture inside a tool's
    /// result comes after the call, not lost with the text of the result.
    #[test]
    fn a_document_and_a_tool_results_picture_show() {
        let text = [
            r#"{"type":"user","uuid":"u0","message":{"role":"user","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"AA=="},"title":"report.pdf"}]}}"#,
            r#"{"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{}}]}}"#,
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"see the shot"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]}]}}"#,
        ]
        .join("\n");
        let transcript = parse_transcript(&text);
        assert!(
            matches!(&transcript.entries[0].blocks[..], [Block::Notice { text }] if text == "📎 report.pdf (PDF)"),
            "{:?}",
            transcript.entries[0].blocks
        );
        let result = transcript.entries.iter().flat_map(|entry| &entry.blocks).find_map(|block| match block {
            Block::ToolCall { result, .. } => result.clone(),
            _ => None,
        });
        assert_eq!(result.unwrap().text, "see the shot");
        // The picture belongs to the answer that made the call, not to a new prompt.
        assert_eq!(transcript.entries.len(), 2, "{:?}", transcript.entries);
        assert_eq!(transcript.entries[1].role, Role::Assistant);
        assert!(
            matches!(
                &transcript.entries[1].blocks[..],
                [Block::ToolCall { .. }, Block::Image { media_type, data: Some(data) }] if media_type == "image/png" && data == "AA=="
            ),
            "{:?}",
            transcript.entries[1].blocks
        );
        assert_eq!(turn_of_tail(text.as_bytes()), Some(TurnState::Working), "the picture's line is still a tool result");
    }

    /// A line is skipped by its own `type`, not by a type quoted in its text or held in a
    /// nested block.
    #[test]
    fn only_the_lines_own_type_skips_it() {
        let quoted = r#"{"type":"user","message":{"role":"user","content":"The text says \"type\":\"frame-link\"."}}"#;
        assert!(!skipped(quoted, false), "a quoted type is not the line's");
        let nested = r#"{"type":"user","message":{"role":"user","content":[{"type":"frame-link","text":"x"}]}}"#;
        assert!(!skipped(nested, false), "a nested type is not the line's");
        assert!(skipped(r#"{"type":"frame-link","data":{}}"#, false));
        assert!(skipped(r#"{"type":"api-request-1","data":{}}"#, false), "a prefix marks the family");
        assert!(skipped(r#"{"type":"frame-link","data":{}}"#, true), "a whole read skips everything but the file history");
        assert!(skipped(r#"{"type":"file-history-snapshot","messageId":"p"}"#, false));
        assert!(!skipped(r#"{"type":"file-history-snapshot","messageId":"p"}"#, true));
        assert!(!skipped(r#"{"message":{"type":"user"},"type":"user"}"#, false), "a type before the line's own object");
        assert!(skipped(r#"{"message":{"type":"frame-link"},"type":"queue-operation"}"#, false), "the own type after a nested one");
        assert!(!skipped(r#"{"type":"frame-link-x","data":{}}"#, false), "a single type matches whole");
        assert!(skipped(r#"{"parentUuid":null, "isSidechain":false, "type" : "atis-latch"}"#, false), "spaces around the colon");
    }

    use super::*;
    use envs::LocalEnvironment;
    use test_support::TempDir;

    /// A subagent's lines are in the history file too: its task and its words are not a
    /// prompt and an answer of the conversation; its calls are, with their results.
    #[test]
    fn a_subagent_in_the_history_shows_by_its_calls_not_its_words() {
        let text = [
            r#"{"type":"user","uuid":"p1","parentUuid":null,"message":{"role":"user","content":"How much is the kettle?"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"p1","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Task","input":{"description":"Find prices","prompt":"Find the price of the kettle."}}]}}"#,
            r#"{"type":"user","uuid":"s1","parentUuid":"t1","isSidechain":true,"message":{"role":"user","content":[{"type":"text","text":"Find the price of the kettle."}]}}"#,
            r#"{"type":"assistant","uuid":"s2","parentUuid":"s1","isSidechain":true,"message":{"id":"sm1","role":"assistant","content":[{"type":"thinking","thinking":"Where to look."},{"type":"text","text":"Let me look it up."},{"type":"tool_use","id":"w1","name":"WebFetch","input":{"url":"https://example.com/kettle"}}]}}"#,
            r#"{"type":"user","uuid":"s3","parentUuid":"s2","isSidechain":true,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"w1","content":"Kettle: 99"}]}}"#,
            r#"{"type":"assistant","uuid":"s4","parentUuid":"s3","isSidechain":true,"message":{"id":"sm2","role":"assistant","content":[{"type":"text","text":"The kettle costs 99."}]}}"#,
            r#"{"type":"user","uuid":"u2","parentUuid":"t1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"The kettle costs 99."}]}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"u2","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"It costs 99."}]}}"#,
        ]
        .join("\n");
        let transcript = parse_transcript(&text);
        let words: Vec<&str> = transcript
            .entries
            .iter()
            .filter(|entry| entry.role != Role::System)
            .flat_map(|entry| &entry.blocks)
            .filter_map(|block| match block {
                Block::Text { text } | Block::Thinking { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(words, ["How much is the kettle?", "It costs 99."], "a subagent's words stay out");
        let calls: Vec<(&str, bool)> = transcript
            .entries
            .iter()
            .flat_map(|entry| &entry.blocks)
            .filter_map(|block| match block {
                Block::ToolCall { name, result, .. } => Some((name.as_str(), result.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("Task", true), ("WebFetch", true)], "its calls and their results stay");
    }

    #[test]
    fn the_end_of_a_history_tells_where_the_turn_stands() {
        let line = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let call = line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#);
        let result = line(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}"#);
        let answer = line(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#);
        let thinking = line(r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"}]}}"#);
        let stop = line(r#"{"type":"user","message":{"content":"[Request interrupted by user]"}}"#);
        let meta = line(r#"{"type":"user","isMeta":true,"message":{"content":"caveat"}}"#);
        assert_eq!(turn_after(&call), Some(TurnState::ToolPending));
        assert_eq!(turn_after(&result), Some(TurnState::Working));
        assert_eq!(turn_after(&answer), Some(TurnState::Idle));
        assert_eq!(turn_after(&thinking), None);
        assert_eq!(turn_after(&stop), Some(TurnState::Idle));
        assert_eq!(turn_after(&meta), None);

        let tail = b"t\":\"cut\"}}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"Bash\",\"input\":{}}]}}\n{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"caveat\"}}\n";
        assert_eq!(turn_of_tail(tail), Some(TurnState::ToolPending), "a meta line keeps the state");
        assert_eq!(turn_of_tail(b""), None);
    }

    /// A synthetic session in the shape Claude Code writes.
    const SESSION: &str = r#"{"type":"queue-operation","operation":"enqueue","content":"hi","sessionId":"s1"}
{"parentUuid":null,"type":"user","message":{"role":"user","content":"Fix the failing test in parser.rs"},"uuid":"u1","timestamp":"2026-11-01T10:00:00.000Z","cwd":"/work/app","gitBranch":"main","sessionId":"s1"}
{"type":"assistant","message":{"id":"m1","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"Let me look."}],"usage":{"input_tokens":5,"output_tokens":10,"cache_read_input_tokens":1000,"cache_creation_input_tokens":200}},"uuid":"a1","timestamp":"2026-11-01T10:00:01.000Z","cwd":"/work/app"}
{"type":"assistant","message":{"id":"m1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/work/app/parser.rs","old_string":"a","new_string":"b\nc"}}],"usage":{"input_tokens":5,"output_tokens":10,"cache_read_input_tokens":1000,"cache_creation_input_tokens":200}},"uuid":"a2","timestamp":"2026-11-01T10:00:02.000Z"}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]},"toolUseResult":{},"uuid":"u2","timestamp":"2026-11-01T10:00:03.000Z"}
{"type":"assistant","message":{"id":"m2","model":"claude-opus-5-5","content":[{"type":"text","text":"Fixed."}],"usage":{"input_tokens":1,"output_tokens":3,"cache_read_input_tokens":1500,"cache_creation_input_tokens":0}},"uuid":"a3","timestamp":"2026-11-01T10:00:04.000Z","gitBranch":"fix/parser"}
{"type":"custom-title","customTitle":"Parser fix","sessionId":"s1"}
{"type":"cost-state","totalCostUSD":0.25}
"#;

    #[test]
    fn a_transcript_merges_split_messages_and_attaches_results() {
        let transcript = parse_transcript(SESSION);
        assert_eq!(transcript.entries.len(), 3);
        let first = &transcript.entries[1];
        assert_eq!(first.blocks.len(), 2, "thinking and the edit share one message");
        let Block::ToolCall { result, kind, .. } = &first.blocks[1] else { panic!("a call") };
        assert_eq!(*kind, ToolKind::Edit);
        assert_eq!(result.as_ref().map(|r| r.text.as_str()), Some("ok"));
        assert_eq!(transcript.last_usage.map(|u| u.context()), Some(1501));
        assert_eq!(transcript.total_usage.output, 13, "a split message counts once");
        assert_eq!(transcript.cost_usd, Some(0.25));
        assert_eq!(transcript.changes()[0].added, 2);
    }

    /// A session whose second prompt only got an API error, as Claude Code writes it (made-up
    /// ids and text, the shape of the lines of a real one).
    const FAILED: &str = r#"{"parentUuid":null,"type":"user","message":{"role":"user","content":"Say one"},"uuid":"p1","timestamp":"2026-11-01T10:00:00.000Z"}
{"parentUuid":"p1","type":"attachment","attachment":{},"uuid":"t1","timestamp":"2026-11-01T10:00:00.100Z"}
{"parentUuid":"t1","type":"assistant","message":{"id":"m1","model":"claude-haiku-5-5","role":"assistant","content":[{"type":"text","text":"One"}],"usage":{"input_tokens":3,"output_tokens":1}},"uuid":"a1","timestamp":"2026-11-01T10:00:01.000Z"}
{"parentUuid":"a1","type":"attachment","attachment":{},"uuid":"t2","timestamp":"2026-11-01T10:00:01.100Z"}
{"type":"last-prompt","leafUuid":"t2"}
{"type":"queue-operation","operation":"enqueue"}
{"parentUuid":"t2","type":"user","message":{"role":"user","content":[{"type":"text","text":"Meant for another session"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}]},"uuid":"p2","timestamp":"2026-11-01T10:01:00.000Z"}
{"parentUuid":"p2","type":"attachment","attachment":{},"uuid":"t3","timestamp":"2026-11-01T10:01:00.100Z"}
{"type":"api-request","id":"r"}
{"parentUuid":"t3","type":"assistant","message":{"id":"e1","model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"API Error: 400 no such model"}]},"isApiErrorMessage":true,"uuid":"a2","timestamp":"2026-11-01T10:01:01.000Z"}
{"type":"last-prompt","leafUuid":"a2"}
"#;

    #[test]
    fn a_prompt_that_only_got_errors_is_a_failed_turn() {
        let mut transcript = parse_transcript(FAILED);
        let failed = transcript.failed_turn.clone().expect("a failed turn");
        assert_eq!((failed.prompt.as_str(), failed.kept.as_str(), failed.start), ("p2", "t2", 2));
        assert_eq!(transcript.entries.len(), 4, "prompt, answer, prompt, error");
        assert!(transcript.hide_failed_turn("p2"));
        assert_eq!(transcript.entries.len(), 2);
        assert!(!parse_transcript(FAILED).hide_failed_turn("p1"), "only the failed prompt goes");

        // An answer after it, or a tool call, makes it a turn like any other.
        let answered = FAILED.to_owned()
            + r#"{"parentUuid":"a2","type":"assistant","message":{"id":"m2","model":"claude-haiku-5-5","role":"assistant","content":[{"type":"text","text":"Two"}]},"uuid":"a3"}"#
            + "\n";
        assert_eq!(parse_transcript(&answered).failed_turn, None);
        let first = SESSION.lines().take(1).collect::<String>();
        assert_eq!(parse_transcript(&first).failed_turn, None, "a first prompt without a line before it cannot be dropped");
    }

    #[test]
    fn a_turn_resumed_before_the_failed_prompt_leaves_it_out() {
        // What Claude Code writes after `--resume-session-at t2 --resume-drops-turn p2`: the
        // failed turn stays in the file, the next prompt hangs under the line before it.
        let resumed = FAILED.to_owned()
            + r#"{"parentUuid":"t2","type":"user","message":{"role":"user","content":"Say two"},"uuid":"p3","timestamp":"2026-11-01T10:02:00.000Z"}"#
            + "\n"
            + r#"{"parentUuid":"p3","type":"assistant","message":{"id":"m3","model":"claude-haiku-5-5","role":"assistant","content":[{"type":"text","text":"Two"}],"usage":{"input_tokens":3,"output_tokens":1}},"uuid":"a4","timestamp":"2026-11-01T10:02:01.000Z"}"#
            + "\n";
        let transcript = parse_transcript(&resumed);
        let texts: Vec<String> = transcript
            .entries
            .iter()
            .flat_map(|entry| &entry.blocks)
            .filter_map(|block| match block {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["Say one", "One", "Say two", "Two"]);
        assert_eq!(transcript.failed_turn, None);
        assert_eq!(transcript.total_usage.output, 2, "both answers count");
    }

    /// The failed turn of a real history file, and what the reader shows of it:
    /// `BOWYER_CLAUDE_FILE=path cargo test -p history failed_turn_of_a_real_file -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads a history file of this computer"]
    fn failed_turn_of_a_real_file() {
        let path = std::env::var("BOWYER_CLAUDE_FILE").expect("BOWYER_CLAUDE_FILE");
        let transcript = parse_transcript(&std::fs::read_to_string(path).unwrap());
        println!("failed turn: {:?}", transcript.failed_turn);
        for entry in &transcript.entries {
            for block in &entry.blocks {
                if let Block::Text { text } = block {
                    println!("{:?}: {}", entry.role, text.lines().next().unwrap_or(""));
                }
            }
        }
    }

    #[test]
    fn the_usage_by_day_counts_each_call_as_the_session_does() {
        let transcript = parse_transcript(SESSION);
        assert_eq!(transcript.usage_since(0), transcript.usage_by_model, "a split message counts once here too");
        let next_day = crate::parse_rfc3339_ms("2026-11-02T00:00:00Z").unwrap();
        assert!(transcript.usage_since(next_day).is_empty());
    }

    /// A session resumed into a new file repeats the calls of the one before: the month's
    /// sum counts them once.
    #[test]
    fn a_resumed_session_does_not_count_the_calls_before_it_twice() {
        let first = parse_transcript(SESSION);
        let resumed = parse_transcript(&format!("{SESSION}{SESSION}"));
        assert!(!first.named_calls.is_empty());
        let mut alone = model::UsageSum::default();
        alone.add_session(&first.spent_since(0));
        let mut both = model::UsageSum::default();
        both.add_session(&first.spent_since(0));
        both.add_session(&resumed.spent_since(0));
        assert_eq!(both.buckets, alone.buckets);
        assert_eq!(alone.buckets, first.usage_by_model);
    }

    #[test]
    fn a_follower_reads_on_as_the_file_grows() {
        let dir = TempDir::new("claude_follow");
        let path = dir.path().join("s1.jsonl");
        let path_text = path.to_string_lossy().into_owned();
        let env = LocalEnvironment::new();
        // The file ends in the middle of the edit line, as a harness writing it would leave it.
        let cut = SESSION.find("\"name\":\"Edit\"").unwrap();
        std::fs::write(&path, &SESSION[..cut]).unwrap();
        let mut follower = ClaudeFollower::open(&env, &path_text).unwrap();
        let start = follower.offset();
        assert!(start > 0 && start < cut as u64, "the half line waits");
        assert!(!follower.read_on(&env).unwrap(), "nothing new");

        std::fs::write(&path, SESSION).unwrap();
        assert!(follower.read_on(&env).unwrap());
        assert_eq!(follower.offset(), SESSION.len() as u64);
        assert_eq!(follower.turn(), Some(TurnState::Idle), "the answer ends the turn");
        let whole = parse_transcript(SESSION);
        let followed = follower.transcript();
        assert_eq!(followed.entries.len(), whole.entries.len());
        assert_eq!(followed.total_usage.output, whole.total_usage.output, "the split message still counts once");
        assert_eq!(followed.changes()[0].added, 2);

        // Written anew and shorter: read from the start.
        let first = SESSION.lines().take(2).map(|line| format!("{line}\n")).collect::<String>();
        std::fs::write(&path, &first).unwrap();
        assert!(follower.read_on(&env).unwrap());
        assert_eq!(follower.offset(), first.len() as u64);
        assert_eq!(follower.transcript().entries.len(), 1);
    }

    /// The same over SSH, on a temporary file of a real host:
    /// `BOWYER_SSH_HOST=user@host BOWYER_SSH_KEY=~/.ssh/key cargo test -p history -- --ignored`.
    #[test]
    #[ignore = "needs an SSH host"]
    fn a_follower_reads_on_over_ssh() {
        let host = std::env::var("BOWYER_SSH_HOST").expect("BOWYER_SSH_HOST");
        let key = std::env::var_os("BOWYER_SSH_KEY").map(std::path::PathBuf::from);
        let env = envs::SshEnvironment::new(&host).with_identity(key);
        let path = env.run("mktemp", &["-t", "bowyer-follow.XXXXXX"], None).unwrap().trim().to_owned();
        let write = |text: &str, append: bool| {
            let script = if append { "cat >> \"$1\"" } else { "cat > \"$1\"" };
            env.run_with_input("sh", &["-c", script, "sh", &path], None, text.as_bytes()).unwrap();
        };
        let cut = SESSION.find("\"name\":\"Edit\"").unwrap();
        write(&SESSION[..cut], false);
        let mut follower = ClaudeFollower::open(&env, &path).unwrap();
        let start = follower.offset();
        assert!(start > 0 && start < cut as u64);
        assert!(!follower.read_on(&env).unwrap());
        write(&SESSION[cut..], true);
        assert!(follower.read_on(&env).unwrap());
        assert_eq!(follower.offset(), SESSION.len() as u64);
        let whole = parse_transcript(SESSION);
        assert_eq!(follower.transcript().entries.len(), whole.entries.len());
        assert_eq!(follower.transcript().total_usage.output, whole.total_usage.output);
        write("{\"type\":\"queue-operation\"}\n", false);
        assert!(follower.read_on(&env).unwrap(), "shorter: read anew");
        assert_eq!(follower.transcript().entries.len(), 0);
        env.run("rm", &["-f", &path], None).unwrap();
    }

    #[test]
    fn a_compaction_after_the_last_call_sets_the_context() {
        let boundary = r#"{"type":"system","subtype":"compact_boundary","compactMetadata":{"trigger":"manual","preTokens":50021,"postTokens":10066},"timestamp":"2026-11-01T10:05:00.000Z"}"#;
        let compacted = parse_transcript(&format!("{SESSION}{boundary}\n"));
        assert_eq!(compacted.last_usage.map(|u| u.context()), Some(10066));
        let after = r#"{"type":"assistant","message":{"id":"m9","model":"claude-opus-5-5","content":[{"type":"text","text":"Next."}],"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":12000,"cache_creation_input_tokens":0}},"timestamp":"2026-11-01T10:06:00.000Z"}"#;
        let answered = parse_transcript(&format!("{SESSION}{boundary}\n{after}\n"));
        assert_eq!(answered.last_usage.map(|u| u.context()), Some(12003), "a later call measures it again");
    }

    /// The summary a compaction leaves folds away in a streaming turn as it does in the
    /// history: the stream sends it after the boundary, unmarked but for `isReplay: false`.
    #[test]
    fn a_streamed_compaction_summary_folds_like_the_history_one() {
        let boundary = r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":50021,"post_tokens":10066},"session_id":"s"}"#;
        let summary = r#"{"type":"user","message":{"role":"user","content":"This session is being continued from a previous conversation."},"session_id":"s","isReplay":false}"#;
        let streamed = parse_transcript(&format!("{SESSION}{boundary}
{summary}
"));
        let last = streamed.entries.last().unwrap();
        assert!(last.compact_summary, "{last:?}");
        // A prompt the user sends later is a prompt, compaction or not.
        let prompt = r#"{"type":"user","message":{"role":"user","content":"Go on."},"session_id":"s","isReplay":true}"#;
        let later = parse_transcript(&format!("{SESSION}{boundary}
{summary}
{prompt}
"));
        assert!(!later.entries.last().unwrap().compact_summary);
        // The history's own mark still counts.
        let marked = r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Summary."},"timestamp":"2026-11-01T10:05:01.000Z"}"#;
        assert!(parse_transcript(&format!("{SESSION}{marked}
")).entries.last().unwrap().compact_summary);
    }

    #[test]
    fn slash_commands_and_their_output_become_notices() {
        assert_eq!(
            command_notice("<command-name>/compact</command-name>\n<command-message>compact</command-message>\n<command-args>keep the plan</command-args>"),
            Some(Some("⌘ /compact keep the plan".to_owned()))
        );
        assert_eq!(command_notice("<local-command-stdout>Compacted </local-command-stdout>"), Some(Some("Compacted".to_owned())));
        assert_eq!(command_notice("<local-command-stdout></local-command-stdout>"), Some(None));
        assert_eq!(command_notice("<local-command-caveat>Caveat: ...</local-command-caveat>"), Some(None));
        assert_eq!(command_notice("Fix the <command-name> parser"), None);
        assert_eq!(without_reminders("<system-reminder>
You are in a worktree.
</system-reminder>
Task 0.16: previews"), "Task 0.16: previews");
        assert_eq!(without_reminders("Fix it<system-reminder>a</system-reminder> now<system-reminder>cut"), "Fix it now");
        assert_eq!(without_reminders("<system-reminder>only</system-reminder>"), "");
        assert_eq!(
            command_notice("<task-notification>
<task-id>b1</task-id>
<status>completed</status>
<summary>Background command \"Run checks\" completed (exit code 0)</summary>
</task-notification>"),
            Some(Some("◷ Background command completed (exit code 0): Run checks".to_owned()))
        );
        // A long command comes escaped and over lines: one line, as written, outcome first.
        assert_eq!(
            command_notice("<task-notification>\n<summary>Background command \"cd /w; gh run watch 7 &gt; /dev/null 2&gt;&amp;1;\n echo \"exit $?\"\" completed (exit code 0)</summary>\n</task-notification>"),
            Some(Some("◷ Background command completed (exit code 0): cd /w; gh run watch 7 > /dev/null 2>&1; echo \"exit $?\"".to_owned()))
        );
        assert_eq!(task_line("Agent finished"), "Agent finished", "no quoted part: as it is");
        assert_eq!(command_notice("<task-notification><status>failed</status></task-notification>"), Some(Some("◷ task failed".to_owned())));

        let line = r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>\n<command-args>haiku</command-args>"},"timestamp":"2026-11-01T10:07:00.000Z"}"#;
        let transcript = parse_transcript(&format!("{SESSION}{line}\n"));
        let last = transcript.entries.last().unwrap();
        assert_eq!(last.role, Role::System);
        assert!(matches!(&last.blocks[0], Block::Notice { text } if text == "⌘ /model haiku"));
    }

    /// The last bytes of a session read as its end: the cut first line and a line still
    /// being written are left out.
    #[test]
    fn the_end_of_a_session_reads_from_its_last_bytes() {
        let text = [
            r#"ssistant","uuid":"a0","message":{"role":"assistant","content":[{"type":"text","text":"cut"}]}}"#,
            r#"{"type":"user","uuid":"p1","parentUuid":null,"message":{"role":"user","content":"Fix it."}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"p1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"On it."}]}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1","message":{"id":"m2","role":"assis"#,
        ]
        .join("\n");
        let transcript = claude_tail(&text, true);
        assert_eq!(transcript.entries.len(), 2, "{:?}", transcript.entries);
        assert_eq!(claude_tail("", true).entries.len(), 0);
        assert_eq!(claude_tail("no newline at all", true).entries.len(), 0);
    }

    /// A big text is parsed on several threads, and its values still come in the order of
    /// its lines; a broken line is left out as before.
    #[test]
    fn a_big_text_is_parsed_in_order_on_several_threads() {
        let mut text = String::new();
        for n in 0..60_000 {
            text.push_str(&format!("{{\"type\":\"user\",\"n\":{n},\"pad\":\"{}\"}}\n", "x".repeat(80)));
            if n == 30_000 {
                text.push_str("not json\n\n");
            }
        }
        assert!(text.len() > PARALLEL_BYTES);
        let mut seen = Vec::new();
        feed_lines(&text, |value| seen.push(value["n"].as_u64().unwrap()));
        assert_eq!(seen, (0..60_000).collect::<Vec<u64>>());
    }

    /// What a Stop hook said to the model shows as one quiet line, marked or not, and is not
    /// taken for a prompt of the user.
    #[test]
    fn a_hook_feedback_is_a_notice_not_a_prompt() {
        let line = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let marked = line(r#"{"type":"user","isMeta":true,"rowSource":"hook","hookText":true,"uuid":"h1","message":{"role":"user","content":"Stop hook feedback:\nWrite the summary, then finish."}}"#);
        let streamed = line(r#"{"type":"user","uuid":"h2","message":{"role":"user","content":[{"type":"text","text":"Stop hook feedback:\nAgain."}]}}"#);
        let caveat = line(r#"{"type":"user","isMeta":true,"uuid":"h3","message":{"content":"caveat"}}"#);
        let mut parser = ClaudeParser::new();
        for value in [&marked, &streamed, &caveat] {
            parser.feed(value);
        }
        let entries = parser.snapshot().entries;
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries.iter().all(|entry| entry.role == Role::System));
        assert_eq!(entries[0].blocks, vec![Block::Notice { text: "⚙ Stop hook feedback: Write the summary, then finish.".into() }]);
    }

    /// Every prompt but the first knows the line it hangs under: a branch starts there.
    #[test]
    fn each_prompt_knows_where_a_branch_before_it_starts() {
        let text = [
            r#"{"type":"user","uuid":"p1","parentUuid":null,"message":{"role":"user","content":"Remember APPLE."}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"p1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"OK"}]}}"#,
            r#"{"type":"user","uuid":"p2","parentUuid":"a1","message":{"role":"user","content":"Remember BANANA."}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"p2","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"OK"}]}}"#,
        ]
        .join("\n");
        let transcript = parse_transcript(&text);
        assert_eq!(transcript.branch_points, vec![("p2".to_owned(), "a1".to_owned())]);
    }

    /// The file history's lines give each prompt its tracked files: an update adds the files
    /// first edited during the turn, and each file sits in the folder Claude says it is in.
    #[test]
    fn the_file_history_follows_each_prompt() {
        let text = [
            r#"{"type":"file-history-snapshot","messageId":"p1","isSnapshotUpdate":false,"snapshot":{"messageId":"p1","trackedFileBackups":{}}}"#,
            r#"{"type":"user","uuid":"p1","parentUuid":null,"message":{"role":"user","content":"Fix it."}}"#,
            r#"{"type":"file-history-snapshot","messageId":"p1","isSnapshotUpdate":true,"snapshot":{"messageId":"p1","trackedFileBackups":{"src/a.rs":{"backupFileName":"h@v1","version":1,"realParentDir":"/home/u/p/src"},"/home/u/p/new.md":{"backupFileName":null,"version":1,"realParentDir":"/home/u/p"}}}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"p1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"Done"}]}}"#,
            r#"{"type":"file-history-snapshot","messageId":"p2","isSnapshotUpdate":false,"snapshot":{"messageId":"p2","trackedFileBackups":{"src/a.rs":{"backupFileName":"h@v2","version":2,"realParentDir":"/home/u/p/src"}}}}"#,
        ]
        .join("\n");
        let mut transcript = parse_transcript(&text);
        // The order of a JSON object's keys depends on serde_json's features.
        for snapshot in &mut transcript.file_snapshots {
            snapshot.files.sort_by(|a, b| a.path.cmp(&b.path));
        }
        assert_eq!(
            transcript.file_snapshots,
            vec![
                model::FileSnapshot {
                    prompt: "p1".into(),
                    files: vec![
                        model::SnapshotFile { path: "/home/u/p/new.md".into(), backup: None },
                        model::SnapshotFile { path: "/home/u/p/src/a.rs".into(), backup: Some("h@v1".into()) },
                    ],
                },
                model::FileSnapshot { prompt: "p2".into(), files: vec![model::SnapshotFile { path: "/home/u/p/src/a.rs".into(), backup: Some("h@v2".into()) }] },
            ]
        );
        assert!(parse_lines(&text, false, false).all(|value| value["type"] != "file-history-snapshot"), "a scan still skips them");
    }

    #[test]
    fn a_scan_takes_the_last_title_and_branch() {
        let dir = TempDir::new("claude_scan");
        let projects = dir.path().join(".claude/projects/-work-app");
        std::fs::create_dir_all(&projects).unwrap();
        // The shell went into a subfolder late in the session: it stays in its project.
        let moved = SESSION.replace(r#""gitBranch":"fix/parser"}"#, r#""gitBranch":"fix/parser","cwd":"/work/app/src/main/java"}"#);
        assert_ne!(moved, SESSION);
        std::fs::write(projects.join("s1.jsonl"), moved).unwrap();
        std::fs::write(projects.join("empty.jsonl"), "{\"type\":\"queue-operation\"}\n").unwrap();
        let env = LocalEnvironment::with_home(dir.path());
        let sessions = ClaudeSource.scan(&env, &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.title, "Parser fix");
        assert_eq!(session.key.id, "s1");
        assert_eq!(session.cwd.as_deref(), Some("/work/app"));
        assert_eq!(session.git_branch.as_deref(), Some("fix/parser"));
        assert_eq!(session.first_prompt.as_deref(), Some("Fix the failing test in parser.rs"));
        assert_eq!(session.model.as_deref(), Some("claude-opus-5-5"));
    }

    struct Known(Vec<SessionSummary>);

    impl KnownSummaries for Known {
        fn known(&self, source_path: &str) -> Option<SessionSummary> {
            self.0.iter().find(|summary| summary.source.path == source_path).cloned()
        }
    }

    /// A picture in the first prompt makes the first line longer than the head that is read:
    /// the prompt, the folder and the start are read further into the file.
    /// A session started with a skill's command has no other prompt: the command is its
    /// prompt, and the session shows.
    #[test]
    fn a_session_started_by_a_command_shows() {
        let dir = TempDir::new("claude_scan_command");
        let projects = dir.path().join(".claude/projects/-work-app");
        std::fs::create_dir_all(&projects).unwrap();
        let first = serde_json::json!({
            "parentUuid": null, "type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z", "cwd": "/work/app", "sessionId": "s1",
            "message": {"role": "user", "content": "<command-message>reviewer</command-message>\n<command-name>/reviewer</command-name>\n<command-args>123</command-args>"}
        });
        let body = serde_json::json!({
            "type": "user", "uuid": "u2", "isMeta": true, "timestamp": "2026-11-01T10:00:01.000Z", "cwd": "/work/app", "sessionId": "s1",
            "message": {"role": "user", "content": [{"type": "text", "text": "Base directory for this skill: /h/.claude/skills/reviewer\n\nReview the PR."}]}
        });
        std::fs::write(projects.join("s1.jsonl"), format!("{first}\n{body}\n")).unwrap();
        let sessions = ClaudeSource.scan(&LocalEnvironment::with_home(dir.path()), &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_prompt.as_deref(), Some("/reviewer 123"));
    }

    #[test]
    fn a_picture_in_the_first_prompt_hides_nothing() {
        let dir = TempDir::new("claude_scan_picture");
        let projects = dir.path().join(".claude/projects/-work-app");
        std::fs::create_dir_all(&projects).unwrap();
        let picture = "A".repeat((HEAD_BYTES + 10_000) as usize);
        let first = serde_json::json!({
            "parentUuid": null, "type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z", "cwd": "/work/app", "sessionId": "s1",
            "message": {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": picture}},
                {"type": "text", "text": "What is wrong on this screen?"}
            ]}
        });
        let answer = serde_json::json!({
            "type": "assistant", "uuid": "a1", "timestamp": "2026-11-01T10:05:00.000Z", "cwd": "/work/app", "sessionId": "s1",
            "message": {"id": "m1", "model": "claude-opus-5-5", "content": [{"type": "text", "text": "z".repeat(1000)}]}
        });
        let mut text = format!("{first}\n");
        while text.len() < (HEAD_BYTES + TAIL_BYTES) as usize + 50_000 {
            text.push_str(&format!("{answer}\n"));
        }
        std::fs::write(projects.join("s1.jsonl"), text).unwrap();
        let sessions = ClaudeSource.scan(&LocalEnvironment::with_home(dir.path()), &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_prompt.as_deref(), Some("What is wrong on this screen?"));
        assert_eq!(sessions[0].cwd.as_deref(), Some("/work/app"));
        assert_eq!(model::format_ms_utc(sessions[0].created_ms).get(..16), Some("2026-11-01 10:00"));
    }

    /// A session begun with a picture and no text has neither a prompt nor a title, but it
    /// shows: the window names it by a label and the day. A session with nothing at all in
    /// it still does not.
    #[test]
    fn a_session_started_by_a_picture_alone_shows() {
        let dir = TempDir::new("claude_scan_picture_only");
        let projects = dir.path().join(".claude/projects/-work-app");
        std::fs::create_dir_all(&projects).unwrap();
        let first = serde_json::json!({
            "parentUuid": null, "type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z", "cwd": "/work/app", "sessionId": "s1",
            "message": {"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}
        });
        std::fs::write(projects.join("s1.jsonl"), format!("{first}\n")).unwrap();
        std::fs::write(projects.join("empty.jsonl"), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[]}}\n").unwrap();
        let sessions = ClaudeSource.scan(&LocalEnvironment::with_home(dir.path()), &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1, "the empty session stays out");
        assert!(sessions[0].first_prompt.is_none());
        assert!(sessions[0].title.is_empty());
        assert!(sessions[0].first_attachment);
        assert_eq!(sessions[0].cwd.as_deref(), Some("/work/app"));
    }

    /// A copied history file has the same id as the original: one row stands for both, and
    /// it is the newer file, so opening it opens what was written last.
    #[test]
    fn a_copied_file_with_the_same_id_keeps_the_newer_copy() {
        let dir = TempDir::new("claude_scan_copy");
        let older = dir.path().join(".claude/projects/-work-old");
        let newer = dir.path().join(".claude/projects/-work-new");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();
        let prompt = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z", "cwd": "/work/app", "sessionId": "same",
                    "message": {"role": "user", "content": text}
                })
            )
        };
        std::fs::write(older.join("same.jsonl"), prompt("older copy")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(newer.join("same.jsonl"), prompt("newer copy")).unwrap();
        let sessions = ClaudeSource.scan(&LocalEnvironment::with_home(dir.path()), &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1, "one row for one id");
        assert_eq!(sessions[0].first_prompt.as_deref(), Some("newer copy"));
        assert!(sessions[0].source.path.contains("-work-new"), "{}", sessions[0].source.path);
    }

    /// A session whose file changed but did not read this time stays as it was known.
    #[test]
    fn a_file_that_does_not_read_keeps_its_session() {
        let dir = TempDir::new("claude_scan_unread");
        let projects = dir.path().join(".claude/projects/-work-app");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(projects.join("s1.jsonl"), SESSION).unwrap();
        let env = LocalEnvironment::with_home(dir.path());
        let before = ClaudeSource.scan(&env, &(), dir.path()).unwrap();
        assert_eq!(before.len(), 1);
        std::fs::write(projects.join("s1.jsonl"), format!("{SESSION}{SESSION}")).unwrap();
        std::fs::write(projects.join("s2.jsonl"), SESSION.replace("\"s1\"", "\"s2\"")).unwrap();
        let after = ClaudeSource.scan(&crate::test_env::Unreadable::all(env), &Known(before.clone()), dir.path()).unwrap();
        assert_eq!(after, before, "the known session stays; the new one waits for a read");
    }

    #[test]
    fn fast_speed_calls_are_bucketed_separately_from_standard() {
        let mut parser = ClaudeParser::default();
        let line = |id: &str, speed: &str| {
            serde_json::json!({
                "type": "assistant",
                "timestamp": "2026-12-22T10:00:00.000Z",
                "message": {
                    "id": id,
                    "model": "claude-opus-5-6",
                    "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 1000, "output_tokens": 500, "speed": speed}
                }
            })
        };
        parser.feed(&line("m1", "standard"));
        parser.feed(&line("m2", "fast"));
        let transcript = parser.finish();
        assert_eq!(transcript.model.as_deref(), Some("claude-opus-5-6"));
        let buckets: Vec<&str> = transcript.usage_by_model.iter().map(|(b, _)| b.as_str()).collect();
        assert_eq!(buckets, vec!["claude-opus-5-6", "claude-opus-5-6@fast"]);
        let (cost, complete) = model::pricing::session_cost(&transcript.usage_by_model);
        assert!(complete);
        // 1K in + 500 out standard ($0.004 + $0.010) + fast ($0.008 + $0.020) = $0.042
        assert!((cost - 0.042).abs() < 1e-9, "{cost}");
    }
}
