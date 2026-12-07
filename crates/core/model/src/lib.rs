//! One shape for every harness: a session as the sidebar sees it, and a transcript as the
//! centre pane draws it. History readers and live sessions both produce these types, so the
//! window renders a replayed Claude session and a running OpenCode one with the same code.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod context;
pub mod pricing;
mod tokens;

pub use context::{ClaudeContext, ContextBreakdown, ContextPart, parse_claude_context, window_of};
pub use tokens::estimate_tokens;

/// The harnesses the application knows how to read and start.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Claude,
    Codex,
    OpenCode,
    DeepSeek,
    /// Pi (pi.dev): sessions in `~/.pi/agent/sessions`.
    Pi,
    /// Google Antigravity: the `agy` CLI, the app and the IDE, in `~/.gemini/antigravity*`.
    Antigravity,
    /// A harness from a plugin, by its id.
    Other(String),
}

impl HarnessKind {
    pub fn id(&self) -> &str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::DeepSeek => "deepseek",
            Self::Pi => "pi",
            Self::Antigravity => "antigravity",
            Self::Other(id) => id,
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "opencode" => Self::OpenCode,
            "deepseek" => Self::DeepSeek,
            "pi" => Self::Pi,
            "antigravity" => Self::Antigravity,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::DeepSeek => "DeepSeek",
            Self::Pi => "Pi",
            Self::Antigravity => "Antigravity",
            Self::Other(id) => id,
        }
    }
}

impl fmt::Display for HarnessKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Where a session lives: this computer or a host reached over SSH.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EnvId(pub String);

impl EnvId {
    pub const LOCAL: &'static str = "local";

    pub fn local() -> Self {
        Self(Self::LOCAL.to_owned())
    }

    pub fn ssh(host: &str) -> Self {
        Self(format!("ssh:{host}"))
    }

    pub fn is_local(&self) -> bool {
        self.0 == Self::LOCAL
    }

    /// The host of an SSH environment.
    pub fn ssh_host(&self) -> Option<&str> {
        self.0.strip_prefix("ssh:")
    }
}

impl fmt::Display for EnvId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A session, unique across environments and harnesses.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionKey {
    pub env: EnvId,
    pub harness: HarnessKind,
    pub id: String,
}

impl SessionKey {
    /// A stable text form for the database: `env|harness|id`.
    pub fn encode(&self) -> String {
        format!("{}|{}|{}", self.env.0, self.harness.id(), self.id)
    }

    pub fn decode(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, '|');
        let env = EnvId(parts.next()?.to_owned());
        let harness = HarnessKind::from_id(parts.next()?);
        let id = parts.next()?.to_owned();
        Some(Self { env, harness, id })
    }
}

/// Where a session's history was read from, to know when to read it again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStamp {
    /// A file path, or `db:<path>#<id>` for sessions inside a database.
    pub path: String,
    pub size: u64,
    /// Modification time in milliseconds since the Unix epoch.
    pub modified_ms: i64,
}

/// What the sidebar needs about a session, cheap to read for hundreds of them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub key: SessionKey,
    pub title: String,
    /// The first prompt, for search and for a title when the harness gave none.
    pub first_prompt: Option<String>,
    /// The first prompt was only a picture or a file, with no text: the window names such a
    /// session by a label and its date, and the summary keeps no title or prompt for it.
    #[serde(default)]
    pub first_attachment: bool,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// The session this one was forked from or runs under, such as a subagent: its id in
    /// the same harness, or the whole key (`env|harness|id`) of a session of another one.
    pub parent: Option<String>,
    pub source: SourceStamp,
    /// Where the last turn stands, as the end of the history tells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnState>,
}

/// Where the last turn of a session stands. With the time of the last write it tells a
/// session at work from one that waits for its user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    /// A prompt or a tool result went in: the model is answering.
    Working,
    /// The model asked for a tool and no result came back yet: a command runs, or the
    /// harness waits for a permission.
    ToolPending,
    /// The model answered, or the user stopped it: the next move is the user's.
    Idle,
}

impl SessionSummary {
    /// The title, or the first prompt cut short, or the id.
    pub fn display_title(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.trim().to_owned();
        }
        if let Some(prompt) = &self.first_prompt {
            let line = prompt.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
            if !line.is_empty() {
                return shorten(line.trim(), 80);
            }
        }
        self.key.id.chars().take(8).collect()
    }
}

/// Cuts text at a character boundary and adds an ellipsis when it was longer.
pub fn shorten(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
}

/// Tokens of one model call or a whole session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    /// Every token written to the cache, of either lifetime.
    pub cache_write: u64,
    /// The part of `cache_write` kept for an hour rather than five minutes.
    #[serde(default)]
    pub cache_write_long: u64,
}

impl Usage {
    /// The size of the context the model saw on this call.
    pub fn context(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cache_write_long += other.cache_write_long;
    }

    pub fn subtract(&mut self, other: &Usage) {
        self.input = self.input.saturating_sub(other.input);
        self.output = self.output.saturating_sub(other.output);
        self.cache_read = self.cache_read.saturating_sub(other.cache_read);
        self.cache_write = self.cache_write.saturating_sub(other.cache_write);
        self.cache_write_long = self.cache_write_long.saturating_sub(other.cache_write_long);
    }

    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Reads files or searches: no side effects.
    Read,
    Edit,
    Shell,
    /// Starts another agent.
    Agent,
    Web,
    Mcp,
    Other,
}

impl ToolKind {
    /// A best guess from the tool name, the same for every harness.
    pub fn classify(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("mcp__") || lower.contains("mcp") {
            return Self::Mcp;
        }
        match lower.as_str() {
            "read" | "glob" | "grep" | "ls" | "list" | "view" | "notebookread" | "read_file"
            | "list_dir" | "search" | "codebase_search" | "find" => Self::Read,
            "edit" | "write" | "multiedit" | "notebookedit" | "apply_patch" | "patch"
            | "write_file" | "edit_file" | "str_replace" | "create_file" => Self::Edit,
            "bash" | "powershell" | "shell" | "exec_command" | "local_shell" | "run_command"
            | "terminal" | "bashoutput" | "killshell" => Self::Shell,
            "task" | "agent" | "subagent" | "spawn_agent" | "workflow" => Self::Agent,
            "webfetch" | "websearch" | "web_search" | "fetch" => Self::Web,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

/// A piece of a message. Text is Markdown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        kind: ToolKind,
        input: Value,
        result: Option<ToolResult>,
    },
    Image {
        media_type: String,
        /// The picture in base64, when the history keeps it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
    },
    /// A note from the harness itself: a hook, a compaction, an error.
    Notice {
        text: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub role: Role,
    pub timestamp_ms: i64,
    pub blocks: Vec<Block>,
    pub model: Option<String>,
    pub usage: Option<Usage>,
    /// A summary the harness wrote when it compacted the context.
    pub compact_summary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

/// A file an agent changed over the session. Its lines are what the session's edits come
/// to: a line one edit added and a later one took out counts nowhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub added: u32,
    pub removed: u32,
    pub edits: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Running,
    Done,
    Failed,
}

/// A command or an agent a session started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRun {
    pub id: String,
    pub kind: ToolKind,
    pub title: String,
    pub status: TaskStatus,
    pub started_ms: i64,
    /// The whole command line of a shell call, to find its processes and to show on a
    /// click; `None` for an agent.
    #[serde(default)]
    pub command: Option<String>,
    /// The start of what the command wrote, for the right pane's detail: a few thousand
    /// bytes, so the logs of a long build are not kept for every command of a session.
    #[serde(default)]
    pub output: Option<String>,
}

/// A whole session, ready to draw.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub entries: Vec<Entry>,
    /// Tokens summed over every call.
    pub total_usage: Usage,
    /// Usage of the last call: what is in the context now.
    pub last_usage: Option<Usage>,
    pub cost_usd: Option<f64>,
    pub model: Option<String>,
    /// MCP servers and plugins the harness reported for the session, by name.
    pub tools_seen: Vec<String>,
    /// Tokens per model, to price a session that switched models.
    pub usage_by_model: Vec<(String, Usage)>,
    /// When the last model call answered, for the state of the prompt cache.
    pub last_call_ms: Option<i64>,
    /// When the last model call was sent: the prompt cache lives from then, not from the
    /// end of its answer, which a long answer puts a minute later.
    #[serde(default)]
    pub last_request_ms: Option<i64>,
    /// Tokens per UTC day (days since the Unix epoch) and bucket, to sum a part of the
    /// session such as this month's.
    #[serde(default)]
    pub usage_by_day: Vec<(i64, String, Usage)>,
    /// The last prompt of a Claude Code session when the model never answered it (only API
    /// errors came back): the harness can resume without it.
    #[serde(default)]
    pub failed_turn: Option<FailedTurn>,
    /// The calls the harness named (Claude's message ids), each with its bucket, tokens and
    /// time: a session resumed into a new file repeats the calls of the one it came from,
    /// and a sum over sessions counts each of them once.
    #[serde(default)]
    pub named_calls: Vec<NamedCall>,
    /// Each prompt of a Claude Code session with the line it hangs under: a new session
    /// can start from that line (`--resume-session-at` with `--fork-session`) and leave this
    /// one as it is.
    #[serde(default)]
    pub branch_points: Vec<(String, String)>,
    /// Claude Code's file history, prompt by prompt: the files it tracks and their backups
    /// as they were when the prompt came (what `/rewind` restores).
    #[serde(default)]
    pub file_snapshots: Vec<FileSnapshot>,
}

/// The files Claude Code's file history knew when a prompt came, with their backups.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileSnapshot {
    /// The uuid of the prompt.
    pub prompt: String,
    pub files: Vec<SnapshotFile>,
}

/// A tracked file: its path on the machine of the session, and the name of its backup in
/// the session's file history (`~/.claude/file-history/<session>/`); `None` when the file
/// did not exist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub path: String,
    pub backup: Option<String>,
}

/// A file a turn changed: as it was before the turn, and after it.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnFile {
    pub path: String,
    pub before: TurnBefore,
    pub after: TurnAfter,
}

/// A file before a turn.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnBefore {
    /// A backup the history names for the prompt; `None` when the file did not exist.
    Backup(Option<String>),
    /// A file first changed during the turn that the history does not name: Claude Code
    /// 2.1 writes no snapshot updates. Its first backup is still made, named by the path as
    /// the edit gave it (`named`). Without that backup the file did not exist when the edit
    /// `created` it; otherwise the backup is gone.
    First { named: String, created: bool },
}

/// A file after a turn.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnAfter {
    /// The backup taken when the next prompt came; `None` when the file was not there.
    Backup(Option<String>),
    /// The file as it is now: no prompt came after the turn.
    Current,
    /// A prompt came after, and the history keeps no copy of the file from then.
    Unknown,
}

/// A path to compare with another of the same machine: one kind of slash, and no case on
/// Windows.
fn same_path(a: &str, b: &str) -> bool {
    let norm = |path: &str| {
        let path = path.replace('\\', "/");
        if path.as_bytes().get(1) == Some(&b':') { path.to_lowercase() } else { path }
    };
    norm(a) == norm(b)
}

/// A model call with the name the harness gave it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NamedCall {
    pub id: String,
    pub bucket: String,
    pub usage: Usage,
    pub at_ms: i64,
}

/// The tokens of sessions summed per bucket, each named call once.
#[derive(Default)]
pub struct UsageSum {
    pub buckets: Vec<(String, Usage)>,
    seen: std::collections::HashSet<String>,
}

impl UsageSum {
    pub fn add(&mut self, bucket: &str, usage: &Usage) {
        match self.buckets.iter_mut().find(|(name, _)| name == bucket) {
            Some((_, sum)) => sum.add(usage),
            None => self.buckets.push((bucket.to_owned(), *usage)),
        }
    }

    /// Adds what a session spent from `since_ms` on, as [`Transcript::spent_since`] gave it.
    pub fn add_session(&mut self, spent: &SpentSince) {
        for (bucket, usage) in &spent.unnamed {
            self.add(bucket, usage);
        }
        for call in &spent.named {
            if self.seen.insert(call.id.clone()) {
                self.add(&call.bucket, &call.usage);
            }
        }
    }
}

/// What a session spent in a span of time: its named calls, and the tokens of the others
/// per bucket.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpentSince {
    pub named: Vec<NamedCall>,
    pub unnamed: Vec<(String, Usage)>,
}

impl SpentSince {
    pub fn is_empty(&self) -> bool {
        self.named.is_empty() && self.unnamed.is_empty()
    }
}

/// What one session spent, day by day, for a [`spend_report`].
#[derive(Clone, Debug)]
pub struct SpendInput {
    pub key: SessionKey,
    pub title: String,
    /// The folder the session ran in.
    pub project: String,
    /// The UTC day number and what was spent that day.
    pub days: Vec<(i64, SpentSince)>,
}

/// Spending of many sessions at API prices: per day, per project, per session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpendReport {
    /// Every UTC day of the span, with nothing spent as zero.
    pub days: Vec<(i64, f64)>,
    /// The most first.
    pub projects: Vec<(String, f64)>,
    /// The most first.
    pub sessions: Vec<(SessionKey, String, f64)>,
    pub total: f64,
    /// Every model's price was known.
    pub complete: bool,
    /// Sessions of the account whose history could not be read: their spending is
    /// missing, and the report is incomplete whenever this is above zero.
    pub unread: usize,
}

/// Sums what sessions spent from UTC day `first_day` to `last_day`, each call a session
/// shares with another (a resumed copy) once. `unread` is how many sessions could not be
/// read: their spending is missing, and the report keeps the count.
pub fn spend_report(inputs: &[SpendInput], first_day: i64, last_day: i64, unread: usize) -> SpendReport {
    let mut days: std::collections::BTreeMap<i64, UsageSum> = (first_day..=last_day).map(|day| (day, UsageSum::default())).collect();
    let mut projects: Vec<(String, UsageSum)> = Vec::new();
    let mut total = UsageSum::default();
    let mut sessions: Vec<(SessionKey, String, f64)> = Vec::new();
    let mut complete = true;
    for input in inputs {
        let mut own = UsageSum::default();
        let at = match projects.iter().position(|(name, _)| *name == input.project) {
            Some(at) => at,
            None => {
                projects.push((input.project.clone(), UsageSum::default()));
                projects.len() - 1
            }
        };
        for (day, spent) in input.days.iter().filter(|(day, _)| (first_day..=last_day).contains(day)) {
            if let Some(sum) = days.get_mut(day) {
                sum.add_session(spent);
            }
            projects[at].1.add_session(spent);
            total.add_session(spent);
            own.add_session(spent);
        }
        let (usd, known) = pricing::session_cost(&own.buckets);
        complete &= known;
        if usd > 0.0 {
            sessions.push((input.key.clone(), input.title.clone(), usd));
        }
    }
    let cost = |sum: &UsageSum| pricing::session_cost(&sum.buckets).0;
    let mut projects: Vec<(String, f64)> = projects.iter().map(|(name, sum)| (name.clone(), cost(sum))).filter(|(_, usd)| *usd > 0.0).collect();
    projects.sort_by(|a, b| b.1.total_cmp(&a.1));
    sessions.sort_by(|a, b| b.2.total_cmp(&a.2));
    SpendReport {
        days: days.iter().map(|(day, sum)| (*day, cost(sum))).collect(),
        projects,
        sessions,
        total: cost(&total),
        complete,
        unread,
    }
}

/// A prompt that only got API errors, at the end of a Claude Code session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedTurn {
    /// The history line of the prompt (`uuid`).
    pub prompt: String,
    /// The line before it: the session goes on from there without the prompt.
    pub kept: String,
    /// The first entry of the turn in [`Transcript::entries`].
    pub start: usize,
}

impl Transcript {
    /// Counts one model call: the totals, the tokens of its model, and the last call.
    /// [`Self::add_call`] for a call the harness named.
    pub fn add_named_call(&mut self, id: &str, model: Option<&str>, usage: Usage, timestamp_ms: i64) {
        self.add_call(model, usage, timestamp_ms);
        if !id.is_empty() {
            let bucket = pricing::bucket(model.unwrap_or("unknown"), &usage, timestamp_ms);
            self.named_calls.push(NamedCall { id: id.to_owned(), bucket, usage, at_ms: timestamp_ms });
        }
    }

    pub fn add_call(&mut self, model: Option<&str>, usage: Usage, timestamp_ms: i64) {
        self.total_usage.add(&usage);
        let bucket = pricing::bucket(model.unwrap_or("unknown"), &usage, timestamp_ms);
        let day = timestamp_ms.div_euclid(DAY_MS);
        match self.usage_by_day.iter_mut().find(|(at, name, _)| *at == day && *name == bucket) {
            Some((_, _, sum)) => sum.add(&usage),
            None => self.usage_by_day.push((day, bucket.clone(), usage)),
        }
        match self.usage_by_model.iter_mut().find(|(name, _)| *name == bucket) {
            Some((_, sum)) => sum.add(&usage),
            None => self.usage_by_model.push((bucket, usage)),
        }
        if usage.context() > 0 {
            self.last_usage = Some(usage);
            self.last_call_ms = Some(self.last_call_ms.map_or(timestamp_ms, |last| last.max(timestamp_ms)));
        }
    }

    /// Leaves out the failed turn of `prompt` when it is the transcript's: the user dropped
    /// it and the next turn resumes before it.
    pub fn hide_failed_turn(&mut self, prompt: &str) -> bool {
        match &self.failed_turn {
            Some(failed) if failed.prompt == prompt && failed.start <= self.entries.len() => {
                self.entries.truncate(failed.start);
                true
            }
            _ => false,
        }
    }

    /// Tokens per bucket of the calls from the UTC day of `since_ms` on.
    pub fn usage_since(&self, since_ms: i64) -> Vec<(String, Usage)> {
        let first = since_ms.div_euclid(DAY_MS);
        let mut sums: Vec<(String, Usage)> = Vec::new();
        for (_, bucket, usage) in self.usage_by_day.iter().filter(|(day, _, _)| *day >= first) {
            match sums.iter_mut().find(|(name, _)| name == bucket) {
                Some((_, sum)) => sum.add(usage),
                None => sums.push((bucket.clone(), *usage)),
            }
        }
        sums
    }

    /// What the session spent from the UTC day of `since_ms` on: its named calls apart, so
    /// that a sum over sessions counts a call two files share once ([`UsageSum`]).
    pub fn spent_since(&self, since_ms: i64) -> SpentSince {
        let first = since_ms.div_euclid(DAY_MS);
        let named: Vec<NamedCall> = self.named_calls.iter().filter(|call| call.at_ms.div_euclid(DAY_MS) >= first).cloned().collect();
        let mut unnamed = self.usage_since(since_ms);
        for call in &named {
            if let Some((_, sum)) = unnamed.iter_mut().find(|(bucket, _)| *bucket == call.bucket) {
                sum.subtract(&call.usage);
            }
        }
        unnamed.retain(|(_, usage)| !usage.is_empty());
        SpentSince { named, unnamed }
    }

    /// What the session spent on each UTC day from the day of `since_ms` on, each day as
    /// [`Self::spent_since`] gives a span.
    pub fn spent_by_day(&self, since_ms: i64) -> Vec<(i64, SpentSince)> {
        let first = since_ms.div_euclid(DAY_MS);
        let mut days: Vec<i64> = self.usage_by_day.iter().map(|(day, _, _)| *day).filter(|day| *day >= first).collect();
        days.sort_unstable();
        days.dedup();
        days.into_iter()
            .map(|day| {
                let named: Vec<NamedCall> = self.named_calls.iter().filter(|call| call.at_ms.div_euclid(DAY_MS) == day).cloned().collect();
                let mut unnamed: Vec<(String, Usage)> = Vec::new();
                for (_, bucket, usage) in self.usage_by_day.iter().filter(|(at, _, _)| *at == day) {
                    match unnamed.iter_mut().find(|(name, _)| name == bucket) {
                        Some((_, sum)) => sum.add(usage),
                        None => unnamed.push((bucket.clone(), *usage)),
                    }
                }
                for call in &named {
                    if let Some((_, sum)) = unnamed.iter_mut().find(|(bucket, _)| *bucket == call.bucket) {
                        sum.subtract(&call.usage);
                    }
                }
                unnamed.retain(|(_, usage)| !usage.is_empty());
                (day, SpentSince { named, unnamed })
            })
            .collect()
    }

    /// Files the session changed, from its edit and write calls, in first-touch order.
    pub fn changes(&self) -> Vec<FileChange> {
        let mut tallies: Vec<LineTally> = Vec::new();
        for block in self.entries.iter().flat_map(|entry| &entry.blocks) {
            let Block::ToolCall { name, kind: ToolKind::Edit, input, result, .. } = block else {
                continue;
            };
            if result.as_ref().is_some_and(|result| result.is_error) {
                continue;
            }
            for effect in edit_effects(name, input) {
                let at = match tallies.iter().position(|tally| tally.change.path == effect.path) {
                    Some(at) => {
                        tallies[at].change.edits += 1;
                        at
                    }
                    None => {
                        let change = FileChange { path: effect.path.clone(), kind: effect.kind, added: 0, removed: 0, edits: 1 };
                        tallies.push(LineTally { change, balance: Lines::new(), text: None });
                        tallies.len() - 1
                    }
                };
                tallies[at].apply(&effect);
            }
        }
        tallies.into_iter().map(LineTally::finish).collect()
    }

    /// The files each prompt's turn changed, by the prompt's uuid: those its edits named,
    /// with their state before and after the turn from Claude Code's file history.
    pub fn turn_files(&self) -> std::collections::HashMap<String, Vec<TurnFile>> {
        let mut turns = std::collections::HashMap::new();
        let at: std::collections::HashMap<&str, usize> = self.entries.iter().enumerate().map(|(ix, entry)| (entry.id.as_str(), ix)).collect();
        for (si, snapshot) in self.file_snapshots.iter().enumerate() {
            let Some(&start) = at.get(snapshot.prompt.as_str()) else { continue };
            let next = self.file_snapshots[si + 1..].iter().find(|later| at.contains_key(later.prompt.as_str()));
            let end = next.and_then(|later| at.get(later.prompt.as_str()).copied()).unwrap_or(self.entries.len());
            let mut files: Vec<TurnFile> = Vec::new();
            for block in self.entries[start..end.max(start)].iter().flat_map(|entry| &entry.blocks) {
                let Block::ToolCall { name, kind: ToolKind::Edit, input, result, .. } = block else { continue };
                if result.as_ref().is_some_and(|result| result.is_error) {
                    continue;
                }
                // Claude Code's own words for a file a write made.
                let created = result.as_ref().is_some_and(|result| result.text.starts_with("File created successfully"));
                for EditEffect { path, .. } in edit_effects(name, input) {
                    if files.iter().any(|file| same_path(&file.path, &path)) {
                        continue;
                    }
                    let known = snapshot.files.iter().find(|file| same_path(&file.path, &path));
                    let before = match known {
                        Some(known) => TurnBefore::Backup(known.backup.clone()),
                        None => TurnBefore::First { named: path.clone(), created },
                    };
                    let after = match next {
                        Some(later) => match later.files.iter().find(|file| same_path(&file.path, &path)) {
                            Some(later) => TurnAfter::Backup(later.backup.clone()),
                            None => TurnAfter::Unknown,
                        },
                        None => TurnAfter::Current,
                    };
                    let path = known.map_or(path, |known| known.path.clone());
                    files.push(TurnFile { path, before, after });
                }
            }
            if !files.is_empty() {
                turns.insert(snapshot.prompt.clone(), files);
            }
        }
        turns
    }

    /// Shell commands and agents the session started. A call without a result still runs
    /// when the session is live, and was cut off otherwise.
    pub fn tasks(&self, live: bool) -> Vec<TaskRun> {
        let mut tasks = Vec::new();
        for entry in &self.entries {
            for block in &entry.blocks {
                let Block::ToolCall { id, name, kind, input, result } = block else {
                    continue;
                };
                if !matches!(kind, ToolKind::Shell | ToolKind::Agent) {
                    continue;
                }
                let title = task_title(name, input);
                let status = match result {
                    Some(result) if result.is_error => TaskStatus::Failed,
                    Some(_) => TaskStatus::Done,
                    None if live => TaskStatus::Running,
                    None => TaskStatus::Failed,
                };
                let command = (*kind == ToolKind::Shell).then(|| command_of(input)).flatten();
                tasks.push(TaskRun {
                    id: id.clone(),
                    kind: *kind,
                    title,
                    status,
                    started_ms: entry.timestamp_ms,
                    command,
                    output: result.as_ref().map(|result| kept_output(&result.text)),
                });
            }
        }
        tasks
    }

    /// The titles of the sessions this one started in a separate session of its host app
    /// (the `start_session` tool of Claude's desktop app) or in an `opencode` command with
    /// `--title` (a session of another harness): the new session takes the title, and
    /// nothing in its own history names the session that started it.
    pub fn started_sessions(&self) -> Vec<String> {
        let mut titles: Vec<String> = Vec::new();
        let mut keep = |title: &str| {
            let title = title.trim();
            if !title.is_empty() && !titles.iter().any(|known| known == title) {
                titles.push(title.to_owned());
            }
        };
        for entry in &self.entries {
            for block in &entry.blocks {
                let Block::ToolCall { name, input, .. } = block else { continue };
                if name.ends_with("start_session")
                    && let Some(title) = input.get("title").and_then(Value::as_str)
                {
                    keep(title);
                }
                if let Some(command) = command_of(input) {
                    for title in command_titles(&command) {
                        keep(&title);
                    }
                }
            }
        }
        titles
    }

    /// The text of the session for the search index: prompts and answers, no tool output.
    /// The text for the search index of a long session: its start and its end, about
    /// `limit` bytes in all, so both how it began and what it came to are found.
    pub fn search_text_ends(&self, limit: usize) -> String {
        let all = self.search_text(usize::MAX);
        if all.len() <= limit {
            return all;
        }
        let half = limit / 2;
        let mut head = half;
        while !all.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = all.len() - half;
        while !all.is_char_boundary(tail) {
            tail += 1;
        }
        format!("{}\n…\n{}", &all[..head], &all[tail..])
    }

    pub fn search_text(&self, limit: usize) -> String {
        let mut text = String::new();
        for entry in &self.entries {
            for block in &entry.blocks {
                if let Block::Text { text: part } = block {
                    if text.len() + part.len() > limit {
                        return text;
                    }
                    text.push_str(part);
                    text.push('\n');
                }
            }
        }
        text
    }
}

const DAY_MS: i64 = 86_400_000;

/// The start of the UTC month holding `ms`, in milliseconds since the Unix epoch.
pub fn month_start_utc_ms(ms: i64) -> i64 {
    let days = ms.div_euclid(DAY_MS);
    let (_, _, day) = civil_from_days(days);
    (days - (day - 1)) * DAY_MS
}

/// The year, month and day of a count of days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A time as `2026-11-20 18:42 UTC`, from milliseconds since the Unix epoch.
pub fn format_ms_utc(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rest / 3600, rest % 3600 / 60)
}

fn str_field<'a>(input: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| input.get(*name).and_then(Value::as_str))
}

/// What one edit call did to one file: the lines it took out and put in, and for a write
/// the whole text.
struct EditEffect<'a> {
    path: String,
    kind: ChangeKind,
    old: Vec<&'a str>,
    new: Vec<&'a str>,
    written: Option<&'a str>,
}

impl<'a> EditEffect<'a> {
    fn new(path: &str, kind: ChangeKind) -> Self {
        Self { path: path.to_owned(), kind, old: Vec::new(), new: Vec::new(), written: None }
    }

    fn replace(&mut self, old: &'a str, new: &'a str) {
        self.old.extend(old.lines());
        self.new.extend(new.lines());
    }
}

/// Lines with how many times each is there, more or less.
type Lines = std::collections::HashMap<String, i64>;

fn count(lines: &mut Lines, of: impl IntoIterator<Item = impl AsRef<str>>, by: i64) {
    for line in of {
        *lines.entry(line.as_ref().trim_end().to_owned()).or_default() += by;
    }
}

/// The lines of one file over a session: how many times each was put in more than taken
/// out (or the other way), and, from the session's first write of it on, the lines it has.
struct LineTally {
    change: FileChange,
    balance: Lines,
    text: Option<Lines>,
}

impl LineTally {
    fn apply(&mut self, effect: &EditEffect<'_>) {
        if effect.kind == ChangeKind::Deleted {
            self.change.kind = ChangeKind::Deleted;
        }
        if let Some(content) = effect.written {
            // A write takes out what the file had since the last one: that write and the
            // edits after it.
            if let Some(before) = self.text.take() {
                for (line, n) in before {
                    *self.balance.entry(line).or_default() -= n;
                }
            }
            count(&mut self.balance, content.lines(), 1);
            let mut text = Lines::new();
            count(&mut text, content.lines(), 1);
            self.text = Some(text);
            return;
        }
        count(&mut self.balance, &effect.old, -1);
        count(&mut self.balance, &effect.new, 1);
        if effect.kind == ChangeKind::Deleted {
            self.text = None;
        } else if let Some(text) = &mut self.text {
            count(text, &effect.old, -1);
            count(text, &effect.new, 1);
        }
    }

    fn finish(mut self) -> FileChange {
        let (added, removed) = self.balance.values().fold((0i64, 0i64), |(a, r), &n| if n > 0 { (a + n, r) } else { (a, r - n) });
        self.change.added = u32::try_from(added).unwrap_or(u32::MAX);
        self.change.removed = u32::try_from(removed).unwrap_or(u32::MAX);
        self.change
    }
}

/// What one edit call did to which files.
fn edit_effects<'a>(name: &str, input: &'a Value) -> Vec<EditEffect<'a>> {
    let lower = name.to_ascii_lowercase();
    if lower == "apply_patch" || lower == "patch" {
        let patch = str_field(input, &["input", "patch", "command"]).unwrap_or_default();
        return patch_effects(patch);
    }
    let Some(path) = str_field(input, &["file_path", "path", "filePath", "notebook_path"]) else {
        return Vec::new();
    };
    match lower.as_str() {
        "write" | "write_file" | "create_file" | "write_to_file" => {
            let mut effect = EditEffect::new(path, ChangeKind::Created);
            effect.written = Some(str_field(input, &["content", "contents"]).unwrap_or_default());
            vec![effect]
        }
        "multiedit" => {
            let mut effect = EditEffect::new(path, ChangeKind::Modified);
            for edit in input.get("edits").and_then(Value::as_array).into_iter().flatten() {
                effect.replace(str_field(edit, &["old_string"]).unwrap_or_default(), str_field(edit, &["new_string"]).unwrap_or_default());
            }
            vec![effect]
        }
        _ => {
            let mut effect = EditEffect::new(path, ChangeKind::Modified);
            effect.replace(
                str_field(input, &["old_string", "oldString", "oldText", "old_str"]).unwrap_or_default(),
                str_field(input, &["new_string", "newString", "newText", "new_str"]).unwrap_or_default(),
            );
            vec![effect]
        }
    }
}

/// The files of a patch in the `*** Begin Patch` format of Codex.
fn patch_effects(patch: &str) -> Vec<EditEffect<'_>> {
    let mut effects: Vec<EditEffect<'_>> = Vec::new();
    for line in patch.lines() {
        let header = [
            ("*** Add File: ", ChangeKind::Created),
            ("*** Update File: ", ChangeKind::Modified),
            ("*** Delete File: ", ChangeKind::Deleted),
        ]
        .into_iter()
        .find_map(|(prefix, kind)| line.strip_prefix(prefix).map(|path| (path, kind)));
        if let Some((path, kind)) = header {
            effects.push(EditEffect::new(path.trim(), kind));
            continue;
        }
        let Some(current) = effects.last_mut() else { continue };
        if let Some(added) = line.strip_prefix('+') {
            current.new.push(added);
        } else if let Some(removed) = line.strip_prefix('-') {
            current.old.push(removed);
        }
    }
    effects
}

fn task_title(name: &str, input: &Value) -> String {
    let text = ["description", "toolSummary", "Description", "TaskSummary", "command", "CommandLine", "cmd", "prompt", "script"]
        .iter()
        .find_map(|field| input.get(*field).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            input.get("command").or_else(|| input.get("CommandLine")).and_then(Value::as_array).map(|parts| {
                parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
            })
        })
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| name.to_owned());
    shorten(text.lines().next().unwrap_or(""), 120)
}

/// The whole command line of a shell call, as the harnesses name it. Antigravity names it
/// `CommandLine`; Claude Code has `command` and Codex a `script`.
fn command_of(input: &Value) -> Option<String> {
    if let Some(text) = str_field(input, &["command", "CommandLine", "cmd", "script"]).map(str::trim).filter(|text| !text.is_empty()) {
        return Some(text.to_owned());
    }
    let parts = input.get("command").or_else(|| input.get("CommandLine"))?.as_array()?;
    Some(parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
}

/// The words of each command in a shell line: a pipeline or a chain (`|`, `;`, `&&`, `||`,
/// a newline) starts a new one, and quotes hold theirs together, with `\"` escaped inside
/// double quotes.
fn command_segments(command: &str) -> Vec<Vec<String>> {
    fn end_word(words: &mut Vec<String>, word: &mut String, started: &mut bool) {
        if *started {
            words.push(std::mem::take(word));
            *started = false;
        }
    }
    fn end_segment(segments: &mut Vec<Vec<String>>, words: &mut Vec<String>, word: &mut String, started: &mut bool) {
        end_word(words, word, started);
        if !words.is_empty() {
            segments.push(std::mem::take(words));
        }
    }
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => match ch {
                '"' => quote = None,
                // A backslash escapes a quote or another backslash here; before anything
                // else it is part of the word, as in a Windows path.
                '\\' => {
                    let next = chars.next_if(|next| matches!(next, '"' | '\\'));
                    word.push(next.unwrap_or('\\'));
                    started = true;
                }
                _ => {
                    word.push(ch);
                    started = true;
                }
            },
            Some(_) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                    started = true;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    let next = chars.next_if(|next| matches!(next, ' ' | '\t' | '"' | '\'' | '\\' | '|' | ';' | '&'));
                    word.push(next.unwrap_or('\\'));
                    started = true;
                }
                '|' | '&' | ';' | '\n' | '\r' => {
                    if chars.peek() == Some(&ch) && matches!(ch, '|' | '&') {
                        chars.next();
                    }
                    end_segment(&mut segments, &mut words, &mut word, &mut started);
                }
                c if c.is_whitespace() => end_word(&mut words, &mut word, &mut started),
                c => {
                    word.push(c);
                    started = true;
                }
            },
        }
    }
    end_segment(&mut segments, &mut words, &mut word, &mut started);
    segments
}

/// Whether a command word runs the `opencode` CLI: the bare name, a path to it, or
/// `opencode.exe`.
fn runs_opencode(word: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name == "opencode" || name.eq_ignore_ascii_case("opencode.exe")
}

/// The `--title` values of every `opencode` command in a shell line: `--title "x"`,
/// `--title 'x'`, `--title=x` and the same without quotes.
fn command_titles(command: &str) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    for segment in command_segments(command) {
        let Some(first) = segment.first() else { continue };
        if !runs_opencode(first) {
            continue;
        }
        let mut words = segment.iter().skip(1);
        while let Some(word) = words.next() {
            let title = match word.strip_prefix("--title=") {
                Some(title) => Some(title),
                None if word == "--title" => words.next().map(String::as_str),
                None => None,
            };
            if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty())
                && !titles.iter().any(|known| known == title)
            {
                titles.push(title.to_owned());
            }
        }
    }
    titles
}

/// How much of a command's output a task keeps, for the detail under its row in the right
/// pane: enough for the preview, not the whole log of a long build.
const TASK_OUTPUT_KEPT: usize = 4096;

fn kept_output(text: &str) -> String {
    if text.len() <= TASK_OUTPUT_KEPT {
        return text.to_owned();
    }
    let mut end = TASK_OUTPUT_KEPT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…", &text[..end])
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_month_starts_on_its_first_utc_day() {
        // 2026-11-23T18:42:00Z and 2024-02-29T00:00:00Z (a leap day).
        assert_eq!(super::month_start_utc_ms(1_795_459_320_000), 1_793_491_200_000);
        assert_eq!(super::format_ms_utc(super::month_start_utc_ms(1_795_459_320_000)), "2026-11-01 00:00 UTC");
        assert_eq!(super::format_ms_utc(super::month_start_utc_ms(1_709_164_800_000)), "2024-02-01 00:00 UTC");
        assert_eq!(super::month_start_utc_ms(1_793_491_200_000), 1_793_491_200_000, "the first moment is its own start");
    }

    #[test]
    fn usage_since_a_day_keeps_the_calls_from_that_day_on() {
        let mut transcript = super::Transcript::default();
        let call = |output| super::Usage { output, ..Default::default() };
        transcript.add_call(Some("claude-haiku-4-5"), call(10), 1_793_400_000_000); // 2026-10-30
        transcript.add_call(Some("claude-haiku-4-5"), call(5), 1_793_500_000_000); // 2026-11-01
        transcript.add_call(Some("claude-opus-4-5"), call(7), 1_793_600_000_000);
        let month = transcript.usage_since(super::month_start_utc_ms(1_795_459_320_000));
        assert_eq!(month.iter().map(|(name, usage)| (name.as_str(), usage.output)).collect::<Vec<_>>(), vec![("claude-haiku-4-5", 5), ("claude-opus-4-5", 7)]);
        assert_eq!(transcript.usage_since(0), transcript.usage_by_model, "all of it is the whole session");
    }

    use super::*;

    #[test]
    fn times_format_as_utc_dates() {
        assert_eq!(format_ms_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_ms_utc(1_795_196_570_000), "2026-11-20 17:42 UTC");
        assert_eq!(format_ms_utc(951_782_400_000), "2000-02-29 00:00 UTC");
    }
    use serde_json::json;

    fn call(name: &str, input: Value, result: Option<&str>) -> Block {
        Block::ToolCall {
            id: format!("id-{name}"),
            name: name.to_owned(),
            kind: ToolKind::classify(name),
            input,
            result: result.map(|text| ToolResult { text: text.to_owned(), is_error: false }),
        }
    }

    fn entry(blocks: Vec<Block>) -> Entry {
        Entry {
            id: "e".into(),
            role: Role::Assistant,
            timestamp_ms: 0,
            blocks,
            model: None,
            usage: None,
            compact_summary: false,
        }
    }

    fn prompt(id: &str) -> Entry {
        Entry { id: id.into(), role: Role::User, blocks: vec![Block::Text { text: "go".into() }], ..entry(Vec::new()) }
    }

    fn tracked(path: &str, backup: Option<&str>) -> SnapshotFile {
        SnapshotFile { path: path.into(), backup: backup.map(str::to_owned) }
    }

    /// A turn's files are those its edits named, with the backup taken when its prompt came
    /// and the one taken when the next came; the last turn's files are as they are now. A
    /// file first changed in the turn has its first backup, by Claude Code's naming.
    #[test]
    fn a_turn_changed_the_files_its_edits_named() {
        let edit = |path: &str| call("Edit", json!({"file_path": path, "old_string": "a", "new_string": "b"}), Some("ok"));
        let failed = Block::ToolCall {
            id: "bad".into(),
            name: "Write".into(),
            kind: ToolKind::Edit,
            input: json!({"file_path": "C:\\p\\c.rs", "content": "x"}),
            result: Some(ToolResult { text: "denied".into(), is_error: true }),
        };
        let transcript = Transcript {
            entries: vec![
                prompt("p1"),
                entry(vec![edit("C:\\p\\a.rs"), edit("C:/P/a.rs"), failed]),
                prompt("p2"),
                entry(vec![edit("C:\\p\\b.rs")]),
                prompt("p3"),
                entry(vec![Block::Text { text: "nothing".into() }]),
                prompt("p4"),
                entry(vec![
                    edit("C:\\p\\a.rs"),
                    edit("C:\\p\\untracked.rs"),
                    call("Write", json!({"file_path": "C:\\p\\made.md", "content": "x"}), Some("File created successfully at: C:\\p\\made.md")),
                ]),
            ],
            file_snapshots: vec![
                FileSnapshot { prompt: "p1".into(), files: vec![tracked("C:\\p\\a.rs", Some("h@v1")), tracked("C:\\p\\c.rs", Some("c@v1"))] },
                FileSnapshot { prompt: "p2".into(), files: vec![tracked("C:\\p\\a.rs", Some("h@v2")), tracked("C:\\p\\b.rs", None)] },
                FileSnapshot { prompt: "p3".into(), files: vec![tracked("C:\\p\\a.rs", Some("h@v2")), tracked("C:\\p\\b.rs", Some("b@v1"))] },
                FileSnapshot { prompt: "p4".into(), files: vec![tracked("C:\\p\\a.rs", Some("h@v2"))] },
            ],
            ..Transcript::default()
        };
        let turns = transcript.turn_files();
        let backup = |name: &str| TurnBefore::Backup(Some(name.into()));
        assert_eq!(turns["p1"], vec![TurnFile { path: "C:\\p\\a.rs".into(), before: backup("h@v1"), after: TurnAfter::Backup(Some("h@v2".into())) }]);
        assert_eq!(turns["p2"], vec![TurnFile { path: "C:\\p\\b.rs".into(), before: TurnBefore::Backup(None), after: TurnAfter::Backup(Some("b@v1".into())) }]);
        assert!(!turns.contains_key("p3"), "a turn without edits changed nothing");
        assert_eq!(
            turns["p4"],
            vec![
                TurnFile { path: "C:\\p\\a.rs".into(), before: backup("h@v2"), after: TurnAfter::Current },
                TurnFile { path: "C:\\p\\untracked.rs".into(), before: TurnBefore::First { named: "C:\\p\\untracked.rs".into(), created: false }, after: TurnAfter::Current },
                TurnFile { path: "C:\\p\\made.md".into(), before: TurnBefore::First { named: "C:\\p\\made.md".into(), created: true }, after: TurnAfter::Current },
            ]
        );
    }


    /// Days, projects and sessions add up what was spent; a call two copies of a session
    /// share counts once, and a day with nothing is there as zero.
    #[test]
    fn spending_adds_up_by_day_project_and_session() {
        let day = 20_400;
        let at = |d: i64| d * DAY_MS + 3_600_000;
        let output = |output| Usage { output, ..Default::default() };
        let mut first = Transcript::default();
        first.add_named_call("m1", Some("claude-haiku-4-5"), output(1_000_000), at(day));
        first.add_named_call("m2", Some("claude-haiku-4-5"), output(1_000_000), at(day + 2));
        let mut copy = Transcript::default();
        copy.add_named_call("m1", Some("claude-haiku-4-5"), output(1_000_000), at(day));
        let mut other = Transcript::default();
        other.add_call(Some("claude-haiku-4-5"), output(2_000_000), at(day + 2));
        let input = |id: &str, project: &str, transcript: &Transcript| SpendInput {
            key: SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: id.into() },
            title: id.into(),
            project: project.into(),
            days: transcript.spent_by_day(at(day - 5)),
        };
        let inputs = [input("a", "/p", &first), input("a2", "/p", &copy), input("b", "/q", &other)];
        let report = spend_report(&inputs, day, day + 2, 0);
        let per_million = pricing::session_cost(&[("claude-haiku-4-5".into(), output(1_000_000))]).0;
        assert!(per_million > 0.0);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert_eq!(report.days.iter().map(|(d, _)| *d).collect::<Vec<_>>(), vec![day, day + 1, day + 2]);
        assert!(close(report.days[0].1, per_million), "the shared call once: {:?}", report.days);
        assert!(close(report.days[1].1, 0.0));
        assert!(close(report.days[2].1, 3.0 * per_million));
        assert!(close(report.total, 4.0 * per_million));
        assert_eq!(report.projects.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), vec!["/p", "/q"]);
        assert!(close(report.projects[0].1, 2.0 * per_million));
        assert_eq!(report.sessions.iter().map(|(_, title, _)| title.as_str()).collect::<Vec<_>>(), vec!["a", "b", "a2"]);
        assert!(report.complete);
        assert_eq!(report.unread, 0);
        let partly = spend_report(&inputs, day, day + 2, 2);
        assert!(partly.complete, "every price is still known");
        assert_eq!(partly.unread, 2);
    }

    #[test]
    fn edits_come_to_what_they_left_per_file() {
        let transcript = Transcript {
            entries: vec![entry(vec![
                // A file the session made: an edit of a line it wrote leaves only lines added.
                call("Write", json!({"file_path": "a.rs", "content": "1\n2\n3"}), Some("ok")),
                call("Edit", json!({"file_path": "a.rs", "old_string": "1", "new_string": "x\ny"}), Some("ok")),
                call("apply_patch", json!({"input": "*** Begin Patch\n*** Update File: b.rs\n-old\n+new\n+more\n*** End Patch"}), Some("ok")),
                // Edited back and forth: the context an edit repeats and a change undone later
                // count nowhere.
                call("Edit", json!({"file_path": "c.rs", "old_string": "fn a() {\n    one();\n}", "new_string": "fn a() {\n    two();\n}"}), Some("ok")),
                call("Edit", json!({"file_path": "c.rs", "old_string": "    two();", "new_string": "    one();"}), Some("ok")),
                call("Edit", json!({"file_path": "c.rs", "old_string": "}", "new_string": "}\nfn b() {}"}), Some("ok")),
                // Written twice: the second write takes the first one's text out.
                call("Write", json!({"file_path": "d.md", "content": "a\nb\nc"}), Some("ok")),
                call("Write", json!({"file_path": "d.md", "content": "a\nb\nd"}), Some("ok")),
                // An edit between two writes whose text the session did not see whole (a
                // file Claude reformatted) still leaves only the last write.
                call("Write", json!({"file_path": "e.md", "content": "1\n2\n3"}), Some("ok")),
                call("Edit", json!({"file_path": "e.md", "old_string": "not there", "new_string": "q"}), Some("ok")),
                call("Write", json!({"file_path": "e.md", "content": "1\n2\n3"}), Some("ok")),
            ])],
            ..Default::default()
        };
        let changes = transcript.changes();
        let lines: Vec<(&str, u32, u32, u32)> = changes.iter().map(|c| (c.path.as_str(), c.added, c.removed, c.edits)).collect();
        assert_eq!(lines, vec![("a.rs", 4, 0, 2), ("b.rs", 2, 1, 1), ("c.rs", 1, 0, 3), ("d.md", 3, 0, 2), ("e.md", 3, 0, 3)]);
        assert_eq!(changes[0].kind, ChangeKind::Created);
    }

    /// Pi's edit tool names its arguments `path`, `oldText` and `newText`: the lines count
    /// like those of Claude's `Edit`.
    #[test]
    fn an_edit_with_pis_argument_names_counts_its_lines() {
        let transcript = Transcript {
            entries: vec![entry(vec![call("edit", json!({"path": "src/a.rs", "oldText": "one\ntwo", "newText": "one\nthree"}), Some("ok"))])],
            ..Default::default()
        };
        let changes = transcript.changes();
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].path.as_str(), changes[0].added, changes[0].removed), ("src/a.rs", 1, 1));
    }

    #[test]
    fn an_unanswered_shell_call_runs_only_in_a_live_session() {
        let transcript = Transcript {
            entries: vec![entry(vec![call("Bash", json!({"command": "cargo test"}), None)])],
            ..Default::default()
        };
        assert_eq!(transcript.tasks(true)[0].status, TaskStatus::Running);
        assert_eq!(transcript.tasks(false)[0].status, TaskStatus::Failed);
        assert_eq!(transcript.tasks(true)[0].title, "cargo test");
    }

    /// Antigravity's `run_command` names its command `CommandLine` and its summary
    /// `toolSummary`: the tasks of the right pane keep both, so a row does not show the
    /// bare tool name.
    #[test]
    fn antigravity_run_command_keeps_its_command_line_and_summary() {
        let input = json!({
            "CommandLine": "cargo test --all",
            "Cwd": "/work/app",
            "toolAction": "Running",
            "toolSummary": "the tests"
        });
        let transcript = Transcript {
            entries: vec![entry(vec![Block::ToolCall {
                id: "c1".into(),
                name: "run_command".into(),
                kind: ToolKind::classify("run_command"),
                input,
                result: Some(ToolResult { text: "ok\n".into(), is_error: false }),
            }])],
            ..Default::default()
        };
        let task = &transcript.tasks(false)[0];
        assert_eq!(task.status, TaskStatus::Done);
        assert_eq!(task.title, "the tests");
        assert_eq!(task.command.as_deref(), Some("cargo test --all"));
        assert_eq!(task.output.as_deref(), Some("ok\n"));
    }

    /// A command without a summary is named by the first line of its command line, while
    /// the whole line stays on the task for the detail of its row.
    #[test]
    fn a_command_without_a_summary_is_named_by_its_first_line() {
        let transcript = Transcript {
            entries: vec![entry(vec![Block::ToolCall {
                id: "c1".into(),
                name: "run_command".into(),
                kind: ToolKind::classify("run_command"),
                input: json!({"CommandLine": "cargo test\ncargo check"}),
                result: None,
            }])],
            ..Default::default()
        };
        let task = &transcript.tasks(true)[0];
        assert_eq!(task.title, "cargo test");
        assert_eq!(task.command.as_deref(), Some("cargo test\ncargo check"));
    }

    /// A long output is cut where it is kept, so the right pane never holds a whole build log.
    #[test]
    fn a_task_keeps_only_the_start_of_a_long_output() {
        let long = "x".repeat(TASK_OUTPUT_KEPT + 10);
        let transcript = Transcript {
            entries: vec![entry(vec![Block::ToolCall {
                id: "c1".into(),
                name: "Bash".into(),
                kind: ToolKind::classify("Bash"),
                input: json!({"command": "cargo test"}),
                result: Some(ToolResult { text: long, is_error: false }),
            }])],
            ..Default::default()
        };
        let output = transcript.tasks(false)[0].output.clone().unwrap();
        assert_eq!(output.len(), TASK_OUTPUT_KEPT + "\n…".len());
        assert!(output.ends_with("\n…"));
    }

    #[test]
    fn keys_survive_the_database() {
        let key = SessionKey {
            env: EnvId::ssh("dev-vm"),
            harness: HarnessKind::OpenCode,
            id: "ses|1".into(),
        };
        assert_eq!(SessionKey::decode(&key.encode()), Some(key));
    }

    fn started_by_command(command: &str) -> Vec<String> {
        Transcript {
            entries: vec![entry(vec![call("Bash", json!({ "command": command }), None)])],
            ..Default::default()
        }
        .started_sessions()
    }

    #[test]
    fn opencode_run_titles_name_the_sessions_it_starts() {
        assert_eq!(started_by_command("opencode run --title \"My task\" --model fast"), ["My task"]);
        assert_eq!(started_by_command("opencode run --title 'Quoted task'"), ["Quoted task"]);
        assert_eq!(started_by_command("C:\\tools\\opencode.exe run --title=Joined"), ["Joined"]);
        assert_eq!(started_by_command("opencode run --title Plain"), ["Plain"]);
        assert_eq!(started_by_command("opencode run --title \"  Padded  \" --quiet"), ["Padded"]);
        assert_eq!(started_by_command("opencode run --title \"say \\\"hi\\\"\""), ["say \"hi\""]);
        assert_eq!(
            started_by_command("cd /w && opencode run --title \"First\" | tee log; opencode run --title 'Second'\n/usr/bin/opencode run --title=\"Third\" || true"),
            ["First", "Second", "Third"]
        );
    }

    #[test]
    fn only_opencode_titles_are_sessions_and_each_is_kept_once() {
        let transcript = Transcript {
            entries: vec![entry(vec![
                call("Bash", json!({ "command": "other-tool --title \"Not a session\"" }), None),
                call("start_session", json!({ "title": "Desktop session" }), None),
                call("Bash", json!({ "command": "opencode run --title \"Same\"" }), None),
                call("Bash", json!({ "command": "opencode run --title=\"Same\"" }), None),
                call("Bash", json!({ "command": "opencode run --title \"   \"" }), None),
            ])],
            ..Default::default()
        };
        assert_eq!(transcript.started_sessions(), ["Desktop session", "Same"]);
    }

    #[test]
    fn titles_fall_back_to_the_first_prompt() {
        let summary = SessionSummary {
            key: SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: "abcdef123".into() },
            title: String::new(),
            first_prompt: Some("\n  fix the build\nplease".into()),
            first_attachment: false,
            cwd: None,
            git_branch: None,
            model: None,
            created_ms: 0,
            updated_ms: 0,
            turn: None,
            parent: None,
            source: SourceStamp::default(),
        };
        assert_eq!(summary.display_title(), "fix the build");
    }
}
