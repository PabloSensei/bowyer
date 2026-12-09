//! Google Antigravity: the `agy` CLI, the Antigravity app and the Antigravity IDE keep
//! their conversations under `~/.gemini`: `antigravity` (the app and the CLI share it),
//! `antigravity-cli` and `antigravity-ide`. In each, `brain/<conversation id>/
//! .system_generated/logs/` holds the conversation as JSON lines, one step a line
//! (`step_index`, `source`, `type`, `status`, `created_at`, `content`, `thinking`,
//! `tool_calls`):
//!
//! - `transcript.jsonl` has the steps with long fields cut (`truncated_fields`);
//! - `transcript_full.jsonl` has them whole, sometimes only for the last steps;
//! - `chunks/transcript/*.jsonl` and `chunks/transcript_full/*.jsonl` are pieces of the two,
//!   cut anywhere, even inside a line or a character, and read joined.
//!
//! The steps are put together by `step_index`, the whole ones over the cut ones. A long
//! conversation may begin late in all of them: its first steps are then only in its
//! database, and the window shows it from where the files begin. A model
//! step with `tool_calls` is followed by one step per call, in their order, with its
//! result. A prompt is wrapped in `<USER_REQUEST>`.
//!
//! Titles and folders are in `conversation_summaries.db` (SQLite, opened read-only, only
//! the table `conversation_summaries`); the IDE keeps none. On a host `python3` opens the
//! indexes there read-only and prints their rows as JSON, so no file is copied whole.
//!
//! Each conversation also has a database of its own, `conversations/<id>.db` (SQLite whose
//! rows are protocol buffers). Of it only the table `gen_metadata` is read, one row per
//! model call, for the model and the tokens of the call (see [`generation_of`]); the rest is
//! not. A host reads it the same way, one hex line a row. Written from the files of
//! Antigravity 1.5 on the development machine; the tests use synthetic files.
//!
//! A prompt may bring pictures and files (`media`). They are read only when the
//! conversation is opened, never while the list is built.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::Path;

use base64::Engine as _;
use envs::{Environment, FileMeta, ReadRange};
use model::{
    Block, Entry, HarnessKind, Role, SessionKey, SessionSummary, SourceStamp, ToolKind, ToolResult,
    Transcript, TurnState, Usage,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};

use crate::time::parse_rfc3339_ms;
use crate::{HistorySource, KnownSummaries};

pub struct AntigravitySource;

/// The folders of `~/.gemini` that hold conversations.
const DATA_DIRS: [&str; 3] = ["antigravity", "antigravity-cli", "antigravity-ide"];

/// The tool names of Antigravity, in the kinds the window draws.
fn kind_of(name: &str) -> ToolKind {
    match name {
        "view_file" | "list_dir" | "grep_search" | "find_by_name" | "view_file_outline" | "view_code_item" => ToolKind::Read,
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" => ToolKind::Edit,
        "run_command" | "command_status" | "send_command_input" => ToolKind::Shell,
        "search_web" | "read_url_content" => ToolKind::Web,
        "browser_subagent" => ToolKind::Agent,
        other => ToolKind::classify(other),
    }
}

/// The arguments of a call with the names the window reads (`command`, `file_path`,
/// `path`, `query`, `url`, `description`) beside Antigravity's own.
fn input_of(args: &Value) -> Value {
    let mut input: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    let mut alias = |to: &str, from: &[&str]| {
        if input.contains_key(to) {
            return;
        }
        if let Some(value) = from.iter().find_map(|key| input.get(*key).filter(|v| v.is_string()).cloned()) {
            input.insert(to.to_owned(), value);
        }
    };
    alias("command", &["CommandLine"]);
    alias("file_path", &["TargetFile", "AbsolutePath"]);
    alias("path", &["DirectoryPath", "SearchPath"]);
    alias("query", &["Query", "query"]);
    alias("url", &["Url"]);
    alias("description", &["toolSummary", "Description", "TaskSummary"]);
    // What an edit wrote and replaced, for the lines it changed.
    alias("content", &["CodeContent"]);
    alias("new_string", &["ReplacementContent"]);
    alias("old_string", &["TargetContent"]);
    // `multi_replace_file_content` gives its pieces as a JSON string; a cut one is skipped.
    if let Some(chunks) = input.get("ReplacementChunks").and_then(Value::as_str).and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok()) {
        let joined = |key: &str| chunks.iter().filter_map(|chunk| chunk.get(key).and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
        input.entry("new_string").or_insert_with(|| Value::String(joined("ReplacementContent")));
        input.entry("old_string").or_insert_with(|| Value::String(joined("TargetContent")));
    }
    Value::Object(input)
}

/// The prompt inside `<USER_REQUEST>`, or the whole text.
fn prompt_of(content: &str) -> String {
    match (content.find("<USER_REQUEST>"), content.find("</USER_REQUEST>")) {
        (Some(start), Some(end)) if end > start => content[start + "<USER_REQUEST>".len()..end].trim().to_owned(),
        _ => content.trim().to_owned(),
    }
}

/// Lines of JSON from bytes that may be cut anywhere: what does not read is passed over.
fn steps_of(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes).lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter(|step| step.get("step_index").is_some()).collect()
}

/// The steps of a conversation from its files, by `step_index`, each source over the ones
/// before it: the cut pieces, the cut transcript, the whole pieces, the whole transcript.
pub fn merge_steps(sources: &[&[u8]]) -> Vec<Value> {
    let mut steps: BTreeMap<i64, Value> = BTreeMap::new();
    for bytes in sources {
        for step in steps_of(bytes) {
            if let Some(index) = step.get("step_index").and_then(Value::as_i64) {
                steps.insert(index, step);
            }
        }
    }
    steps.into_values().collect()
}

pub struct Parsed {
    pub first_prompt: Option<String>,
    /// The first prompt was only a picture or a file, with no text.
    pub first_attachment: bool,
    pub created_ms: Option<i64>,
    pub updated_ms: Option<i64>,
    pub transcript: Transcript,
    pub turn: Option<TurnState>,
    /// The entry each answer of the model (a `PLANNER_RESPONSE` step) went into, by step.
    pub answers: HashMap<i64, usize>,
    /// When each step was made, by step.
    pub times: HashMap<i64, i64>,
    /// The pictures of the prompts, whose bytes are read when the conversation is opened.
    pub media: Vec<PendingMedia>,
}

/// A picture of a user's prompt: its entry and block wait for the bytes, which only a load
/// reads from the environment.
pub struct PendingMedia {
    pub entry: usize,
    pub block: usize,
    pub mime_type: String,
    pub uri: String,
}

pub fn parse(steps: &[Value]) -> Parsed {
    let mut parsed = Parsed {
        first_prompt: None,
        first_attachment: false,
        created_ms: None,
        updated_ms: None,
        transcript: Transcript::default(),
        turn: None,
        answers: HashMap::new(),
        times: HashMap::new(),
        media: Vec::new(),
    };
    let transcript = &mut parsed.transcript;
    // The calls of the last model step that wait for their results, in order.
    let mut waiting: VecDeque<(usize, usize)> = VecDeque::new();
    for step in steps {
        let text = |key: &str| step.get(key).and_then(Value::as_str).unwrap_or("");
        let time = parse_rfc3339_ms(text("created_at")).unwrap_or(0);
        if time > 0 {
            parsed.created_ms.get_or_insert(time);
            parsed.updated_ms = Some(parsed.updated_ms.map_or(time, |t| t.max(time)));
        }
        let index = step.get("step_index").and_then(Value::as_i64).unwrap_or(0);
        if time > 0 {
            parsed.times.insert(index, time);
        }
        match (text("source"), text("type")) {
            ("USER_EXPLICIT", "USER_INPUT") => {
                waiting.clear();
                let prompt = prompt_of(text("content"));
                // The pictures and files a prompt brought, as the step names them.
                let media: Vec<(&str, &str)> = step
                    .get("media")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let uri = item.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty())?;
                        Some((item.get("mime_type").and_then(Value::as_str).unwrap_or(""), uri))
                    })
                    .collect();
                if prompt.is_empty() && media.is_empty() {
                    continue;
                }
                if parsed.first_prompt.is_none() {
                    if !prompt.is_empty() {
                        parsed.first_prompt = Some(model::shorten(&prompt, 500));
                    } else {
                        parsed.first_attachment = true;
                    }
                }
                parsed.turn = Some(TurnState::Working);
                let at = transcript.entries.len();
                let mut blocks = Vec::new();
                if !prompt.is_empty() {
                    blocks.push(Block::Text { text: prompt });
                }
                let mut pictures = Vec::new();
                for (mime_type, uri) in media {
                    let block = blocks.len();
                    if mime_type.starts_with("image/") {
                        // The bytes come from a load: a scan reads no picture.
                        blocks.push(Block::Image { media_type: mime_type.to_owned(), data: None });
                        pictures.push(PendingMedia { entry: at, block, mime_type: mime_type.to_owned(), uri: uri.to_owned() });
                    } else {
                        blocks.push(Block::Notice { text: format!("📎 {}", media_name(uri)) });
                    }
                }
                transcript.entries.push(Entry {
                    id: index.to_string(),
                    role: Role::User,
                    timestamp_ms: time,
                    blocks,
                    model: None,
                    usage: None,
                    compact_summary: false,
                });
                parsed.media.extend(pictures);
            }
            ("MODEL", "PLANNER_RESPONSE") => {
                waiting.clear();
                let mut blocks = Vec::new();
                if !text("thinking").trim().is_empty() {
                    blocks.push(Block::Thinking { text: text("thinking").to_owned() });
                }
                if !text("content").trim().is_empty() {
                    blocks.push(Block::Text { text: text("content").to_owned() });
                }
                let calls = step.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
                for (n, call) in calls.iter().enumerate() {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool").to_owned();
                    blocks.push(Block::ToolCall {
                        id: format!("{index}-{n}"),
                        kind: kind_of(&name),
                        name,
                        input: input_of(call.get("args").unwrap_or(&Value::Null)),
                        result: None,
                    });
                }
                parsed.turn = Some(if calls.is_empty() { TurnState::Idle } else { TurnState::ToolPending });
                let joins = transcript.entries.last().is_some_and(|last| last.role == Role::Assistant);
                if blocks.is_empty() {
                    // An empty answer still cost a call: it counts with the entry it ends.
                    if joins {
                        parsed.answers.insert(index, transcript.entries.len() - 1);
                    }
                    continue;
                }
                if !joins {
                    transcript.entries.push(Entry {
                        id: index.to_string(),
                        role: Role::Assistant,
                        timestamp_ms: time,
                        blocks: Vec::new(),
                        model: None,
                        usage: None,
                        compact_summary: false,
                    });
                }
                let at = transcript.entries.len() - 1;
                parsed.answers.insert(index, at);
                let entry = &mut transcript.entries[at];
                for block in blocks {
                    if matches!(block, Block::ToolCall { .. }) {
                        waiting.push_back((at, entry.blocks.len()));
                    }
                    entry.blocks.push(block);
                }
            }
            ("MODEL", _) => {
                // The result of the next call that waits for one.
                let Some((entry, block)) = waiting.pop_front() else { continue };
                parsed.turn = Some(if waiting.is_empty() { TurnState::Working } else { TurnState::ToolPending });
                if text("status") == "RUNNING" {
                    continue;
                }
                if let Some(Block::ToolCall { result, .. }) = transcript.entries[entry].blocks.get_mut(block) {
                    *result = Some(ToolResult { text: text("content").to_owned(), is_error: text("status") == "ERROR" });
                }
            }
            ("SYSTEM", "CHECKPOINT") => {
                waiting.clear();
                let content = text("content").trim().to_owned();
                if !content.is_empty() {
                    transcript.entries.push(Entry {
                        id: index.to_string(),
                        role: Role::User,
                        timestamp_ms: time,
                        blocks: vec![Block::Text { text: content }],
                        model: None,
                        usage: None,
                        compact_summary: true,
                    });
                }
                if text("status") == "DONE" {
                    parsed.turn = Some(TurnState::Idle);
                }
            }
            ("SYSTEM", "ERROR_MESSAGE") if !text("content").trim().is_empty() => {
                // An error ends the turn: the user goes on.
                waiting.clear();
                parsed.turn = Some(TurnState::Idle);
                transcript.entries.push(Entry {
                    id: index.to_string(),
                    role: Role::System,
                    timestamp_ms: time,
                    blocks: vec![Block::Notice { text: text("content").trim().to_owned() }],
                    model: None,
                    usage: None,
                    compact_summary: false,
                });
            }
            _ => {}
        }
    }
    parsed
}

/// The name of an attached file as the window shows it.
fn media_name(uri: &str) -> String {
    uri.rsplit(['/', '\\']).next().filter(|name| !name.is_empty()).unwrap_or(uri).to_owned()
}

/// A picture larger than this is not read: the window would hold it in memory for nothing.
const MAX_MEDIA_BYTES: u64 = 20 * 1024 * 1024;

/// The bytes of a media item as base64. A `file://` URI becomes a path of this computer; a
/// plain path stays as it is. None when the file is missing, too large or unreadable.
fn picture_data(env: &dyn Environment, uri: &str) -> Option<String> {
    let path = if uri.starts_with("file://") { folder_of_uri(uri, env.is_windows())? } else { uri.to_owned() };
    if env.stat(&path).ok()?.size > MAX_MEDIA_BYTES {
        return None;
    }
    let bytes = env.read(&path, ReadRange::All).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Fills the pictures of a parsed conversation with their bytes, read from the environment.
/// A picture that cannot be read stays in place without its data.
pub fn fill_media(env: &dyn Environment, parsed: &mut Parsed) {
    for media in std::mem::take(&mut parsed.media) {
        let Some(block) = parsed.transcript.entries.get_mut(media.entry).and_then(|entry| entry.blocks.get_mut(media.block)) else {
            continue;
        };
        let data = picture_data(env, &media.uri);
        *block = Block::Image { media_type: media.mime_type, data };
    }
}

/// A field of a protocol buffer: a number, or bytes (a string or a message inside).
enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of a protocol buffer, in order, up to where it stops reading as one.
fn fields(mut bytes: &[u8]) -> Vec<(u64, Field<'_>)> {
    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let Some(key) = varint(&mut bytes) else { break };
        let field = match key & 7 {
            0 => varint(&mut bytes).map(Field::Number),
            1 | 5 => {
                let size = if key & 7 == 1 { 8 } else { 4 };
                let Some((_, rest)) = bytes.split_at_checked(size) else { break };
                bytes = rest;
                continue;
            }
            2 => varint(&mut bytes).and_then(|size| usize::try_from(size).ok()).and_then(|size| bytes.split_at_checked(size)).map(|(inside, rest)| {
                bytes = rest;
                Field::Bytes(inside)
            }),
            _ => None,
        };
        let Some(field) = field else { break };
        found.push((key >> 3, field));
    }
    found
}

fn bytes_at(message: &[u8], number: u64) -> Option<&[u8]> {
    fields(message).into_iter().find_map(|(n, field)| match field {
        Field::Bytes(bytes) if n == number => Some(bytes),
        _ => None,
    })
}

fn number_at(message: &[u8], number: u64) -> u64 {
    fields(message)
        .into_iter()
        .find_map(|(n, field)| match field {
            Field::Number(value) if n == number => Some(value),
            _ => None,
        })
        .unwrap_or(0)
}

fn text_at(message: &[u8], number: u64) -> Option<String> {
    bytes_at(message, number).and_then(|bytes| std::str::from_utf8(bytes).ok()).map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

/// A model call of a conversation, from a row of its `gen_metadata`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Generation {
    /// The call's own name (`request_id`), to count it once.
    pub id: String,
    /// The model's name as the API knows it: `gemini-4-neon`, `claude-opus-4-6-thinking`.
    pub model: Option<String>,
    /// The name Antigravity shows: `Gemini 4 Neon (High)`.
    pub label: Option<String>,
    pub usage: Usage,
    /// The last step the call saw: its answer is the step after it.
    pub after_step: Option<i64>,
}

/// A row of `gen_metadata`. Field 1 is the request: its field 19 is the model, 21 the name
/// shown for it, 17.2 the tokens (2 input, 3 output with thinking, 5 read from the cache;
/// 9 and 10 split the output into thinking and answer), and 20 pairs of strings such as
/// `request_id` and `last_step_index`. A call still running has no tokens yet.
pub fn generation_of(data: &[u8]) -> Option<Generation> {
    let request = bytes_at(data, 1)?;
    let tokens = bytes_at(request, 17).and_then(|stats| bytes_at(stats, 2)).unwrap_or_default();
    let usage = Usage { input: number_at(tokens, 2), output: number_at(tokens, 3), cache_read: number_at(tokens, 5), ..Usage::default() };
    let mut generation = Generation { model: text_at(request, 19), label: text_at(request, 21), usage, ..Generation::default() };
    for (number, field) in fields(request) {
        let Field::Bytes(pair) = field else { continue };
        if number != 20 {
            continue;
        }
        match (text_at(pair, 1).as_deref(), text_at(pair, 2)) {
            (Some("request_id"), Some(value)) => generation.id = value,
            (Some("last_step_index"), Some(value)) => generation.after_step = value.parse().ok(),
            _ => {}
        }
    }
    Some(generation)
}

/// The database of the conversation whose transcript is at `transcript`:
/// `<data dir>/brain/<id>/.system_generated/logs/…` has `<data dir>/conversations/<id>.db`.
fn database_of(transcript: &str) -> Option<std::path::PathBuf> {
    let (logs, id) = conversation_of(transcript)?;
    let data_dir = Path::new(logs).ancestors().nth(4)?;
    Some(data_dir.join("conversations").join(format!("{id}.db")))
}

/// [`database_of`] with string paths, for a host, where nothing may be checked on this
/// computer: `<data dir>/conversations/<id>.db`.
fn remote_database_of(transcript: &str) -> Option<String> {
    let (logs, id) = conversation_of(transcript)?;
    let mut data_dir = logs;
    for _ in 0..4 {
        data_dir = data_dir.rsplit_once(['/', '\\'])?.0;
    }
    Some(format!("{data_dir}/conversations/{id}.db"))
}

/// The shell that runs a Python script given as `$0`, or nothing when the host has none.
const PYTHON_SCRIPT: &str = r#"command -v python3 >/dev/null 2>&1 || exit 0; exec python3 -c "$0" "$@""#;

/// Python on a host reads the `gen_metadata` rows of a conversation's database read-only
/// and prints each `data` blob as hex, one a line. Arguments: the database, the number of
/// last rows to take (empty for all).
const GENERATIONS_SCRIPT: &str = r#"
import sqlite3, sys
db, last = sys.argv[1], sys.argv[2]
if last:
    query = 'SELECT data FROM (SELECT idx, data FROM gen_metadata ORDER BY idx DESC LIMIT %d) ORDER BY idx' % int(last)
else:
    query = 'SELECT data FROM gen_metadata ORDER BY idx'
try:
    rows = sqlite3.connect('file:' + db + '?mode=ro', uri=True).execute(query)
    for (data,) in rows:
        if isinstance(data, bytes):
            sys.stdout.write(data.hex() + '\n')
except Exception:
    pass
"#;

/// The bytes of a hex string, or None when it is not one.
fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if digits.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push((high * 16 + low) as u8);
    }
    Some(bytes)
}

/// The calls of the hex rows a host printed: a broken line is passed over.
fn generations_of_hex(text: &str) -> Vec<Generation> {
    text.lines().filter_map(|line| from_hex(line.trim())).filter_map(|data| generation_of(&data)).collect()
}

/// The model calls of a conversation, oldest first; the `last` ones only when given. Empty
/// when the database cannot be read.
fn read_generations(env: &dyn Environment, transcript: &str, last: Option<u32>) -> Vec<Generation> {
    if !env.id().is_local() {
        let Some(db) = remote_database_of(transcript) else { return Vec::new() };
        let last = last.map(|n| n.to_string()).unwrap_or_default();
        let Ok(out) = env.run("sh", &["-c", PYTHON_SCRIPT, GENERATIONS_SCRIPT, &db, &last], None) else { return Vec::new() };
        return generations_of_hex(&out);
    }
    let Some(db) = database_of(transcript).filter(|db| db.is_file()) else { return Vec::new() };
    let Ok(connection) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return Vec::new() };
    let query = match last {
        Some(n) => format!("SELECT data FROM (SELECT idx, data FROM gen_metadata ORDER BY idx DESC LIMIT {n}) ORDER BY idx"),
        None => "SELECT data FROM gen_metadata ORDER BY idx".to_owned(),
    };
    let Ok(mut statement) = connection.prepare(&query) else { return Vec::new() };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, Option<Vec<u8>>>(0)) else { return Vec::new() };
    rows.flatten().flatten().filter_map(|data| generation_of(&data)).collect()
}

/// The name of the model a conversation used last: the one Antigravity shows.
fn last_model(generations: &[Generation]) -> Option<String> {
    generations.iter().rev().find_map(|g| g.label.clone().or_else(|| g.model.clone()))
}

/// Counts the model calls into the transcript: the session's tokens, each call's with the
/// entry of its answer, and the model.
pub fn count_generations(parsed: &mut Parsed, generations: &[Generation]) {
    let fallback = parsed.updated_ms.unwrap_or(0);
    let transcript = &mut parsed.transcript;
    for generation in generations {
        let usage = generation.usage;
        if usage.context() + usage.output == 0 {
            continue;
        }
        let answer = generation.after_step.map(|step| step + 1);
        let at = answer
            .and_then(|step| parsed.times.get(&step))
            .or_else(|| generation.after_step.and_then(|step| parsed.times.get(&step)))
            .copied()
            .unwrap_or(fallback);
        transcript.add_named_call(&generation.id, generation.model.as_deref(), usage, at);
        if let Some(entry) = answer.and_then(|step| parsed.answers.get(&step)).and_then(|&at| transcript.entries.get_mut(at)) {
            entry.usage.get_or_insert_with(Usage::default).add(&usage);
            entry.model = generation.model.clone().or(entry.model.take());
        }
    }
    if let Some(model) = last_model(generations) {
        transcript.model = Some(model);
    }
}

/// A folder from a `file://` URI: `file:///c%3A/Users/me/app` is `C:\Users\me\app` on
/// Windows, `file:///home/me/app` is `/home/me/app`.
pub fn folder_of_uri(uri: &str, windows: bool) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = rest.get(i + 1..i + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    let drive = path.strip_prefix('/').filter(|p| p.as_bytes().get(1) == Some(&b':'));
    Some(match drive {
        Some(path) if windows => {
            let mut chars = path.chars();
            let letter = chars.next()?.to_ascii_uppercase();
            format!("{letter}{}", chars.as_str().replace('/', "\\"))
        }
        _ => path,
    })
}

/// What the index of an app keeps of a conversation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Indexed {
    pub title: String,
    pub cwd: Option<String>,
    pub updated_ms: Option<i64>,
    pub parent: Option<String>,
}

/// A row of `conversation_summaries`: its columns as the SQL selects them.
struct IndexRow {
    id: String,
    title: String,
    uris: String,
    modified: String,
    parent: String,
}

/// Python on a host reads each index read-only and prints its rows as JSON: a list of
/// lists in the order of [`IndexRow`]. Arguments: the databases.
const INDEXES_SCRIPT: &str = r#"
import json, os, sqlite3, sys
def text(value):
    return value if isinstance(value, str) else ('' if value is None else str(value))
rows = []
for path in sys.argv[1:]:
    if not os.path.isfile(path):
        continue
    try:
        for row in sqlite3.connect('file:' + path + '?mode=ro', uri=True).execute(
                'SELECT conversation_id, title, workspace_uris, last_modified_time, parent_conversation_id FROM conversation_summaries'):
            rows.append([text(value) for value in row])
    except Exception:
        pass
print(json.dumps(rows))
"#;

/// [`IndexRow`]s of the JSON a host printed: a row that does not read is passed over.
fn index_rows_of(text: &str) -> Vec<IndexRow> {
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text.trim()) else { return Vec::new() };
    rows.iter()
        .filter_map(|row| {
            let row = row.as_array()?;
            Some(IndexRow {
                id: row.first()?.as_str()?.to_owned(),
                title: row.get(1).and_then(Value::as_str).unwrap_or("").to_owned(),
                uris: row.get(2).and_then(Value::as_str).unwrap_or("").to_owned(),
                modified: row.get(3).and_then(Value::as_str).unwrap_or("").to_owned(),
                parent: row.get(4).and_then(Value::as_str).unwrap_or("").to_owned(),
            })
        })
        .collect()
}

/// Puts rows of an index into the conversations found so far: the first non-empty title
/// wins, since an app sets it and the CLI's index may hold an empty one.
fn merge_index_rows(found: &mut HashMap<String, Indexed>, rows: impl IntoIterator<Item = IndexRow>, windows: bool) {
    for IndexRow { id, title, uris, modified, parent } in rows {
        let cwd = serde_json::from_str::<Vec<String>>(&uris)
            .ok()
            .and_then(|uris| uris.first().and_then(|uri| folder_of_uri(uri, windows)));
        let entry = found.entry(id).or_default();
        if entry.title.trim().is_empty() {
            entry.title = title.trim().to_owned();
        }
        entry.cwd = entry.cwd.take().or(cwd);
        let modified = parse_rfc3339_ms(&modified);
        entry.updated_ms = match (entry.updated_ms, modified) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if entry.parent.is_none() && !parent.trim().is_empty() {
            entry.parent = Some(parent);
        }
    }
}

/// The conversations the indexes name, by id. On a host `python3` reads them there, so no
/// file is checked or copied here; without it, the list is left without titles.
fn read_indexes(env: &dyn Environment, gemini: &str) -> HashMap<String, Indexed> {
    let mut found: HashMap<String, Indexed> = HashMap::new();
    if !env.id().is_local() {
        let dbs: Vec<String> = DATA_DIRS.iter().map(|dir| env.join(&env.join(gemini, dir), "conversation_summaries.db")).collect();
        let mut args: Vec<&str> = vec!["-c", PYTHON_SCRIPT, INDEXES_SCRIPT];
        args.extend(dbs.iter().map(String::as_str));
        let Ok(out) = env.run("sh", &args, None) else { return found };
        merge_index_rows(&mut found, index_rows_of(&out), false);
        return found;
    }
    for dir in DATA_DIRS {
        let db = env.join(&env.join(gemini, dir), "conversation_summaries.db");
        if !Path::new(&db).is_file() {
            continue;
        }
        let Ok(connection) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { continue };
        let Ok(mut statement) = connection.prepare(
            "SELECT conversation_id, title, workspace_uris, last_modified_time, parent_conversation_id FROM conversation_summaries",
        ) else {
            continue;
        };
        let rows = statement.query_map([], |row| {
            Ok(IndexRow {
                id: row.get::<_, String>(0)?,
                title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                uris: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                modified: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                parent: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            })
        });
        let Ok(rows) = rows else { continue };
        merge_index_rows(&mut found, rows.flatten(), env.is_windows());
    }
    found
}

/// The logs folder of a transcript file, and the conversation id two folders up:
/// `brain/<id>/.system_generated/logs/transcript.jsonl`.
fn conversation_of(path: &str) -> Option<(&str, &str)> {
    let logs = &path[..path.rfind(['/', '\\'])?];
    let generated = &logs[..logs.rfind(['/', '\\'])?];
    let conversation = &generated[..generated.rfind(['/', '\\'])?];
    let id = conversation.rsplit(['/', '\\']).next()?;
    Some((logs, id))
}

/// The number at the end of a chunk's name: `transcript_full_10.jsonl` is the tenth piece.
fn chunk_number(path: &str) -> Option<u64> {
    let name = path.rsplit(['/', '\\']).next()?.strip_suffix(".jsonl")?;
    let digits = name.as_bytes().iter().rev().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    name[name.len() - digits..].parse().ok()
}

/// Chunks in the order their pieces go: by the number in the name, so `_2` comes before
/// `_10`; a name without a number first, then the path. One key, so the order is total.
fn chunk_order(a: &str, b: &str) -> std::cmp::Ordering {
    (chunk_number(a), a).cmp(&(chunk_number(b), b))
}

/// The logs folder of a file a conversation's transcript is joined from: one of the two
/// transcripts, `logs/transcript.jsonl` and `logs/transcript_full.jsonl`, or one of their
/// chunks, `logs/chunks/<transcript|transcript_full>/<piece>.jsonl`. `true` for a transcript.
fn logs_of(path: &str) -> Option<(&str, bool)> {
    let (dir, name) = path.rsplit_once(['/', '\\'])?;
    if name == "transcript.jsonl" || name == "transcript_full.jsonl" {
        return Some((dir, true));
    }
    let (chunks, pieces) = dir.rsplit_once(['/', '\\'])?;
    let (logs, chunks_name) = chunks.rsplit_once(['/', '\\'])?;
    (chunks_name == "chunks" && matches!(pieces, "transcript" | "transcript_full") && name.ends_with(".jsonl")).then_some((logs, false))
}

/// The steps of the conversation whose logs are in `logs`.
fn read_steps(env: &dyn Environment, logs: &str) -> io::Result<Vec<Value>> {
    let read = |name: &str| env.read(&env.join(logs, name), ReadRange::All).unwrap_or_default();
    let joined = |name: &str| {
        let mut pieces: Vec<FileMeta> = env.find_files(&env.join(&env.join(logs, "chunks"), name), ".jsonl", 1).unwrap_or_default();
        pieces.sort_by(|a, b| chunk_order(&a.path, &b.path));
        let mut bytes = Vec::new();
        for piece in pieces {
            bytes.extend(env.read(&piece.path, ReadRange::All).unwrap_or_default());
        }
        bytes
    };
    let sources = [joined("transcript"), read("transcript.jsonl"), joined("transcript_full"), read("transcript_full.jsonl")];
    if sources.iter().all(Vec::is_empty) {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("no transcript in {logs}")));
    }
    Ok(merge_steps(&sources.iter().map(Vec::as_slice).collect::<Vec<_>>()))
}

fn gemini_dir(env: &dyn Environment) -> io::Result<String> {
    Ok(env.join(&env.home()?, ".gemini"))
}

impl HistorySource for AntigravitySource {
    fn harness(&self) -> HarnessKind {
        HarnessKind::Antigravity
    }

    fn scan(&self, env: &dyn Environment, known: &dyn KnownSummaries, _cache: &Path) -> io::Result<Vec<SessionSummary>> {
        let gemini = gemini_dir(env)?;
        let mut files: HashMap<String, FileMeta> = HashMap::new();
        // Per logs folder, the sizes of the transcripts and their chunks added up and the
        // newest change among them: a growing `transcript_full.jsonl` or a new chunk changes
        // it even when `transcript.jsonl` stays as it was.
        let mut stamps: HashMap<String, (u64, i64)> = HashMap::new();
        for dir in DATA_DIRS {
            let brain = env.join(&env.join(&gemini, dir), "brain");
            // One listing (one round trip on a host) finds the transcripts and their chunks,
            // `<id>/.system_generated/logs/chunks/<name>/<piece>.jsonl` six folders down.
            for meta in env.find_files(&brain, ".jsonl", 6).unwrap_or_default() {
                let Some((logs, transcript)) = logs_of(&meta.path) else { continue };
                let stamp = stamps.entry(logs.to_owned()).or_default();
                stamp.0 += meta.size;
                stamp.1 = stamp.1.max(meta.modified_ms);
                if !transcript {
                    continue;
                }
                let Some((_, id)) = conversation_of(&meta.path) else { continue };
                // One file stands for the conversation: the cut transcript, which has every
                // step, when there is one; the newest of a conversation in two folders.
                let better = match files.get(id) {
                    None => true,
                    Some(current) => {
                        let cut = |m: &FileMeta| m.path.ends_with("transcript.jsonl");
                        (cut(&meta), meta.modified_ms) > (cut(current), current.modified_ms)
                    }
                };
                if better {
                    files.insert(id.to_owned(), meta);
                }
            }
        }
        let index = read_indexes(env, &gemini);
        let mut sessions = Vec::new();
        for (id, meta) in files {
            let indexed = index.get(&id);
            let Some((logs, _)) = conversation_of(&meta.path) else { continue };
            let (size, modified_ms) = stamps.get(logs).copied().unwrap_or((meta.size, meta.modified_ms));
            let stamp = SourceStamp { path: meta.path.clone(), size, modified_ms };
            let known = known.known(&meta.path);
            if let Some(summary) = &known
                && summary.source.size == stamp.size
                && summary.source.modified_ms == stamp.modified_ms
            {
                let mut summary = summary.clone();
                // A title set in the app after the last change of the transcript.
                if let Some(indexed) = indexed.filter(|i| !i.title.is_empty()) {
                    summary.title = indexed.title.clone();
                }
                sessions.push(summary);
                continue;
            }
            let steps = match read_steps(env, logs) {
                Ok(steps) => steps,
                Err(error) => {
                    eprintln!("antigravity history {}: {error}", meta.path);
                    sessions.extend(known);
                    continue;
                }
            };
            let parsed = parse(&steps);
            let title = indexed.map(|i| i.title.clone()).unwrap_or_default();
            // A long conversation may begin after the first steps the files keep: what is
            // left of it still shows when the index names it, or when only pictures came
            // before it.
            if parsed.first_prompt.is_none() && !parsed.first_attachment && title.trim().is_empty() {
                continue;
            }
            let updated = parsed.updated_ms.into_iter().chain(indexed.and_then(|i| i.updated_ms)).max();
            sessions.push(SessionSummary {
                key: SessionKey { env: env.id(), harness: HarnessKind::Antigravity, id: id.clone() },
                title,
                first_prompt: parsed.first_prompt,
                first_attachment: parsed.first_attachment,
                cwd: indexed.and_then(|i| i.cwd.clone()),
                git_branch: None,
                model: last_model(&read_generations(env, &meta.path, Some(3))),
                created_ms: parsed.created_ms.unwrap_or(meta.modified_ms),
                updated_ms: updated.unwrap_or(meta.modified_ms),
                turn: parsed.turn,
                parent: indexed.and_then(|i| i.parent.clone()),
                source: stamp,
            });
        }
        Ok(sessions)
    }

    fn load(&self, env: &dyn Environment, summary: &SessionSummary, _cache: &Path) -> io::Result<Transcript> {
        let (logs, _) = conversation_of(&summary.source.path).ok_or_else(|| io::Error::other("not a transcript path"))?;
        let mut parsed = parse(&read_steps(env, logs)?);
        fill_media(env, &mut parsed);
        count_generations(&mut parsed, &read_generations(env, &summary.source.path, None));
        Ok(parsed.transcript)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use envs::LocalEnvironment;
    use test_support::TempDir;

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    fn conversation() -> Vec<Value> {
        vec![
            serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-03-01T10:00:00Z", "content": "<USER_REQUEST>\nList the files\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"}),
            serde_json::json!({"step_index": 1, "source": "SYSTEM", "type": "CONVERSATION_HISTORY", "status": "DONE", "created_at": "2026-03-01T10:00:00Z"}),
            serde_json::json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-03-01T10:00:01Z", "thinking": "Look first.", "tool_calls": [
                {"name": "list_dir", "args": {"DirectoryPath": "/work/app", "toolAction": "Listing", "toolSummary": "the folder"}},
                {"name": "run_command", "args": {"CommandLine": "cargo test", "Cwd": "/work/app", "toolAction": "Running", "toolSummary": "the tests"}}
            ]}),
            serde_json::json!({"step_index": 3, "source": "MODEL", "type": "LIST_DIRECTORY", "status": "DONE", "created_at": "2026-03-01T10:00:02Z", "content": "src\nCargo.toml"}),
            serde_json::json!({"step_index": 4, "source": "MODEL", "type": "RUN_COMMAND", "status": "ERROR", "created_at": "2026-03-01T10:00:03Z", "content": "1 failed"}),
            serde_json::json!({"step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-03-01T10:00:04Z", "content": "Two entries; one test fails."}),
        ]
    }

    #[test]
    fn steps_become_a_transcript_with_results_in_order() {
        let parsed = parse(&conversation());
        assert_eq!(parsed.first_prompt.as_deref(), Some("List the files"), "the prompt without its wrapping");
        assert_eq!(parsed.turn, Some(TurnState::Idle));
        let entries = &parsed.transcript.entries;
        assert_eq!(entries.len(), 2, "the steps of a turn join");
        let Block::ToolCall { kind, input, result, .. } = &entries[1].blocks[1] else { panic!("{:?}", entries[1].blocks) };
        assert_eq!(*kind, ToolKind::Read);
        assert_eq!(input["path"], "/work/app");
        assert_eq!(result.as_ref().unwrap().text, "src\nCargo.toml");
        let Block::ToolCall { kind, input, result, .. } = &entries[1].blocks[2] else { panic!() };
        assert_eq!(*kind, ToolKind::Shell);
        assert_eq!(input["command"], "cargo test");
        assert!(result.as_ref().unwrap().is_error);
        assert!(matches!(&entries[1].blocks[3], Block::Text { text } if text.starts_with("Two entries")));
        assert_eq!(parse(&conversation()[..3]).turn, Some(TurnState::ToolPending), "calls wait on their results");
    }

    #[test]
    fn whole_steps_win_over_cut_ones_and_broken_lines_are_passed_over() {
        let cut = line(serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "<USER_REQUEST>short</USER_REQUEST>", "truncated_fields": ["content"]}))
            + &line(serde_json::json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": "first"}));
        let whole = line(serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "<USER_REQUEST>the whole prompt</USER_REQUEST>"}));
        let mut pieces = line(serde_json::json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": "second"})).into_bytes();
        pieces.extend_from_slice("{\"step_index\": 3, \"content\": \"cut in the mid".as_bytes());
        let steps = merge_steps(&[cut.as_bytes(), &pieces, whole.as_bytes()]);
        assert_eq!(steps.len(), 3);
        assert_eq!(parse(&steps).first_prompt.as_deref(), Some("the whole prompt"));
    }

    /// Chunks are pieces of one text: `_2` must be read before `_10`, or a line cut between
    /// them reads as nothing.
    #[test]
    fn chunks_follow_the_number_in_their_names() {
        assert_eq!(chunk_number("/l/chunks/transcript_full/part_10.jsonl"), Some(10));
        assert_eq!(chunk_number("/l/chunks/transcript_full/part.jsonl"), None);
        let mut names = vec!["/l/part_10.jsonl", "/l/part_2.jsonl", "/l/part_1.jsonl", "/l/part.jsonl"];
        names.sort_by(|a, b| chunk_order(a, b));
        assert_eq!(names, ["/l/part.jsonl", "/l/part_1.jsonl", "/l/part_2.jsonl", "/l/part_10.jsonl"]);

        let dir = TempDir::new("antigravity_chunks");
        let logs = dir.path().join("logs");
        let chunks = logs.join("chunks/transcript_full");
        std::fs::create_dir_all(&chunks).unwrap();
        let step = line(serde_json::json!({"step_index": 7, "source": "MODEL", "type": "PLANNER_RESPONSE", "content": "late piece"}));
        let cut = step.len() / 2;
        std::fs::write(chunks.join("transcript_full_2.jsonl"), &step[..cut]).unwrap();
        std::fs::write(chunks.join("transcript_full_10.jsonl"), &step[cut..]).unwrap();
        let env = LocalEnvironment::with_home(dir.path());
        let steps = read_steps(&env, logs.to_str().unwrap()).unwrap();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0]["content"], "late piece");
    }

    /// A protocol buffer field: `(number, value)` with a number or bytes.
    enum Pb {
        N(u64, u64),
        B(u64, Vec<u8>),
    }

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn message(fields: Vec<Pb>) -> Vec<u8> {
        let mut out = Vec::new();
        for field in fields {
            match field {
                Pb::N(number, value) => {
                    varint(number << 3, &mut out);
                    varint(value, &mut out);
                }
                Pb::B(number, bytes) => {
                    varint((number << 3) | 2, &mut out);
                    varint(bytes.len() as u64, &mut out);
                    out.extend(bytes);
                }
            }
        }
        out
    }

    fn pair(key: &str, value: &str) -> Pb {
        Pb::B(20, message(vec![Pb::B(1, key.into()), Pb::B(2, value.into())]))
    }

    /// A `gen_metadata` row as Antigravity 1.5 writes one: other fields before the request,
    /// a fixed-size field among them.
    fn generation_row(id: &str, after_step: i64, input: u64, output: u64, cached: u64) -> Vec<u8> {
        let tokens = message(vec![Pb::N(1, 1532), Pb::N(2, input), Pb::N(3, output), Pb::N(5, cached), Pb::N(6, 24), Pb::N(9, 1), Pb::N(10, output - 1)]);
        let request = message(vec![
            Pb::B(1, "<identity>system prompt".into()),
            Pb::N(3, 1532),
            Pb::B(17, message(vec![Pb::B(2, tokens), Pb::B(4, "x".into())])),
            Pb::B(19, "gemini-4-neon".into()),
            pair("request_id", id),
            pair("last_step_index", &after_step.to_string()),
            Pb::B(21, "Gemini 4 Neon (High)".into()),
        ]);
        let mut row = message(vec![Pb::B(2, "!".into()), Pb::B(3, message(vec![Pb::N(1, 1532)]))]);
        row.extend([0x2d, 1, 2, 3, 4]); // field 5, fixed 32 bits
        row.extend(message(vec![Pb::B(1, request)]));
        row
    }

    #[test]
    fn a_generation_row_gives_the_model_and_the_tokens() {
        let generation = generation_of(&generation_row("conv-3", 4, 120, 30, 9_000)).unwrap();
        assert_eq!(generation.id, "conv-3");
        assert_eq!(generation.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(generation.label.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(generation.usage, Usage { input: 120, output: 30, cache_read: 9_000, ..Usage::default() });
        assert_eq!(generation.after_step, Some(4));
        // A call still running has a request without tokens; broken bytes give nothing.
        let running = message(vec![Pb::B(1, message(vec![Pb::B(21, "Gemini 4 Neon (High)".into())]))]);
        assert_eq!(generation_of(&running).unwrap().usage, Usage::default());
        assert_eq!(generation_of(&[0x0a, 0xff]), None);
    }

    #[test]
    fn the_calls_count_with_the_answers_they_made() {
        let mut parsed = parse(&conversation());
        let generations = [
            generation_of(&generation_row("c-0", 1, 100, 20, 1_000)).unwrap(),
            generation_of(&generation_row("c-1", 4, 50, 10, 2_000)).unwrap(),
            Generation { label: Some("Gemini 4 Neon (High)".into()), ..Generation::default() },
        ];
        count_generations(&mut parsed, &generations);
        let transcript = &parsed.transcript;
        assert_eq!(transcript.total_usage, Usage { input: 150, output: 30, cache_read: 3_000, ..Usage::default() });
        assert_eq!(transcript.last_usage.map(|u| u.context()), Some(2_050), "the context is the last call's");
        assert_eq!(transcript.model.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(transcript.usage_by_model, vec![("gemini-4-neon".to_owned(), transcript.total_usage)]);
        assert_eq!(transcript.last_call_ms, parse_rfc3339_ms("2026-03-01T10:00:04Z"), "the time of the answer, the step after the call");
        let answer = &transcript.entries[1];
        assert_eq!(answer.usage, Some(transcript.total_usage), "both answers went into one entry");
        assert_eq!(answer.model.as_deref(), Some("gemini-4-neon"));
    }

    /// A long conversation whose files begin after its first steps (the module's own
    /// account of them): what is left of it is listed, named by the index. One that no
    /// index names (the IDE keeps none) and no prompt names still stays out.
    #[test]
    fn a_conversation_whose_files_begin_late_still_shows() {
        let dir = TempDir::new("antigravity_tail");
        let gemini = dir.path().join(".gemini");
        let answer = line(serde_json::json!({"step_index": 40, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-03-01T10:05:00Z", "content": "The last answer of a long chat."}));
        let logs = gemini.join("antigravity/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("transcript.jsonl"), &answer).unwrap();
        let ide = gemini.join("antigravity-ide/brain/99999999-2222-3333-4444-555555555555/.system_generated/logs");
        std::fs::create_dir_all(&ide).unwrap();
        std::fs::write(ide.join("transcript_full.jsonl"), &answer).unwrap();
        let index = Connection::open(gemini.join("antigravity/conversation_summaries.db")).unwrap();
        index
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text, title text, preview text, workspace_uris text, last_modified_time datetime, parent_conversation_id text);
                 INSERT INTO conversation_summaries VALUES ('11111111-2222-3333-4444-555555555555', 'A long chat', '', '[\"file:///work/app\"]', '2026-03-01 10:05:00+00:00', '');",
            )
            .unwrap();
        drop(index);
        let sessions = AntigravitySource.scan(&LocalEnvironment::with_home(dir.path()), &(), dir.path()).unwrap();
        assert_eq!(sessions.len(), 1, "only the conversation the index names: {sessions:?}");
        assert_eq!(sessions[0].title, "A long chat");
        assert_eq!(sessions[0].first_prompt, None);
        assert_eq!(sessions[0].display_title(), "A long chat");
        let transcript = AntigravitySource.load(&LocalEnvironment::with_home(dir.path()), &sessions[0], dir.path()).unwrap();
        assert!(matches!(&transcript.entries[0].blocks[0], Block::Text { text } if text == "The last answer of a long chat."));
    }

    /// A chunk or `transcript_full.jsonl` that grows changes the scan's stamp: the title and
    /// the turn are read again even when `transcript.jsonl` itself did not change.
    #[test]
    fn a_new_chunk_makes_the_scan_read_the_conversation_again() {
        assert_eq!(logs_of("/b/c/.system_generated/logs/transcript_full.jsonl"), Some(("/b/c/.system_generated/logs", true)));
        assert_eq!(logs_of("/b/c/.system_generated/logs/chunks/transcript/part_3.jsonl"), Some(("/b/c/.system_generated/logs", false)));
        assert_eq!(logs_of("/b/c/.system_generated/logs/other.jsonl"), None);
        let dir = TempDir::new("antigravity_stamp");
        let gemini = dir.path().join(".gemini");
        let logs = gemini.join("antigravity/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let answer = line(serde_json::json!({"step_index": 40, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-03-01T10:05:00Z", "content": "The last answer."}));
        std::fs::write(logs.join("transcript.jsonl"), &answer).unwrap();
        let index = Connection::open(gemini.join("antigravity/conversation_summaries.db")).unwrap();
        index
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text, title text, preview text, workspace_uris text, last_modified_time datetime, parent_conversation_id text);
                 INSERT INTO conversation_summaries VALUES ('11111111-2222-3333-4444-555555555555', 'A long chat', '', '[]', '2026-03-01 10:05:00+00:00', '');",
            )
            .unwrap();
        drop(index);
        let env = LocalEnvironment::with_home(dir.path());
        let first = AntigravitySource.scan(&env, &(), dir.path()).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].first_prompt, None);
        let known: HashMap<String, SessionSummary> = first.iter().map(|summary| (summary.source.path.clone(), summary.clone())).collect();

        let chunks = logs.join("chunks/transcript_full");
        std::fs::create_dir_all(&chunks).unwrap();
        let prompt = line(serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-03-01T10:00:00Z", "content": "<USER_REQUEST>The prompt</USER_REQUEST>"}));
        std::fs::write(chunks.join("transcript_full_1.jsonl"), prompt).unwrap();

        let again = AntigravitySource.scan(&env, &|path: &str| known.get(path).cloned(), dir.path()).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].first_prompt.as_deref(), Some("The prompt"));
        assert_ne!(again[0].source.size, first[0].source.size, "the chunk is part of the stamp");
    }

    #[test]
    fn edits_count_their_lines() {
        let chunks = serde_json::json!([
            {"TargetContent": "a", "ReplacementContent": "a\nb", "StartLine": "1", "EndLine": "1"},
            {"TargetContent": "c", "ReplacementContent": "d", "StartLine": "5", "EndLine": "5"}
        ])
        .to_string();
        let steps = vec![
            serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "<USER_REQUEST>Edit</USER_REQUEST>"}),
            serde_json::json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "tool_calls": [
                {"name": "write_to_file", "args": {"TargetFile": "/w/new.md", "CodeContent": "one\ntwo\nthree\n", "Overwrite": "true"}},
                {"name": "replace_file_content", "args": {"TargetFile": "/w/old.rs", "TargetContent": "x", "ReplacementContent": "y\nz"}},
                {"name": "multi_replace_file_content", "args": {"TargetFile": "/w/many.rs", "ReplacementChunks": chunks}},
                {"name": "multi_replace_file_content", "args": {"TargetFile": "/w/cut.rs", "ReplacementChunks": "[{\"TargetCon"}}
            ]}),
        ];
        let changes = parse(&steps).transcript.changes();
        let lines: Vec<(&str, u32, u32)> = changes.iter().map(|c| (c.path.as_str(), c.added, c.removed)).collect();
        assert_eq!(lines, vec![("/w/new.md", 3, 0), ("/w/old.rs", 2, 1), ("/w/many.rs", 2, 1), ("/w/cut.rs", 0, 0)]);
    }

    #[test]
    fn a_workspace_uri_is_a_folder() {
        assert_eq!(folder_of_uri("file:///c%3A/Users/me/my%20app", true).as_deref(), Some("C:\\Users\\me\\my app"));
        assert_eq!(folder_of_uri("file:///d:/work", true).as_deref(), Some("D:\\work"));
        assert_eq!(folder_of_uri("file:///home/me/app", false).as_deref(), Some("/home/me/app"));
        assert_eq!(folder_of_uri("/plain", false), None);
    }

    /// A host prints its indexes as JSON rows; they merge by id exactly as local SQL rows do,
    /// so the first non-empty title and the first folder win.
    #[test]
    fn remote_index_rows_merge_by_id() {
        let json = r#"[
            ["11111111-2222-3333-4444-555555555555", "Alpha", "[\"file:///home/alice/work/alpha\"]", "2026-03-01 10:05:00+00:00", ""],
            ["22222222-3333-4444-5555-666666666666", "", "[]", "", "11111111-2222-3333-4444-555555555555"]
        ]"#;
        let rows = index_rows_of(json);
        assert_eq!(rows.len(), 2);
        let mut merged = HashMap::new();
        merge_index_rows(&mut merged, rows, false);
        let alpha = &merged["11111111-2222-3333-4444-555555555555"];
        assert_eq!(alpha.title, "Alpha");
        assert_eq!(alpha.cwd.as_deref(), Some("/home/alice/work/alpha"));
        assert_eq!(alpha.updated_ms, parse_rfc3339_ms("2026-03-01 10:05:00+00:00"));
        assert_eq!(merged["22222222-3333-4444-5555-666666666666"].parent.as_deref(), Some("11111111-2222-3333-4444-555555555555"));

        // The CLI's index may hold an empty title for a conversation already named.
        merge_index_rows(&mut merged, index_rows_of(r#"[["11111111-2222-3333-4444-555555555555", "", "[]", "", ""]]"#), false);
        assert_eq!(merged["11111111-2222-3333-4444-555555555555"].title, "Alpha");
        assert_eq!(merged["11111111-2222-3333-4444-555555555555"].cwd.as_deref(), Some("/home/alice/work/alpha"));
        assert!(index_rows_of("not json").is_empty());
    }

    /// The database of a conversation of a host is put together from the transcript's path
    /// alone, and its rows come back as hex.
    #[test]
    fn a_remote_conversation_database_and_hex_rows() {
        let transcript = "/home/alice/.gemini/antigravity/brain/c0c0c0c0-1111-2222-3333-444444444444/.system_generated/logs/transcript.jsonl";
        assert_eq!(
            remote_database_of(transcript).as_deref(),
            Some("/home/alice/.gemini/antigravity/conversations/c0c0c0c0-1111-2222-3333-444444444444.db")
        );
        let row = generation_row("req-7", 4, 120, 30, 9_000);
        let hex: String = row.iter().map(|byte| format!("{byte:02x}")).collect();
        let generations = generations_of_hex(&format!("{hex}\nnot hex\n{hex}\n"));
        assert_eq!(generations.len(), 2);
        assert_eq!(generations[0].id, "req-7");
        assert_eq!(generations[0].usage, Usage { input: 120, output: 30, cache_read: 9_000, ..Usage::default() });
        assert_eq!(from_hex("0a0b"), Some(vec![10, 11]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    /// Pictures and files of a prompt are placeholders after a scan and real blocks after a
    /// load, which reads them through the environment.
    #[test]
    fn prompt_pictures_and_files_come_back_with_a_load() {
        let dir = TempDir::new("antigravity_media");
        let image = dir.path().join("uploaded_media_0.png");
        let bytes = b"\x89PNG\r\n\x1a\nsynthetic";
        std::fs::write(&image, bytes).unwrap();
        let uri = image.to_string_lossy().replace('\\', "/");
        let steps = vec![serde_json::json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": "2026-03-01T10:00:00Z",
            "content": "<USER_REQUEST>What is this?\n</USER_REQUEST>",
            "media": [
                {"mime_type": "image/png", "uri": uri},
                {"mime_type": "application/pdf", "uri": "file:///home/alice/docs/report.pdf"}
            ]
        })];
        let mut parsed = parse(&steps);
        assert_eq!(parsed.first_prompt.as_deref(), Some("What is this?"));
        assert!(!parsed.first_attachment);
        let blocks = &parsed.transcript.entries[0].blocks;
        assert_eq!(blocks.len(), 3);
        assert!(matches!(&blocks[1], Block::Image { media_type, data } if media_type == "image/png" && data.is_none()), "a scan reads no bytes: {blocks:?}");
        assert!(matches!(&blocks[2], Block::Notice { text } if text.contains("report.pdf")), "{blocks:?}");

        fill_media(&LocalEnvironment::with_home(dir.path()), &mut parsed);
        let blocks = &parsed.transcript.entries[0].blocks;
        let Block::Image { media_type, data } = &blocks[1] else { panic!("{:?}", blocks) };
        assert_eq!(media_type, "image/png");
        assert_eq!(data.as_deref(), Some(base64::engine::general_purpose::STANDARD.encode(bytes).as_str()));
        assert!(matches!(&blocks[2], Block::Notice { text } if text.contains("report.pdf")));
    }

    /// A prompt of a picture alone names nothing, so the summary keeps the picture for the
    /// window to label; a step with neither text nor media still adds nothing.
    #[test]
    fn a_prompt_of_a_picture_alone_is_a_first_attachment() {
        let dir = TempDir::new("antigravity_picture");
        let image = dir.path().join("shot.png");
        std::fs::write(&image, b"png-bytes").unwrap();
        let uri = image.to_string_lossy().replace('\\', "/");
        let steps = vec![serde_json::json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": "2026-03-01T10:00:00Z", "content": "",
            "media": [{"mime_type": "image/png", "uri": uri}]
        })];
        let mut parsed = parse(&steps);
        assert_eq!(parsed.first_prompt, None);
        assert!(parsed.first_attachment);
        assert_eq!(parsed.transcript.entries.len(), 1);
        assert!(matches!(&parsed.transcript.entries[0].blocks[..], [Block::Image { data: None, .. }]));
        fill_media(&LocalEnvironment::with_home(dir.path()), &mut parsed);
        let Block::Image { media_type, data } = &parsed.transcript.entries[0].blocks[0] else { panic!() };
        assert_eq!(media_type, "image/png");
        assert_eq!(data.as_deref(), Some("cG5nLWJ5dGVz"));

        let empty = parse(&[serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "content": ""})]);
        assert!(empty.transcript.entries.is_empty());
        assert!(!empty.first_attachment);
    }

    #[test]
    fn the_brain_folders_and_the_index_make_the_list() {
        let dir = TempDir::new("antigravity_scan");
        let gemini = dir.path().join(".gemini");
        let logs = gemini.join("antigravity/brain/11111111-2222-3333-4444-555555555555/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let text: String = conversation().into_iter().map(line).collect();
        std::fs::write(logs.join("transcript.jsonl"), &text).unwrap();
        let ide = gemini.join("antigravity-ide/brain/99999999-2222-3333-4444-555555555555/.system_generated/logs");
        std::fs::create_dir_all(&ide).unwrap();
        std::fs::write(ide.join("transcript_full.jsonl"), line(serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": "2026-03-02T10:00:00Z", "content": "From the IDE"}))).unwrap();
        let index = Connection::open(gemini.join("antigravity/conversation_summaries.db")).unwrap();
        index
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text, title text, preview text, workspace_uris text, last_modified_time datetime, parent_conversation_id text);
                 INSERT INTO conversation_summaries VALUES ('11111111-2222-3333-4444-555555555555', 'Listing files', '', '[\"file:///work/app\"]', '2026-03-01 10:05:00.1234567+00:00', '');",
            )
            .unwrap();
        drop(index);
        std::fs::create_dir_all(gemini.join("antigravity/conversations")).unwrap();
        let calls = Connection::open(gemini.join("antigravity/conversations/11111111-2222-3333-4444-555555555555.db")).unwrap();
        calls.execute_batch("CREATE TABLE gen_metadata (idx integer, data blob, size integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));").unwrap();
        for (idx, row) in [generation_row("c-0", 1, 100, 20, 1_000), generation_row("c-1", 4, 50, 10, 2_000)].into_iter().enumerate() {
            calls.execute("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)", rusqlite::params![idx as i64, row]).unwrap();
        }
        drop(calls);
        let env = LocalEnvironment::with_home(dir.path());
        let mut sessions = AntigravitySource.scan(&env, &(), dir.path()).unwrap();
        sessions.sort_by(|a, b| a.key.id.cmp(&b.key.id));
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].title, "Listing files");
        assert!(sessions[0].cwd.as_deref().is_some_and(|cwd| cwd.ends_with("work/app") || cwd.ends_with("work\\app")), "{:?}", sessions[0].cwd);
        assert_eq!(sessions[0].updated_ms, parse_rfc3339_ms("2026-03-01T10:05:00.123Z").unwrap());
        assert_eq!(sessions[1].title, "", "the IDE keeps no index: the first prompt names it");
        assert_eq!(sessions[1].first_prompt.as_deref(), Some("From the IDE"));
        assert_eq!(sessions[0].model.as_deref(), Some("Gemini 4 Neon (High)"), "the model from the conversation's database");
        assert_eq!(sessions[1].model, None, "no database, no model");
        let transcript = AntigravitySource.load(&env, &sessions[0], dir.path()).unwrap();
        assert_eq!(transcript.entries.len(), 2);
        assert_eq!(transcript.total_usage.output, 30);
        assert_eq!(transcript.last_usage.map(|u| u.context()), Some(2_050));
    }

    #[test]
    fn checkpoint_becomes_a_compact_summary_entry_and_marks_turn_idle() {
        let mut steps = conversation();
        steps.push(serde_json::json!({
            "step_index": 6,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-03-01T10:01:00Z",
            "content": "<USER_REQUEST>\n/compact\n</USER_REQUEST>"
        }));
        steps.push(serde_json::json!({
            "step_index": 7,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "status": "DONE",
            "created_at": "2026-03-01T10:01:01Z",
            "content": "# Resuming from a compaction\n\nSummary body."
        }));
        let parsed = parse(&steps);
        assert_eq!(parsed.turn, Some(TurnState::Idle));
        let last = parsed.transcript.entries.last().expect("checkpoint entry");
        assert_eq!(last.role, Role::User);
        assert!(last.compact_summary);
        assert!(matches!(&last.blocks[..], [Block::Text { text }] if text.contains("Summary body.")));
    }
}
