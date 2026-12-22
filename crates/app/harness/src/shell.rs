//! The window: the session tree on the left, the open session in the middle, what the
//! session is and did on the right. Disk and network work runs on background threads;
//! this file only arranges state and draws it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use envs::{Environment, GitInfo, LocalEnvironment, ReadRange, SharedEnv, SshEnvironment};
use library::{
    Folder, FolderId, Grouping, Library, Placement, SearchHit, SortOrder, TreeNode, TreeNodeKind, build_tree,
    flatten_visible,
};
use model::{
    ContextBreakdown, ContextPart, FileChange, HarnessKind, Role, SessionKey, SessionSummary, TaskRun, TaskStatus,
    Transcript, TurnState, Usage,
};
use ui_kit::prelude::*;
use ui_kit::*;

use live::{Permission, StopHandle};

use crate::display::{self, Item, Piece, ToolView};
use crate::extensions::{self, Extension, ExtensionKind};
use crate::highlight;
use crate::i18n::t;
use crate::launch;
use crate::rerank;
use crate::markdown::{Inline, MdBlock, Rich};

mod composer;
mod auto_compact;
mod antigravity;
mod replies;
pub(crate) use composer::picture_of_base64;
mod change_tree;
mod changes_view;
mod cost_view;
mod files_view;
mod find_bar;
mod live_view;
mod memory_view;
mod drop_view;
mod plan_view;
mod quit_view;
mod awake_view;
mod context_menu;
mod selection;
mod settings_view;
mod templates;
mod theme_editor;
mod theme_import;
mod titlebar;
mod term_grid;
mod terminal_view;
mod update_view;

pub use titlebar::window_options;
mod ssh_view;
mod new_session;
mod transfer;
mod harness_view;
mod turn_view;
mod spend_view;
mod mission_view;
mod memory_tunnel;
mod model_picker;
mod welcome_view;
mod worktree_view;

pub const APP_NAME: &str = "Bowyer";

const LEFT_WIDTH: f32 = 300.;
const RIGHT_WIDTH: f32 = 330.;
/// How often the local history is looked at for sessions running elsewhere.
const POLL_SECONDS: u64 = 6;

/// When to try again something that failed: 10 s after the first failure, twice as long
/// after each next one, at most every 5 minutes.
#[derive(Clone, Copy, Debug)]
struct Retry {
    next: std::time::Instant,
    delay: std::time::Duration,
}

impl Retry {
    const FIRST: std::time::Duration = std::time::Duration::from_secs(10);
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(300);

    /// The retry after a failure, `before` being the one of the failure before it.
    fn after(before: Option<&Retry>) -> Retry {
        let delay = before.map_or(Self::FIRST, |before| (before.delay * 2).min(Self::LONGEST));
        Retry { next: std::time::Instant::now() + delay, delay }
    }

    fn due(&self) -> bool {
        std::time::Instant::now() >= self.next
    }
}
/// Session files bigger than this are not read for the search index in the background.
const INDEX_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// The text of one session in the search index: its start and its end.
const INDEX_TEXT_BYTES: usize = 120_000;
/// A session written to in this time is left for later: a running one would be read again
/// on every poll.
const INDEX_QUIET_MS: i64 = 10 * 60_000;
/// The limits a dragged pane keeps to.
const LEFT_RANGE: (f32, f32) = (200., 640.);
const RIGHT_RANGE: (f32, f32) = (240., 720.);
/// The padding of the window around the panes, and the handle between two panes.
const EDGE: f32 = 6.;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Left,
    Right,
}
const TREE_ROW: f32 = 30.;
const TREE_HEAD: f32 = 36.;
const TREE_TAIL_PAD: f32 = 4.;
const TREE_CARD_GAP_TOP: f32 = 5.;
const TREE_CARD_GAP_BOTTOM: f32 = 7.;
/// A search result: the session and the words that matched under it.
const SEARCH_ROW: f32 = 46.;
/// The width of the stripe a folded side pane leaves.
const STRIPE_WIDTH: f32 = 40.;
/// The height of the terminal panel under the conversation, and how far it goes.
const TERMINAL_HEIGHT: f32 = 300.;
const TERMINAL_RANGE: (f32, f32) = (120., 2000.);
pub(crate) const MONO: &str = "JetBrains Mono";

fn hex(color: u32) -> Hsla {
    rgb(color).into()
}

/// Puts the results a model ranked first back in its order, the others after them as the
/// search gave them.
fn keep_ranking(hits: &mut [SearchHit], order: &[SessionKey]) {
    let rank = |hit: &SearchHit| order.iter().position(|key| *key == hit.key).unwrap_or(usize::MAX);
    hits.sort_by_key(rank);
}

fn harness_color(harness: &HarnessKind) -> Hsla {
    match harness {
        HarnessKind::Claude => hex(0xD97757),
        HarnessKind::Codex => hex(0x10A37F),
        HarnessKind::OpenCode => hex(0x6E8BFF),
        HarnessKind::DeepSeek => hex(0x4D6BFE),
        HarnessKind::Pi => hex(0x2BB3C0),
        HarnessKind::Antigravity => hex(0x9B72CB),
        HarnessKind::Other(_) => hex(0x9AA0A6),
    }
}

/// Bowyer's own pixel critter of a harness, in one colour: it stands for the harness in the
/// tree, beside an answer, on a card and where a harness is picked.
fn critter(harness: &HarnessKind, color: Hsla, size: f32) -> Svg {
    let name = match harness {
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::OpenCode => "opencode",
        HarnessKind::DeepSeek => "deepseek",
        HarnessKind::Pi => "pi",
        HarnessKind::Antigravity => "antigravity",
        HarnessKind::Other(_) => "other",
    };
    svg().path(format!("icons/critters/{name}.svg")).size(px(size)).flex_none().text_color(color)
}

fn part_color(part: ContextPart) -> Hsla {
    match part {
        ContextPart::System => hex(0x8B8FA3),
        ContextPart::Memory => hex(0x4FB8A8),
        ContextPart::Prompts => hex(0xF2A65A),
        ContextPart::Answers => hex(0x7BC67E),
        ContextPart::Thinking => hex(0xB38CF2),
        ContextPart::ToolCalls => hex(0x5AB0F2),
        ContextPart::ToolResults => hex(0x3E7CC9),
        ContextPart::Images => hex(0xE36D8F),
        ContextPart::Summary => hex(0xE8D35A),
    }
}

/// A category of Claude Code's own count of its context, in the language of the window.
fn claude_category_label(name: &str) -> String {
    let key = match name {
        "System prompt" => "claude_part.system_prompt",
        "System tools" => "claude_part.system_tools",
        "MCP tools" => "claude_part.mcp_tools",
        "MCP server instructions" => "claude_part.mcp_instructions",
        "Custom agents" => "claude_part.agents",
        "Memory files" => "claude_part.memory",
        "Skills" => "claude_part.skills",
        "Messages" => "claude_part.messages",
        _ => return name.to_owned(),
    };
    t(key).to_owned()
}

/// Colours of Claude's categories, in their order.
fn claude_category_color(name: &str, index: usize) -> Hsla {
    match name {
        "System prompt" => hex(0x8A8F98),
        "System tools" => hex(0x6B7B8C),
        "MCP tools" | "MCP server instructions" => hex(0xA07CD6),
        "Memory files" => part_color(ContextPart::Memory),
        "Messages" => part_color(ContextPart::Prompts),
        "Skills" => hex(0x5FB3A1),
        "Custom agents" => hex(0xD68A5F),
        _ => [hex(0xC9A227), hex(0x5F8FD6), hex(0xD65F7C)][index % 3],
    }
}

fn part_label(part: ContextPart) -> &'static str {
    t(match part {
        ContextPart::System => "part.system",
        ContextPart::Memory => "part.memory",
        ContextPart::Prompts => "part.prompts",
        ContextPart::Answers => "part.answers",
        ContextPart::Thinking => "part.thinking",
        ContextPart::ToolCalls => "part.tool_calls",
        ContextPart::ToolResults => "part.tool_results",
        ContextPart::Images => "part.images",
        ContextPart::Summary => "part.summary",
    })
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// How much older than the turn's start its prompt may look in the history: some harnesses
/// keep whole seconds, and a host's clock may be a little behind the window's.
const PROMPT_CLOCK_SLACK_MS: i64 = 5_000;

/// Where a live turn began in the history read while it runs: the last prompt of the
/// history that is its own, not older than the turn's start. `None` when the history does
/// not show it yet.
fn live_turn_start(items: &[Item], started_ms: i64, prompt: &str) -> Option<usize> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return None;
    }
    items.iter().rposition(|item| {
        item.role == Role::User && item.timestamp_ms >= started_ms - PROMPT_CLOCK_SLACK_MS && item.text.trim() == prompt
    })
}

/// "now", "5m", "3h", "2d", "6w", "4mo".
fn ago(ms: i64) -> String {
    let minutes = (now_ms() - ms).max(0) / 60_000;
    match minutes {
        0 => "now".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 60 * 24 => format!("{}h", m / 60),
        m if m < 60 * 24 * 14 => format!("{}d", m / (60 * 24)),
        m if m < 60 * 24 * 60 => format!("{}w", m / (60 * 24 * 7)),
        m => format!("{}mo", m / (60 * 24 * 30)),
    }
}

/// When a message came, in local time: the hour for today, the date with it before, and
/// the moment to the second for a tooltip. None when the history has no time for it.
fn clock(ms: i64) -> Option<(String, String)> {
    use chrono::TimeZone as _;
    if ms <= 0 {
        return None;
    }
    let at = chrono::Local.timestamp_millis_opt(ms).single()?.naive_local();
    Some(clock_text(at, chrono::Local::now().date_naive()))
}

fn clock_text(at: chrono::NaiveDateTime, today: chrono::NaiveDate) -> (String, String) {
    let short = if at.date() == today { at.format("%H:%M") } else { at.format("%Y-%m-%d %H:%M") };
    (short.to_string(), at.format("%Y-%m-%d %H:%M:%S").to_string())
}

/// The window's name for a session begun with a picture and no text: "Picture" and when it
/// began. `None` for every other session, which its title or first prompt names.
fn picture_title(summary: &model::SessionSummary) -> Option<String> {
    if !summary.first_attachment || !summary.title.trim().is_empty() || summary.first_prompt.is_some() {
        return None;
    }
    use chrono::TimeZone as _;
    let at = (summary.created_ms > 0).then(|| chrono::Local.timestamp_millis_opt(summary.created_ms).single()).flatten();
    Some(match at {
        Some(at) => format!("{} · {}", t("tree.picture"), at.format("%Y-%m-%d %H:%M")),
        None => t("tree.picture").to_owned(),
    })
}

/// Whether `name` is only the window's fallback name of the session: renaming to it keeps
/// the session without a name of its own.
fn is_picture_fallback(summary: Option<&model::SessionSummary>, name: &str) -> bool {
    summary.and_then(picture_title).is_some_and(|fallback| fallback == name)
}

/// The name of a session in the window: its own, its first prompt, or the fallback for a
/// picture alone. Only for the window: the summary keeps no such title.
fn session_title(summary: &model::SessionSummary) -> String {
    picture_title(summary).unwrap_or_else(|| summary.display_title())
}

fn tokens_text(tokens: u64) -> String {
    match tokens {
        t if t >= 1_000_000 => format!("{:.2}M", t as f64 / 1e6),
        t if t >= 10_000 => format!("{}k", t / 1_000),
        t if t >= 1_000 => format!("{:.1}k", t as f64 / 1e3),
        t => t.to_string(),
    }
}

/// One bucket of the token usage of a session: the table and the bar share these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenBucket {
    Input,
    Output,
    CacheRead,
    CacheWrite,
}

impl TokenBucket {
    /// The order of the breakdown table.
    const ALL: [TokenBucket; 4] = [TokenBucket::Input, TokenBucket::Output, TokenBucket::CacheRead, TokenBucket::CacheWrite];
    /// The order of the bar: the cache first, the output last.
    const BAR: [TokenBucket; 4] = [TokenBucket::CacheRead, TokenBucket::Input, TokenBucket::CacheWrite, TokenBucket::Output];

    fn tokens(self, usage: &Usage) -> u64 {
        match self {
            TokenBucket::Input => usage.input,
            TokenBucket::Output => usage.output,
            TokenBucket::CacheRead => usage.cache_read,
            TokenBucket::CacheWrite => usage.cache_write,
        }
    }

    fn label(self) -> &'static str {
        t(match self {
            TokenBucket::Input => "tokens.input",
            TokenBucket::Output => "tokens.output",
            TokenBucket::CacheRead => "tokens.cache_read",
            TokenBucket::CacheWrite => "tokens.cache_write",
        })
    }
}

/// A segment of the tokens bar and a row of its table.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TokenSlice {
    bucket: TokenBucket,
    tokens: u64,
    /// The true share of all tokens, 0..=1.
    share: f32,
    /// The share of the bar, 0..=1. A non-zero bucket keeps at least
    /// [`MIN_TOKEN_SLICE`] of the width, so that a small count stays visible beside a huge one.
    bar: f32,
}

/// The smallest part of the bar a non-zero bucket takes: 2% of its width.
const MIN_TOKEN_SLICE: f32 = 0.02;

/// All tokens a session spent: the prompt it sent and what came back.
fn token_total(usage: &Usage) -> u64 {
    usage.input.saturating_add(usage.output).saturating_add(usage.cache_read).saturating_add(usage.cache_write)
}

/// The shares of the four buckets, in the order of the breakdown table. Every non-zero
/// bucket gets `MIN_TOKEN_SLICE` of the bar, and the rest is split by the true counts, so
/// the segments always fill the bar exactly.
fn token_slices(usage: &Usage) -> [TokenSlice; 4] {
    let total = token_total(usage);
    let nonzero = TokenBucket::ALL.iter().filter(|bucket| bucket.tokens(usage) > 0).count() as f32;
    let reserved = MIN_TOKEN_SLICE * nonzero;
    let rest = 1.0 - reserved;
    TokenBucket::ALL.map(|bucket| {
        let tokens = bucket.tokens(usage);
        if total == 0 || tokens == 0 {
            return TokenSlice { bucket, tokens, share: 0.0, bar: 0.0 };
        }
        let share = (tokens as f64 / total as f64) as f32;
        TokenSlice { bucket, tokens, share, bar: MIN_TOKEN_SLICE + rest * share }
    })
}

/// The share of the prompt that came from the cache, in whole percent. `None` when there
/// is no prompt yet or nothing was read from the cache.
fn cache_hit_percent(usage: &Usage) -> Option<u8> {
    let prompt = usage.input.saturating_add(usage.cache_read).saturating_add(usage.cache_write);
    if prompt == 0 || usage.cache_read == 0 {
        return None;
    }
    let percent = (usage.cache_read as f64 * 100.0 / prompt as f64).round().clamp(0.0, 100.0);
    Some(percent as u8)
}

/// The percentage of a row, short enough for a fixed column: whole percent from 10% up,
/// a tenth below that, and `<0.1%` for a sliver that rounding would hide.
fn share_text(share: f32) -> String {
    let percent = share * 100.0;
    if percent <= 0.0 {
        "0%".to_owned()
    } else if percent < 0.05 {
        "<0.1%".to_owned()
    } else if percent < 9.95 {
        format!("{percent:.1}%")
    } else if percent < 99.95 {
        format!("{percent:.0}%")
    } else {
        "100%".to_owned()
    }
}

/// The colour of a bucket in the bar and in the table: the cache in the green of a saving,
/// the input in the blue of information, the write in the amber of a cost, and the output
/// in a calm violet that stays apart from the three.
fn token_color(bucket: TokenBucket, theme: &Theme) -> Hsla {
    match bucket {
        TokenBucket::CacheRead => theme.success,
        TokenBucket::Input => theme.info,
        TokenBucket::CacheWrite => theme.warning_mark,
        TokenBucket::Output => theme.number,
    }
}

/// A row of the flattened tree or of the search results.
#[derive(Clone)]
struct Row {
    depth: usize,
    kind: TreeNodeKind,
    label: SharedString,
    detail: Option<SharedString>,
    collapsed: bool,
    expandable: bool,
    pinned: bool,
    count: usize,
    updated_ms: i64,
    turn: Option<model::TurnState>,
    /// Where the + of a project row starts a new session.
    start: Option<library::SessionStart>,
    /// Short name of the session's project folder, shown when sessions from different projects
    /// share a custom group card.
    project: Option<SharedString>,
    /// The environment and harness of a harness group: its version and updates.
    harness: Option<(model::EnvId, HarnessKind)>,
    /// Inside the card of a group of the tree's first level (an environment, the pinned
    /// sessions, or a user-named group): whether the row opens it and whether it closes it.
    block: Option<Block>,
    /// The group of recent sessions or one of its rows: a copy of a session that is in its
    /// place in the tree too, so nothing is dropped there.
    recent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Block {
    head: bool,
    tail: bool,
    /// The card is one environment: its rows need not name the host.
    by_env: bool,
    /// User-defined named group of sessions across harnesses and projects.
    custom: bool,
}

/// Puts the rows under each group or custom folder of the first level into a card of their own,
/// so the machines, harnesses and user groups stand apart.
fn mark_blocks(rows: &mut [Row]) {
    let (mut open, mut by_env, mut custom) = (false, false, false);
    for ix in 0..rows.len() {
        let top = rows[ix].depth == 0;
        if top {
            open = matches!(rows[ix].kind, TreeNodeKind::Group(_) | TreeNodeKind::Folder(_));
            by_env = matches!(&rows[ix].kind, TreeNodeKind::Group(id) if id == model::EnvId::LOCAL || id.starts_with("ssh:"));
            custom = matches!(rows[ix].kind, TreeNodeKind::Folder(_));
        }
        let tail = rows.get(ix + 1).is_none_or(|next| next.depth == 0);
        rows[ix].block = open.then_some(Block { head: top, tail, by_env, custom });
    }
}

/// What a session is doing now, by where its last turn stands and when it last wrote.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowStatus {
    Working,
    /// A tool call waits: a long command, or a permission prompt in a terminal.
    Waiting,
    /// The model answered a short while ago: the user's move.
    YourTurn,
}

fn row_status(turn: Option<model::TurnState>, updated_ms: i64, now: i64) -> Option<RowStatus> {
    let age = now - updated_ms;
    match turn? {
        model::TurnState::Working if age < 90_000 => Some(RowStatus::Working),
        model::TurnState::ToolPending if age < 20_000 => Some(RowStatus::Working),
        model::TurnState::ToolPending if age < 2 * 3_600_000 => Some(RowStatus::Waiting),
        model::TurnState::Idle if age < 20 * 60_000 => Some(RowStatus::YourTurn),
        _ => None,
    }
}

/// Whether a watched session that changed status now waits for the user with an answer
/// they have not seen: it was tracked before, it stopped working, and it is not the session
/// on screen. The first look at a session marks nothing, so a start marks nothing.
fn unread_after(previous: Option<Option<RowStatus>>, status: Option<RowStatus>, open: bool) -> bool {
    let Some(previous) = previous else { return false };
    !open && previous != status && matches!(status, Some(RowStatus::Waiting | RowStatus::YourTurn))
}

/// Records an answer that finished while another session was on screen. The session on
/// screen is read as it answers.
fn mark_unread(unread: &mut HashSet<SessionKey>, key: &SessionKey, open: Option<&SessionKey>) {
    if open != Some(key) {
        unread.insert(key.clone());
    }
}

/// The user opened `key`: its answer is read.
fn mark_read(unread: &mut HashSet<SessionKey>, key: &SessionKey) {
    unread.remove(key);
}

/// The key of the window's word for a group the library names itself: the pinned and the
/// recent sessions, this computer, and a project without a folder.
fn group_label_key(node: &TreeNode) -> Option<&'static str> {
    match &node.kind {
        TreeNodeKind::Group(id) if id == library::PINNED_GROUP => Some("group.pinned"),
        TreeNodeKind::Group(id) if id == library::RECENT_GROUP => Some("group.recent"),
        TreeNodeKind::Group(id) if id == model::EnvId::LOCAL => Some("group.local"),
        // A project has its folder as detail: one named "No folder" keeps its name.
        TreeNodeKind::Group(_) if node.label == library::NO_FOLDER && node.detail.is_none() => Some("spend.no_folder"),
        _ => None,
    }
}

#[derive(Clone)]
enum DragItem {
    Session(SessionKey, SharedString),
    Folder(FolderId, SharedString),
}

struct Ghost(SharedString);

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<Theme>();
        div()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(8.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.accent)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.))
            .text_color(theme.text)
            .child(self.0.clone())
    }
}

#[derive(Clone, PartialEq)]
enum RenameTarget {
    Folder(FolderId),
    Session(SessionKey),
}

/// The sessions the user opened, in the order they opened them, and the ones visited most
/// recently: Alt+Left and Alt+Right walk the first list, Ctrl+Tab toggles the second.
#[derive(Default)]
struct SessionHistory {
    /// The places visited, oldest first, with `cursor` at the one shown.
    entries: Vec<SessionKey>,
    cursor: usize,
    /// The sessions visited most recently, the latest first, for Ctrl+Tab.
    recent: Vec<SessionKey>,
}

/// How many sessions the history keeps.
const SESSION_HISTORY: usize = 50;

impl SessionHistory {
    /// Records opening `key` normally: the places after the shown one are given up, and a
    /// session opened twice in a row is one visit.
    fn visit(&mut self, key: SessionKey) {
        self.remember(&key);
        self.entries.truncate(self.cursor + 1);
        if self.entries.get(self.cursor) != Some(&key) {
            self.entries.push(key);
            if self.entries.len() > SESSION_HISTORY {
                let extra = self.entries.len() - SESSION_HISTORY;
                self.entries.drain(..extra);
            }
        }
        self.cursor = self.entries.len().saturating_sub(1);
    }

    /// Puts `key` at the front of the recent list.
    fn remember(&mut self, key: &SessionKey) {
        self.recent.retain(|seen| seen != key);
        self.recent.insert(0, key.clone());
        self.recent.truncate(SESSION_HISTORY);
    }

    /// Steps back to the session visited before the shown one.
    fn go_back(&mut self) -> Option<SessionKey> {
        if self.cursor == 0 {
            return None;
        }
        self.cursor -= 1;
        let key = self.entries[self.cursor].clone();
        self.remember(&key);
        Some(key)
    }

    /// Steps forward to the session left after going back.
    fn go_forward(&mut self) -> Option<SessionKey> {
        let key = self.entries.get(self.cursor + 1).cloned()?;
        self.cursor += 1;
        self.remember(&key);
        Some(key)
    }

    /// The session visited most recently that is not `current`, for Ctrl+Tab: pressing it
    /// twice toggles between the two latest sessions.
    fn previous(&self, current: Option<&SessionKey>) -> Option<SessionKey> {
        self.recent.iter().find(|key| current != Some(*key)).cloned()
    }
}

/// The prompt to jump to from where the conversation is scrolled: the one before (`step`
/// below zero) or after it, in a list of prompt places in order.
fn step_prompt_index(prompts: &[usize], current_top: usize, step: isize) -> Option<usize> {
    match step.signum() {
        -1 => prompts.iter().rev().copied().find(|ix| *ix < current_top),
        1 => prompts.iter().copied().find(|ix| *ix > current_top),
        _ => None,
    }
}

/// A session loaded for the centre and right panes.
struct OpenSession {
    summary: SessionSummary,
    /// Only what the panes show: the transcript itself is dropped after loading.
    model: Option<String>,
    usage: model::Usage,
    cost_usd: Option<f64>,
    items: Arc<Vec<Item>>,
    list: ListState,
    breakdown: ContextBreakdown,
    changes: Vec<FileChange>,
    tasks: Vec<TaskRun>,
    /// The files each prompt's turn changed, from Claude Code's file history.
    turns: Arc<std::collections::HashMap<String, Vec<model::TurnFile>>>,
    git: Option<GitInfo>,
    /// When the last model call answered, for the state of the prompt cache.
    last_call_ms: Option<i64>,
    /// When the last model call went out, and what it read: the cache kept while away.
    last_request_ms: Option<i64>,
    last_usage: Option<model::Usage>,
    /// Tokens per price bucket, for the cost.
    usage_by_model: Vec<(String, model::Usage)>,
    /// A Claude session that grew while open keeps its reader, so the next growth reads
    /// only the new lines. Sessions that never grow do not pay for keeping it.
    follower: Arc<Mutex<Option<history::ClaudeFollower>>>,
    /// The bytes of the file the panes show, so a slower read cannot undo a newer one.
    shown_offset: u64,
    /// Tokens of the memory files the harness loads, read once when the session opens.
    memory_tokens: u64,
    /// The context as Claude Code counts it, asked for by the user, with the bytes of the
    /// file it was asked at: once the session grows it is out of date and not shown.
    exact: Option<(u64, model::ClaudeContext)>,
    exact_busy: bool,
    /// The turn started from this view, before the harness names a new session.
    run: Option<u64>,
    /// The last prompt, when the model never answered it.
    failed: Option<model::FailedTurn>,
}

/// A prompt waiting for the end of a turn, and the files sent with it.
struct Queued {
    text: String,
    attached: Vec<composer::Attached>,
}

/// A turn the window runs. Each belongs to its session: several sessions can run at once,
/// and the composer and the conversation show the one of the open session.
struct LiveRun {
    /// Names the run for its events and for the draft session it was started from.
    id: u64,
    /// The session the turn runs in; the id is empty until the harness names a new one.
    key: SessionKey,
    /// How many items of the history the conversation had when the turn began: the
    /// history read while the turn runs already has part of it. `usize::MAX` when unknown.
    base_items: usize,
    /// What the turn was started with, kept for the session once the harness names it.
    model: Option<String>,
    effort: Option<String>,
    /// The turn as it was asked for: a prompt sent while it runs goes the same way.
    spec: live::TurnSpec,
    /// Prompts sent while the turn runs, with their files: they go as the next turn of the
    /// session when this one ends well, and back into the composer when it fails or is
    /// stopped.
    queued: Vec<Queued>,
    stop: StopHandle,
    items: Arc<Vec<Item>>,
    turn: Option<Transcript>,
    started: std::time::Instant,
    /// The wall-clock time the turn began: its prompt in a history read meanwhile is not
    /// older than this.
    started_ms: i64,
    /// Questions of the harness before it acts, waiting for the user's answer.
    asks: Vec<live::PermissionAsk>,
    /// Commands being stopped one by one, by tool call.
    stopping: Vec<String>,
    /// Choices picked so far in questions with several answers, by tool call: per question,
    /// the picked choices.
    picks: std::collections::HashMap<String, Vec<Vec<usize>>>,
    /// Answers of the user's own to questions of the harness, by tool call: per question.
    texts: std::collections::HashMap<String, Vec<TextField>>,
    /// The answer field being typed in: tool call and question.
    typing: Option<(String, usize)>,
    answer_focus: FocusHandle,
    finished: bool,
    /// The user pressed Stop: the turn ends quietly, whatever its process says.
    stopped: bool,
    /// The harness answered and runs on only for what it left in the background (a command,
    /// an agent, a wakeup): the user's move, though its process lives.
    resting: bool,
    /// What the harness runs in the background, and since when the window knows of each.
    background: Vec<(live::BackgroundTask, std::time::Instant)>,
    /// Prompts sent into the running harness that it has not taken yet: they go as the
    /// next turn, like queued ones, if the turn ends first.
    said: Vec<Queued>,
    /// A prompt is on its way into the running harness (its files going up, a round trip
    /// to the host): the next one waits for it.
    saying: bool,
    error: Option<String>,
    stderr: String,
    /// The harness could not reach its model and tries again, since when it said so.
    retry: Option<(live::ApiRetry, std::time::Instant)>,
    /// When the harness last said anything: a turn that runs and says nothing for long
    /// shows that it is quiet.
    heard_at: std::time::Instant,
    /// How often the history was read after the turn ended without its answer yet.
    history_waits: u8,
}

/// How often a finished turn's history is read again while the harness has not written the
/// answer yet, a second apart, before the history is shown as it is.
const HISTORY_WAITS: u8 = 5;

/// The beginning of the last text the model wrote in a transcript, to find it again in the
/// history: what the window showed live and the harness keeps may differ in their spaces.
fn answer_mark(transcript: &Transcript) -> Option<String> {
    let entry = transcript.entries.iter().rev().find(|entry| entry.role == model::Role::Assistant)?;
    let text = entry.blocks.iter().rev().find_map(|block| match block {
        model::Block::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    })?;
    let words: Vec<&str> = text.split_whitespace().take(12).collect();
    Some(words.join(" "))
}

/// Whether the last answers of a history hold the text marked by [`answer_mark`].
fn holds_answer(transcript: &Transcript, mark: &str) -> bool {
    transcript.entries.iter().rev().filter(|entry| entry.role == model::Role::Assistant).take(4).any(|entry| {
        entry.blocks.iter().any(|block| match block {
            model::Block::Text { text } => text.split_whitespace().collect::<Vec<_>>().join(" ").contains(mark),
            _ => false,
        })
    })
}

/// How long a running turn may say nothing before the window says it is quiet.
const QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

impl LiveRun {
    /// How long the harness has said nothing while its turn runs and waits for nobody: not
    /// while it rests between background work, asks the user, or tries its model again.
    fn quiet_for(&self) -> Option<std::time::Duration> {
        let quiet = self.heard_at.elapsed();
        (!self.finished && !self.resting && self.asks.is_empty() && self.retry.is_none() && quiet >= QUIET_AFTER).then_some(quiet)
    }

    /// Whether the turn runs and could turn quiet: the window looks again every second.
    fn running_quietly_soon(&self) -> bool {
        !self.finished && !self.resting && self.asks.is_empty()
    }
}

/// `45 s`, `2 min 05 s`: how long something has lasted, for a line of the window.
fn lasted(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 { format!("{seconds} s") } else { format!("{} min {:02} s", seconds / 60, seconds % 60) }
}

/// Models a turn can ask for, per harness; `None` is the harness default.
fn model_presets(harness: &HarnessKind) -> &'static [Option<&'static str>] {
    match harness {
        HarnessKind::Claude => &[None, Some("haiku"), Some("sonnet"), Some("opus"), Some("fable")],
        HarnessKind::OpenCode => &[None, Some("opencode-go/deepseek-v4.1-flash"), Some("opencode-go/deepseek-v4-pro")],
        _ => &[None],
    }
}

/// The efforts a harness takes for a turn, the harness default first; none for a harness
/// whose effort Bowyer cannot set (OpenCode over ACP, DeepSeek Harness).
fn effort_presets(harness: &HarnessKind) -> &'static [Option<&'static str>] {
    match harness {
        HarnessKind::Claude => &[None, Some("low"), Some("medium"), Some("high"), Some("xhigh"), Some("max")],
        HarnessKind::Codex => &[None, Some("minimal"), Some("low"), Some("medium"), Some("high"), Some("xhigh"), Some("max")],
        // Pi's thinking levels (`--thinking`), clamped by Pi to what the model can.
        HarnessKind::Pi => &[None, Some("off"), Some("minimal"), Some("low"), Some("medium"), Some("high"), Some("xhigh"), Some("max")],
        _ => &[],
    }
}

/// The list of a conversation. It follows its end while the reader is there: new text
/// scrolls it, and a scroll up leaves the end until the reader comes back to it.
fn conversation_list(items: usize) -> ListState {
    let list = ListState::new(items, ListAlignment::Top, px(1200.)).with_uniform_item_height(ROW_HEIGHT_GUESS);
    list.set_follow_mode(FollowMode::Tail);
    list
}

/// The height a row of a conversation is taken to have until it is drawn: GPUI counts a
/// row it has not measured as empty, and the scrollbar of a long session would lie.
const ROW_HEIGHT_GUESS: Pixels = px(120.);

/// Replaces rows of a conversation where the reader may be. GPUI moves a place inside
/// the replaced rows to the first of them; a reader who is not at the end keeps theirs.
///
/// GPUI counts a new row as empty until it is drawn: in a long session the scrollbar then
/// shrank with every read of a growing file and grew back once the row was drawn, and rows
/// never drawn stayed empty. New rows take the guess instead; rows already drawn keep the
/// height they were drawn at (and are measured again when next drawn).
fn splice_in_place(list: &ListState, range: std::ops::Range<usize>, count: usize) {
    let top = list.logical_scroll_top();
    list.splice(range, count);
    let _ = list.clone().with_uniform_item_height(ROW_HEIGHT_GUESS);
    if !list.is_following_tail() {
        list.scroll_to(top);
    }
}

/// The rows to replace when a conversation of `old` rows becomes one of `new`: the last old
/// row (it may have grown) and everything after it. Rows before it are the same.
fn changed_tail(old: usize, new: usize) -> (std::ops::Range<usize>, usize) {
    let start = old.min(new).saturating_sub(1);
    (start..old, new - start)
}

/// Whether the window can go on with this very session: its harness runs turns here, and
/// the harness can reach it. `agy` does not see the conversations of the Antigravity IDE.
fn can_continue(summary: &SessionSummary) -> bool {
    can_run_live(&summary.key.harness) && !ide_only(summary)
}

/// A conversation of the Antigravity IDE, which only the IDE goes on with.
fn ide_only(summary: &SessionSummary) -> bool {
    summary.key.harness == HarnessKind::Antigravity && summary.source.path.replace('\\', "/").contains("/antigravity-ide/")
}

fn can_run_live(harness: &HarnessKind) -> bool {
    matches!(
        harness,
        HarnessKind::Claude | HarnessKind::Codex | HarnessKind::OpenCode | HarnessKind::DeepSeek | HarnessKind::Pi | HarnessKind::Antigravity
    )
}

struct Loaded {
    transcript: Transcript,
    /// How far the reader of a Claude Code session got.
    offset: u64,
    memory_tokens: u64,
    items: Vec<Item>,
    breakdown: ContextBreakdown,
    changes: Vec<FileChange>,
    tasks: Vec<TaskRun>,
    turns: std::collections::HashMap<String, Vec<model::TurnFile>>,
    /// What goes into the search index once the session shows.
    search_text: String,
    started: Vec<String>,
}

/// Claude Code sessions opened lately keep their reader, so going back to one reads only
/// what was written since: a big session is parsed once, not at every switch.
const KEPT_READERS: usize = 4;
/// The readers kept, by the size of their files: their transcripts stay in memory.
const KEPT_READER_BYTES: u64 = 1_200_000_000;

type Reader = Arc<Mutex<Option<history::ClaudeFollower>>>;

/// A skill switch that has to change the project's shared `.claude/settings.json`, waiting
/// for the user's answer first.
struct SkillAsk {
    extension: Extension,
    /// The state the switch is going to: on is true.
    enabled: bool,
    /// Claude Code's config folder on this computer.
    claude: String,
    cwd: Option<String>,
}

pub struct Shell {
    library: Arc<Mutex<Library>>,
    envs: Vec<SharedEnv>,
    cache_dir: PathBuf,
    catalog: ThemeCatalog,

    summaries: Vec<SessionSummary>,
    /// Sessions that started others in separate sessions, with the titles they gave them.
    started: Vec<(SessionKey, String)>,
    folders: Vec<Folder>,
    placements: HashMap<SessionKey, Placement>,
    collapsed: HashSet<String>,
    /// Lists the user asked to see whole (collapse ids), for this run of the window.
    show_all: HashSet<String>,
    /// Folders of the changed files the user opened; the others show one line each.
    opened_change_folders: HashSet<String>,
    /// The settings page shown over the panes, if any.
    settings: Option<settings_view::SettingsPage>,
    settings_scroll: ScrollHandle,
    settings_dir: PathBuf,
    /// The prompts the composer offers after `/`, from the library.
    templates: Vec<templates::PromptTemplate>,
    /// The form of the Prompts page of the settings, and which of its fields has the keys.
    template_form: settings_view::TemplateForm,
    template_focus: FocusHandle,
    /// The shells of this computer, found when the terminal settings first open.
    shells: Option<Vec<terminal::Shell>>,
    updates: update_view::UpdateState,
    sort: SortOrder,
    grouping: Grouping,
    /// How many sessions the group of recent ones shows under the pinned ones; 0 hides it.
    recent_count: usize,
    /// The prompt caches of sessions kept while the user is away.
    keep: auto_compact::Keep,
    rows: Vec<Row>,
    tree_scroll: ListState,
    scanning: usize,
    /// Scans that failed, by environment and harness: the error and when to try again. A
    /// host that dropped comes back by itself, and its error goes once a scan answers.
    scan_failures: HashMap<(model::EnvId, HarnessKind), (String, Retry)>,
    /// Scans running now, so a retry never runs next to one.
    scans_running: HashSet<(model::EnvId, HarnessKind)>,

    search: TextField,
    search_focus: FocusHandle,
    search_db_path: Option<PathBuf>,
    hits: Option<Vec<SearchHit>>,
    /// The order a model ranked the results of a query in: the same query searched again
    /// (after a scan, say) keeps it.
    ranked: Option<(String, Vec<SessionKey>)>,
    /// The number of the latest search: an older one that finishes later is dropped.
    search_seq: u64,
    /// Cancels the in-flight FTS5 query when newer keystrokes arrive.
    search_cancel: Option<library::SearchCancel>,
    /// True while a typed query is waiting on debounce or running in the background.
    search_pending: bool,
    /// The bar that finds text in the open conversation, Ctrl+F.
    find_bar: find_bar::FindBar,

    renaming: Option<(RenameTarget, TextField)>,
    rename_focus: FocusHandle,
    rename_scroll: ScrollHandle,
    context_group_focus: FocusHandle,
    /// The dialog of a new session, when open.
    new_session: Option<new_session::NewSession>,
    /// The dialog for transferring a session to another harness or model, when open.
    transfer: Option<transfer::TransferDialog>,

    selected: Option<SessionKey>,
    /// The sessions opened in order, for Alt+Left, Alt+Right and Ctrl+Tab.
    history: SessionHistory,
    open: Option<OpenSession>,
    loading: bool,
    load_generation: u64,
    /// The readers of the Claude Code sessions opened lately, the latest last.
    readers: Vec<(SessionKey, u64, Reader)>,
    load_error: Option<String>,
    /// The whole message of the load error is shown under its reason.
    error_details: bool,
    /// The environment whose failed scan is open under the tree, with its whole message.
    failure_open: Option<String>,
    /// The session that failed to load and when to load it again.
    load_retry: Option<(SessionKey, Retry)>,
    open_runs: HashSet<(usize, usize)>,
    open_calls: HashSet<(usize, usize, usize)>,
    open_thinking: HashSet<(usize, usize)>,
    /// Command opened in the modal overlay from the right pane (or live turn tasks).
    command_modal: Option<CommandModal>,
    /// Compaction summaries the reader unfolded; the rest show only their title.
    open_summaries: HashSet<usize>,
    show_tools: bool,
    info_scroll: ScrollHandle,

    composer: TextField,
    composer_focus: FocusHandle,
    /// The scroll of the composer's text, taller than the field when long.
    composer_scroll: ScrollHandle,
    /// A drag of the mouse selects in the composer: by letters, or by whole words or lines
    /// after a double or triple click, keeping the one it took first.
    composer_selecting: Option<(SelectUnit, std::ops::Range<usize>)>,
    ssh_hosts: Vec<SshEnvironment>,
    ssh_form: Option<ssh_view::SshForm>,
    ssh_focus: FocusHandle,
    /// The commit message field of the Changes tab.
    commit_focus: FocusHandle,
    attachments: Vec<composer::Attached>,
    completion: Option<composer::Completion>,
    /// The text before the caret when Escape closed the suggestions, so they stay closed.
    completion_dismissed: Option<String>,
    folder_index: composer::FolderIndex,
    /// A picture shown over the window, with its size.
    viewer: Option<(Arc<Image>, u32, u32)>,
    /// Attachments are being copied to the host of the session.
    uploading: bool,
    /// When the next repaint for a moving timer is due, so a render schedules one, not one more.
    repaint_at: std::cell::Cell<Option<std::time::Instant>>,
    /// How the composer's text was laid out when last drawn: Up and Down go by its lines.
    composer_layout: std::cell::RefCell<Option<TextLayout>>,
    left_width: f32,
    right_width: f32,
    /// Side panes the user hid: the conversation takes their room.
    left_hidden: bool,
    right_hidden: bool,
    /// The pane whose edge is being dragged.
    resizing: Option<Side>,
    /// A look at the local history for changes is under way.
    polling: bool,
    /// A look at the file of the open remote session is under way.
    polling_remote: bool,
    /// The IDE that has the open session's folder open, by that folder: Claude Code on
    /// this computer started from the window connects to it. Looked for at each poll.
    ide: Option<(String, live::IdeLink)>,
    looking_for_ide: bool,
    /// The text of local sessions is being read into the search index.
    indexing: bool,
    /// The menu of a tree row, open after a right click.
    context_menu: Option<context_menu::ContextMenu>,
    /// Text selected in an answer, with its bubble.
    selection: Option<selection::TextSelection>,
    /// A file an answer names, right-clicked: its path on this computer and where the menu opens.
    path_menu: Option<(std::path::PathBuf, Point<Pixels>)>,
    /// The menu of the project badge in the conversation header.
    project_menu: bool,
    /// When a press outside closed the project menu, so the click on the badge that follows
    /// (the press arrives first) does not open it again at once.
    project_menu_closed_at: Option<std::time::Instant>,
    /// The blocks of text drawn in the last frame, for a selection whose end is over none.
    drawn_text: selection::DrawnText,
    /// Where the pointer is while a selection is dragged at the edge of the conversation.
    autoscroll: Option<Point<Pixels>>,
    autoscrolling: bool,
    /// The search results are being ranked by Haiku.
    reranking: bool,
    /// Who orders the search results: Haiku or a local model, remembered.
    ranker: rerank::Ranker,
    /// The menu of rankers under the search: `Some(None)` while the local servers are asked.
    ranker_menu: Option<Option<Vec<rerank::LocalModel>>>,
    /// Ticks of the poll, to look at a remote session every other one.
    poll_ticks: u64,
    /// What the poll of pinned remote sessions learnt since the last scan of their host.
    remote_watch: HashMap<SessionKey, WatchedRemote>,
    polling_pinned: bool,
    /// Remote session files a poll found and asked a scan for.
    remote_unknown: std::collections::HashSet<String>,
    /// When Codex, dsh and OpenCode last wrote on each host, as the poll saw it.
    remote_written: HashMap<(model::EnvId, String), i64>,
    /// The code block copied last, for its "Copied" mark.
    copied: Option<(usize, std::time::Instant)>,
    /// The command copied last, for its "Copied" mark.
    copied_command: Option<(String, std::time::Instant)>,
    /// The last status of each watched session (pinned or open), to see it change.
    statuses: HashMap<SessionKey, Option<RowStatus>>,
    statuses_seeded: bool,
    /// Sessions that finished an answer while another one was on screen.
    unread: HashSet<SessionKey>,
    /// The terminals of the window, as tabs of the panel under the conversation.
    terminals: Vec<Entity<terminal_view::TermView>>,
    /// The tab each session's panel shows, and the sessions whose panel is open: switching
    /// sessions switches the terminals with them.
    active_terminal: HashMap<Option<SessionKey>, EntityId>,
    /// The height of the terminal panel, kept between runs.
    terminal_height: f32,
    /// The edge between the conversation and the terminal panel is being dragged.
    resizing_terminal: bool,
    terminal_shown: HashSet<Option<SessionKey>>,
    /// The list of shells under the ▾ of the terminal panel, and where its button is.
    terminal_menu: bool,
    terminal_anchor: MenuAnchor,
    /// The sections of the right pane folded to their titles, by id, kept between runs.
    folded: HashSet<&'static str>,
    /// How many of the open session's commands and agents the right pane lists, newest first;
    /// another session starts again from `TASKS_SHOWN`.
    tasks_shown: Option<(SessionKey, usize)>,
    /// The same for its agents.
    agents_shown: Option<(SessionKey, usize)>,
    /// The plan of each account the open sessions used, and an API account's month.
    plans: HashMap<(model::EnvId, HarnessKind), plan_view::PlanState>,
    months: HashMap<(model::EnvId, HarnessKind), plan_view::MonthState>,
    month_cache: plan_view::MonthCache,
    /// The question before quitting while turns or terminals run.
    quit_ask: Option<quit_view::QuitAsk>,
    /// The next message of this session starts a new one from the line `at`, before the
    /// prompt shown at item `cut`.
    branch: Option<(SessionKey, String, usize)>,
    /// The computer kept from sleeping while agents work.
    awake: crate::awake::Awake,
    /// A watched session wants its user (no key: the open one): on the next draw the
    /// window flashes and the system shows a notification, if the window is not in front.
    attention: Option<(Option<SessionKey>, Call)>,
    right_tab: files_view::RightTab,
    files: files_view::FilesState,
    /// A file shown in the centre in place of the conversation.
    preview: Option<files_view::Preview>,
    changes: changes_view::ChangesState,
    /// The git diff of a file shown in the centre.
    diff_view: Option<changes_view::DiffView>,
    /// A commit of the history opened in the centre.
    commit_view: Option<changes_view::CommitView>,
    /// The files a turn changed, opened from its prompt.
    turn_view: Option<turn_view::TurnView>,
    /// What an account spent over the last weeks, opened from the plan.
    spend_view: Option<spend_view::SpendView>,
    spend_cache: spend_view::SpendCache,
    /// Turns the window runs, of any session; finished ones stay until their session is
    /// read again.
    runs: Vec<LiveRun>,
    /// Mission control, while it is open: every agent at work in one grid.
    mission: Option<mission_view::Mission>,
    /// Counts the openings of mission control, so the ticker of a closed one stops.
    mission_generation: u64,
    /// The order of mission control's cards when it was last open: it opens again the same way.
    mission_order: Vec<mission_view::CardId>,
    /// The harnesses' versions in each environment and the newest releases.
    harness_versions: harness_view::HarnessVersions,
    /// The memory server over HTTP and the tunnels that bring it to SSH hosts.
    memory_link: memory_tunnel::MemoryLink,
    next_run: u64,
    /// The text typed in the composer of each session the user left, waiting for their
    /// return. A session still open keeps its text in the composer, not here.
    composer_drafts: composer::ComposerDrafts,
    /// The files attached to the composer of each session the user left.
    draft_attachments: HashMap<SessionKey, Vec<composer::Attached>>,
    /// The prompts sent from the composer, walked by Up and Down.
    prompt_history: composer::PromptHistory,
    permission: Permission,
    /// The list of the composer that is open: models, efforts or permissions, and the
    /// buttons the lists open under (in that order).
    composer_menu: Option<live_view::ComposerMenu>,
    composer_anchors: [MenuAnchor; 3],
    /// The models each harness of each environment listed, asked when its list first opens.
    model_lists: HashMap<(model::EnvId, HarnessKind), model_picker::ModelList>,
    /// What is typed in the search of the model list, the provider it is narrowed to, and
    /// the search's focus.
    model_search: TextField,
    model_provider: Option<String>,
    model_search_focus: FocusHandle,
    /// The open list of the sessions pane's footer, and where its buttons are.
    footer_menu: Option<FooterMenu>,
    footer_anchors: [MenuAnchor; 2],
    /// A session to open as soon as a scan has it: the one a new turn just created.
    pending_open: Option<SessionKey>,
    extensions_open: bool,
    /// When a press outside the panel closed it, so the click on its button does not open
    /// it again at once.
    extensions_closed_at: Option<std::time::Instant>,
    extensions_scroll: ScrollHandle,
    /// Frames asked again to learn whether the open list scrolls.
    extensions_measures: u8,
    theme_editor: Option<theme_editor::ThemeEditor>,
    extensions: Option<Result<Vec<Extension>, String>>,
    /// The session place `extensions` is (or is being read) for: its environment, harness
    /// and folder. Another session open reads them again.
    extensions_of: Option<(model::EnvId, HarnessKind, Option<String>)>,
    /// A switch of a skill waiting for the user's answer about the project's shared
    /// Claude Code settings.
    skill_ask: Option<SkillAsk>,
    status: Option<String>,
    pub(super) harness_notice: Option<(String, Option<SessionKey>)>,
    /// The memory's config of a turn on a host, by its text, already put there: where and
    /// when. The next turns name the file instead of a round trip before they start.
    placed_mcp: HashMap<String, (String, std::time::Instant)>,
    /// The list of what the open session's turn runs in the background is unfolded.
    background_open: bool,
    /// The branch of the open session when it runs in a worktree of its own.
    worktree: Option<worktree_view::Worktree>,
    /// Worktrees the window merged or threw away: their sessions are read, not continued.
    removed_worktrees: Vec<String>,
    pub(crate) focus: FocusHandle,
}

impl Shell {
    pub fn new(library: Library, settings_dir: PathBuf, cache_dir: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut envs: Vec<SharedEnv> = vec![Arc::new(LocalEnvironment::new())];
        let mut ssh_hosts = Vec::new();
        for record in library.ssh_environments().unwrap_or_default() {
            if record.enabled {
                let ssh = SshEnvironment::new(&record.host)
                    .with_identity(record.identity.map(PathBuf::from))
                    .with_password(envs::secret::exists(&record.host));
                envs.push(Arc::new(ssh.clone()));
                ssh_hosts.push(ssh);
            }
        }
        let width = |key: &str, default: f32, (min, max): (f32, f32)| {
            library.setting(key).and_then(|w| w.parse::<f32>().ok()).unwrap_or(default).clamp(min, max)
        };
        let left_width = width("layout.left", LEFT_WIDTH, LEFT_RANGE);
        let right_width = width("layout.right", RIGHT_WIDTH, RIGHT_RANGE);
        let hidden = |key: &str| library.setting(key).is_some_and(|value| value == "1");
        let (left_hidden, right_hidden) = (hidden("layout.left_hidden"), hidden("layout.right_hidden"));
        let terminal_height = width("layout.terminal", TERMINAL_HEIGHT, TERMINAL_RANGE);
        let mut folded: HashSet<&'static str> = library
            .setting("layout.folded")
            .map(|ids| ids.split(',').filter_map(|id| FOLDING.iter().find(|known| **known == id).copied()).collect())
            .unwrap_or_default();
        if hidden("layout.tasks_collapsed") {
            folded.insert("tasks");
        }
        let sort = library.setting("sort").map_or_else(SortOrder::default, |id| SortOrder::from_id(&id));
        // Nested groups became the default after users had saved a grouping: they get it
        // once, and keep whatever they choose after.
        let grouping = if library.setting("grouping.nested_default").is_none() {
            let _ = library.set_setting("grouping", Grouping::Nested.id());
            let _ = library.set_setting("grouping.nested_default", "1");
            Grouping::Nested
        } else {
            library.setting("grouping").map_or_else(Grouping::default, |id| Grouping::from_id(&id))
        };
        let recent_count = library.setting("tree.recent").and_then(|n| n.parse().ok()).unwrap_or(DEFAULT_RECENT);
        // Off unless the user turns it on: a compaction keeps only a summary of the talk.
        let keep = auto_compact::Keep::new(
            library.setting("live.auto_compact").and_then(|n| n.parse().ok()).unwrap_or(0.0),
            library.setting("live.keep_compact").is_none_or(|on| on != "0"),
            library.setting("live.auto_compact_sessions").and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default(),
        );
        let ranker = library.setting("rerank.model").map_or(rerank::Ranker::Haiku, |value| rerank::Ranker::from_setting(&value));
        let collapsed = library
            .setting("collapsed")
            .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default();
        let templates = templates::parse_templates(library.setting(templates::SETTING).as_deref());
        let catalog = ThemeCatalog::load(&settings_dir);
        launch::set_local_shell(library.setting("terminal.shell").filter(|line| !line.is_empty()));
        let search_db_path = library.db_path().map(std::path::Path::to_path_buf);
        let mut shell = Self {
            library: Arc::new(Mutex::new(library)),
            envs,
            cache_dir,
            catalog,
            summaries: Vec::new(),
            started: Vec::new(),
            folders: Vec::new(),
            placements: HashMap::new(),
            collapsed,
            show_all: HashSet::new(),
            opened_change_folders: HashSet::new(),
            settings: None,
            settings_scroll: ScrollHandle::new(),
            settings_dir: settings_dir.clone(),
            templates,
            template_form: Default::default(),
            template_focus: cx.focus_handle(),
            shells: None,
            updates: Default::default(),
            sort,
            grouping,
            recent_count,
            keep,
            rows: Vec::new(),
            tree_scroll: ListState::new(0, ListAlignment::Top, px(600.)).with_uniform_item_height(px(TREE_ROW)),
            scanning: 0,
            scan_failures: HashMap::new(),
            scans_running: HashSet::new(),
            search: TextField::from_text(""),
            search_focus: cx.focus_handle(),
            search_db_path,
            hits: None,
            ranked: None,
            search_seq: 0,
            search_cancel: None,
            search_pending: false,
            find_bar: find_bar::FindBar::new(cx.focus_handle()),
            renaming: None,
            rename_focus: cx.focus_handle(),
            rename_scroll: ScrollHandle::new(),
            context_group_focus: cx.focus_handle(),
            new_session: None,
            transfer: None,
            selected: None,
            history: SessionHistory::default(),
            open: None,
            loading: false,
            load_generation: 0,
            readers: Vec::new(),
            load_error: None,
            error_details: false,
            failure_open: None,
            load_retry: None,
            open_runs: HashSet::new(),
            open_calls: HashSet::new(),
            open_thinking: HashSet::new(),
            command_modal: None,
            open_summaries: HashSet::new(),
            show_tools: false,
            info_scroll: ScrollHandle::new(),
            composer: TextField::from_text(""),
            composer_focus: cx.focus_handle(),
            composer_scroll: ScrollHandle::new(),
            composer_selecting: None,
            ssh_hosts,
            ssh_form: None,
            ssh_focus: cx.focus_handle(),
            commit_focus: cx.focus_handle(),
            attachments: Vec::new(),
            completion: None,
            completion_dismissed: None,
            folder_index: Default::default(),
            viewer: None,
            uploading: false,
            repaint_at: Default::default(),
            composer_layout: Default::default(),
            left_width,
            right_width,
            left_hidden,
            right_hidden,
            resizing: None,
            polling: false,
            polling_remote: false,
            ide: None,
            looking_for_ide: false,
            remote_watch: HashMap::new(),
            polling_pinned: false,
            remote_unknown: Default::default(),
            remote_written: HashMap::new(),
            indexing: false,
            context_menu: None,
            selection: None,
            path_menu: None,
            project_menu: false,
            project_menu_closed_at: None,
            drawn_text: Default::default(),
            autoscroll: None,
            autoscrolling: false,
            reranking: false,
            ranker,
            ranker_menu: None,
            poll_ticks: 0,
            copied: None,
            copied_command: None,
            statuses: HashMap::new(),
            statuses_seeded: false,
            unread: HashSet::new(),
            attention: None,
            terminals: Vec::new(),
            active_terminal: HashMap::new(),
            terminal_height,
            resizing_terminal: false,
            terminal_shown: HashSet::new(),
            terminal_menu: false,
            terminal_anchor: Default::default(),
            folded,
            tasks_shown: None,
            agents_shown: None,
            plans: HashMap::new(),
            months: HashMap::new(),
            month_cache: Default::default(),
            quit_ask: None,
            branch: None,
            awake: Default::default(),
            right_tab: Default::default(),
            files: Default::default(),
            preview: None,
            changes: Default::default(),
            diff_view: None,
            commit_view: None,
            turn_view: None,
            spend_view: None,
            spend_cache: Default::default(),
            runs: Vec::new(),
            mission: None,
            mission_generation: 0,
            mission_order: Vec::new(),
            harness_versions: Default::default(),
            memory_link: Default::default(),
            next_run: 1,
            composer_drafts: Default::default(),
            draft_attachments: Default::default(),
            prompt_history: Default::default(),
            // Turns from the window run with everything allowed unless the user picks otherwise.
            permission: Permission::Bypass,
            composer_menu: None,
            composer_anchors: Default::default(),
            model_lists: HashMap::new(),
            model_search: TextField::from_text(""),
            model_provider: None,
            model_search_focus: cx.focus_handle(),
            footer_menu: None,
            footer_anchors: Default::default(),
            pending_open: None,
            extensions_open: false,
            extensions_closed_at: None,
            extensions_scroll: ScrollHandle::new(),
            extensions_measures: 0,
            theme_editor: None,
            extensions: None,
            extensions_of: None,
            skill_ask: None,
            status: None,
            harness_notice: None,
            placed_mcp: HashMap::new(),
            background_open: false,
            worktree: None,
            removed_worktrees: Vec::new(),
            focus: cx.focus_handle(),
        };
        shell.reload(cx);
        shell.rescan(cx);
        shell.schedule_update_checks(cx);
        // Sessions that run in a terminal: their state and new turns, every few seconds.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(POLL_SECONDS)).await;
                let polled = this.update(cx, |this, cx| {
                    this.poll_local(cx);
                    this.look_for_ide(cx);
                    this.look_at_plan(false, cx);
                    this.poll_open_remote(cx);
                    this.poll_pinned_remote(cx);
                    this.retry_failures(cx);
                    this.keep_awake(cx);
                    this.look_at_logins(cx);
                });
                if polled.is_err() {
                    break;
                }
            }
        })
        .detach();
        shell
    }

    fn lib(&self) -> std::sync::MutexGuard<'_, Library> {
        self.library.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Redraws the window when the reader leaves the end of a conversation or comes back
    /// to it, for the button that takes them down. Only those changes redraw: a scroll
    /// otherwise draws the list alone.
    pub(super) fn watch_scroll(&self, list: &ListState, cx: &mut Context<Self>) {
        let shell = cx.entity().downgrade();
        let seen = std::rc::Rc::new(std::cell::Cell::new((list.is_following_tail(), false)));
        list.set_scroll_handler(move |event, _, cx| {
            let now = (event.is_following_tail, event.visible_range.end >= event.count);
            if seen.replace(now) != now {
                shell.update(cx, |_, cx| cx.notify()).ok();
            }
        });
    }

    /// The round button over the end of a conversation the reader scrolled up from: it
    /// takes them to the end, which the list then follows again.
    fn render_jump_down(&self, list: &ListState, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Not following, yet at the bottom (the end was reached some other way than by the
        // wheel): nothing to go down to.
        let to_end = list.max_offset_for_scrollbar().y + list.scroll_px_offset_for_scrollbar().y;
        if list.is_following_tail() || list.max_offset_for_scrollbar().y <= px(0.) || to_end <= px(4.) {
            return None;
        }
        let list = list.clone();
        Some(
            div()
                .absolute()
                .bottom(px(14.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("jump-down")
                        .size(px(34.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        // Solid over the text it sits on.
                        .bg(Hsla { a: 1.0, ..theme.popup_bg })
                        .border_1()
                        .border_color(theme.border)
                        .shadow_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.hover))
                        .child(icon("general/arrowDown", theme))
                        .tooltip(|_, cx| tooltip(t("conversation.to_end"), None, cx))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            list.set_follow_mode(FollowMode::Tail);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    fn env_for(&self, id: &model::EnvId) -> Option<SharedEnv> {
        self.envs.iter().find(|env| &env.id() == id).cloned()
    }

    /// The reader of a Claude Code session, kept from the last time it was open or new.
    fn reader_for(&mut self, key: &SessionKey, size: u64) -> Reader {
        let reader = match self.readers.iter().position(|(kept, ..)| kept == key) {
            Some(at) => self.readers.remove(at).2,
            None => Reader::default(),
        };
        self.readers.push((key.clone(), size, reader.clone()));
        while self.readers.len() > 1
            && (self.readers.len() > KEPT_READERS || self.readers.iter().map(|(_, size, _)| size).sum::<u64>() > KEPT_READER_BYTES)
        {
            self.readers.remove(0);
        }
        reader
    }

    fn summary(&self, key: &SessionKey) -> Option<&SessionSummary> {
        self.summaries.iter().find(|s| &s.key == key)
    }

    // State ------------------------------------------------------------------------------

    /// Reads the cached tree from the library and rebuilds the rows.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let (summaries, folders, placements, started) = {
            let library = self.lib();
            (
                library.summaries().unwrap_or_default(),
                library.folders().unwrap_or_default(),
                library.placements().unwrap_or_default(),
                library.started().unwrap_or_default(),
            )
        };
        self.summaries = summaries;
        self.started = started;
        self.apply_remote_watch(true);
        // An unread mark for a session the library no longer has goes with it; a live turn
        // may name a session a scan has not brought yet.
        let stale: Vec<SessionKey> = self
            .unread
            .iter()
            .filter(|key| {
                !self.summaries.iter().any(|summary| summary.key == **key)
                    && !self.runs.iter().any(|run| run.key == **key)
                    && !self.open.as_ref().is_some_and(|open| open.summary.key == **key)
            })
            .cloned()
            .collect();
        for key in stale {
            self.unread.remove(&key);
        }
        // The open remote session knows its state better than the last scan of its host.
        if let Some(open) = &self.open
            && !open.summary.key.env.is_local()
            && let Some(row) = self.summaries.iter_mut().find(|s| s.key == open.summary.key)
            && row.source.modified_ms < open.summary.source.modified_ms
        {
            row.turn = open.summary.turn;
            row.updated_ms = row.updated_ms.max(open.summary.updated_ms);
        }
        self.folders = folders;
        self.placements = placements;
        // A search that is open finds the sessions the scan just brought.
        if !self.search.text.trim().is_empty() && !self.search_pending {
            self.start_search(true, cx);
        }
        self.rebuild_rows();
        if self.scanning == 0 {
            self.index_bodies(cx);
        }
        let mut grew = false;
        if let Some(open) = &mut self.open
            && let Some(fresh) = self.summaries.iter().find(|s| s.key == open.summary.key)
        {
            grew = fresh.source != open.summary.source && fresh.source.modified_ms >= open.summary.source.modified_ms;
            // A remote session the window followed on its own knows its file better than
            // the last scan of the host.
            let followed = (fresh.source.modified_ms < open.summary.source.modified_ms).then(|| open.summary.source.clone());
            open.summary = fresh.clone();
            if let Some(source) = followed {
                open.summary.source = source;
            }
        }
        // The open session was written to elsewhere, in a terminal: show the new turns.
        if grew && !self.live_running() && !self.loading {
            self.refresh_open(cx);
        }
        self.check_attention();
        if let Some(key) = self.pending_open.clone()
            && self.summaries.iter().any(|s| s.key == key)
        {
            self.pending_open = None;
            self.selected = None;
            self.open_session(key, cx);
        }
        cx.notify();
    }

    fn rebuild_rows(&mut self) {
        let top = self.tree_scroll.logical_scroll_top();
        let searching = self.hits.is_some();
        if let Some(hits) = &self.hits {
            self.rows = hits
                .iter()
                .filter_map(|hit| {
                    let summary = self.summaries.iter().find(|s| s.key == hit.key)?;
                    let title = self.placements.get(&hit.key).and_then(|p| p.title.clone()).unwrap_or_else(|| session_title(summary));
                    Some(Row {
                        depth: 0,
                        kind: TreeNodeKind::Session(hit.key.clone()),
                        label: title.into(),
                        detail: Some(hit.snippet.clone().into()),
                        collapsed: false,
                        expandable: false,
                        pinned: false,
                        count: 0,
                        updated_ms: summary.updated_ms,
                        turn: summary.turn,
                        start: None,
                        project: summary
                            .cwd
                            .as_deref()
                            .map(|cwd| library::project_label(library::project_root(cwd).0))
                            .filter(|name| !name.is_empty())
                            .map(SharedString::from),
                        harness: None,
                        block: None,
                        recent: false,
                    })
                })
                .collect();
        } else {
            // The same sessions the tree hangs under their parents: a session started by another
            // is not among the recent ones either.
            let linked = library::link_started(&self.summaries, &self.started);
            let mut tree = build_tree(&linked, &self.folders, &self.placements, self.sort, self.grouping, &self.collapsed, &self.show_all);
            // The sessions at work last, under the pinned ones.
            if let Some(recent) = library::recent_group(&linked, &self.placements, self.recent_count, &self.collapsed) {
                let at = usize::from(tree.first().is_some_and(|node| node.kind == TreeNodeKind::Group(library::PINNED_GROUP.to_owned())));
                tree.insert(at, recent);
            }
            let mut in_recent = false;
            let by_key: HashMap<&SessionKey, &SessionSummary> = self.summaries.iter().map(|s| (&s.key, s)).collect();
            self.rows = flatten_visible(&tree)
                .into_iter()
                .map(|(depth, node): (usize, &TreeNode)| {
                    let summary = match &node.kind {
                        TreeNodeKind::Session(key) => by_key.get(key).copied(),
                        _ => None,
                    };
                    Row {
                        recent: {
                            if depth == 0 {
                                in_recent = node.kind == TreeNodeKind::Group(library::RECENT_GROUP.to_owned());
                            }
                            in_recent
                        },
                        depth,
                        kind: node.kind.clone(),
                        label: match &node.kind {
                            TreeNodeKind::More(_, hidden) => t("tree.show_more").replace("{n}", &hidden.to_string()).into(),
                            TreeNodeKind::Session(key) if self.placements.get(key).and_then(|p| p.title.as_ref()).is_none() => {
                                summary.and_then(picture_title).unwrap_or_else(|| node.label.clone()).into()
                            }
                            _ => group_label_key(node).map(|key| t(key).to_owned()).unwrap_or_else(|| node.label.clone()).into(),
                        },
                        detail: node.detail.clone().map(Into::into),
                        collapsed: node.collapsed,
                        expandable: !node.children.is_empty() || matches!(node.kind, TreeNodeKind::Folder(_)),
                        pinned: node.pinned,
                        count: node.session_count(),
                        updated_ms: node.updated_ms,
                        turn: summary.and_then(|s| s.turn),
                        // Only a harness the window can run takes a new session from the tree.
                        start: node.start.clone().filter(|start| can_run_live(&start.harness)),
                        project: summary
                            .and_then(|s| s.cwd.as_deref())
                            .map(|cwd| library::project_label(library::project_root(cwd).0))
                            .filter(|name| !name.is_empty())
                            .map(SharedString::from),
                        harness: node.harness.clone(),
                        block: None,
                    }
                })
                .collect();
            mark_blocks(&mut self.rows);
        }
        self.tree_scroll.reset_with_uniform_height(self.rows.len(), px(TREE_ROW));
        if !searching && !self.rows.is_empty() && top.item_ix < self.rows.len() {
            self.tree_scroll.scroll_to(top);
        }
    }

    /// Closes every folder, group and opened session; opens the folders and groups again when
    /// all of them are closed already.
    fn toggle_collapse_all(&mut self, cx: &mut Context<Self>) {
        let mut tree =
            build_tree(&self.summaries, &self.folders, &self.placements, self.sort, self.grouping, &HashSet::new(), &HashSet::new());
        tree.extend(library::recent_group(&self.summaries, &self.placements, self.recent_count, &HashSet::new()));
        let groups: Vec<String> = tree
            .iter()
            .filter(|node| matches!(node.kind, TreeNodeKind::Group(_)))
            .map(TreeNode::collapse_id)
            .collect();
        let all_closed = groups.iter().all(|id| self.collapsed.contains(id)) && self.folders.iter().all(|f| f.collapsed);
        // Opened sessions close in both cases: their children are the long lists.
        self.collapsed.retain(|id| !id.starts_with("o:"));
        self.show_all.clear();
        let open = all_closed;
        for id in groups {
            if open {
                self.collapsed.remove(&id);
            } else {
                self.collapsed.insert(id);
            }
        }
        let folders: Vec<FolderId> = self.folders.iter().filter(|f| f.collapsed == open).map(|f| f.id).collect();
        for id in folders {
            let _ = self.lib().set_folder_collapsed(id, !open);
        }
        self.save_collapsed();
        self.reload(cx);
    }

    /// Opens what hides a session in the tree: the groups and folders above it, the session
    /// it hangs under, and a list cut before it.
    fn reveal_in_tree(&mut self, key: &SessionKey) {
        let summaries = library::link_started(&self.summaries, &self.started);
        let Some(above) = library::above_session(&summaries, &self.folders, &self.placements, self.sort, self.grouping, &self.collapsed, key) else {
            return;
        };
        let mut changed = false;
        for step in above {
            match &step.kind {
                TreeNodeKind::Folder(id) => {
                    if let Some(folder) = self.folders.iter_mut().find(|folder| folder.id == *id && folder.collapsed) {
                        folder.collapsed = false;
                        let _ = self.lib().set_folder_collapsed(*id, false);
                    }
                }
                // A session with sessions under it is named in the set when it is open.
                TreeNodeKind::Session(_) => changed |= self.collapsed.insert(step.id.clone()),
                _ => changed |= self.collapsed.remove(&step.id),
            }
            if step.cut {
                self.show_all.insert(step.id);
            }
        }
        if changed {
            self.save_collapsed();
        }
        if self.hits.is_none() {
            self.rebuild_rows();
        }
    }

    /// The button over the tree: the open session found in it, however folded the tree is,
    /// and out of a search first.
    fn locate_open(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.open.as_ref().map(|open| open.summary.key.clone()).or_else(|| self.selected.clone()) else { return };
        self.selected = Some(key);
        if self.hits.is_some() || !self.search.text.is_empty() {
            // Back from the search, the tree shows the selected session by itself.
            self.search = TextField::from_text("");
            self.start_search(true, cx);
        } else {
            self.show_selected_in_tree();
        }
        cx.notify();
    }

    /// The row of a session in its place in the tree, not its copy among the recent ones
    /// (unless that copy is the only row of it shown).
    fn tree_row_of(&self, key: &SessionKey) -> Option<usize> {
        let of = |row: &Row| row.kind == TreeNodeKind::Session(key.clone());
        self.rows.iter().position(|row| of(row) && !row.recent).or_else(|| self.rows.iter().position(of))
    }

    /// The open session in the tree: opened up to it, selected and scrolled into view.
    fn show_selected_in_tree(&mut self) {
        let Some(key) = self.selected.clone() else { return };
        self.reveal_in_tree(&key);
        if let Some(ix) = self.tree_row_of(&key) {
            self.tree_scroll.scroll_to_reveal_item(ix);
        }
    }

    fn save_collapsed(&self) {
        let ids: Vec<&String> = self.collapsed.iter().collect();
        let _ = self.lib().set_setting("collapsed", &serde_json::to_string(&ids).unwrap_or_default());
    }

    /// Reads every environment's history again, each harness on a thread of its own.
    fn rescan(&mut self, cx: &mut Context<Self>) {
        self.scan_failures.clear();
        for env in self.envs.clone() {
            for source in history::builtin_sources() {
                self.scan_source(env.clone(), source, cx);
            }
        }
        cx.notify();
    }

    /// Scans that failed are tried again when their time comes, and a session that failed
    /// to load is loaded again: a host that dropped (a network gone for a while, a rebuilt
    /// askpass program) comes back without a restart.
    fn retry_failures(&mut self, cx: &mut Context<Self>) {
        let due: Vec<(model::EnvId, HarnessKind)> = self
            .scan_failures
            .iter()
            .filter(|(key, (_, retry))| retry.due() && !self.scans_running.contains(*key))
            .map(|(key, _)| key.clone())
            .collect();
        for (env_id, harness) in due {
            match (self.env_for(&env_id), history::source_for(&harness)) {
                (Some(env), Some(source)) => self.scan_source(env, source, cx),
                // A host the user forgot: nothing to try again.
                _ => {
                    self.scan_failures.remove(&(env_id, harness));
                }
            }
        }
        if let Some((key, retry)) = &self.load_retry
            && retry.due()
            && !self.loading
            && self.load_error.is_some()
            && self.selected.as_ref() == Some(key)
        {
            let key = key.clone();
            // A load tried again is not a new visit.
            self.show_session(key, cx);
        }
    }

    /// Reads the history of `harness` in `env` again in a moment: a new session there is
    /// written by then.
    pub(super) fn scan_soon(&mut self, env: model::EnvId, harness: HarnessKind, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            this.update(cx, |this, cx| {
                if let (Some(env), Some(source)) = (this.env_for(&env), history::source_for(&harness)) {
                    this.scan_source(env, source, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the history of one harness in one environment again, on a thread of its own.
    fn scan_source(&mut self, env: SharedEnv, source: Box<dyn history::HistorySource>, cx: &mut Context<Self>) {
        let scan_key = (env.id(), source.harness());
        if !self.scans_running.insert(scan_key.clone()) {
            return;
        }
        self.scanning += 1;
        let library = self.library.clone();
        let cache = self.cache_dir.join("remote");
        let task = cx.background_spawn(async move {
            let env_id = env.id();
            let known = |path: &str| library.lock().ok()?.summary_by_source(&env_id.0, path);
            let result = source.scan(&*env, &known, &cache);
            match result {
                Ok(list) => {
                    let stored = library
                        .lock()
                        .map_err(|_| "library lock".to_owned())
                        .and_then(|mut library| {
                            library.store_scan(&env.id().0, source.harness().id(), &list).map_err(|e| e.to_string())
                        });
                    stored.map(|_| ())
                }
                Err(error) => Err(format!("{} · {}: {error}", env.label(), source.harness())),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.scanning -= 1;
                this.scans_running.remove(&scan_key);
                match result {
                    // A host removed while it was being read has nothing to try again, and
                    // what the scan stored before it ended leaves the library with it.
                    _ if this.env_for(&scan_key.0).is_none() => {
                        let _ = this.lib().store_scan(&scan_key.0.0, scan_key.1.id(), &[]);
                    }
                    Err(error) => {
                        let retry = Retry::after(this.scan_failures.get(&scan_key).map(|(_, retry)| retry));
                        log::info!("scan failed, again in {:?}: {error}", retry.delay);
                        this.scan_failures.insert(scan_key, (error, retry));
                    }
                    Ok(()) => {
                        this.scan_failures.remove(&scan_key);
                    }
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Pinned sessions and the open one call for their user when they start to wait or
    /// finish: the window flashes in the taskbar if it is not in front. Nothing fires on
    /// the first look after the start.
    fn check_attention(&mut self) {
        let now = now_ms();
        let open = self.open.as_ref().map(|open| open.summary.key.clone());
        let watched: Vec<(SessionKey, Option<RowStatus>)> = self
            .summaries
            .iter()
            .filter(|s| self.placements.get(&s.key).is_some_and(|p| p.pinned) || open.as_ref() == Some(&s.key))
            .map(|s| (s.key.clone(), row_status(s.turn, s.updated_ms, now)))
            .collect();
        for (key, status) in watched {
            let before = self.statuses.insert(key.clone(), status);
            let call = match status {
                Some(RowStatus::Waiting) => Some(Call::Waiting),
                Some(RowStatus::YourTurn) => Some(Call::YourTurn),
                _ => None,
            };
            if self.statuses_seeded && before.flatten() != status {
                if unread_after(before, status, open.as_ref() == Some(&key)) {
                    self.unread.insert(key.clone());
                }
                if let Some(call) = call {
                    self.call_attention(Some(key), call);
                }
            }
        }
        self.statuses_seeded = true;
    }

    /// Calls the user back: the next drawing flashes the window and notifies when it is not
    /// in front; with the window away in the tray nothing is drawn, so the notification goes
    /// at once.
    fn call_attention(&mut self, key: Option<SessionKey>, call: Call) {
        if crate::tray::window_away() {
            self.notify_attention(key, call);
        } else {
            self.attention = Some((key, call));
        }
    }

    /// The system notification of a call: the session's title and what happened.
    fn notify_attention(&self, key: Option<SessionKey>, call: Call) {
        if !self.notifications_enabled() {
            return;
        }
        let key = key.or_else(|| self.open.as_ref().map(|open| open.summary.key.clone()));
        let title = key
            .and_then(|key| {
                let summary = self.summaries.iter().find(|s| s.key == key).or(self.open.as_ref().map(|open| &open.summary).filter(|s| s.key == key))?;
                Some(self.placements.get(&key).and_then(|p| p.title.clone()).unwrap_or_else(|| session_title(summary)))
            })
            .unwrap_or_else(|| APP_NAME.to_owned());
        crate::notify::show(&model::shorten(&title, 120), call.text());
    }

    /// Reads the open session again and adds what is new, keeping the place in the list.
    fn refresh_open(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let summary = open.summary.clone();
        let Some(env) = self.env_for(&summary.key.env) else { return };
        let cache = self.cache_dir.join("remote");
        let generation = self.load_generation;
        let follower = open.follower.clone();
        let dropped = self.dropped_prompt(&summary.key);
        let task = cx.background_spawn(async move {
            let (mut transcript, offset, turn) = if summary.key.harness == HarnessKind::Claude {
                // Read on from where the last refresh stopped; the first one reads it all.
                let mut follower = follower.lock().map_err(|_| "reader poisoned".to_owned())?;
                let path = &summary.source.path;
                match follower.as_mut().filter(|f| f.path() == path.as_str()) {
                    Some(reader) => {
                        if !reader.read_on(&*env).map_err(|e| e.to_string())? {
                            return Err("nothing new".to_owned());
                        }
                    }
                    None => *follower = Some(history::ClaudeFollower::open(&*env, path).map_err(|e| e.to_string())?),
                }
                let reader = follower.as_ref().ok_or_else(|| "no reader".to_owned())?;
                (reader.transcript(), reader.offset(), reader.turn())
            } else {
                let source = history::source_for(&summary.key.harness).ok_or_else(|| "no reader".to_owned())?;
                (source.load(&*env, &summary, &cache).map_err(|e| e.to_string())?, 0, None)
            };
            if let Some(prompt) = &dropped {
                transcript.hide_failed_turn(prompt);
            }
            let items = display::items(&transcript);
            let breakdown = ContextBreakdown::of(&transcript);
            let changes = transcript.changes();
            let tasks = transcript.tasks(false);
            let turns = transcript.turn_files();
            Ok::<_, String>((summary.key, transcript, offset, turn, items, breakdown, changes, tasks, turns))
        });
        cx.spawn(async move |this, cx| {
            let Ok((key, transcript, offset, turn, items, breakdown, changes, tasks, turns)) = task.await else { return };
            this.update(cx, |this, cx| {
                if this.load_generation != generation || this.live_running() {
                    return;
                }
                let Some(open) = &mut this.open else { return };
                if open.summary.key != key || offset < open.shown_offset {
                    return;
                }
                open.shown_offset = offset;
                // A remote session is not scanned while it runs: its row takes the state
                // the reader saw.
                if !key.env.is_local() && turn.is_some() {
                    open.summary.turn = turn;
                    let updated = open.summary.source.modified_ms;
                    if let Some(row) = this.summaries.iter_mut().find(|s| s.key == key) {
                        row.turn = turn;
                        row.updated_ms = row.updated_ms.max(updated);
                    }
                    this.rebuild_rows();
                    this.check_attention();
                }
                let Some(open) = &mut this.open else { return };
                let (old, new) = (open.items.len(), items.len());
                // The list follows the end by itself while the reader is there. Only the end
                // changes as a session grows: the last item may have grown (a reply that went
                // on), or folded into the one before; the rows before keep their heights.
                let (range, count) = changed_tail(old, new);
                splice_in_place(&open.list, range, count);
                open.items = Arc::new(items);
                open.model = transcript.model.clone();
                open.usage = transcript.total_usage;
                open.cost_usd = transcript.cost_usd;
                open.last_call_ms = transcript.last_call_ms;
                open.last_request_ms = transcript.last_request_ms;
                open.last_usage = transcript.last_usage;
                open.usage_by_model = transcript.usage_by_model.clone();
                open.breakdown = breakdown;
                open.breakdown.take_memory(open.memory_tokens);
                open.changes = changes;
                open.tasks = tasks;
                open.turns = Arc::new(turns);
                open.failed = transcript.failed_turn.clone();
                // A turn that ran elsewhere: its cache kept from here, if asked.
                this.keep_from_history(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Looks at the history on this computer again, every few seconds: sessions that run in
    /// a terminal show their state in the tree, and the open one follows its new turns.
    /// Only changed files are read; nothing changed, nothing is redrawn but the labels.
    fn poll_local(&mut self, cx: &mut Context<Self>) {
        if self.scanning > 0 || self.polling {
            return;
        }
        let Some(env) = self.envs.iter().find(|env| env.id().is_local()).cloned() else { return };
        self.polling = true;
        let library = self.library.clone();
        let cache = self.cache_dir.join("remote");
        let task = cx.background_spawn(async move {
            let mut changed = false;
            for source in history::builtin_sources() {
                let env_id = env.id();
                let known = |path: &str| library.lock().ok()?.summary_by_source(&env_id.0, path);
                if let Ok(list) = source.scan(&*env, &known, &cache)
                    && let Ok(mut library) = library.lock()
                {
                    changed |= library.store_scan(&env.id().0, source.harness().id(), &list).unwrap_or(false);
                }
            }
            changed
        });
        cx.spawn(async move |this, cx| {
            let changed = task.await;
            this.update(cx, |this, cx| {
                this.polling = false;
                if changed {
                    this.reload(cx);
                } else {
                    // The labels of the tree move with the clock.
                    this.check_attention();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Opens the menu of rankers and asks the local servers for their models, or closes it.
    fn toggle_ranker_menu(&mut self, cx: &mut Context<Self>) {
        if self.ranker_menu.take().is_some() {
            cx.notify();
            return;
        }
        self.ranker_menu = Some(None);
        let task = cx.background_spawn(async move { rerank::local_models() });
        cx.spawn(async move |this, cx| {
            let models = task.await;
            this.update(cx, |this, cx| {
                if this.ranker_menu.is_some() {
                    this.ranker_menu = Some(Some(models));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn choose_ranker(&mut self, ranker: rerank::Ranker, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting("rerank.model", &ranker.to_setting());
        self.ranker = ranker;
        self.ranker_menu = None;
        cx.notify();
    }

    /// The menu of rankers: Haiku and the models of the local servers that run.
    fn render_ranker_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.ranker_menu.as_ref()?;
        let row = |id: SharedString, label: String, detail: String, chosen: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(26.))
                .px(px(8.))
                .rounded(px(6.))
                .hover(|style| style.bg(theme.hover))
                .child(div().w(px(10.)).flex_none().text_color(theme.accent).child(if chosen { "✓" } else { "" }))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(div().flex_none().text_color(theme.text_muted).child(detail))
        };
        let haiku = row("ranker-haiku".into(), "Haiku".to_owned(), t("search.ranker_account").to_owned(), self.ranker == rerank::Ranker::Haiku)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.choose_ranker(rerank::Ranker::Haiku, cx)));
        let locals: Vec<AnyElement> = match menu {
            None => vec![div().px(px(8.)).py(px(4.)).text_color(theme.text_muted).child(t("search.ranker_looking")).into_any_element()],
            Some(models) if models.is_empty() => {
                vec![div().px(px(8.)).py(px(4.)).text_color(theme.text_muted).child(t("search.ranker_none")).into_any_element()]
            }
            Some(models) => models
                .iter()
                .enumerate()
                .map(|(ix, model)| {
                    let ranker = rerank::Ranker::Local(model.clone());
                    let chosen = self.ranker == ranker;
                    row(format!("ranker-local-{ix}").into(), model.name.clone(), model.server.label().to_owned(), chosen)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.choose_ranker(ranker.clone(), cx)))
                        .into_any_element()
                })
                .collect(),
        };
        Some(
            div()
                .mx(px(10.))
                .mb(px(8.))
                .p(px(4.))
                .rounded(px(10.))
                .bg(theme.popup_bg)
                .border_1()
                .border_color(theme.popup_border)
                .text_size(px(12.))
                .child(haiku)
                .children(locals)
                .into_any_element(),
        )
    }

    /// Asks the chosen model (Haiku or a local one) to order the first search results by
    /// what the query means.
    fn rerank_search(&mut self, cx: &mut Context<Self>) {
        let Some(hits) = self.hits.clone() else { return };
        if self.reranking || hits.len() < 2 {
            return;
        }
        let query = self.search.text.trim().to_owned();
        let items: Vec<(String, String)> = hits
            .iter()
            .take(rerank::TOP)
            .map(|hit| {
                let title = self.summaries.iter().find(|s| s.key == hit.key).map(session_title).unwrap_or_else(|| hit.title.clone());
                (title, hit.bracketed())
            })
            .collect();
        let count = items.len();
        let prompt = rerank::prompt(&query, &items);
        self.reranking = true;
        self.ranker_menu = None;
        self.status = Some(t("search.ranking").to_owned());
        let ranker = self.ranker.clone();
        let label = ranker.label();
        let task = cx.background_spawn(async move {
            match ranker {
                rerank::Ranker::Haiku => {
                    let folder = std::env::temp_dir();
                    let out = rerank::run_claude(&rerank::arguments(), folder.to_str(), prompt.as_bytes()).map_err(|e| e.to_string())?;
                    rerank::read_answer(&out).ok_or_else(|| model::shorten(out.trim(), 200))
                }
                rerank::Ranker::Local(model) => rerank::ask_local(&model, &prompt).map(|text| (text, None)),
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = task.await;
            this.update(cx, |this, cx| {
                this.reranking = false;
                match answer {
                    Ok((text, cost)) => {
                        // The query may have changed while the model thought.
                        if this.search.text.trim() == query
                            && let Some(hits) = &mut this.hits
                            && hits.len() >= count
                        {
                            let order = rerank::parse_order(&text, count);
                            let top: Vec<SearchHit> = order.iter().map(|&i| hits[i].clone()).collect();
                            let keys = top.iter().map(|hit| hit.key.clone()).collect();
                            hits.splice(0..count, top);
                            this.ranked = Some((query.clone(), keys));
                            this.rebuild_rows();
                        }
                        let cost = cost.map(|c| format!(" · ${c:.4}")).unwrap_or_default();
                        this.status = Some(format!("{} {label}{cost}", t("search.ranked")));
                    }
                    Err(error) => this.status = Some(format!("{} ({label}): {error}", t("search.rank_failed"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Reads the conversations of local sessions into the search index, newest first, one
    /// at a time and with pauses, so the window stays quiet. A session is read again only
    /// when its file changed. Remote sessions are indexed when they are opened.
    fn index_bodies(&mut self, cx: &mut Context<Self>) {
        if self.indexing {
            return;
        }
        let Some(env) = self.envs.iter().find(|env| env.id().is_local()).cloned() else { return };
        self.indexing = true;
        let library = self.library.clone();
        let cache = self.cache_dir.join("remote");
        cx.spawn(async move |this, cx| {
            loop {
                let lib = library.clone();
                let batch = cx
                    .background_spawn(async move { lib.lock().ok().and_then(|lib| lib.bodies_to_index(model::EnvId::LOCAL, now_ms() - INDEX_QUIET_MS, 16).ok()).unwrap_or_default() })
                    .await;
                if batch.is_empty() {
                    break;
                }
                for summary in batch {
                    let (env, lib, cache) = (env.clone(), library.clone(), cache.clone());
                    cx.background_spawn(async move {
                        // A file too big to read whole in the background keeps its title,
                        // prompt and folder in the index; opening it indexes its text.
                        let transcript = if summary.source.size > INDEX_MAX_BYTES {
                            None
                        } else {
                            history::source_for(&summary.key.harness).and_then(|source| source.load(&*env, &summary, &cache).ok())
                        };
                        let body = transcript.as_ref().map(|transcript| transcript.search_text_ends(INDEX_TEXT_BYTES)).unwrap_or_default();
                        if let Ok(lib) = lib.lock() {
                            let _ = lib.index_session(&summary, &body);
                            if let Some(transcript) = &transcript {
                                let _ = lib.set_started(&summary.key, &transcript.started_sessions());
                            }
                        }
                    })
                    .await;
                    cx.background_executor().timer(std::time::Duration::from_millis(30)).await;
                }
            }
            // The sessions read may have started others: the tree hangs those under them.
            this.update(cx, |this, cx| {
                this.indexing = false;
                let started = this.lib().started().unwrap_or_default();
                this.started = started;
                this.rebuild_rows();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Looks for an IDE with the folder of the open session, if it is a Claude Code session
    /// on this computer: Arro, VS Code and the JetBrains plugin leave a lock file for it.
    fn look_for_ide(&mut self, cx: &mut Context<Self>) {
        let folder = self.open.as_ref().and_then(|open| {
            let summary = &open.summary;
            (summary.key.env.is_local() && summary.key.harness == HarnessKind::Claude).then(|| summary.cwd.clone()).flatten()
        });
        let Some(folder) = folder else {
            if self.ide.take().is_some() {
                cx.notify();
            }
            return;
        };
        if self.looking_for_ide {
            return;
        }
        self.looking_for_ide = true;
        let task = cx.background_spawn({
            let folder = folder.clone();
            async move { live::ide_for(&folder) }
        });
        cx.spawn(async move |this, cx| {
            let found = task.await;
            this.update(cx, |this, cx| {
                this.looking_for_ide = false;
                let found = found.map(|link| (folder, link));
                if this.ide != found {
                    this.ide = found;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The IDE of `folder`, when the last look found one there.
    fn ide_of(&self, folder: &str) -> Option<live::IdeLink> {
        self.ide.as_ref().filter(|(found, _)| found == folder).map(|(_, link)| link.clone())
    }

    /// The open session of an SSH host, looked at every other poll (a round trip each
    /// time): when its file grew, the new lines are read on. Only Claude sessions, whose
    /// history is a file that grows; the rest of the host is scanned when asked.
    fn poll_open_remote(&mut self, cx: &mut Context<Self>) {
        self.poll_ticks += 1;
        if self.polling_remote || !self.poll_ticks.is_multiple_of(2) || self.loading || self.live_running() {
            return;
        }
        let Some(open) = &self.open else { return };
        let summary = &open.summary;
        if summary.key.env.is_local() || summary.key.harness != HarnessKind::Claude || summary.source.path.is_empty() {
            return;
        }
        let Some(env) = self.env_for(&summary.key.env) else { return };
        let (key, path) = (summary.key.clone(), summary.source.path.clone());
        self.polling_remote = true;
        let task = cx.background_spawn(async move { env.stat(&path) });
        cx.spawn(async move |this, cx| {
            let meta = task.await;
            this.update(cx, |this, cx| {
                this.polling_remote = false;
                let Ok(meta) = meta else { return };
                let Some(open) = &mut this.open else { return };
                if open.summary.key != key {
                    return;
                }
                let source = &mut open.summary.source;
                if source.size == meta.size && source.modified_ms == meta.modified_ms {
                    return;
                }
                source.size = meta.size;
                source.modified_ms = meta.modified_ms;
                open.summary.updated_ms = open.summary.updated_ms.max(meta.modified_ms);
                this.refresh_open(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Sessions on SSH hosts, other than the open one, tell their state without a scan
    /// of the host. Every few polls, per host: one command stats the pinned Claude
    /// sessions and every Claude session file written in the last minutes, then the tails
    /// of the files that grew are read; a file the window does not know yet is a new
    /// session, and the host's Claude history is scanned again. A second command tells when
    /// Codex, dsh and OpenCode last wrote there; a harness that wrote since the last look
    /// has its history on the host scanned again (only changed files are read).
    fn poll_pinned_remote(&mut self, cx: &mut Context<Self>) {
        if self.polling_pinned || self.poll_ticks % PINNED_POLL_TICKS != 1 {
            return;
        }
        let open = self.open.as_ref().map(|open| open.summary.key.clone());
        let mut hosts: HashMap<model::EnvId, WatchedHost> = HashMap::new();
        for env in self.envs.iter().filter(|env| !env.id().is_local()) {
            hosts.insert(env.id(), WatchedHost { env: env.clone(), root: None, pinned: Vec::new(), known: HashMap::new() });
        }
        for summary in &self.summaries {
            if summary.key.env.is_local() || summary.key.harness != HarnessKind::Claude || summary.source.path.is_empty() {
                continue;
            }
            let Some(host) = hosts.get_mut(&summary.key.env) else { continue };
            if host.root.is_none() {
                host.root = claude_projects_root(&summary.source.path);
            }
            // The open session has a poll of its own; its file is still a known one.
            let followed = open.as_ref() == Some(&summary.key);
            if !followed && self.placements.get(&summary.key).is_some_and(|p| p.pinned) {
                host.pinned.push(summary.source.path.clone());
            }
            host.known.insert(summary.source.path.clone(), (summary.key.clone(), (!followed).then_some(summary.source.size)));
        }
        if hosts.is_empty() {
            return;
        }
        self.polling_pinned = true;
        let task = cx.background_spawn(async move {
            let mut seen = Vec::new();
            let mut new_sessions = Vec::new();
            let mut written = Vec::new();
            for host in hosts.into_values() {
                if let Ok(stamps) = other_stamps(&*host.env) {
                    written.extend(stamps.into_iter().map(|(harness, ms)| (host.env.clone(), harness, ms)));
                }
                if host.root.is_none() && host.pinned.is_empty() {
                    continue;
                }
                let paths: Vec<&str> = host.pinned.iter().map(String::as_str).collect();
                let Ok(stats) = remote_stats(&*host.env, host.root.as_deref(), &paths) else { continue };
                let unknown: Vec<String> = stats.keys().filter(|path| !host.known.contains_key(*path)).cloned().collect();
                if !unknown.is_empty() {
                    new_sessions.push((host.env.clone(), unknown));
                }
                let grown: Vec<(SessionKey, String, u64, i64)> = stats
                    .iter()
                    .filter_map(|(path, &(now_size, modified_ms))| {
                        let (key, size) = host.known.get(path)?;
                        (size.is_some_and(|size| size != now_size)).then(|| (key.clone(), path.clone(), now_size, modified_ms))
                    })
                    .collect();
                if grown.is_empty() {
                    continue;
                }
                let reads: Vec<(String, ReadRange)> = grown.iter().map(|(_, path, _, _)| (path.clone(), ReadRange::Tail(PINNED_TAIL_BYTES))).collect();
                for ((key, _, size, modified_ms), tail) in grown.into_iter().zip(host.env.read_many(&reads)) {
                    let Ok(tail) = tail else { continue };
                    seen.push((key, WatchedRemote { size, modified_ms, turn: history::turn_of_tail(&tail) }));
                }
            }
            (seen, new_sessions, written)
        });
        cx.spawn(async move |this, cx| {
            let (seen, new_sessions, written) = task.await;
            this.update(cx, |this, cx| {
                this.polling_pinned = false;
                // A harness that wrote since the last look: its history on the host again.
                for (env, harness, ms) in written {
                    let key = (env.id(), harness.id().to_owned());
                    if this.remote_written.get(&key).is_some_and(|&before| before >= ms) {
                        continue;
                    }
                    this.remote_written.insert(key, ms);
                    if let Some(source) = history::source_for(&harness) {
                        this.scan_source(env, source, cx);
                    }
                }
                // A file the scan leaves out (a session without messages) asks only once.
                for (env, paths) in new_sessions {
                    let mut fresh = false;
                    for path in paths {
                        fresh |= this.remote_unknown.insert(path);
                    }
                    if fresh && let Some(source) = history::source_for(&HarnessKind::Claude) {
                        this.scan_source(env, source, cx);
                    }
                }
                if seen.is_empty() {
                    return;
                }
                this.remote_watch.extend(seen);
                this.apply_remote_watch(false);
                this.rebuild_rows();
                this.check_attention();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Puts what the poll learnt into the rows, where it is newer than the last scan.
    /// `fresh` rows come straight from the library: one that caught up with the poll ends
    /// its entry. Other rows may already carry what the poll saw.
    fn apply_remote_watch(&mut self, fresh: bool) {
        let watch = &mut self.remote_watch;
        for summary in &mut self.summaries {
            let Some(seen) = watch.get(&summary.key) else { continue };
            if summary.source.size >= seen.size {
                if fresh {
                    // A scan caught up with it.
                    watch.remove(&summary.key);
                }
                continue;
            }
            summary.turn = seen.turn.or(summary.turn);
            summary.source.size = seen.size;
            summary.source.modified_ms = summary.source.modified_ms.max(seen.modified_ms);
            summary.updated_ms = summary.updated_ms.max(seen.modified_ms);
        }
    }

    /// Opens a session the user picked: the history records the visit and the places
    /// after the shown one are given up.
    fn open_session(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&key) && (self.open.is_some() || self.loading) {
            return;
        }
        self.history.visit(key.clone());
        self.show_session(key, cx);
    }

    /// Opens a session the history picked, without recording a visit: the forward places
    /// stay, so Alt+Left and Alt+Right keep walking the same list.
    fn open_session_from_history(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        self.show_session(key, cx);
    }

    /// Walks the sessions opened before or after the shown one, skipping the ones the
    /// library no longer has.
    fn navigate_sessions(&mut self, step: isize, cx: &mut Context<Self>) {
        loop {
            let key = if step < 0 { self.history.go_back() } else { self.history.go_forward() };
            let Some(key) = key else {
                cx.notify();
                return;
            };
            if self.summaries.iter().any(|summary| summary.key == key) {
                self.open_session_from_history(key, cx);
                return;
            }
        }
    }

    /// Switches to the session visited most recently before this one: Ctrl+Tab again
    /// toggles back to the one just left. Sessions the library no longer has are skipped.
    fn switch_recent_session(&mut self, cx: &mut Context<Self>) {
        let mut skip = self.selected.clone();
        loop {
            let Some(key) = self.history.previous(skip.as_ref()) else {
                return;
            };
            if self.summaries.iter().any(|summary| summary.key == key) {
                self.open_session_from_history(key, cx);
                return;
            }
            skip = Some(key);
        }
    }

    /// Scrolls the conversation to its previous (up) or next (down) prompt, at the top of
    /// the view; at the first or last prompt it stays there.
    fn jump_prompt(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(open) = &self.open else {
            return;
        };
        let prompts: Vec<usize> = open.items.iter().enumerate().filter(|(_, item)| item.prompt.is_some()).map(|(ix, _)| ix).collect();
        let (Some(&first), Some(&last)) = (prompts.first(), prompts.last()) else {
            return;
        };
        let top = open.list.logical_scroll_top().item_ix;
        let target = step_prompt_index(&prompts, top, step).unwrap_or(if step < 0 { first } else { last });
        open.list.pause_following_tail();
        open.list.scroll_to(ListOffset { item_ix: target, offset_in_item: px(0.) });
        cx.notify();
    }

    fn show_session(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        mark_read(&mut self.unread, &key);
        // A branch begun in another session is given up.
        self.branch = self.branch.take().filter(|(branched, ..)| *branched == key);
        self.turn_view = self.turn_view.take().filter(|view| view.key() == &key);
        self.spend_view = None;
        self.project_menu = false;
        self.project_menu_closed_at = None;
        self.selected = Some(key.clone());
        // Another session has other items: a find bar left over the last one means nothing
        // here.
        if self.open.as_ref().is_none_or(|open| open.summary.key != key) {
            self.find_bar.close();
        }
        // The user went to another session: the one a finished turn wanted to show again
        // stays where it is.
        if self.pending_open.as_ref().is_some_and(|pending| *pending != key) {
            self.pending_open = None;
        }
        // A finished turn of the session read again stays on screen until the history that
        // holds it is read: without it the rows of the turn were empty for as long as the
        // reading took (a second over SSH), and the conversation looked wiped.
        let reloading = self.open.as_ref().is_some_and(|open| open.summary.key == key);
        // Another session's file, diff or commit is not this one's to show. A session opened
        // because its turn of the window ended (a new one, a branch) keeps what the user
        // opened while it ran.
        let turn_ended = self.runs.iter().any(|run| run.finished && run.key == key);
        if !reloading && !turn_ended {
            self.preview = None;
            self.diff_view = None;
            self.commit_view = None;
        }
        self.runs.retain(|run| !run.finished || (reloading && run.key == key));
        let (Some(summary), Some(env)) = (self.summary(&key).cloned(), self.env_for(&key.env)) else {
            cx.notify();
            return;
        };
        self.load_generation += 1;
        let generation = self.load_generation;
        self.loading = true;
        self.load_error = None;
        self.error_details = false;
        let asked_at = std::time::Instant::now();
        let cache = self.cache_dir.join("remote");
        let library = self.library.clone();
        let dropped = self.dropped_prompt(&summary.key);
        let reader = (summary.key.harness == HarnessKind::Claude).then(|| self.reader_for(&summary.key, summary.source.size));
        let kept = reader.clone();
        // Git is asked beside the reading: a process or two, while the history is parsed.
        let git_env = env.clone();
        let git_cwd = summary.cwd.clone();
        let git_task = cx.background_spawn(async move { git_cwd.as_deref().and_then(|cwd| git_env.git_info(cwd)) });
        let task = cx.background_spawn(async move {
            // A Claude Code session read before reads on from where it stopped.
            let (mut transcript, offset) = match &kept {
                Some(reader) => {
                    let mut follower = reader.lock().map_err(|_| "reader poisoned".to_owned())?;
                    let path = summary.source.path.as_str();
                    match follower.as_mut().filter(|f| f.path() == path) {
                        Some(f) => {
                            f.read_on(&*env).map_err(|e| e.to_string())?;
                        }
                        None => *follower = Some(history::ClaudeFollower::open(&*env, path).map_err(|e| e.to_string())?),
                    }
                    let f = follower.as_ref().ok_or_else(|| "no reader".to_owned())?;
                    (f.transcript(), f.offset())
                }
                None => {
                    let source = history::source_for(&summary.key.harness).ok_or_else(|| "no reader for this harness".to_owned())?;
                    (source.load(&*env, &summary, &cache).map_err(|e| e.to_string())?, 0)
                }
            };
            // A prompt the user dropped is left out until the next turn resumes before it.
            if let Some(prompt) = &dropped {
                transcript.hide_failed_turn(prompt);
            }
            let items = display::items(&transcript);
            let mut breakdown = ContextBreakdown::of(&transcript);
            let memory_tokens = history::memory_tokens(&*env, &summary);
            breakdown.take_memory(memory_tokens);
            let changes = transcript.changes();
            let tasks = transcript.tasks(false);
            let turns = transcript.turn_files();
            let search_text = transcript.search_text_ends(INDEX_TEXT_BYTES);
            let started = transcript.started_sessions();
            Ok::<_, String>((summary, Loaded { transcript, offset, items, breakdown, memory_tokens, changes, tasks, turns, search_text, started }))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            // The index is written after the session shows: the library may be busy.
            if let Ok((summary, loaded)) = &result {
                let (summary, text, started) = (summary.clone(), loaded.search_text.clone(), loaded.started.clone());
                let library = library.clone();
                cx.background_spawn(async move {
                    if let Ok(library) = library.lock() {
                        let _ = library.index_session(&summary, &text);
                        let _ = library.set_started(&summary.key, &started);
                    }
                })
                .detach();
            }
            this.update(cx, |this, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok((summary, mut loaded)) => {
                        log::info!("session {} shown in {} ms", summary.key.id, asked_at.elapsed().as_millis());
                        // A harness may write the answer a moment after its turn ends (OpenCode
                        // and Antigravity were seen to): the finished turn stays on screen, and
                        // the history is read again, rather than the answer vanishing.
                        if let Some(run) = this.runs.iter_mut().find(|run| run.finished && run.key == summary.key)
                            && run.history_waits < HISTORY_WAITS
                            && let Some(mark) = run.turn.as_ref().and_then(answer_mark)
                            && !holds_answer(&loaded.transcript, &mark)
                        {
                            run.history_waits += 1;
                            let key = summary.key.clone();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                                this.update(cx, |this, cx| {
                                    if this.selected.as_ref() == Some(&key) && this.runs.iter().any(|run| run.finished && run.key == key) {
                                        this.selected = None;
                                        // Reading the session again is not a new visit.
                                        this.show_session(key, cx);
                                    }
                                })
                                .ok();
                            })
                            .detach();
                            cx.notify();
                            return;
                        }
                        this.load_retry = None;
                        this.ide = None;
                        // An orchestrator session opened now hangs the children it started
                        // in another harness under it at once, before the index catches up.
                        let key = summary.key.clone();
                        let mut kept: Vec<String> = this.started.iter().filter(|(parent, _)| parent == &key).map(|(_, title)| title.clone()).collect();
                        let mut fresh = loaded.started.clone();
                        kept.sort();
                        fresh.sort();
                        if kept != fresh {
                            this.started.retain(|(parent, _)| parent != &key);
                            this.started.extend(loaded.started.iter().cloned().map(|title| (key.clone(), title)));
                            this.rebuild_rows();
                        }
                        // The history now holds the finished turn kept on screen meanwhile.
                        this.runs.retain(|run| !run.finished);
                        // A turn the window still runs in this session shows after the history
                        // it began on; the history on disk already has part of it.
                        let running = this.runs.iter().find(|run| !run.key.id.is_empty() && run.key == summary.key);
                        let live_items = running.map_or(0, |run| run.items.len());
                        if let Some(run) = running {
                            // A turn begun in a session the user had left has no known base:
                            // its prompt is found in the history, which may already hold it.
                            let base = if run.base_items == usize::MAX {
                                live_turn_start(&loaded.items, run.started_ms, &run.spec.prompt).unwrap_or(usize::MAX)
                            } else {
                                run.base_items
                            };
                            loaded.items.truncate(base);
                        }
                        this.switch_composer(Some(&summary), cx);
                        let list = conversation_list(loaded.items.len() + live_items);
                        this.watch_scroll(&list, cx);
                        // The same session read again after a turn of the window keeps the
                        // place the reader was at; a session opened anew shows its end and
                        // follows it, as the list does from the start.
                        let before = this.open.as_ref().filter(|open| open.summary.key == summary.key).map(|open| &open.list);
                        let same = before.is_some();
                        if let Some(before) = before
                            && !before.is_following_tail()
                        {
                            list.scroll_to(before.logical_scroll_top());
                        }
                        // The same session read again keeps its blocks open and its selection.
                        if !same {
                            this.forget_view_state();
                        }
                        this.open = Some(OpenSession {
                            summary,
                            model: loaded.transcript.model.clone(),
                            usage: loaded.transcript.total_usage,
                            cost_usd: loaded.transcript.cost_usd,
                            last_call_ms: loaded.transcript.last_call_ms,
                            last_request_ms: loaded.transcript.last_request_ms,
                            last_usage: loaded.transcript.last_usage,
                            usage_by_model: loaded.transcript.usage_by_model.clone(),
                            items: Arc::new(loaded.items),
                            list,
                            breakdown: loaded.breakdown,
                            changes: loaded.changes,
                            tasks: loaded.tasks,
                            turns: Arc::new(loaded.turns),
                            git: None,
                            follower: reader.clone().unwrap_or_default(),
                            shown_offset: loaded.offset,
                            memory_tokens: loaded.memory_tokens,
                            exact: None,
                            exact_busy: false,
                            failed: loaded.transcript.failed_turn.clone(),
                            run: None,
                        });
                        // A find bar open while the same session is read again finds its
                        // matches in the items just read.
                        if this.find_bar.is_open()
                            && let Some(items) = this.open.as_ref().map(|open| open.items.clone())
                        {
                            this.find_bar.recompute(&items);
                        }
                        // Each session read (a turn may have added a server) reads the
                        // extensions again, while the panel is open.
                        this.extensions_of = None;
                        this.look_for_ide(cx);
                        this.look_at_plan(false, cx);
                        // A session whose cache is kept while away, its last turn run elsewhere.
                        this.keep_from_history(cx);
                        cx.spawn(async move |this, cx| {
                            let git = git_task.await;
                            this.update(cx, |this, cx| {
                                if this.load_generation == generation
                                    && let Some(open) = &mut this.open
                                {
                                    open.git = git;
                                    cx.notify();
                                }
                            })
                            .ok();
                        })
                        .detach();
                    }
                    Err(error) => {
                        // What was typed for the session left stays with it.
                        this.switch_composer(None, cx);
                        this.open = None;
                        this.load_error = Some(error);
                        // Loaded again later by itself; the same session's failures space
                        // the tries out.
                        let key = this.selected.clone();
                        if let Some(key) = key {
                            let before = this.load_retry.as_ref().filter(|(failed, _)| *failed == key).map(|(_, retry)| retry);
                            this.load_retry = Some((key, Retry::after(before)));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn toggle_row(&mut self, row: &Row, cx: &mut Context<Self>) {
        match &row.kind {
            TreeNodeKind::Folder(id) => {
                let _ = self.lib().set_folder_collapsed(*id, !row.collapsed);
                self.reload(cx);
            }
            kind => {
                let id = TreeNode {
                    kind: kind.clone(),
                    label: String::new(),
                    detail: None,
                    collapsed: false,
                    pinned: false,
                    updated_ms: 0,
                    children: Vec::new(),
                    start: None,
                    harness: None,
                }
                .collapse_id();
                if !self.collapsed.remove(&id) {
                    self.collapsed.insert(id);
                }
                self.save_collapsed();
                self.rebuild_rows();
                cx.notify();
            }
        }
    }

    fn set_sort(&mut self, sort: SortOrder, cx: &mut Context<Self>) {
        self.sort = sort;
        let _ = self.lib().set_setting("sort", sort.id());
        self.rebuild_rows();
        cx.notify();
    }

    /// A button of the sessions pane's footer that opens its list.
    fn footer_button(&self, menu: FooterMenu, label: &str, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = *cx.global::<Theme>();
        let (id, tip) = match menu {
            FooterMenu::Sort => ("sort", t("menu.sort")),
            FooterMenu::Group => ("group", t("menu.group")),
        };
        let open = self.footer_menu == Some(menu);
        // A long choice is cut short with an ellipsis; the arrow stays.
        let full = format!("{tip}: {label}");
        div()
            .id(id)
            .relative()
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(24.))
            .px(px(8.))
            .min_w_0()
            .when(menu == FooterMenu::Sort, |this| this.flex_none())
            .overflow_hidden()
            .rounded(px(6.))
            .text_size(px(12.))
            .text_color(theme.text_secondary)
            .hover(|style| style.bg(theme.hover))
            .when(open, |this| this.bg(theme.hover))
            .child(div().min_w_0().truncate().child(label.to_owned()))
            .child(div().flex_none().text_size(px(10.)).child("▾"))
            .tooltip(move |_, cx| tooltip(full.clone(), None, cx))
            .child(self.footer_anchors[menu as usize].canvas())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.footer_menu = if this.footer_menu == Some(menu) { None } else { Some(menu) };
                cx.notify();
            }))
    }

    /// The open list of the footer, above its button.
    fn render_footer_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let menu = self.footer_menu?;
        let bounds = self.footer_anchors[menu as usize].bounds()?;
        let rows: Vec<(String, bool)> = match menu {
            FooterMenu::Sort => SortOrder::ALL.iter().map(|sort| (t(&format!("sort.{}", sort.id())).to_owned(), *sort == self.sort)).collect(),
            FooterMenu::Group => {
                Grouping::ALL.iter().map(|grouping| (t(&format!("group.{}", grouping.id())).to_owned(), *grouping == self.grouping)).collect()
            }
        };
        let title = match menu {
            FooterMenu::Sort => t("menu.sort"),
            FooterMenu::Group => t("menu.group"),
        };
        let list = div()
            .id("footer-menu")
            .min_w(bounds.size.width.max(px(200.)))
            .p(px(4.))
            .rounded(px(9.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.footer_menu = None;
                cx.notify();
            }))
            .child(div().px(px(10.)).pt(px(4.)).pb(px(6.)).text_size(px(11.)).text_color(theme.text_muted).child(title.to_owned()))
            .children(rows.into_iter().enumerate().map(|(ix, (label, chosen))| {
                div()
                    .id(("footer-menu-row", ix))
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(chosen, |this| this.bg(theme.selection).text_color(theme.text))
                    .when(!chosen, |this| this.text_color(theme.text_secondary).hover(|style| style.bg(theme.selection_hover)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.footer_menu = None;
                        match menu {
                            FooterMenu::Sort => this.set_sort(SortOrder::ALL[ix], cx),
                            FooterMenu::Group => this.set_grouping(Grouping::ALL[ix], cx),
                        }
                    }))
            }));
        // The footer sits at the bottom: the list opens upwards.
        let at = point(bounds.left(), bounds.top() - px(4.));
        Some(deferred(anchored().anchor(Anchor::BottomLeft).position(at).snap_to_window_with_margin(px(8.)).child(list)).with_priority(2).into_any_element())
    }

    fn new_folder(&mut self, cx: &mut Context<Self>, window: &mut Window) {
        let id = self.lib().create_folder(None, t("new_folder"));
        if let Ok(id) = id {
            self.reload(cx);
            self.renaming = Some((RenameTarget::Folder(id), TextField::from_text(t("new_folder"))));
            if let Some((_, field)) = &mut self.renaming {
                field.select_all();
            }
            self.rename_focus.focus(window, cx);
        }
    }

    fn start_rename(&mut self, row: &Row, window: &mut Window, cx: &mut Context<Self>) {
        let target = match &row.kind {
            TreeNodeKind::Folder(id) => RenameTarget::Folder(*id),
            TreeNodeKind::Session(key) => RenameTarget::Session(key.clone()),
            TreeNodeKind::Group(_) | TreeNodeKind::More(..) => return,
        };
        let mut field = TextField::from_text(row.label.to_string());
        field.select_all();
        self.renaming = Some((target, field));
        self.rename_scroll = ScrollHandle::new();
        self.rename_focus.focus(window, cx);
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        if let Some((target, field)) = self.renaming.take() {
            let name = field.text.trim().to_owned();
            let fallback = match &target {
                RenameTarget::Session(key) => is_picture_fallback(self.summaries.iter().find(|s| &s.key == key), &name),
                RenameTarget::Folder(_) => false,
            };
            {
                let library = self.lib();
                match target {
                    RenameTarget::Folder(id) if !name.is_empty() => {
                        let _ = library.rename_folder(id, &name);
                    }
                    RenameTarget::Session(key) if !fallback => {
                        let _ = library.rename_session(&key, Some(&name));
                    }
                    _ => {}
                }
            }
            self.reload(cx);
        }
    }

    fn rename_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "enter" => self.commit_rename(cx),
            "escape" => {
                self.renaming = None;
                cx.notify();
            }
            _ => {
                if let Some((_, field)) = &mut self.renaming
                    && field.key_with_clipboard(event, false, cx)
                {
                    if !field.has_selection() {
                        let max = self.rename_scroll.max_offset().x;
                        if max > px(0.) {
                            let ratio = if field.text.is_empty() { 0. } else { field.caret() as f32 / field.text.len() as f32 };
                            self.rename_scroll.set_offset(point(-max * ratio, px(0.)));
                        }
                    } else {
                        self.rename_scroll.set_offset(point(px(0.), px(0.)));
                    }
                    cx.notify();
                }
            }
        }
        cx.stop_propagation();
    }

    fn search_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mut immediate = false;
        match event.keystroke.key.as_str() {
            "escape" => {
                self.search = TextField::from_text("");
                self.focus.focus(window, cx);
                immediate = true;
            }
            "enter" => {
                if !self.search_pending
                    && let Some(Row { kind: TreeNodeKind::Session(key), .. }) = self.rows.first().cloned()
                {
                    self.mission = None;
                    self.open_session(key, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                immediate = true;
            }
            "down" => {
                if let Some(Row { kind: TreeNodeKind::Session(key), .. }) = self.rows.first().cloned() {
                    self.mission = None;
                    self.open_session(key, cx);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            _ => {
                if !self.search.key_with_clipboard(event, false, cx) {
                    return;
                }
            }
        }
        self.start_search(immediate, cx);
        cx.stop_propagation();
        cx.notify();
    }

    /// Searches the library asynchronously without blocking the UI thread or locking the shared
    /// library mutex: rapid typing is debounced, and any in-flight SQLite query is cancelled
    /// via `SearchCancel` when a new keystroke arrives. Shown results stay until fresh ones land.
    fn start_search(&mut self, immediate: bool, cx: &mut Context<Self>) {
        self.search_seq += 1;
        let seq = self.search_seq;
        if let Some(prev) = self.search_cancel.take() {
            prev.cancel();
        }
        let query = self.search.text.trim().to_owned();
        if query.is_empty() {
            self.search_pending = false;
            let searched = self.hits.take().is_some();
            self.rebuild_rows();
            // Back from the search, the tree shows the session opened from it.
            if searched {
                self.show_selected_in_tree();
            }
            return;
        }
        let cancel = library::SearchCancel::new();
        self.search_cancel = Some(cancel.clone());
        self.search_pending = true;
        let library = self.library.clone();
        let db_path = self.search_db_path.clone();
        let asked = query.clone();
        cx.spawn(async move |this, cx| {
            if !immediate {
                cx.background_executor().timer(std::time::Duration::from_millis(180)).await;
                let still_current = this.read_with(cx, |this, _| this.search_seq == seq).unwrap_or(false);
                if !still_current {
                    return;
                }
            }
            let hits = cx
                .background_spawn(async move {
                    if let Some(path) = db_path {
                        library::search_at(&path, &asked, 200, &cancel).ok()
                    } else {
                        library.lock().ok().and_then(|lib| lib.search(&asked, 200).ok())
                    }
                })
                .await;
            let Some(mut hits) = hits else {
                let _ = this.update(cx, |this, cx| {
                    if this.search_seq == seq {
                        this.search_pending = false;
                        cx.notify();
                    }
                });
                return;
            };
            this.update(cx, |this, cx| {
                if this.search_seq == seq {
                    this.search_pending = false;
                    if let Some((ranked, order)) = &this.ranked
                        && *ranked == query
                    {
                        keep_ranking(&mut hits, order);
                    }
                    this.hits = Some(hits);
                    this.rebuild_rows();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Whether the shortcuts of the conversation reach it: no dialog, menu or panel over
    /// it holds the keys.
    fn conversation_keys_free(&self, window: &Window, cx: &App) -> bool {
        self.settings.is_none()
            && self.new_session.is_none()
            && self.transfer.is_none()
            && self.ssh_form.is_none()
            && self.viewer.is_none()
            && self.mission.is_none()
            && self.quit_ask.is_none()
            && self.skill_ask.is_none()
            && self.command_modal.is_none()
            && self.renaming.is_none()
            && self.context_menu.is_none()
            && !self.search_focus.is_focused(window)
            && !self.terminal_focused(window, cx)
    }

    /// Window shortcuts that work wherever the focus is, before text fields see the key.
    fn root_capture_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if self.ssh_form.is_some() {
            return;
        }
        if self.transfer.as_ref().is_some_and(|d| d.has_key_focus(window)) { return; }
        if stroke.key == "escape" && self.context_menu.is_some() {
            self.context_menu = None;
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // The project menu keeps Escape before anything else takes it: a turn at work would
        // otherwise stop, and the menu would stay open.
        if stroke.key == "escape" && self.project_menu && self.settings.is_none() && self.viewer.is_none() && self.mission.is_none() {
            self.project_menu = false;
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Escape closes the find bar of the conversation before a turn at work ever stops,
        // and Ctrl+F (Cmd+F) opens it over the open conversation.
        if stroke.key == "escape" && self.find_bar.is_open() && self.find_bar_keys_free() {
            self.close_find(window, cx);
            cx.stop_propagation();
            return;
        }
        if (stroke.modifiers.control || stroke.modifiers.platform)
            && !stroke.modifiers.alt
            && !stroke.modifiers.shift
            && stroke.key == "f"
            && self.find_bar_available()
        {
            self.open_find(window, cx);
            cx.stop_propagation();
            return;
        }
        // Alt+Up and Alt+Down walk the prompts of the conversation; Alt+Left and Alt+Right
        // walk the sessions opened lately, and Ctrl+Tab toggles the last two.
        if self.conversation_keys_free(window, cx) {
            let alt = stroke.modifiers.alt && !stroke.modifiers.control && !stroke.modifiers.shift;
            let plain = stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.shift;
            if alt && stroke.key == "up" && self.open.is_some() {
                self.jump_prompt(-1, cx);
                cx.stop_propagation();
                return;
            }
            if alt && stroke.key == "down" && self.open.is_some() {
                self.jump_prompt(1, cx);
                cx.stop_propagation();
                return;
            }
            if alt && stroke.key == "left" {
                self.navigate_sessions(-1, cx);
                cx.stop_propagation();
                return;
            }
            if alt && stroke.key == "right" {
                self.navigate_sessions(1, cx);
                cx.stop_propagation();
                return;
            }
            if plain && stroke.key == "tab" {
                self.switch_recent_session(cx);
                cx.stop_propagation();
                return;
            }
        }
        if stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.shift && stroke.key == "`" {
            self.toggle_terminal(window, cx);
            cx.stop_propagation();
            return;
        }
        // Ctrl+B hides the left pane or shows it, Ctrl+Alt+B the right one. The terminal
        // keeps Ctrl+B for its programs.
        if stroke.modifiers.control && !stroke.modifiers.shift && stroke.key == "b" && !self.terminal_focused(window, cx) {
            self.toggle_pane(if stroke.modifiers.alt { Side::Right } else { Side::Left }, cx);
            cx.stop_propagation();
            return;
        }
        let primary = stroke.modifiers.control || stroke.modifiers.platform;
        if self.command_modal.is_some() {
            if primary && !stroke.modifiers.alt && !stroke.modifiers.shift {
                if stroke.key == "c" && self.copy_command_modal_selection(cx) {
                    cx.stop_propagation();
                    return;
                }
                if stroke.key == "a" && self.select_all_command_modal(cx) {
                    cx.stop_propagation();
                    return;
                }
            }
            return;
        }
        // Ctrl+C copies what is selected in the conversation. The composer keeps the
        // focus while the reader selects: its own selection, if any, goes first. Other
        // fields and the terminal copy their own text.
        let here = (self.composer_focus.is_focused(window) && !self.composer.has_selection()) || self.focus.is_focused(window);
        if primary
            && !stroke.modifiers.alt
            && !stroke.modifiers.shift
            && stroke.key == "c"
            && here
            && self.copy_selection(cx)
        {
            cx.stop_propagation();
        }
    }

    fn root_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        let primary = stroke.modifiers.control || stroke.modifiers.platform;
        // The SSH hosts dialog keeps the keys: none reaches the window behind it.
        if self.ssh_form.is_some() {
            if stroke.key == "escape" {
                self.close_ssh_hosts(cx);
            }
            return;
        }
        if stroke.key == "escape" && self.command_modal.take().is_some() {
            cx.notify();
            return;
        }
        if stroke.key == "escape" && self.viewer.take().is_some() {
            cx.notify();
            return;
        }
        if stroke.key == "escape" && self.mission.take().is_some() {
            cx.notify();
            return;
        }
        if stroke.key == "escape" && self.settings.is_some() {
            self.close_settings(cx);
            return;
        }
        if primary && stroke.modifiers.shift && stroke.key == "m" {
            self.toggle_mission(cx);
            return;
        }
        if primary && stroke.key == "," {
            self.open_settings(settings_view::SettingsPage::General, window, cx);
            return;
        }
        if stroke.key == "escape"
            && (self.commit_view.take().is_some()
                || self.diff_view.take().is_some()
                || self.preview.is_some()
                || self.turn_view.take().is_some()
                || self.spend_view.take().is_some())
        {
            self.preview = None;
            cx.notify();
            return;
        }
        if primary && (stroke.key == "k" || stroke.key == "f") {
            self.show_pane(Side::Left, cx);
            self.search_focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Moves a dragged session or folder onto a row: into a folder, before a session, or
    /// out to the top level over a group.
    fn drop_on(&mut self, item: &DragItem, target: &Row, cx: &mut Context<Self>) {
        // The recent sessions are copies of rows that are in the tree too: nothing goes there.
        if target.recent {
            return;
        }
        // A pinned session stays on top wherever it is filed: dragged out of the pinned
        // group, it is unpinned so it shows where it was dropped.
        let into_pinned = match &target.kind {
            TreeNodeKind::Group(id) => id == library::PINNED_GROUP,
            TreeNodeKind::Session(other) => self.placements.get(other).is_some_and(|p| p.pinned),
            _ => false,
        };
        if let DragItem::Session(key, _) = item
            && !into_pinned
            && self.placements.get(key).is_some_and(|p| p.pinned)
        {
            let _ = self.lib().set_pinned(key, false);
        }
        match (item, &target.kind) {
            (DragItem::Session(key, _), TreeNodeKind::Folder(folder)) => {
                let position = -(now_ms() as f64); // On top of the folder in manual order.
                let _ = self.lib().move_session(key, Some(*folder), position);
            }
            (DragItem::Session(key, _), TreeNodeKind::Group(_)) => {
                let position = self.placements.get(key).map_or(0., |p| p.position);
                let _ = self.lib().move_session(key, None, position);
            }
            (DragItem::Session(key, _), TreeNodeKind::Session(before)) if key != before => {
                let folder = self.placements.get(before).and_then(|p| p.folder);
                // Renumber the siblings of the target in their shown order, the dragged one
                // just before the target.
                let mut order: Vec<SessionKey> = Vec::new();
                let target_depth = target.depth;
                if let Some(start) = self.rows.iter().position(|row| row.kind == target.kind) {
                    let mut begin = start;
                    while begin > 0 && self.rows[begin - 1].depth >= target_depth {
                        begin -= 1;
                    }
                    for row in &self.rows[begin..] {
                        if row.depth < target_depth {
                            break;
                        }
                        if row.depth == target_depth
                            && let TreeNodeKind::Session(k) = &row.kind
                            && k != key
                        {
                            if k == before {
                                order.push(key.clone());
                            }
                            order.push(k.clone());
                        }
                    }
                }
                {
                    let library = self.lib();
                    for (index, k) in order.iter().enumerate() {
                        let _ = library.move_session(k, folder, index as f64);
                    }
                }
                if self.sort != SortOrder::Manual {
                    self.set_sort(SortOrder::Manual, cx);
                }
            }
            (DragItem::Folder(id, _), TreeNodeKind::Folder(parent)) if id != parent => {
                let _ = self.lib().move_folder(*id, Some(*parent), now_ms() as f64);
            }
            (DragItem::Folder(id, _), TreeNodeKind::Group(_)) => {
                let _ = self.lib().move_folder(*id, None, now_ms() as f64);
            }
            _ => return,
        }
        self.reload(cx);
    }

    /// Forgets which blocks of the conversation are open and what is selected in it: they
    /// name items by their place, which in another session are other items.
    pub(super) fn forget_view_state(&mut self) {
        self.open_runs.clear();
        self.open_calls.clear();
        self.open_thinking.clear();
        self.command_modal = None;
        self.copied_command = None;
        self.open_summaries.clear();
        self.selection = None;
        self.find_bar.close();
        self.project_menu = false;
        self.project_menu_closed_at = None;
    }

    fn toggle_extensions(&mut self, cx: &mut Context<Self>) {
        // The press on the button closed the panel already (a press outside it): the click
        // that follows must not open it again.
        if self.extensions_closed_at.take().is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(500)) {
            return;
        }
        self.extensions_open = !self.extensions_open;
        self.extensions_measures = 0;
        // Opened again, the panel reads again: a server added since then shows.
        if self.extensions_open {
            self.extensions_of = None;
        }
        self.want_extensions(cx);
        cx.notify();
    }

    /// Reads the extensions of the open session while the panel is open, unless they are
    /// read (or being read) for its place already.
    fn want_extensions(&mut self, cx: &mut Context<Self>) {
        if !self.extensions_open {
            return;
        }
        let place = self.open.as_ref().map(|open| (open.summary.key.env.clone(), open.summary.key.harness.clone(), open.summary.cwd.clone()));
        if place != self.extensions_of {
            self.extensions = None;
            self.extensions_of = place;
            self.load_extensions(cx);
        }
    }

    /// Reads the open session's extensions again: a skill or server added since shows.
    fn reload_extensions(&mut self, cx: &mut Context<Self>) {
        self.extensions = None;
        self.extensions_measures = 0;
        self.load_extensions(cx);
        cx.notify();
    }

    fn load_extensions(&mut self, cx: &mut Context<Self>) {
        let Some(asked) = self.extensions_of.clone() else { return };
        let Some(env) = self.env_for(&asked.0) else { return };
        let (harness, cwd) = (asked.1.clone(), asked.2.clone());
        let task = cx.background_spawn(async move {
            extensions::list(&*env, &harness, cwd.as_deref()).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // The answer for a session left since then is not this one's.
                if this.extensions_of.as_ref() == Some(&asked) {
                    this.extensions = Some(result);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The setting for changing the project's shared Claude Code settings.
    fn shared_settings(&self) -> extensions::SharedSettings {
        extensions::SharedSettings::from_setting(self.lib().setting("claude.shared_settings").as_deref())
    }

    /// Says what a switch did, and reads the list again.
    fn report_extension_switch(&mut self, extension: &Extension, enabled: bool, blocked: bool, cx: &mut Context<Self>) {
        self.status = Some(if blocked {
            // Only turning on can be left to the shared file: turning off never needs it.
            t("ext.shared_off").replace("{name}", &extension.name)
        } else {
            format!("{} → {}", extension.name, t(if enabled { "ext.on" } else { "ext.off" }))
        });
        self.load_extensions(cx);
    }

    fn toggle_extension(&mut self, extension: &Extension, cx: &mut Context<Self>) {
        if !extension.toggleable {
            return;
        }
        let enabled = !extension.enabled;
        let env = LocalEnvironment::new();
        let claude = history::claude_config_dir(&env, &env.home().unwrap_or_default());
        match extension.kind {
            ExtensionKind::Plugin => match extensions::set_claude_plugin(&claude, &extension.name, enabled) {
                Ok(()) => self.report_extension_switch(extension, enabled, false, cx),
                Err(error) => self.status = Some(format!("{}: {error}", t("error"))),
            },
            ExtensionKind::Skill => {
                let cwd = self.extensions_of.as_ref().and_then(|(_, _, cwd)| cwd.clone());
                let layers = extensions::claude_skill_layers(&claude, cwd.as_deref(), &extension.name);
                let plan = extensions::skill_plan(&layers, extension.scope, enabled, self.shared_settings());
                if plan.ask.is_some() {
                    self.skill_ask = Some(SkillAsk { extension: extension.clone(), enabled, claude, cwd });
                } else {
                    match extensions::apply_claude_skill(&claude, cwd.as_deref(), &extension.name, &plan.changes) {
                        Ok(()) => self.report_extension_switch(extension, enabled, plan.blocked, cx),
                        Err(error) => self.status = Some(format!("{}: {error}", t("error"))),
                    }
                }
            }
            ExtensionKind::Mcp => return,
        }
        cx.notify();
    }

    /// Answers the question about the project's shared settings: `change` changes the file,
    /// `always` also stops asking from now on.
    fn answer_skill_ask(&mut self, change: bool, always: bool, cx: &mut Context<Self>) {
        let Some(ask) = self.skill_ask.take() else { return };
        if always {
            let _ = self.lib().set_setting("claude.shared_settings", extensions::SharedSettings::Always.id());
        }
        let policy = if change { extensions::SharedSettings::Always } else { extensions::SharedSettings::Never };
        let layers = extensions::claude_skill_layers(&ask.claude, ask.cwd.as_deref(), &ask.extension.name);
        let plan = extensions::skill_plan(&layers, ask.extension.scope, ask.enabled, policy);
        match extensions::apply_claude_skill(&ask.claude, ask.cwd.as_deref(), &ask.extension.name, &plan.changes) {
            Ok(()) => self.report_extension_switch(&ask.extension, ask.enabled, plan.blocked, cx),
            Err(error) => self.status = Some(format!("{}: {error}", t("error"))),
        }
        cx.notify();
    }

    /// Asks for a repaint after `delay`, unless one comes sooner already. Renders call it for
    /// moving timers; each render scheduling its own repaint would multiply them without end.
    pub(super) fn repaint_after(&self, delay: std::time::Duration, cx: &mut Context<Self>) {
        let at = std::time::Instant::now() + delay;
        if self.repaint_at.get().is_some_and(|due| due <= at) {
            return;
        }
        self.repaint_at.set(Some(at));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                if this.repaint_at.get() == Some(at) {
                    this.repaint_at.set(None);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Whether the window runs a turn of this session now.
    fn runs_turn_of(&self, key: &SessionKey) -> bool {
        self.runs.iter().any(|run| !run.finished && !run.key.id.is_empty() && run.key == *key)
    }

    /// Whether the window's turn of this session has answered and waits only for what it
    /// runs in the background.
    fn runs_in_background(&self, key: &SessionKey) -> bool {
        self.runs.iter().any(|run| !run.finished && run.resting && !run.background.is_empty() && !run.key.id.is_empty() && run.key == *key)
    }

    /// Pins a session to the group on top, or puts it back where it was. A pinned session
    /// is shown: its group opens and the list goes to it.
    fn toggle_pin(&mut self, key: &SessionKey, cx: &mut Context<Self>) {
        let pinned = self.placements.get(key).is_some_and(|p| p.pinned);
        let _ = self.lib().set_pinned(key, !pinned);
        let placements = self.lib().placements().unwrap_or_default();
        self.placements = placements;
        if !pinned && self.collapsed.remove(&format!("g:{}", library::PINNED_GROUP)) {
            self.save_collapsed();
        }
        self.rebuild_rows();
        if let Some(ix) = self.tree_row_of(&key) {
            self.tree_scroll.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    /// The strip between two panes: drag it to resize the pane, double-click for the default.
    fn render_handle(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let active = self.resizing == Some(side);
        div()
            .id(match side {
                Side::Left => "left-handle",
                Side::Right => "right-handle",
            })
            .flex_none()
            .w(px(EDGE))
            .h_full()
            .flex()
            .justify_center()
            .cursor_col_resize()
            .child(
                div()
                    .w(px(2.))
                    .h_full()
                    .rounded_full()
                    .when(active, |this| this.bg(theme.accent))
                    .when(!active, |this| this.hover(|style| style.bg(theme.border))),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        match side {
                            Side::Left => this.left_width = LEFT_WIDTH,
                            Side::Right => this.right_width = RIGHT_WIDTH,
                        }
                        this.save_layout();
                    } else {
                        this.resizing = Some(side);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    fn resize_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.resizing_terminal {
            if event.pressed_button != Some(MouseButton::Left) {
                self.end_resize(cx);
                return;
            }
            let height = f32::from(window.viewport_size().height);
            let wanted = height - f32::from(event.position.y) - EDGE;
            self.terminal_height = wanted.clamp(TERMINAL_RANGE.0, (height - 220.).max(TERMINAL_RANGE.0));
            cx.notify();
            return;
        }
        let Some(side) = self.resizing else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            // The button came up outside the window.
            self.end_resize(cx);
            return;
        }
        let x = f32::from(event.position.x);
        let width = f32::from(window.viewport_size().width);
        match side {
            Side::Left => self.left_width = (x - EDGE).clamp(LEFT_RANGE.0, LEFT_RANGE.1),
            Side::Right => self.right_width = (width - x - EDGE).clamp(RIGHT_RANGE.0, RIGHT_RANGE.1),
        }
        cx.notify();
    }

    fn end_resize(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.resizing_terminal) {
            let _ = self.lib().set_setting("layout.terminal", &format!("{:.0}", self.terminal_height));
            cx.notify();
        }
        if self.resizing.take().is_some() {
            self.save_layout();
            cx.notify();
        }
    }

    /// Hides a side pane or shows it again; the choice outlives the window.
    fn toggle_pane(&mut self, side: Side, cx: &mut Context<Self>) {
        let (hidden, key) = match side {
            Side::Left => (&mut self.left_hidden, "layout.left_hidden"),
            Side::Right => (&mut self.right_hidden, "layout.right_hidden"),
        };
        *hidden = !*hidden;
        let value = if *hidden { "1" } else { "0" };
        let _ = self.lib().set_setting(key, value);
        cx.notify();
    }

    /// Shows a hidden side pane, for what needs it: the search, the theme editor.
    fn show_pane(&mut self, side: Side, cx: &mut Context<Self>) {
        let hidden = match side {
            Side::Left => self.left_hidden,
            Side::Right => self.right_hidden,
        };
        if hidden {
            self.toggle_pane(side, cx);
        }
    }

    /// The button in a pane's header that folds the pane into its stripe.
    fn hide_pane_button(&self, side: Side, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = *cx.global::<Theme>();
        let (id, keys) = match side {
            Side::Left => ("hide-left", "Ctrl+B"),
            Side::Right => ("hide-right", "Ctrl+Alt+B"),
        };
        icon_button(id, "general/hide", t("panel.hide"), Some(keys.into()), &theme).on_click(cx.listener(
            move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.toggle_pane(side, cx);
            },
        ))
    }

    /// A folded pane: a narrow stripe at the edge of the window with the button that
    /// unfolds it, as the tool window stripes of an IDE.
    fn render_stripe(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let (id, name, label, keys) = match side {
            Side::Left => ("show-left", "own/aiSessions", t("panel.left"), "Ctrl+B"),
            Side::Right => ("show-right", "own/panelRight", t("panel.right"), "Ctrl+Alt+B"),
        };
        island(&theme)
            .flex_none()
            .h_full()
            .w(px(STRIPE_WIDTH))
            .items_center()
            .pt(px(6.))
            .child(stripe_button(id, name, label.into(), Some(keys.into()), false, &theme).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| this.toggle_pane(side, cx),
            )))
    }

    fn save_layout(&self) {
        let _ = self.lib().set_setting("layout.left", &format!("{:.0}", self.left_width));
        let _ = self.lib().set_setting("layout.right", &format!("{:.0}", self.right_width));
    }

    fn report<T>(&mut self, result: std::io::Result<T>, cx: &mut Context<Self>) {
        if let Err(error) = result {
            self.status = Some(format!("{}: {error}", t("error")));
            cx.notify();
        }
    }

    // Left pane ------------------------------------------------------------------------

    fn render_left(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let focused = self.search_focus.is_focused(window);
        let search_box = div()
            .id("search")
            .track_focus(&self.search_focus)
            .on_key_down(cx.listener(Self::search_key))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.search_focus.focus(window, cx);
                cx.notify();
            }))
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(32.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(theme.editor_bg)
            .border_1()
            .border_color(if focused { theme.accent } else { theme.border })
            .child(icon("general/search", &theme))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .items_center()
                    .min_w_0()
                    .h(px(20.))
                    .overflow_hidden()
                    .when(self.search.text.is_empty(), |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .h_full()
                                .flex()
                                .items_center()
                                .whitespace_nowrap()
                                .text_color(theme.text_muted)
                                .child(format!("{}  ·  Ctrl+K", t("search"))),
                        )
                    })
                    .when(!self.search.text.is_empty() || focused, |this| {
                        this.children(text_field_children(&self.search, theme.text, theme.text, text_selection(&theme), theme.caret, 16., focused))
                    }),
            )
            .when(self.search_pending && !self.search.text.trim().is_empty(), |this| {
                this.child(div().flex_none().text_size(px(12.)).text_color(theme.text_muted).child("…"))
            })
            .when(!self.search.text.is_empty(), |this| {
                this.child(
                    div()
                        .id("search-clear")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.hover))
                        .child(icon("general/close", &theme))
                        .tooltip(|_, cx| tooltip(t("search.clear"), Some("Esc".into()), cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.search = TextField::from_text("");
                            this.search_focus.focus(window, cx);
                            this.start_search(true, cx);
                            cx.stop_propagation();
                            cx.notify();
                        })),
                )
            });

        let rank_bar = self.hits.as_ref().filter(|hits| hits.len() > 1).map(|hits| {
            let busy = self.reranking;
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(12.))
                .pb(px(6.))
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(format!("{} {}", hits.len(), t("search.results")))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(
                            chip("rerank", if busy { t("search.ranking").to_owned() } else { format!("{} · {}", t("search.rerank"), self.ranker.label()) }, &theme)
                                .when(busy, |this| this.opacity(0.6))
                                .tooltip(|_, cx| tooltip(t("search.rerank_tip"), None, cx))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.rerank_search(cx))),
                        )
                        .child(
                            chip("ranker", "▾", &theme)
                                .tooltip(|_, cx| tooltip(t("search.ranker_tip"), None, cx))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_ranker_menu(cx))),
                        ),
                )
        });
        let ranker_menu = rank_bar.is_some().then(|| self.render_ranker_menu(&theme, cx)).flatten();
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(40.))
            .px(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(14.)).child(t("sessions"))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(
                        icon_button("mission", "own/grid", t("mission.open"), Some("Ctrl+Shift+M".into()), &theme)
                            .when(self.mission_open(), |this| this.bg(theme.selection_muted))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_mission(cx))),
                    )
                    .child(icon_button("new-session", "general/add", t("new_session"), None, &theme).on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.open_new_session(window, cx),
                    )))
                    .child(icon_button("new-folder", "general/newFolder", t("new_folder"), None, &theme).on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.new_folder(cx, window)),
                    ))
                    .child(icon_button("locate-open", "general/locate", t("tree.locate"), None, &theme).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.locate_open(cx)),
                    ))
                    .child(icon_button("collapse-all", "general/collapseAll", t("tree.collapse_all"), None, &theme).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_collapse_all(cx)),
                    ))
                    .child(icon_button("rescan", "general/refresh", t("refresh"), None, &theme).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| this.rescan(cx),
                    )))
                    .child(self.hide_pane_button(Side::Left, cx)),
            );

        let rows = self.rows.len();
        let tree = list(self.tree_scroll.clone(), cx.processor(|this, ix: usize, window, cx| {
            this.render_row(ix, window, cx)
        }))
        .size_full();

        let count = self.summaries.len();
        let empty = (rows == 0).then(|| {
            div()
                .p(px(16.))
                .text_color(theme.text_muted)
                .child(if self.hits.is_some() {
                    t("no_results")
                } else if self.scanning > 0 {
                    t("scanning")
                } else if self.summaries.is_empty() {
                    t("no_sessions")
                } else {
                    t("no_results")
                })
        });

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(34.))
            .px(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .text_size(px(12.))
            .text_color(theme.text_secondary)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .min_w_0()
                    .child(icon_button("settings", "general/settings", t("settings"), Some("Ctrl+,".into()), &theme).flex_none().on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| match this.settings {
                            Some(_) => this.close_settings(cx),
                            None => this.open_settings(settings_view::SettingsPage::General, window, cx),
                        },
                    )))
                    .child(self.footer_button(FooterMenu::Sort, t(&format!("sort.{}", self.sort.id())), cx))
                    .child(self.footer_button(FooterMenu::Group, t(&format!("group.{}", self.grouping.id())), cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(2.))
                    .children(self.render_update_chip(&theme, cx))
                    .child(chip("ssh", "SSH +", &theme).on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.open_ssh_hosts(true, window, cx),
                    ))),
            );
        let footer_menu = self.render_footer_menu(cx);

        let status_line = if self.scanning > 0 {
            Some(format!("{}  {count} {}", t("scanning"), t("sessions_count")))
        } else {
            // What the window just did shows even when a host cannot be read.
            self.status.clone()
        };
        // A host that cannot be read takes one short line, whatever ssh printed: the tree
        // keeps its room. The whole message is in the line's tooltip.
        let failures = if self.scanning > 0 { Vec::new() } else { self.scan_failure_lines() };
        let failure_box = (!failures.is_empty()).then(|| {
            let more = failures.len().saturating_sub(SHOWN_FAILURES);
            div()
                .px(px(12.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .text_size(px(11.))
                .text_color(theme.text_muted)
                .border_t_1()
                .border_color(theme.border)
                .children(failures.into_iter().take(SHOWN_FAILURES).enumerate().map(|(i, (id, short, full))| {
                    let open = self.failure_open.as_deref() == Some(id.as_str());
                    let copied = full.clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .id(("scan-failure", i))
                                .w_full()
                                .min_w_0()
                                .cursor_pointer()
                                .when(!open, |this| this.truncate())
                                .text_color(theme.warning_mark)
                                .hover(|style| style.underline())
                                .child(short)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.failure_open = if this.failure_open.as_deref() == Some(id.as_str()) { None } else { Some(id.clone()) };
                                    cx.notify();
                                })),
                        )
                        .when(open, |this| {
                            this.child(
                                div()
                                    .id(("scan-failure-text", i))
                                    .max_h(px(220.))
                                    .overflow_y_scroll()
                                    .p(px(8.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(theme.border)
                                    .font_family(MONO)
                                    .text_size(px(10.5))
                                    .text_color(theme.text_secondary)
                                    .child(full),
                            )
                            .child(div().flex().child(chip("scan-failure-copy", t("code.copy"), &theme).on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                            })))
                        })
                }))
                .when(more > 0, |this| this.child(t("scan.more").replace("{n}", &more.to_string())))
                .child(t("retry.soon"))
        });

        island(&theme)
            .w(px(self.left_width))
            .flex_none()
            .h_full()
            .child(header)
            .child(div().px(px(10.)).pb(px(8.)).child(search_box))
            .children(rank_bar)
            .children(ranker_menu)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(2.))
                    .children(empty)
                    .child(scrollable("tree-scroll", &self.tree_scroll, tree, &theme, window, cx).size_full()),
            )
            .children(status_line.map(|line| {
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .text_size(px(11.))
                    .text_color(theme.text_muted)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(line)
            }))
            .children(failure_box)
            .child(footer)
            .children(footer_menu)
    }

    /// One line for each environment whose scan failed: its id, its name and, in a few words,
    /// why, and what the program said.
    fn scan_failure_lines(&self) -> Vec<(String, String, String)> {
        let mut by_env: std::collections::BTreeMap<String, &str> = std::collections::BTreeMap::new();
        for ((env, _), (error, _)) in &self.scan_failures {
            by_env.entry(env.0.clone()).or_insert(error.as_str());
        }
        by_env
            .into_iter()
            .map(|(id, error)| {
                let label = self.envs.iter().find(|env| env.id().0 == id).map(|env| env.label()).unwrap_or_else(|| id.clone());
                (id, format!("{label}: {}", scan_problem(error)), clean_error(error))
            })
            .collect()
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let Some(row) = self.rows.get(ix).cloned() else { return div().into_any_element() };
        let selected = matches!(&row.kind, TreeNodeKind::Session(key) if self.selected.as_ref() == Some(key));
        let unread = matches!(&row.kind, TreeNodeKind::Session(key) if self.unread.contains(key));
        let renaming = self.renaming.as_ref().filter(|(target, _)| match (target, &row.kind) {
            (RenameTarget::Folder(a), TreeNodeKind::Folder(b)) => a == b,
            (RenameTarget::Session(a), TreeNodeKind::Session(b)) => a == b,
            _ => false,
        });
        let label: AnyElement = match renaming {
            Some((_, field)) => div()
                .id("rename")
                .track_focus(&self.rename_focus)
                .on_key_down(cx.listener(Self::rename_key))
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .h(px(22.))
                .px(px(5.))
                .rounded(px(4.))
                .bg(theme.editor_bg)
                .border_1()
                .border_color(theme.accent)
                .overflow_hidden()
                .child(
                    div()
                        .id("rename-scroll")
                        .flex()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .overflow_x_scroll()
                        .track_scroll(&self.rename_scroll)
                        .children(text_field_children(field, theme.text, theme.text, text_selection(&theme), theme.caret, 15., self.rename_focus.is_focused(window))),
                )
                .into_any_element(),
            None if unread => div()
                .flex()
                .items_center()
                .gap(px(5.))
                .flex_1()
                .min_w_0()
                .text_color(theme.text)
                .font_weight(FontWeight::SEMIBOLD)
                .child(div().size(px(6.)).flex_none().rounded(px(3.)).bg(theme.accent))
                .child(div().min_w_0().truncate().child(row.label.clone()))
                .into_any_element(),
            None => div().flex_1().min_w_0().truncate().child(row.label.clone()).into_any_element(),
        };

        let row_for_chevron = row.clone();
        let chevron = div().id(("chevron", ix)).size(px(16.)).flex_none().when(row.expandable, |this| {
            this.child(icon(if row.collapsed { "general/chevronRight" } else { "general/chevronDown" }, &theme))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.toggle_row(&row_for_chevron, cx);
                }))
        });

        let (lead, trailing, drag): (AnyElement, AnyElement, Option<DragItem>) = match &row.kind {
            TreeNodeKind::Folder(id) => {
                let head = row.block.is_some_and(|block| block.head);
                let count = div()
                    .text_size(px(11.))
                    .text_color(if head { theme.accent } else { theme.text_muted })
                    .child(row.count.to_string());
                (
                    icon_sized("general/folder", if head { 14. } else { 13. }, &theme).into_any_element(),
                    if head { count.px(px(6.)).rounded(px(8.)).bg(theme.accent.opacity(0.16)) } else { count }.into_any_element(),
                    Some(DragItem::Folder(*id, row.label.clone())),
                )
            }
            TreeNodeKind::Group(id) => {
                let head = row.block.is_some_and(|block| block.head);
                // A harness row shows its version there, and an arrow when a newer one is out.
                let version = row
                    .harness
                    .clone()
                    .and_then(|(env, harness)| self.version_mark(&env, &harness, SharedString::from(format!("tree-update-{ix}")), true, false, cx));
                // A project row starts a new session in its folder.
                let new_session = row.start.clone().map(|start| {
                    let tip = t("tree.new_session").replace("{harness}", start.harness.label());
                    div()
                        .id(("new-in-project", ix))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(18.))
                        .rounded(px(4.))
                        .text_size(px(14.))
                        .text_color(theme.text_muted)
                        .hover(|style| style.bg(theme.hover).text_color(theme.text))
                        .child("+")
                        .tooltip(move |_, cx| tooltip(tip.clone(), None, cx))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.start_draft_at(start.clone(), window, cx);
                        }))
                });
                // The head of a card: what it holds, by an icon, and its count in a pill.
                let lead = match id.as_str() {
                    _ if !head => div().into_any_element(),
                    library::PINNED_GROUP => icon_sized("general/pin", 14., &theme).into_any_element(),
                    library::RECENT_GROUP => icon_sized("general/history", 14., &theme).into_any_element(),
                    model::EnvId::LOCAL => icon_sized("own/computer", 14., &theme).into_any_element(),
                    id if id.starts_with("ssh:") => icon_sized("toolwindows/services", 14., &theme).into_any_element(),
                    id => match HarnessKind::from_id(id) {
                        HarnessKind::Other(_) => div().into_any_element(),
                        harness => critter(&harness, harness_color(&harness), 14.).into_any_element(),
                    },
                };
                let count = div().text_size(px(11.)).text_color(theme.text_muted).child(row.count.to_string());
                (
                    lead,
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .children(version)
                        .children(new_session)
                        .child(if head { count.px(px(6.)).rounded(px(8.)).bg(theme.hover) } else { count })
                        .into_any_element(),
                    None,
                )
            }
            TreeNodeKind::More(..) => (div().into_any_element(), div().into_any_element(), None),
            TreeNodeKind::Session(key) => {
                let running = self.runs_turn_of(key);
                let pinned = row.pinned;
                let pin_key = key.clone();
                let pin = div()
                    .id(("pin", ix))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.))
                    .rounded(px(4.))
                    .when(!pinned, |this| this.opacity(0.).group_hover("tree-row", |style| style.opacity(0.7)))
                    .hover(|style| style.bg(theme.hover).opacity(1.))
                    .child(icon_sized("general/pin", 12., &theme))
                    .tooltip(move |_, cx| tooltip(if pinned { t("unpin") } else { t("pin") }, None, cx))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.toggle_pin(&pin_key, cx);
                    }));
                (
                    div()
                        .size(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .when(running, |this| this.bg(theme.accent.opacity(0.22)))
                        .child(critter(&key.harness, harness_color(&key.harness), 12.))
                        .into_any_element(),
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_color(theme.text_muted)
                        .text_size(px(11.))
                        .when_some(row.project.clone().filter(|_| row.block.is_some_and(|block| block.custom)), |this, project| {
                            this.child(
                                div()
                                    .max_w(px(72.))
                                    .truncate()
                                    .px(px(4.))
                                    .rounded(px(4.))
                                    .bg(theme.hover)
                                    .text_color(theme.text_muted)
                                    .text_size(px(10.5))
                                    .child(project),
                            )
                        })
                        .when(!key.env.is_local() && !row.block.is_some_and(|block| block.by_env), |this| this.child(key.env.ssh_host().unwrap_or("").to_owned()))
                        .when(key.harness == HarnessKind::Claude && self.pays_by_key(&key.env), |this| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("api-badge-{ix}")))
                                    .px(px(4.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(theme.warning_mark)
                                    .text_color(theme.warning_mark)
                                    .text_size(px(10.))
                                    .child(t("plan.api_badge"))
                                    .tooltip(|_, cx| tooltip(t("plan.api_badge_tip"), None, cx)),
                            )
                        })
                        .child(match (running, row_status(row.turn, row.updated_ms, now_ms())) {
                            (true, _) if self.runs_in_background(key) => {
                                div().text_color(theme.text_secondary).child(t("status.background")).into_any_element()
                            }
                            (true, _) | (false, Some(RowStatus::Working)) => {
                                div().text_color(theme.accent).child(t("status.working")).into_any_element()
                            }
                            (false, Some(RowStatus::Waiting)) => {
                                div().text_color(theme.warning_mark).child(t("status.waiting")).into_any_element()
                            }
                            (false, Some(RowStatus::YourTurn)) => {
                                div().text_color(theme.success).child(t("status.your_turn")).into_any_element()
                            }
                            (false, None) => div().child(ago(row.updated_ms)).into_any_element(),
                        })
                        .child(pin)
                        .into_any_element(),
                    Some(DragItem::Session(key.clone(), row.label.clone())),
                )
            }
        };
        let is_group = matches!(row.kind, TreeNodeKind::Group(_));
        let block = row.block;
        let is_head = block.is_some_and(|block| block.head);
        let is_more = matches!(row.kind, TreeNodeKind::More(..));
        let search_detail = (self.hits.is_some()).then(|| row.detail.clone()).flatten();
        let hover = theme.selection_hover;
        let drop_color = theme.accent.opacity(0.18);
        let row_for_click = row.clone();
        let row_for_drop = row.clone();
        let row_for_menu = row.clone();
        let base = div()
            .id(("row", ix))
            .group("tree-row")
            .flex()
            .items_center()
            .gap(px(6.))
            .w_full()
            .pl(px(if is_head { 10. } else { 8. } + row.depth as f32 * 14.))
            // Room for the scrollbar, which widens over the right edge under the mouse.
            .pr(px(if block.is_some() { 10. } else { TREE_ROW_END }))
            .rounded(px(if block.is_some_and(|block| block.head && block.tail) {
                10.
            } else if is_head {
                9.
            } else {
                6.
            }))
            .text_size(px(if is_group && !is_head { 12. } else { 13. }))
            .when(is_group && !is_head, |this| this.text_color(theme.text_secondary).font_weight(FontWeight::MEDIUM))
            .when(is_head, |this| this.text_color(theme.text).font_weight(FontWeight::SEMIBOLD))
            .when(is_more, |this| this.text_size(px(12.)).text_color(theme.accent))
            .when(selected, |this| this.bg(theme.selection_inactive))
            .when(!selected, |this| this.hover(move |style| style.bg(hover)));
        let mut element = match search_detail {
            // A search result: the session as in the tree, and under it the words that matched
            // in their sentence.
            Some(detail) => base.h(px(SEARCH_ROW)).child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().flex().items_center().gap(px(6.)).child(lead).child(label).child(trailing))
                    .child(div().pl(px(22.)).truncate().text_size(px(11.5)).text_color(theme.text_muted).child(matched_snippet(&detail, &theme))),
            ),
            None if block.is_some() => base.h_full().child(chevron).child(lead).child(label).child(trailing),
            None => base.h(px(TREE_ROW)).child(chevron).child(lead).child(label).child(trailing),
        }
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() >= 2 {
                    this.start_rename(&row_for_click, window, cx);
                    return;
                }
                match &row_for_click.kind {
                    TreeNodeKind::More(id, _) => {
                        this.show_all.insert(id.clone());
                        this.rebuild_rows();
                        cx.notify();
                    }
                    TreeNodeKind::Session(key) => {
                        if row_for_click.expandable && event.click_count() == 1 && this.selected.as_ref() == Some(key) {
                            this.toggle_row(&row_for_click, cx);
                        }
                        this.mission = None;
                        this.open_session(key.clone(), cx);
                    }
                    _ => this.toggle_row(&row_for_click, cx),
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.open_context_menu(row_for_menu.clone(), event.position, cx)),
            )
            .drag_over::<DragItem>(move |style, _, _, _| style.bg(drop_color))
            .on_drop(cx.listener(move |this, item: &DragItem, _, cx| this.drop_on(item, &row_for_drop, cx)));
        if let Some(drag) = drag {
            element = element.on_drag(drag, |item: &DragItem, _, _, cx| {
                let label = match item {
                    DragItem::Session(_, label) | DragItem::Folder(_, label) => label.clone(),
                };
                cx.new(|_| Ghost(label))
            });
        }
        let Some(block) = block else { return element.into_any_element() };
        // A slice of the card: the head rounds its top, the last row its bottom, and generous
        // spacing outside keeps collapsed cards from looking flat while overflow clipping keeps
        // card drop shadows continuous without seams between rows.
        let (head_bg, card, border) = if block.custom {
            (
                theme.accent.opacity(if theme.dark { 0.14 } else { 0.10 }),
                theme.accent.opacity(if theme.dark { 0.05 } else { 0.035 }),
                theme.accent.opacity(if theme.dark { 0.34 } else { 0.28 }),
            )
        } else {
            (
                theme.text.opacity(if theme.dark { 0.065 } else { 0.045 }),
                theme.text.opacity(if theme.dark { 0.035 } else { 0.025 }),
                theme.border,
            )
        };
        let card_h = if block.head {
            TREE_HEAD
        } else if block.tail {
            TREE_ROW + TREE_TAIL_PAD
        } else {
            TREE_ROW
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .pl(px(5.))
            .pr(px(5. + TREE_CARD_END))
            .when(block.head, |this| this.pt(px(TREE_CARD_GAP_TOP)))
            .when(block.tail, |this| this.pb(px(TREE_CARD_GAP_BOTTOM)))
            .child(
                div()
                    .h(px(card_h))
                    .w_full()
                    .flex()
                    .flex_col()
                    .bg(if block.head { head_bg } else { card })
                    .border_l_1()
                    .border_r_1()
                    .border_color(border)
                    .when(block.head, |this| this.border_t_1().rounded_t(px(10.)))
                    .when(block.tail, |this| this.border_b_1().rounded_b(px(10.)))
                    .when(!block.head && block.tail, |this| this.pb(px(TREE_TAIL_PAD)))
                    .shadow(tree_card_shadow(block.custom, &theme))
                    .child(div().flex_1().min_h_0().flex().child(element))
                    .when(block.head && !block.tail, |this| this.child(div().h(px(1.)).w_full().bg(border.opacity(0.45)))),
            )
            .into_any_element()
    }

    // Centre pane ----------------------------------------------------------------------

    /// The conversation, and the terminal panel under it when it is shown.
    fn render_center(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let pane = if self.mission_open() {
            self.render_mission(cx)
        } else {
            self.render_conversation_pane(window, cx).into_any_element()
        };
        let notice = self.harness_notice.clone().map(|(text, jump)| {
            island(&theme)
                .flex_none()
                .mt(px(EDGE))
                .px(px(12.))
                .py(px(7.))
                .border_color(theme.warning_mark)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(12.5))
                        .child(div().flex_none().size(px(8.)).rounded_full().bg(theme.warning_mark))
                        .child(div().flex_1().min_w_0().text_color(theme.text).child(text))
                        .when_some(jump, |this, key| {
                            this.child(chip("harness-notice-open", t("path.open"), &theme).on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| this.jump_to_busy_session(key.clone(), cx),
                            )))
                        })
                        .child(
                            icon_button("harness-notice-close", "general/close", t("settings.close"), None, &theme)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.harness_notice = None;
                                    cx.notify();
                                })),
                        ),
                )
        });
        let panel = self.render_terminal_panel(cx);
        if notice.is_none() && panel.is_none() {
            return pane;
        }
        let edge = div()
            .id("terminal-edge")
            .flex_none()
            .h(px(EDGE))
            .cursor_row_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.resizing_terminal = true;
                    cx.stop_propagation();
                }),
            );
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(div().flex().flex_1().min_h_0().child(pane))
            .children(notice)
            .when_some(panel, |this, panel| this.child(edge).child(panel))
            .into_any_element()
    }

    /// A session that could not be read: why, in a few words, and what the program said
    /// when the user asks for it.
    fn render_load_error(&self, error: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let details = clean_error(error);
        let copied = details.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(40.))
            .child(logo(48.))
            .child(div().text_size(px(18.)).font_weight(FontWeight::SEMIBOLD).child(t("load.failed")))
            .child(div().max_w(px(620.)).text_center().text_color(theme.warning_mark).child(scan_problem(error)))
            .child(div().text_size(px(12.)).text_color(theme.text_muted).child(t("retry.soon")))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(chip("error-details", if self.error_details { t("details.hide") } else { t("details.show") }, &theme).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.error_details = !this.error_details;
                            cx.notify();
                        }),
                    ))
                    .child(chip("error-copy", t("code.copy"), &theme).on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    })),
            )
            .when(self.error_details, |this| {
                this.child(
                    div()
                        .id("load-error-details")
                        .w_full()
                        .max_w(px(820.))
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .p(px(12.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .font_family(MONO)
                        .text_size(px(12.))
                        .text_color(theme.text_secondary)
                        .child(details),
                )
            })
            .into_any_element()
    }

    fn render_conversation_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let pane = island(&theme).relative().flex_1().min_w_0().h_full().bg(theme.editor_bg);
        let worktree_chip = self.render_worktree_chip(&theme, cx);
        let worktree_menu = self.render_worktree_menu(&theme, cx);
        let project_menu = self.render_project_menu(&theme, cx);
        let Some(open) = &self.open else {
            if !self.loading
                && let Some(error) = self.load_error.clone()
            {
                return pane.child(self.render_load_error(&error, cx));
            }
            if self.shows_welcome() {
                return pane.child(self.render_welcome(cx));
            }
            let message = if self.loading {
                t("loading")
            } else if self.summaries.is_empty() {
                t("scanning")
            } else {
                t("no_session")
            };
            return pane.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(16.))
                    .child(logo(64.))
                    .child(div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child(APP_NAME))
                    .child(div().text_color(theme.text_muted).child(message)),
            );
        };
        let summary = &open.summary;
        let title = self.placements.get(&summary.key).and_then(|p| p.title.clone()).unwrap_or_else(|| session_title(summary));
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(48.))
            .px(px(16.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .min_w_0()
                    .child(env_badge(&summary.key.env, &theme))
                    .children(project_badge(summary.cwd.as_deref(), &theme, self.project_menu).map(|badge| {
                        badge.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            // A press outside closed the menu just before this click.
                            if this.project_menu_closed_at.take().is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(500)) {
                                return;
                            }
                            this.project_menu = !this.project_menu;
                            cx.notify();
                        }))
                    }))
                    .children(worktree_chip)
                    .child(badge(&summary.key.harness, harness_color(&summary.key.harness)))
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(14.)).truncate().child(title))
                    .when(self.loading, |this| this.child(div().text_color(theme.text_muted).child(t("loading")))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        chip("tools-toggle", if self.show_tools { t("tools.hide") } else { t("tools.show") }, &theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.show_tools = !this.show_tools;
                                // What the reader opens grows down from where it is, not up from the end.
                                if let Some(open) = &this.open {
                                    open.list.pause_following_tail();
                                    open.list.remeasure();
                                }
                                cx.notify();
                            })),
                    )
                    .children((!summary.key.id.is_empty()).then(|| {
                        chip("session-transfer", t("transfer"), &theme)
                            .tooltip(|_, cx| tooltip(t("transfer.tip"), None, cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_transfer(window, cx)))
                    }))
                    .child(icon_button("extensions", "nodes/plugin", t("mcp"), None, &theme).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| this.toggle_extensions(cx),
                    )))
                    .child(icon_button("terminal", "toolwindows/terminal", t("open_terminal"), Some("Ctrl+`".into()), &theme).on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_terminal(window, cx)),
                    ))
                    .child(icon_button("resume", "run/run", t("resume"), None, &theme).on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.resume_in_terminal(window, cx),
                    ))),
            );
        // Where the conversation is while a turn runs (`BOWYER_LOG=debug`): text that jumps
        // shows here as a position that goes back or a height of the view that changes.
        if self.live_running() && log::log_enabled!(target: "scroll", log::Level::Debug) {
            let state = &open.list;
            let top = state.logical_scroll_top();
            log::debug!(
                target: "scroll",
                "t={} follow={} top={}+{:.0} px={:.0} max={:.0} view={:.0} rows={}",
                now_ms() % 100_000,
                state.is_following_tail(),
                top.item_ix,
                f32::from(top.offset_in_item),
                -f32::from(state.scroll_px_offset_for_scrollbar().y),
                f32::from(state.max_offset_for_scrollbar().y),
                f32::from(state.viewport_bounds().size.height),
                state.item_count()
            );
        }
        let list = list(open.list.clone(), cx.processor(|this, ix: usize, window, cx| this.render_item(ix, window, cx)))
            .size_full();
        let list = scrollable("conversation-scroll", &open.list, list, &theme, window, cx).size_full();
        let jump_down = self.render_jump_down(&open.list, &theme, cx);
        let extensions = self.extensions_open.then(|| self.render_extensions(window, cx));
        let preview = self
            .render_commit_view(cx)
            .or_else(|| self.render_diff(cx))
            .or_else(|| self.render_preview(window, cx))
            .or_else(|| self.render_turn_view(cx))
            .or_else(|| self.render_spend_view(cx));
        let turn_shown = self.turn_view_shown() || self.spend_view.is_some();
        let composer = self.render_composer(window, cx);
        let find_bar = self.render_find_bar(window, cx);
        pane.drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(theme.accent))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_paths(paths.paths().to_vec(), cx);
            }))
            .child(header)
            .children(find_bar)
            .when_some(preview, |this, preview| this.child(preview))
            .when(self.preview.is_none() && self.diff_view.is_none() && self.commit_view.is_none() && !turn_shown, |this| {
                this.child(div().relative().flex_1().min_h_0().child(list).children(jump_down).children(worktree_menu))
            })
            .child(composer)
            .children(project_menu)
            .children(extensions)
    }

    /// The menu of the project badge: the folder of the open session, to copy its path, show
    /// it in the file manager, or start a session of the same harness in it.
    fn render_project_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.project_menu {
            return None;
        }
        let open = self.open.as_ref()?;
        let cwd = open.summary.cwd.clone().filter(|cwd| !cwd.is_empty())?;
        let local = open.summary.key.env.is_local();
        let start = library::SessionStart {
            env: open.summary.key.env.clone(),
            harness: open.summary.key.harness.clone(),
            cwd: library::project_root(&cwd).0.to_owned(),
        };
        let theme = *theme;
        let hover = theme.selection_hover;
        let item = move |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .h(px(28.))
                .px(px(10.))
                .rounded(px(6.))
                .hover(move |style| style.bg(hover))
                .child(label)
        };
        let copied = cwd.clone();
        let folder = cwd.clone();
        let mut menu = div()
            .id("project-menu")
            .absolute()
            .top(px(56.))
            .left(px(16.))
            .w(px(280.))
            .max_w(relative(0.9))
            .p(px(4.))
            .flex()
            .flex_col()
            .rounded(px(8.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_project_menu(cx)))
            .child(div().min_w_0().truncate().px(px(10.)).py(px(4.)).text_size(px(11.)).text_color(theme.text_muted).child(selection::path_tail(&cwd, 36)))
            .child(item("project-copy", t("project.copy_path")).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                this.status = Some(t("code.copied").to_owned());
                this.project_menu = false;
                cx.notify();
            })));
        if local {
            menu = menu.child(item("project-open", t("project.open_folder")).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                ui_kit::open_folder(std::path::Path::new(&folder));
                this.project_menu = false;
                cx.notify();
            })));
        }
        menu = menu.child(item("project-new", t("project.new_session")).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.project_menu = false;
            this.start_draft_at(start.clone(), window, cx);
        })));
        Some(menu.into_any_element())
    }

    /// Closes the project menu after a press outside it, remembering when, so the click on
    /// the badge that follows the press does not open it again at once.
    fn close_project_menu(&mut self, cx: &mut Context<Self>) {
        self.project_menu = false;
        self.project_menu_closed_at = Some(std::time::Instant::now());
        cx.notify();
    }

    fn render_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.want_extensions(cx);
        let theme = *cx.global::<Theme>();
        let connected = matches!(&self.extensions, Some(Ok(list)) if list.iter().any(|e| e.kind == ExtensionKind::Mcp && e.name == "bowyer"));
        let harness = self.open.as_ref().map(|open| open.summary.key.harness.clone());
        let memory = harness.and_then(|harness| self.render_memory_block(&harness, connected, cx));
        let row = |ix: usize, extension: &Extension, cx: &mut Context<Self>| {
            let item = extension.clone();
            div()
                .id(("ext", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(6.))
                .hover(|style| style.bg(theme.selection_hover))
                .child(switch(extension.enabled, extension.toggleable, &theme))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(div().truncate().child(extension.name.clone()))
                        .child(div().text_size(px(11.)).text_color(theme.text_muted).truncate().child({
                            let scope = extensions::scope_key(extension.scope).map_or(extension.scope, t);
                            if extension.detail.is_empty() { scope.to_owned() } else { format!("{scope} · {}", extension.detail) }
                        })),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_extension(&item, cx)))
        };
        let body: AnyElement = match &self.extensions {
            None => div().p(px(12.)).text_color(theme.text_muted).child(t("loading")).into_any_element(),
            Some(Err(error)) => div().p(px(12.)).text_color(theme.error).child(error.clone()).into_any_element(),
            Some(Ok(list)) if list.is_empty() => {
                div().p(px(12.)).text_color(theme.text_muted).child(t("no_results")).into_any_element()
            }
            Some(Ok(list)) => {
                // In groups with their counts, so a long list shows how much of it there is.
                let mut column = div().flex().flex_col();
                for (kind, title) in [(ExtensionKind::Mcp, t("ext.servers")), (ExtensionKind::Plugin, t("ext.plugins")), (ExtensionKind::Skill, t("ext.skills"))] {
                    let items: Vec<(usize, &Extension)> = list.iter().enumerate().filter(|(_, extension)| extension.kind == kind).collect();
                    if items.is_empty() {
                        continue;
                    }
                    column = column.child(
                        div()
                            .px(px(10.))
                            .pt(px(10.))
                            .pb(px(2.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .child(format!("{title} · {}", items.len())),
                    );
                    for (ix, extension) in items {
                        column = column.child(row(ix, extension, cx));
                    }
                }
                column.into_any_element()
            }
        };
        // The list scrolls under the header, with a bar, and fades at the bottom while more
        // of it is below.
        let room = (window.viewport_size().height - px(300.)).max(px(260.));
        let scroll = self.extensions_scroll.clone();
        let max = scroll.max_offset().y;
        let more_below = max > px(1.) && -scroll.offset().y < max - px(2.);
        // The first frame lays the list out; the next one knows whether it scrolls.
        if max <= px(1.) && self.extensions.as_ref().is_some_and(|list| list.is_ok()) && self.extensions_measures < 2 {
            self.extensions_measures += 1;
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        let inner = div()
            .id("extensions-list")
            .max_h(room)
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .px(px(6.))
            .pb(px(6.))
            .on_scroll(cx.listener(|_, _: &ScrollEvent, _, cx| cx.notify()))
            .children(memory)
            .child(body);
        let fade = more_below.then(|| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(36.))
                .rounded_b(px(12.))
                .bg(linear_gradient(180., linear_color_stop(theme.popup_bg.opacity(0.), 0.), linear_color_stop(theme.popup_bg, 1.)))
        });
        let area = scrollable("extensions-scroll", &scroll, inner, &theme, window, cx).children(fade);
        div()
            .id("extensions")
            .absolute()
            .top(px(56.))
            .right(px(12.))
            .w(px(380.))
            .flex()
            .flex_col()
            .pt(px(6.))
            .rounded(px(12.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .occlude()
            // A press anywhere else in the window closes it.
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.extensions_open = false;
                this.extensions_closed_at = Some(std::time::Instant::now());
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(px(16.))
                    .pr(px(10.))
                    .pb(px(4.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(t("mcp")))
                    .child(
                        icon_button("extensions-refresh", "general/refresh", t("extensions.refresh"), None, &theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.reload_extensions(cx))),
                    ),
            )
            .child(area)
            .into_any_element()
    }

    /// The question about changing the project's shared Claude Code settings for a skill.
    fn render_skill_ask(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ask = self.skill_ask.as_ref()?;
        let theme = *cx.global::<Theme>();
        let path = ask
            .cwd
            .as_deref()
            .map(|cwd| std::path::Path::new(cwd).join(".claude").join("settings.json").to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = t("skill_ask.text").replace("{name}", &ask.extension.name).replace("{path}", &path);
        let button = |id: &'static str, label: &str, primary: bool| {
            div()
                .id(id)
                .h(px(30.))
                .px(px(14.))
                .flex()
                .items_center()
                .rounded(px(7.))
                .text_size(px(13.))
                .when(primary, |this| this.bg(theme.accent).text_color(theme.over_accent).hover(|style| style.opacity(0.9)))
                .when(!primary, |this| this.border_1().border_color(theme.border).hover(|style| style.bg(theme.hover)))
                .child(label.to_owned())
        };
        Some(
            div()
                .id("skill-ask-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(0., 0., 0., 0.45))
                .occlude()
                .child(
                    island(&theme)
                        .id("skill-ask")
                        .w(px(460.))
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .bg(theme.editor_bg)
                        .shadow(popup_shadow(&theme))
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t("skill_ask.title")))
                        .child(div().text_size(px(12.5)).text_color(theme.text_secondary).child(text))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    button("skill-ask-later", t("skill_ask.later"), false)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.answer_skill_ask(false, false, cx))),
                                )
                                .child(
                                    button("skill-ask-always", t("settings.shared_skill_always"), false)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.answer_skill_ask(true, true, cx))),
                                )
                                .child(
                                    button("skill-ask-change", t("skill_ask.change"), true)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.answer_skill_ask(true, false, cx))),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_item(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let Some(open) = &self.open else { return div().into_any_element() };
        let base = open.items.clone();
        let live_items = self.live_items();
        let item = match base.get(ix) {
            Some(item) => item,
            None => match live_items.as_ref().and_then(|items| items.get(ix - base.len())) {
                Some(item) => item,
                None => return div().into_any_element(),
            },
        };
        // A find match, and the one shown now, tint the row so the reader sees where they
        // landed: the shown one stronger, with an accent edge.
        let find_match = self.find_bar.is_match(ix);
        let find_current = self.find_bar.is_current(ix);
        // The query of the find bar, painted inside the text of a match: the shown one
        // stronger than the others.
        let find = self.find_bar.active_query().map(|query| FindHighlight {
            query,
            background: theme.accent.opacity(if find_current { 0.38 } else { 0.22 }),
        });
        let user = item.role == Role::User && !item.compact_summary;
        // A prompt of the history can start a branch, a new session before it, and shows
        // the files its turn changed.
        let can_branch = user
            && ix < base.len()
            && item.branch.is_some()
            && open.summary.key.harness == HarnessKind::Claude
            && !self.live_running();
        let turn_files = (user && ix < base.len()).then(|| self.turn_files_of(ix)).flatten();
        let action = |id: &'static str, label: String| {
            div().id((id, ix)).px(px(6.)).rounded(px(5.)).hover(|style| style.bg(theme.hover).text_color(theme.text)).child(label)
        };
        let when = |ms: i64| {
            clock(ms).map(|(short, full)| {
                div().id(("message-time", ix)).px(px(4.)).child(short).tooltip(move |_, cx| tooltip(full.clone(), None, cx))
            })
        };
        let prompt_text = item.prompt.as_ref().map_or_else(|| item.text.clone(), |(_, text)| text.clone());
        let branch = user.then(|| {
            div()
                .id(("branch", ix))
                .flex()
                .justify_end()
                .items_center()
                .gap(px(4.))
                .mt(px(4.))
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .opacity(0.)
                .group_hover("user-message", |style| style.opacity(1.))
                .children(when(item.timestamp_ms))
                .when_some(turn_files, |this, n| {
                    this.child(
                        action("turn-action", t("turn.action").replace("{n}", &n.to_string()))
                            .tooltip(|_, cx| tooltip(t("turn.tip"), None, cx))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.open_turn(ix, cx))),
                    )
                })
                .when(can_branch, |this| {
                    this.child(
                        action("branch-action", t("branch.action").to_owned())
                            .tooltip(|_, cx| tooltip(t("branch.tip"), None, cx))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.start_branch(ix, window, cx))),
                    )
                })
                .when(!prompt_text.trim().is_empty(), |this| this.child(self.copy_message(ix, prompt_text, t("copy.prompt"), cx)))
        });
        // Under an answer: when it ended, and its text to copy. Not while it is still coming.
        let total = base.len() + live_items.as_ref().map_or(0, |items| items.len());
        let answer_foot = (item.role == Role::Assistant && !item.compact_summary && !(ix + 1 == total && self.live_running()))
            .then(|| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .mt(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .children(when(item.end_ms))
                    .when(!item.text.is_empty(), |this| this.child(self.copy_message(ix, item.text.clone(), t("copy.answer"), cx)))
            });
        // A compaction summary is long and repeats what came before: folded until asked.
        let summary_open = item.compact_summary && self.open_summaries.contains(&ix);
        let mut column = div().flex().flex_col().gap(px(8.)).min_w_0();
        if !item.compact_summary || summary_open {
            for (pi, piece) in item.pieces.iter().enumerate() {
                column = column.child(self.render_piece(ix, pi, piece, user, find, cx));
            }
        }
        let content = if user {
            div()
                .group("user-message")
                .flex()
                .flex_col()
                .child(
                    div().flex().justify_end().child(
                        div()
                            .max_w(relative(0.82))
                            .px(px(14.))
                            .py(px(10.))
                            .rounded(px(14.))
                            .bg(theme.selection_muted)
                            .child(column),
                    ),
                )
                .children(branch)
                .into_any_element()
        } else if item.role == Role::System {
            column.into_any_element()
        } else {
            div()
                .flex()
                .gap(px(12.))
                .child(
                    div()
                        .mt(px(3.))
                        .size(px(22.))
                        .flex_none()
                        .rounded_full()
                        .bg(open.summary.key.harness_color())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(critter(&open.summary.key.harness, hex(0xFFFFFF), 12.)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(item.compact_summary, |this| {
                            this.px(px(10.)).py(px(6.)).rounded(px(10.)).border_1().border_color(theme.border).child(
                                div()
                                    .id(("compact-summary", ix))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(px(12.))
                                    .text_color(theme.text_muted)
                                    .hover(|style| style.text_color(theme.text_secondary))
                                    .when(summary_open, |this| this.mb(px(6.)))
                                    .child(icon_sized(if summary_open { "general/chevronDown" } else { "general/chevronRight" }, 12., &theme))
                                    .child(t("compacted"))
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        if !this.open_summaries.remove(&ix) {
                                            this.open_summaries.insert(ix);
                                        }
                                        if let Some(open) = &this.open {
                                            open.list.pause_following_tail();
                                            open.list.remeasure_items(ix..ix + 1);
                                        }
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(column)
                        .children(answer_foot),
                )
                .into_any_element()
        };
        // A row of the list is laid out on its own, where `mx_auto` has no parent to centre
        // in: a full-width row centres the column instead.
        div()
            .w_full()
            .flex()
            .justify_center()
            .when(find_current, |this| {
                this.bg(theme.accent.opacity(0.08)).border_l_2().border_color(theme.accent)
            })
            .when(find_match && !find_current, |this| this.bg(theme.accent.opacity(0.04)))
            .child(div().w_full().max_w(px(980.)).min_w_0().px(px(24.)).py(px(10.)).child(content))
            .into_any_element()
    }

    fn render_piece(&self, ix: usize, pi: usize, piece: &Piece, user: bool, find: Option<FindHighlight>, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        match piece {
            Piece::Markdown(blocks) => self.markdown_view(blocks, ix * 1000 + pi, find, cx).into_any_element(),
            // One line, as wide as the column at most: a long one ends in an ellipsis.
            Piece::Notice(text) => div()
                .flex()
                .justify_center()
                .min_w_0()
                .child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .px(px(10.))
                        .py(px(3.))
                        .rounded_full()
                        .bg(theme.hover)
                        .text_size(px(11.))
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(text_with_find(text, find)),
                )
                .into_any_element(),
            Piece::Image(_, Some((image, width, height))) => {
                let (w, h) = composer::fit(*width, *height, 420., 300.);
                let shown = (image.clone(), *width, *height);
                div()
                    .id(("picture", ix * 1000 + pi))
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .child(img(image.clone()).size_full())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.viewer = Some(shown.clone());
                        cx.notify();
                    }))
                    .into_any_element()
            }
            Piece::Image(media, None) => div()
                .text_size(px(12.))
                .text_color(theme.text_muted)
                .child(format!("🖼 {media}"))
                .into_any_element(),
            Piece::Thinking(text) => {
                let open = self.open_thinking.contains(&(ix, pi));
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .id(("thinking", ix * 1000 + pi))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .hover(|style| style.text_color(theme.text_secondary))
                            .child(icon_sized(if open { "general/chevronDown" } else { "general/chevronRight" }, 12., &theme))
                            .child(t("thinking"))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if !this.open_thinking.remove(&(ix, pi)) {
                                    this.open_thinking.insert((ix, pi));
                                }
                                if let Some(open) = &this.open {
                                    open.list.pause_following_tail();
                                    open.list.remeasure_items(ix..ix + 1);
                                }
                                cx.notify();
                            })),
                    )
                    .when(open, |this| {
                        this.child(
                            div()
                                .pl(px(10.))
                                .border_l_2()
                                .border_color(theme.border)
                                .text_size(px(12.5))
                                .text_color(theme.text_secondary)
                                .italic()
                                .child(text_with_find(text, find)),
                        )
                    })
                    .into_any_element()
            }
            Piece::Tools(run) => {
                let _ = user;
                let unfolded = self.show_tools || self.open_runs.contains(&(ix, pi));
                let header = div()
                    .id(("run", ix * 1000 + pi))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(theme.hover.opacity(0.5))
                    .text_size(px(12.))
                    .text_color(theme.text_secondary)
                    .hover(|style| style.bg(theme.hover))
                    .child(icon_sized(if unfolded { "general/chevronDown" } else { "general/chevronRight" }, 12., &theme))
                    .child(div().font_weight(FontWeight::MEDIUM).child(format!("{} ", run.len())))
                    .child(div().truncate().child(text_with_find(&display::run_summary(run), find)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if !this.open_runs.remove(&(ix, pi)) {
                            this.open_runs.insert((ix, pi));
                        }
                        if let Some(open) = &this.open {
                            open.list.pause_following_tail();
                            open.list.remeasure_items(ix..ix + 1);
                        }
                        cx.notify();
                    }));
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(header)
                    .when(unfolded, |this| {
                        this.children(run.iter().enumerate().map(|(ci, tool)| self.render_tool(ix, pi, ci, tool, find, cx)))
                    })
                    .into_any_element()
            }
        }
    }

    fn render_tool(&self, ix: usize, pi: usize, ci: usize, tool: &ToolView, find: Option<FindHighlight>, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let open = self.open_calls.contains(&(ix, pi, ci));
        let status_color = match &tool.result {
            Some(result) if result.is_error => theme.error,
            Some(_) => theme.success,
            None => theme.text_disabled,
        };
        let row = div()
            .id(("call", (ix * 1000 + pi) * 1000 + ci))
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(24.))
            .pl(px(22.))
            .pr(px(8.))
            .rounded(px(5.))
            .text_size(px(12.))
            .hover(|style| style.bg(theme.hover))
            .child(div().size(px(6.)).flex_none().rounded_full().bg(status_color))
            .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(text_with_find(&tool.name, find)))
            .child(div().truncate().font_family(MONO).text_color(theme.text_muted).child(text_with_find(&tool.summary, find)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.open_calls.remove(&(ix, pi, ci)) {
                    this.open_calls.insert((ix, pi, ci));
                }
                if let Some(open) = &this.open {
                    open.list.pause_following_tail();
                    open.list.remeasure_items(ix..ix + 1);
                }
                cx.notify();
            }));
        let detail = open.then(|| {
            let mut body = div().ml(px(22.)).flex().flex_col().gap(px(6.));
            if let Some((old, new)) = &tool.diff {
                body = body.child(diff_view(old, new, &theme));
            } else if !tool.input.is_empty() {
                body = body.child(code_box(&tool.input, &theme));
            }
            if let Some(result) = &tool.result
                && !result.text.trim().is_empty()
            {
                body = body.child(
                    code_box(&result.text, &theme).when(result.is_error, |this| this.text_color(theme.error)),
                );
            }
            body
        });
        div().flex().flex_col().gap(px(4.)).child(row).children(detail).into_any_element()
    }

    // Right pane -----------------------------------------------------------------------

    fn render_right(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let pane = island(&theme).w(px(self.right_width)).flex_none().h_full();
        if let Some(editor) = self.render_theme_editor(window, cx) {
            return pane.child(editor);
        }
        let Some(open) = &self.open else {
            return pane.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl(px(16.))
                    .pr(px(8.))
                    .pt(px(8.))
                    .text_color(theme.text_muted)
                    .child(t("info"))
                    .child(self.hide_pane_button(Side::Right, cx)),
            );
        };
        let summary = &open.summary;
        let env_label = self.env_for(&summary.key.env).map_or_else(|| summary.key.env.0.clone(), |env| {
            if env.id().is_local() { t("local").to_owned() } else { env.label() }
        });
        let branch = open
            .git
            .as_ref()
            .map(|git| format!("{}{}", git.branch, if git.worktree { "  (worktree)" } else { "" }))
            .or_else(|| summary.git_branch.clone())
            .unwrap_or_else(|| "—".into());
        let facts = info_card(&theme)
            .px(px(12.))
            .py(px(10.))
            .gap(px(7.))
            .child(fact(t("environment"), env_label, &theme))
            .child(fact(t("folder"), summary.cwd.clone().unwrap_or_else(|| "—".into()), &theme))
            .child(fact(t("branch"), branch, &theme))
            .child(fact(
                t("model"),
                open.model.clone().or_else(|| summary.model.clone()).unwrap_or_else(|| "—".into()),
                &theme,
            ));

        let breakdown = &open.breakdown;
        // Claude's own count, while the session has not grown since it was asked.
        let exact = open.exact.as_ref().filter(|(offset, _)| *offset == open.shown_offset).map(|(_, exact)| exact);
        // The window of the model; Claude's /context divides by a smaller working limit.
        let window_size = breakdown.window.or_else(|| exact.and_then(|exact| exact.window));
        let total = exact.map_or(breakdown.total, |exact| exact.total);
        let measured = breakdown.measured || exact.is_some();
        // Parts with their label and colour: Claude's categories, or the estimate.
        let parts: Vec<(String, Hsla, u64)> = match exact {
            Some(exact) => exact
                .categories
                .iter()
                .enumerate()
                .map(|(ix, (name, tokens))| (claude_category_label(name), claude_category_color(name, ix), *tokens))
                .collect(),
            None => breakdown.parts.iter().map(|(part, tokens)| (part_label(*part).to_owned(), part_color(*part), *tokens)).collect(),
        };
        let bar_total = window_size.unwrap_or(total).max(total).max(1) as f32;
        let bar = div()
            .flex()
            .h(px(10.))
            .w_full()
            .rounded(px(5.))
            .overflow_hidden()
            .bg(theme.hover)
            .children(parts.iter().map(|(_, color, tokens)| div().h_full().w(relative(*tokens as f32 / bar_total)).bg(*color)));
        let legend = div().flex().flex_col().gap(px(4.)).children(parts.into_iter().map(|(label, color, tokens)| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(12.))
                .child(div().size(px(8.)).rounded(px(2.)).bg(color))
                .child(div().flex_1().text_color(theme.text_secondary).child(label))
                .child(div().font_family(MONO).text_size(px(11.5)).child(tokens_text(tokens)))
        }));
        // Claude Code tells its own count of the context on request.
        let can_ask = summary.key.harness == HarnessKind::Claude && !summary.key.id.is_empty();
        let exact_button = can_ask.then(|| {
            let busy = open.exact_busy;
            div()
                .id("exact-context")
                .h(px(26.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border)
                .text_size(px(12.))
                .when(busy, |this| this.opacity(0.6))
                .when(!busy, |this| this.hover(|style| style.bg(theme.hover)))
                .tooltip(|_, cx| tooltip(t("context.exact_tip"), None, cx))
                .child(if busy { t("context.exact_busy") } else { t("context.exact") })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.exact_context(cx)))
        });
        let exact_note = exact.map(|_| div().text_size(px(11.)).text_color(theme.text_muted).child(t("context.by_claude")));
        let context = section_body()
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(px(6.))
                            .child(div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child(tokens_text(total)))
                            .child(div().pb(px(3.)).text_color(theme.text_muted).text_size(px(12.)).child(match window_size {
                                Some(size) => format!("{} {}{}", t("of"), tokens_text(size), if measured { String::new() } else { format!(" · {}", t("context.estimated")) }),
                                None => if measured { String::new() } else { t("context.estimated").to_owned() },
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .children(exact_button)
                            // A new session has no history yet: there is nothing to compact.
                            .children((!summary.key.id.is_empty()).then(|| div()
                            .id("compact")
                            .h(px(26.))
                            .px(px(10.))
                            .flex()
                            .items_center()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border)
                            .text_size(px(12.))
                            .hover(|style| style.bg(theme.hover))
                            .tooltip(|_, cx| tooltip(t("compact.hint"), None, cx))
                            .child(t("compact"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.compact(cx))))),
                    ),
            )
            .child(bar)
            .child(legend)
            .children(exact_note);
        // How full the context is, in the title, so it shows with the section folded too.
        let fill = match window_size {
            Some(size) if size > 0 => {
                let percent = total as f64 * 100.0 / size as f64;
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().text_size(px(11.)).font_family(MONO).text_color(theme.text_muted).child(format!("{:.0}%", percent)))
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(6.))
                            .rounded(px(3.))
                            .overflow_hidden()
                            .bg(theme.hover)
                            .child(div().h_full().w(relative((percent / 100.0).clamp(0.0, 1.0) as f32)).bg(plan_view::fill_color(percent, &theme))),
                    )
                    .into_any_element()
            }
            _ => div().text_size(px(11.)).font_family(MONO).text_color(theme.text_muted).child(tokens_text(total)).into_any_element(),
        };
        let context = self.fold("context", t("context"), Some(fill), context, cx);

        let cost = self.render_cost(cx);
        let plan = self.render_plan(cx);
        let usage = open.usage;
        let tokens_total = token_total(&usage);
        let slices = token_slices(&usage);
        let cached = cache_hit_percent(&usage).map(|percent| {
            div()
                .flex()
                .items_center()
                .h(px(20.))
                .px(px(8.))
                .rounded_full()
                .bg(theme.success.opacity(0.14))
                .font_family(MONO)
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.success)
                .child(t("tokens.cached").replace("{n}", &percent.to_string()))
        });
        let header = div()
            .flex()
            .items_end()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(6.))
                    .child(div().text_size(px(20.)).font_weight(FontWeight::SEMIBOLD).child(tokens_text(tokens_total)))
                    .child(div().pb(px(2.)).text_size(px(12.)).text_color(theme.text_muted).child(t("total"))),
            )
            .children(cached);
        let bar = div()
            .flex()
            .h(px(10.))
            .w_full()
            .rounded(px(5.))
            .overflow_hidden()
            .bg(theme.hover)
            .children(TokenBucket::BAR.into_iter().filter_map(|bucket| {
                let slice = slices.iter().find(|slice| slice.bucket == bucket)?;
                (slice.bar > 0.0).then(|| div().h_full().w(relative(slice.bar)).bg(token_color(bucket, &theme)))
            }));
        let table = div().flex().flex_col().gap(px(2.)).children(slices.iter().map(|slice| {
            let color = token_color(slice.bucket, &theme);
            let empty = slice.tokens == 0;
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(20.))
                .text_size(px(12.))
                .child(div().size(px(8.)).flex_none().rounded_full().bg(color).when(empty, |this| this.opacity(0.35)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if empty { theme.text_muted } else { theme.text_secondary })
                        .child(slice.bucket.label().to_owned()),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .when(!empty, |this| this.font_weight(FontWeight::MEDIUM))
                        .text_color(if empty { theme.text_muted } else { theme.text })
                        .child(tokens_text(slice.tokens)),
                )
                .child(
                    div()
                        .w(px(38.))
                        .flex_none()
                        .text_right()
                        .font_family(MONO)
                        .text_size(px(11.))
                        .text_color(theme.text_muted)
                        .child(share_text(slice.share)),
                )
        }));
        let spend = self.fold("tokens", t("tokens"), None, section_body().child(header).child(bar).child(table), cx);

        let cwd = summary.cwd.clone().unwrap_or_default();
        let outputs = if open.changes.is_empty() {
            div().text_size(px(12.)).text_color(theme.text_muted).child(t("no_outputs")).into_any_element()
        } else {
            change_tree::render(&open.changes, &cwd, &self.opened_change_folders, &theme, cx).into_any_element()
        };
        let outputs = self.fold("outputs", t("outputs"), None, outputs, cx);

        // Agents and commands are lists of their own: an agent is a piece of the work, a
        // command one step, and hundreds of commands would bury the few agents.
        let (agents, commands): (Vec<&TaskRun>, Vec<&TaskRun>) = open.tasks.iter().partition(|task| task.kind == model::ToolKind::Agent);
        let shown_of = |state: &Option<(SessionKey, usize)>| match state {
            Some((key, shown)) if *key == summary.key => *shown,
            _ => TASKS_SHOWN,
        };
        let (agents_shown, commands_shown) = (shown_of(&self.agents_shown), shown_of(&self.tasks_shown));
        let count_of = |n: usize| {
            (n > 0).then(|| {
                div()
                    .px(px(6.))
                    .rounded(px(8.))
                    .bg(theme.hover)
                    .text_size(px(11.))
                    .text_color(theme.text_muted)
                    .child(n.to_string())
                    .into_any_element()
            })
        };
        let (agents_count, commands_count) = (count_of(agents.len()), count_of(commands.len()));
        let more = |id: &'static str, hidden: usize, agents: bool, shown: usize, cx: &mut Context<Self>| {
            let key = summary.key.clone();
            (hidden > 0).then(|| {
                div()
                    .id(id)
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(theme.accent)
                    .hover(|style| style.underline())
                    .child(t("tree.show_more").replace("{n}", &hidden.min(TASKS_MORE).to_string()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let state = Some((key.clone(), shown + TASKS_MORE));
                        if agents {
                            this.agents_shown = state;
                        } else {
                            this.tasks_shown = state;
                        }
                        cx.notify();
                    }))
            })
        };
        let agents_more = more("agents-more", agents.len().saturating_sub(agents_shown), true, agents_shown, cx);
        let commands_more = more("tasks-more", commands.len().saturating_sub(commands_shown), false, commands_shown, cx);
        let agents = (!agents.is_empty()).then(|| {
            let list = div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(agents.iter().rev().take(agents_shown).map(|task| task_row(task, false, &theme)))
                .children(agents_more);
            self.fold("agents", t("agents"), agents_count, list, cx)
        });
        let live_tasks = if self.folded.contains("tasks") { None } else { self.render_live_tasks(cx) };
        let tasks = section_body().children(live_tasks).child(if commands.is_empty() {
            div().text_size(px(12.)).text_color(theme.text_muted).child(t("no_commands")).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(commands.iter().rev().take(commands_shown).map(|task| self.command_row(task, false, None, &theme, cx)))
                .children(commands_more)
                .into_any_element()
        });
        let tasks = self.fold("tasks", t("commands"), commands_count, tasks, cx);

        let notes = self.render_notes(cx);
        let tabs = self.render_right_tabs(cx);
        match self.right_tab {
            files_view::RightTab::Files => {
                let files = self.render_files(window, cx);
                return pane.flex().flex_col().child(tabs).child(files);
            }
            files_view::RightTab::Changes => {
                let changes = self.render_changes(window, cx);
                return pane.flex().flex_col().child(tabs).child(changes);
            }
            files_view::RightTab::Session => {}
        }
        let info = div()
            .id("info")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.info_scroll)
            .px(px(12.))
            .pt(px(10.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(facts)
            .child(context)
            .children(plan)
            .child(cost)
            .child(spend)
            .child(outputs)
            .children(agents)
            .child(tasks)
            .children(notes);
        pane.flex()
            .flex_col()
            .child(tabs)
            .child(div().flex_1().min_h_0().w_full().child(scrollable("info-scroll", &self.info_scroll, info, &theme, window, cx).size_full()))
    }
}

trait HarnessColor {
    fn harness_color(&self) -> Hsla;
}

impl HarnessColor for SessionKey {
    fn harness_color(&self) -> Hsla {
        harness_color(&self.harness)
    }
}

// Pieces of drawing ----------------------------------------------------------------------

/// The background of selected text, in answers and in every text field. The theme's own
/// `selection` marks rows of lists: in light themes it is too pale to show on text.
pub(crate) fn text_selection(theme: &Theme) -> Hsla {
    theme.accent.opacity(0.32)
}

/// The mark of the application: a bow loosing three arrows, drawn by Gemini.
fn logo(size: f32) -> impl IntoElement {
    img("brand/bowyer.png").size(px(size)).rounded(px(size * 0.22))
}

fn badge(harness: &HarnessKind, color: Hsla) -> impl IntoElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.))
        .px(px(8.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(color.opacity(0.16))
        .text_color(color)
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(critter(harness, color, 12.))
        .child(harness.label().to_owned())
}

/// Where the session runs, before its harness: this computer in quiet colours, a host in
/// the colour of information, so a prompt is not sent to the wrong machine by mistake.
fn env_badge(env: &model::EnvId, theme: &Theme) -> impl IntoElement + use<> {
    let (icon_name, label, color, tip) = match env.ssh_host() {
        Some(host) => ("toolwindows/services", host.to_owned(), theme.info, format!("{} {host}", t("env.runs_on_host"))),
        None => ("own/computer", t("group.local").to_owned(), theme.text_secondary, t("env.runs_here").to_owned()),
    };
    div()
        .id("session-env")
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.))
        .px(px(7.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(color.opacity(0.14))
        .text_color(color)
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(icon_sized(icon_name, 12., theme))
        .child(label)
        .tooltip(move |_, cx| tooltip(tip.clone(), None, cx))
}

/// The project the open session runs in, shown next to its machine; hovering reveals the
/// full folder path, and a click opens the project's menu.
fn project_badge(cwd: Option<&str>, theme: &Theme, open: bool) -> Option<Stateful<Div>> {
    let cwd = cwd.filter(|cwd| !cwd.is_empty())?;
    let root = library::project_root(cwd).0;
    let name = library::project_label(root);
    let label = if name.is_empty() { root.to_owned() } else { name };
    let tip = cwd.to_owned();
    let color = theme.text_secondary;
    let hover = theme.hover;
    Some(
        div()
            .id("session-project")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(7.))
            .py(px(2.))
            .rounded(px(5.))
            .bg(color.opacity(0.14))
            .when(open, |this| this.bg(hover))
            .text_color(color)
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon_sized("general/folder", 12., theme))
            .child(label)
            .child("▾")
            .tooltip(move |_, cx| tooltip(tip.clone(), None, cx)),
    )
}

fn tree_card_shadow(custom: bool, theme: &Theme) -> Vec<BoxShadow> {
    let alpha = match (custom, theme.dark) {
        (true, false) => 0.08,
        (true, true) => 0.28,
        (false, false) => 0.045,
        (false, true) => 0.20,
    };
    vec![BoxShadow {
        color: hsla(0., 0., 0., alpha),
        offset: point(px(0.), px(2.)),
        blur_radius: px(if custom { 7. } else { 5. }),
        spread_radius: px(0.),
        inset: false,
    }]
}

/// The space at the end of a tree row: the counts and times stay clear of the scrollbar.
const TREE_ROW_END: f32 = 18.;

/// The room between a card of the tree and its right edge, where the scrollbar widens.
const TREE_CARD_END: f32 = 4.;

fn chip(id: &'static str, label: impl Into<SharedString>, theme: &Theme) -> Stateful<Div> {
    let hover = theme.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(24.))
        .px(px(8.))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(theme.text_secondary)
        .hover(move |style| style.bg(hover))
        .child(label.into())
}

fn switch(on: bool, enabled: bool, theme: &Theme) -> impl IntoElement {
    let track = if on { theme.accent } else { theme.text_disabled };
    div()
        .flex_none()
        .w(px(28.))
        .h(px(16.))
        .rounded_full()
        .bg(track)
        .when(!enabled, |this| this.opacity(0.45))
        .flex()
        .items_center()
        .when(on, |this| this.justify_end())
        .px(px(2.))
        .child(div().size(px(12.)).rounded_full().bg(hex(0xFFFFFF)))
}

/// The commands and agents the right pane lists at first, newest first, and how many more
/// each "show more" adds.
const TASKS_SHOWN: usize = 10;
const TASKS_MORE: usize = 50;

/// The lists of the sessions pane's footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FooterMenu {
    Sort = 0,
    Group = 1,
}

/// The sections of the right pane that fold.
const FOLDING: [&str; 8] = ["context", "plan", "cost", "tokens", "outputs", "agents", "tasks", "notes"];

impl Shell {
    /// A section of the right pane whose title folds it: rendered as a framed card with a
    /// distinct header band, `extra` beside the title, and `body` under it while open.
    fn fold(&self, id: &'static str, title: &str, extra: Option<AnyElement>, body: impl IntoElement, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let folded = self.folded.contains(id);
        let head_bg = theme.text.opacity(if theme.dark { 0.055 } else { 0.035 });
        let head = div()
            .id(SharedString::from(format!("fold-{id}")))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_secondary)
            .hover(|style| style.text_color(theme.text))
            .child(icon_sized(if folded { "general/chevronRight" } else { "general/chevronDown" }, 12., &theme))
            .child(title.to_uppercase())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.folded.remove(id) {
                    this.folded.insert(id);
                }
                let ids: Vec<&str> = FOLDING.iter().copied().filter(|known| this.folded.contains(known)).collect();
                let _ = this.lib().set_setting("layout.folded", &ids.join(","));
                let _ = this.lib().set_setting("layout.tasks_collapsed", "0");
                cx.notify();
            }));
        info_card(&theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .bg(head_bg)
                    .when(folded, |this| this.rounded(px(9.)))
                    .when(!folded, |this| this.rounded_t(px(9.)).border_b_1().border_color(theme.border.opacity(0.6)))
                    .child(head)
                    .children(extra),
            )
            .when(!folded, |this| this.child(div().px(px(12.)).py(px(10.)).child(body)))
            .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModalField {
    Command,
    Output,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ModalSelection {
    field: ModalField,
    anchor: usize,
    head: usize,
    dragging: bool,
    unit: SelectUnit,
    origin: (usize, usize),
}

impl ModalSelection {
    fn range(self, len: usize) -> Option<std::ops::Range<usize>> {
        let from = self.anchor.min(self.head).min(len);
        let to = self.anchor.max(self.head).min(len);
        (from < to).then_some(from..to)
    }

    fn slice<'a>(self, text: &'a str) -> Option<&'a str> {
        let range = self.range(text.len())?;
        text.get(range).filter(|part| !part.is_empty())
    }

    fn drag_to(&mut self, offset: usize, letter: usize, text: &str) -> bool {
        let (anchor, head) = match self.unit {
            SelectUnit::Letter => (self.anchor, offset),
            unit => {
                let here = unit_around(text, letter, unit);
                grow_selection(self.origin, (here.start, here.end))
            }
        };
        let changed = (anchor, head) != (self.anchor, self.head);
        self.anchor = anchor;
        self.head = head;
        changed
    }
}

fn clamp_point(pos: Point<Pixels>, bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        pos.x.clamp(bounds.left(), bounds.right()),
        pos.y.clamp(bounds.top(), (bounds.bottom() - px(1.)).max(bounds.top())),
    )
}

struct CommandModal {
    key: String,
    fallback: TaskRun,
    cmd_scroll: ScrollHandle,
    out_scroll: ScrollHandle,
    selection: Option<ModalSelection>,
    cmd_box: std::rc::Rc<std::cell::RefCell<Option<(Bounds<Pixels>, TextLayout)>>>,
    out_box: std::rc::Rc<std::cell::RefCell<Option<(Bounds<Pixels>, TextLayout)>>>,
}

/// The key of a command row's detail: a live task and the completed entry of the same call
/// never share it, since the history read while a turn runs can list both.
fn command_key(live: bool, id: &str) -> String {
    format!("{}:{id}", if live { "live" } else { "done" })
}

/// Finds the freshest `TaskRun` for `key`, checking live tasks first when opened from the
/// running turn and falling back to completed tasks when the turn finishes.
fn resolve_command_task<'a>(key: &str, live: &'a [TaskRun], done: &'a [TaskRun]) -> Option<&'a TaskRun> {
    if let Some(id) = key.strip_prefix("live:") {
        live.iter().find(|t| t.id == id).or_else(|| done.iter().find(|t| t.id == id))
    } else if let Some(id) = key.strip_prefix("done:") {
        done.iter().find(|t| t.id == id)
    } else {
        None
    }
}

/// How much of a command's output a bounded preview keeps: about a screenful.
#[cfg(test)]
const OUTPUT_PREVIEW_LINES: usize = 12;
#[cfg(test)]
const OUTPUT_PREVIEW_CHARS: usize = 1000;

/// The start of a command's output, at most [`OUTPUT_PREVIEW_LINES`] lines and
/// [`OUTPUT_PREVIEW_CHARS`] bytes, ended by an ellipsis when there is more.
#[cfg(test)]
fn command_output_preview(text: &str) -> String {
    let mut shown = String::new();
    let mut cut = false;
    for (ix, line) in text.lines().enumerate() {
        if ix == OUTPUT_PREVIEW_LINES {
            cut = true;
            break;
        }
        if ix > 0 {
            shown.push('\n');
        }
        let room = OUTPUT_PREVIEW_CHARS.saturating_sub(shown.len());
        if line.len() > room {
            let mut end = room;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            shown.push_str(&line[..end]);
            cut = true;
            break;
        }
        shown.push_str(line);
    }
    if cut {
        shown.push_str("\n…");
    }
    shown
}

/// A command or an agent of the session: whether it runs, ended or failed, and what it is.
fn task_row(task: &TaskRun, command: bool, theme: &Theme) -> Div {
    let color = match task.status {
        TaskStatus::Running => theme.accent,
        TaskStatus::Done => theme.success,
        TaskStatus::Failed => theme.error,
    };
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .h(px(22.))
        .text_size(px(12.))
        .child(div().size(px(6.)).flex_none().rounded_full().bg(color))
        .when(command, |this| this.child(div().flex_none().text_color(theme.text_muted).child("$")))
        .child(div().truncate().when(command, |this| this.font_family(MONO).text_size(px(11.5))).child(task.title.clone()))
}

/// Framed card container for an information section of the right pane.
fn info_card(theme: &Theme) -> Div {
    let (bg, shadow_alpha) = if theme.dark {
        (theme.text.opacity(0.035), 0.22)
    } else {
        (theme.editor_bg, 0.055)
    };
    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .bg(bg)
        .border_1()
        .border_color(theme.border)
        .shadow(vec![BoxShadow {
            color: hsla(0., 0., 0., shadow_alpha),
            offset: point(px(0.), px(2.)),
            blur_radius: px(6.),
            spread_radius: px(0.),
            inset: false,
        }])
}

/// The body of a section: its parts one under another.
fn section_body() -> Div {
    div().flex().flex_col().gap(px(10.))
}

fn fact(label: &str, value: String, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .gap(px(10.))
        .text_size(px(12.5))
        .child(div().w(px(86.)).flex_none().text_color(theme.text_muted).child(label.to_owned()))
        .child(div().flex_1().min_w_0().truncate().child(value))
}

fn code_box(text: &str, theme: &Theme) -> Div {
    div()
        .p(px(10.))
        .rounded(px(8.))
        .bg(theme.main_bg)
        .border_1()
        .border_color(theme.border)
        .font_family(MONO)
        .text_size(px(12.))
        .line_height(px(18.))
        .child(text.to_owned())
}

/// Old lines in red, new lines in green.
fn diff_view(old: &str, new: &str, theme: &Theme) -> impl IntoElement {
    let line = |text: &str, sign: &str, color: Hsla| {
        div()
            .flex()
            .px(px(8.))
            .bg(color.opacity(0.12))
            .child(div().w(px(14.)).flex_none().text_color(color).child(sign.to_owned()))
            .child(div().flex_1().min_w_0().child(text.to_owned()))
    };
    div()
        .rounded(px(8.))
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .bg(theme.main_bg)
        .font_family(MONO)
        .text_size(px(12.))
        .line_height(px(18.))
        .py(px(4.))
        .children(old.lines().take(400).map(|l| line(l, "−", theme.error)))
        .children(new.lines().take(400).map(|l| line(l, "+", theme.success)))
}

/// The words around a search match, the matched ones bright on a tint of the accent.
fn matched_snippet(snippet: &str, theme: &Theme) -> StyledText {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for (piece, matched) in library::snippet_pieces(snippet) {
        let start = text.len();
        text.push_str(&piece);
        if matched {
            let style = HighlightStyle {
                color: Some(theme.text),
                font_weight: Some(FontWeight::SEMIBOLD),
                background_color: Some(theme.accent.opacity(0.2)),
                ..Default::default()
            };
            highlights.push((start..text.len(), style));
        }
    }
    StyledText::new(text).with_highlights(highlights)
}

/// What a program said, without empty lines and without ssh's banner of `@` signs.
fn clean_error(error: &str) -> String {
    error.lines().map(str::trim).filter(|line| !line.is_empty() && !line.chars().all(|c| c == '@')).map(|line| line.trim_matches('@').trim()).collect::<Vec<_>>().join("\n")
}

/// How many recent sessions the tree shows until the user picks another number.
const DEFAULT_RECENT: usize = 5;

/// The numbers of recent sessions to choose from in the settings; 0 hides the group.
pub(crate) const RECENT_CHOICES: [usize; 5] = [0, 3, 5, 10, 20];

/// The scan failures shown under the tree; the others are counted.
const SHOWN_FAILURES: usize = 3;

/// Why a scan failed, in a few words: a changed or unknown host key, a refused sign-in, or
/// the last line the program wrote.
fn scan_problem(error: &str) -> String {
    // Before the changed key: a stranger's machine shows a changed key too, and the key is
    // not what to forget.
    if let Some(text) = misdirected_text(error) {
        return text;
    }
    if error.contains("HAS CHANGED") {
        let host = error.split("Host key for ").nth(1).and_then(|rest| rest.split_whitespace().next()).unwrap_or("<host>");
        return t("scan.key_changed").replace("{host}", host);
    }
    if envs::is_unknown_host_key(error) {
        return t("scan.key_unknown").to_string();
    }
    if envs::refused_sign_in(error).is_some() {
        return t("scan.refused").to_string();
    }
    // ssh's last line tells the most.
    let said = scan_said(error);
    let last = said.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or(said);
    last.chars().take(200).collect()
}

/// What the program said when a scan failed: the scan's own prefix (`host · Harness: `)
/// goes, and the host's name the connection puts before it.
fn scan_said(error: &str) -> &str {
    match error.split_once(": ") {
        Some((prefix, rest)) => {
            let host = prefix.split(" · ").next().unwrap_or(prefix);
            rest.strip_prefix(host).and_then(|rest| rest.strip_prefix(": ")).unwrap_or(rest)
        }
        None => error,
    }
}

/// The whole of what the program said when a scan failed, when it says more than the
/// short line of [`scan_problem`].
pub(crate) fn scan_detail(error: &str) -> Option<String> {
    let detail = clean_error(scan_said(error));
    (detail.trim() != scan_problem(error).trim()).then_some(detail)
}

/// What a failure ssh reports in its own words usually means, for the ones that do not
/// say it themselves.
pub(crate) fn scan_hint(error: &str) -> Option<&'static str> {
    let said = scan_said(error);
    if said.contains("Could not resolve hostname") {
        Some(t("scan.hint_dns"))
    } else if said.contains("connect to host") && (said.contains("Permission denied") || said.contains("forbidden by its access permissions")) {
        Some(t("scan.hint_blocked"))
    } else if said.contains("connect to host") && said.contains("timed out") {
        Some(t("scan.hint_timeout"))
    } else if said.contains("connect to host") && said.contains("refused") {
        Some(t("scan.hint_refused"))
    } else {
        None
    }
}

/// What to tell when `error` says the host's local name leads to the internet (see
/// [`SshEnvironment::misdirected`]), with where Windows keeps the names of the Hyper-V
/// Default Switch.
pub(crate) fn misdirected_text(error: &str) -> Option<String> {
    let (name, addresses) = envs::misdirected_name(error)?;
    let mut text = t("scan.misdirected").replace("{host}", &name).replace("{addresses}", &addresses);
    if cfg!(windows) && name.trim_end_matches('.').to_ascii_lowercase().ends_with(".mshome.net") {
        text.push(' ');
        text.push_str(t("scan.hosts_ics"));
    }
    Some(text)
}

/// Text coloured by the highlighter, with the code colours of the theme.
pub(crate) fn code_text(text: SharedString, spans: &[(std::ops::Range<usize>, highlight::Kind)], theme: &Theme) -> StyledText {
    let highlights = code_highlights(&text, spans, theme);
    StyledText::new(text).with_highlights(highlights)
}

fn code_highlights(text: &str, spans: &[(std::ops::Range<usize>, highlight::Kind)], theme: &Theme) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    spans
        .iter()
        .filter(|(range, _)| range.end <= text.len() && text.is_char_boundary(range.start) && text.is_char_boundary(range.end))
        .map(|(range, kind)| {
            let color = match kind {
                highlight::Kind::Keyword => theme.keyword,
                highlight::Kind::String => theme.string,
                highlight::Kind::Number => theme.number,
                highlight::Kind::Comment => theme.comment,
                highlight::Kind::Function => theme.function,
                highlight::Kind::Type => theme.semantic_type,
                highlight::Kind::Annotation => theme.annotation,
            };
            (range.clone(), HighlightStyle { color: Some(color), ..Default::default() })
        })
        .collect()
}

/// A whole block of code coloured line by line, as one text.
fn code_block_text(language: &str, text: &str, theme: &Theme, selected: Option<std::ops::Range<usize>>, find: Option<FindHighlight>) -> StyledText {
    let mut spans = Vec::new();
    if let Some(lang) = highlight::lang_for(language) {
        let mut highlighter = highlight::Highlighter::new(lang);
        let mut offset = 0;
        for line in text.split('\n') {
            for (range, kind) in highlighter.line(line) {
                spans.push((range.start + offset..range.end + offset, kind));
            }
            offset += line.len() + 1;
        }
    }
    let highlights = selection::with_selection(text, code_highlights(text, &spans, theme), selected, text_selection(theme));
    let highlights = with_find(text, highlights, find);
    StyledText::new(text.to_owned()).with_highlights(highlights)
}

/// The selectable texts one block of an answer may hold: a table has one per cell.
const BLOCK_PIECES: usize = 100_000;

/// The texts of the block `bi` of an answer as they are drawn and selected, each with its
/// key in the selection and what joins it to the text before when copied: one text for
/// most blocks, one per cell for a table (a tab between cells, a line between rows), none
/// for a rule.
fn block_pieces(block: &MdBlock, bi: usize) -> Vec<(usize, &str, &'static str)> {
    let key = bi * BLOCK_PIECES;
    match block {
        MdBlock::Paragraph(rich) | MdBlock::Heading(_, rich) | MdBlock::Quote(rich) | MdBlock::Item { text: rich, .. } => vec![(key, rich.text.as_str(), "\n\n")],
        MdBlock::Code { text, .. } => vec![(key, text.as_str(), "\n\n")],
        MdBlock::Rule => Vec::new(),
        MdBlock::Table { rows, .. } => rows
            .iter()
            .enumerate()
            .flat_map(|(r, row)| row.iter().enumerate().map(move |(c, cell)| (r, c, cell)))
            .enumerate()
            .map(|(i, (r, c, cell))| {
                let joint = match (r, c) {
                    (0, 0) => "\n\n",
                    (_, 0) => "\n",
                    _ => "\t",
                };
                (key + i.min(BLOCK_PIECES - 1), cell.text.as_str(), joint)
            })
            .collect(),
    }
}

fn rich_text(rich: &Rich, theme: &Theme, selected: Option<std::ops::Range<usize>>, find: Option<FindHighlight>) -> StyledText {
    let style_of = |kind: &Inline| -> HighlightStyle {
        match kind {
            Inline::Bold => HighlightStyle { font_weight: Some(FontWeight::BOLD), ..Default::default() },
            Inline::Italic => HighlightStyle { font_style: Some(FontStyle::Italic), ..Default::default() },
            Inline::Code => HighlightStyle {
                color: Some(theme.string),
                background_color: Some(theme.hover),
                ..Default::default()
            },
            Inline::Link => HighlightStyle {
                color: Some(theme.link),
                underline: Some(UnderlineStyle { thickness: px(1.), color: Some(theme.link), wavy: false }),
                ..Default::default()
            },
            Inline::Strike => HighlightStyle {
                strikethrough: Some(StrikethroughStyle { thickness: px(1.), color: Some(theme.text_muted) }),
                ..Default::default()
            },
        }
    };
    // Nested styles (bold with code inside) come as pieces that do not overlap.
    let highlights: Vec<(std::ops::Range<usize>, HighlightStyle)> = rich
        .segments()
        .into_iter()
        .map(|(range, kinds)| {
            let mut style = HighlightStyle::default();
            for kind in &kinds {
                style = style.highlight(style_of(kind));
            }
            (range, style)
        })
        .collect();
    let highlights = selection::with_selection(&rich.text, highlights, selected, text_selection(theme));
    let highlights = with_find(&rich.text, highlights, find);
    StyledText::new(rich.text.clone()).with_highlights(highlights)
}

/// Where the find bar's query sits in a text drawn in the conversation, and the colour
/// of its matches there.
#[derive(Clone, Copy)]
struct FindHighlight<'a> {
    query: &'a str,
    background: Hsla,
}

/// The styles of a text with the find bar's matches painted over them, with the shown
/// match stronger than the others.
fn with_find(
    text: &str,
    highlights: Vec<(std::ops::Range<usize>, HighlightStyle)>,
    find: Option<FindHighlight>,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let Some(find) = find else { return highlights };
    let matches = find_bar::find_match_ranges(text, find.query)
        .into_iter()
        .map(|range| (range, HighlightStyle { background_color: Some(find.background), ..Default::default() }));
    selection::with_overlays(text, highlights, matches)
}

/// A plain text of the conversation with the find bar's matches painted on it.
fn text_with_find(text: &str, find: Option<FindHighlight>) -> StyledText {
    StyledText::new(text.to_owned()).with_highlights(with_find(text, Vec::new(), find))
}

impl Shell {
    /// A button that copies a whole prompt or answer as written, a tick for a moment after.
    fn copy_message(&self, ix: usize, text: String, tip: &'static str, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = *cx.global::<Theme>();
        // Clear of the ids of code blocks, which count up from zero.
        let id = usize::MAX - ix;
        let copied = self.copied.is_some_and(|(at, when)| at == id && when.elapsed().as_millis() < 1500);
        div()
            .id(("copy-message", ix))
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.))
            .rounded(px(5.))
            .hover(|style| style.bg(theme.hover))
            .child(icon_sized(if copied { "general/check" } else { "general/copy" }, 14., &theme))
            .tooltip(move |_, cx| tooltip(if copied { t("code.copied") } else { tip }, None, cx))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.copy_block(id, &text, cx)))
    }

    /// Copies a code block, and marks its button for a moment.
    fn copy_block(&mut self, id: usize, text: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.copied = Some((id, std::time::Instant::now()));
        self.repaint_after(std::time::Duration::from_millis(1600), cx);
        cx.notify();
    }

    /// A command row of the right pane, live or completed: a click opens a modal showing
    /// its full command line and formatted output.
    pub(super) fn command_row(&self, task: &TaskRun, live: bool, trailing: Option<AnyElement>, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let color = match task.status {
            TaskStatus::Running => theme.accent,
            TaskStatus::Done => theme.success,
            TaskStatus::Failed => theme.error,
        };
        let key = command_key(live, &task.id);
        let active = self.command_modal.as_ref().is_some_and(|modal| modal.key == key);
        let click_key = key.clone();
        let click_task = task.clone();
        div()
            .id(SharedString::from(format!("command-row-{key}")))
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(24.))
            .text_size(px(12.))
            .px(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(active, |this| this.bg(theme.selection_inactive))
            .when(!active, |this| this.hover(|style| style.bg(theme.hover)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.open_command_modal(click_key.clone(), click_task.clone(), cx)))
            .child(div().size(px(6.)).flex_none().rounded_full().bg(color))
            .child(div().flex_none().text_color(theme.text_muted).child("$"))
            .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(11.5)).child(task.title.clone()))
            .children(trailing)
            .into_any_element()
    }

    /// Opens the modal viewer for a clicked command row.
    fn open_command_modal(&mut self, key: String, task: TaskRun, cx: &mut Context<Self>) {
        self.command_modal = Some(CommandModal {
            key,
            fallback: task,
            cmd_scroll: ScrollHandle::new(),
            out_scroll: ScrollHandle::new(),
            selection: None,
            cmd_box: Default::default(),
            out_box: Default::default(),
        });
        cx.notify();
    }

    fn command_modal_texts(&self) -> Option<(String, String, Option<String>)> {
        let modal = self.command_modal.as_ref()?;
        let live_tasks = self.live_tasks();
        let done_tasks = self.open.as_ref().map(|open| open.tasks.as_slice()).unwrap_or(&[]);
        let task = resolve_command_task(&modal.key, &live_tasks, done_tasks).unwrap_or(&modal.fallback);
        let command = task.command.as_deref().unwrap_or(task.title.as_str()).trim().to_owned();
        let output = task.output.as_deref().map(|s| s.trim_matches(['\r', '\n'])).filter(|s| !s.trim().is_empty()).map(str::to_owned);
        Some((modal.key.clone(), command, output))
    }

    fn copy_command_modal_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((key, command, output)) = self.command_modal_texts() else { return false };
        let Some(sel) = self.command_modal.as_ref().and_then(|m| m.selection) else { return false };
        let source = match sel.field {
            ModalField::Command => command.as_str(),
            ModalField::Output => output.as_deref().unwrap_or(""),
        };
        let Some(slice) = sel.slice(source).map(str::to_owned) else { return false };
        let prefix = match sel.field {
            ModalField::Command => "cmd",
            ModalField::Output => "out",
        };
        self.copy_command(format!("{prefix}:{key}"), &slice, cx);
        self.status = Some(t("code.copied").to_owned());
        true
    }

    fn select_all_command_modal(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_, command, output)) = self.command_modal_texts() else { return false };
        let Some(modal) = &mut self.command_modal else { return false };
        let field = modal.selection.map(|s| s.field).unwrap_or_else(|| if output.is_some() { ModalField::Output } else { ModalField::Command });
        let len = match field {
            ModalField::Command => command.len(),
            ModalField::Output => output.as_ref().map_or(0, String::len),
        };
        if len == 0 {
            return false;
        }
        modal.selection = Some(ModalSelection {
            field,
            anchor: 0,
            head: len,
            dragging: false,
            unit: SelectUnit::All,
            origin: (0, len),
        });
        cx.notify();
        true
    }

    fn render_modal_selectable_text(
        &self,
        id: &'static str,
        field: ModalField,
        text: String,
        color: Hsla,
        box_ref: &std::rc::Rc<std::cell::RefCell<Option<(Bounds<Pixels>, TextLayout)>>>,
        selected: Option<std::ops::Range<usize>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let highlights = selection::with_selection(&text, Vec::new(), selected, text_selection(theme));
        let styled = StyledText::new(text.clone()).with_highlights(highlights);
        let layout = styled.layout().clone();
        let down_layout = layout.clone();
        let move_box = box_ref.clone();
        let record_box = box_ref.clone();
        let down_box = box_ref.clone();
        let record = canvas(
            move |bounds, _, _| {
                *record_box.borrow_mut() = Some((bounds, layout.clone()));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .id(id)
            .relative()
            .w_full()
            .cursor_text()
            .text_color(color)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.focus.focus(window, cx);
                    let Some(modal) = &mut this.command_modal else { return };
                    let pos = if let Some((bounds, _)) = *down_box.borrow() {
                        clamp_point(event.position, bounds)
                    } else {
                        event.position
                    };
                    let offset = text_index_at(&down_layout, pos);
                    let letter = text_letter_at(&down_layout, pos);
                    let unit = match event.click_count {
                        2 => SelectUnit::Word,
                        count if count >= 3 => SelectUnit::Line,
                        _ => SelectUnit::Letter,
                    };
                    let sel = match modal.selection {
                        _ if unit != SelectUnit::Letter => {
                            let taken = unit_around(&text, letter, unit);
                            ModalSelection { field, anchor: taken.start, head: taken.end, dragging: true, unit, origin: (taken.start, taken.end) }
                        }
                        Some(prev) if event.modifiers.shift && prev.field == field => {
                            ModalSelection { field, anchor: prev.anchor, head: offset, dragging: true, unit: SelectUnit::Letter, origin: (prev.anchor, prev.anchor) }
                        }
                        _ => ModalSelection { field, anchor: offset, head: offset, dragging: true, unit: SelectUnit::Letter, origin: (offset, offset) },
                    };
                    modal.selection = Some(sel);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let Some(modal) = &mut this.command_modal else { return };
                let Some(sel) = &mut modal.selection else { return };
                if !sel.dragging || sel.field != field || event.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                if let Some((bounds, layout)) = move_box.borrow().as_ref() {
                    let pos = clamp_point(event.position, *bounds);
                    let offset = text_index_at(layout, pos);
                    let letter = text_letter_at(layout, pos);
                    if sel.drag_to(offset, letter, &layout.text()) {
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| {
                    if let Some(sel) = this.command_modal.as_mut().and_then(|m| m.selection.as_mut()) {
                        sel.dragging = false;
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| {
                    if let Some(sel) = this.command_modal.as_mut().and_then(|m| m.selection.as_mut()) {
                        sel.dragging = false;
                    }
                }),
            )
            .child(styled)
            .child(record)
            .into_any_element()
    }

    /// Full-window modal showing a clicked command's full command line and output clearly.
    fn render_command_modal(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.command_modal.as_ref()?;
        let theme = *cx.global::<Theme>();
        let live_tasks = self.live_tasks();
        let done_tasks = self.open.as_ref().map(|open| open.tasks.as_slice()).unwrap_or(&[]);
        let task = resolve_command_task(&modal.key, &live_tasks, done_tasks).unwrap_or(&modal.fallback);
        let failed = task.status == TaskStatus::Failed;
        let (status_color, status_text) = match task.status {
            TaskStatus::Running => (theme.accent, t("status.working")),
            TaskStatus::Done => (theme.success, t("mission.state.done")),
            TaskStatus::Failed => (theme.error, t("mission.state.failed")),
        };
        let command = task.command.as_deref().unwrap_or(task.title.as_str()).trim().to_owned();
        let output = task.output.as_deref().map(|s| s.trim_matches(['\r', '\n'])).filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let cmd_selected = modal.selection.filter(|s| s.field == ModalField::Command).and_then(|s| s.range(command.len()));
        let out_selected = modal
            .selection
            .filter(|s| s.field == ModalField::Output)
            .and_then(|s| output.as_ref().and_then(|o| s.range(o.len())));

        let copy_btn = |id: &'static str, copy_key: String, text: String, cx: &mut Context<Self>| {
            let copied = self.copied_command.as_ref().is_some_and(|(shown, at)| *shown == copy_key && at.elapsed().as_millis() < 1500);
            div()
                .id(id)
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(if copied { theme.accent } else { theme.text_secondary })
                .hover(|style| style.bg(theme.hover).text_color(theme.text))
                .child(if copied { t("code.copied") } else { t("code.copy") })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.copy_command(copy_key.clone(), &text, cx);
                }))
        };
        let copy_cmd = copy_btn("command-modal-copy-cmd", format!("cmd:{}", modal.key), command.clone(), cx);
        let copy_out = output.clone().map(|out_text| copy_btn("command-modal-copy-out", format!("out:{}", modal.key), out_text, cx));
        let cmd_elem = self.render_modal_selectable_text(
            "command-modal-cmd-text",
            ModalField::Command,
            command,
            theme.text,
            &modal.cmd_box,
            cmd_selected,
            &theme,
            cx,
        );
        let out_elem = output.as_ref().map(|out| {
            self.render_modal_selectable_text(
                "command-modal-out-text",
                ModalField::Output,
                out.clone(),
                if failed { theme.error } else { theme.text_secondary },
                &modal.out_box,
                out_selected,
                &theme,
                cx,
            )
        });

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(999.))
                            .bg(status_color.opacity(0.14))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(status_color)
                            .child(div().size(px(6.)).rounded_full().bg(status_color))
                            .child(status_text),
                    )
                    .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_size(px(14.)).child(task.title.clone())),
            )
            .child(icon_button("command-modal-close", "general/close", t("window.close"), Some("Esc".into()), &theme).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.command_modal = None;
                cx.notify();
            })));

        let cmd_scroll = div()
            .id("command-modal-cmd-body")
            .w_full()
            .max_h(px(160.))
            .overflow_y_scroll()
            .track_scroll(&modal.cmd_scroll)
            .p(px(12.))
            .font_family(MONO)
            .text_size(px(12.5))
            .line_height(px(19.))
            .whitespace_normal()
            .child(cmd_elem);

        let command_card = div()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(8.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(if failed { theme.error.opacity(0.45) } else { theme.border })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .child("$")
                            .child(t("command.command").to_uppercase()),
                    )
                    .child(copy_cmd),
            )
            .child(scrollable("command-modal-cmd-scroll", &modal.cmd_scroll, cmd_scroll, &theme, window, cx));

        let output_body: AnyElement = match out_elem {
            Some(elem) => {
                let out_inner = div()
                    .id("command-modal-out-body")
                    .w_full()
                    .min_h(px(120.))
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .track_scroll(&modal.out_scroll)
                    .p(px(12.))
                    .font_family(MONO)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .whitespace_normal()
                    .child(elem);
                scrollable("command-modal-out-scroll", &modal.out_scroll, out_inner, &theme, window, cx).into_any_element()
            }
            None => div()
                .px(px(12.))
                .py(px(18.))
                .text_size(px(12.5))
                .text_color(theme.text_muted)
                .child(if task.status == TaskStatus::Running { t("status.working") } else { t("command.no_output") })
                .into_any_element(),
        };

        let output_card = div()
            .flex()
            .flex_col()
            .rounded(px(8.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(if failed { theme.error.opacity(0.45) } else { theme.border })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if failed { theme.error } else { theme.text_muted })
                            .child(t("command.output").to_uppercase())
                            .when_some(output.as_ref().map(|o| o.lines().count()), |this, count| {
                                this.child(
                                    div()
                                        .px(px(6.))
                                        .rounded(px(8.))
                                        .bg(theme.hover)
                                        .text_color(theme.text_muted)
                                        .font_weight(FontWeight::NORMAL)
                                        .child(count.to_string()),
                                )
                            }),
                    )
                    .children(copy_out),
            )
            .child(output_body);

        Some(
            div()
                .id("command-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(0., 0., 0., 0.45))
                .occlude()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.command_modal = None;
                    cx.notify();
                }))
                .child(
                    island(&theme)
                        .id("command-modal")
                        .w(px(760.))
                        .max_w(relative(0.88))
                        .max_h(relative(0.84))
                        .p(px(18.))
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .bg(theme.editor_bg)
                        .shadow(popup_shadow(&theme))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(header)
                        .child(command_card)
                        .child(output_card),
                )
                .into_any_element(),
        )
    }

    /// Copies a command line, and marks its button for a moment.
    fn copy_command(&mut self, key: String, text: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.copied_command = Some((key, std::time::Instant::now()));
        self.repaint_after(std::time::Duration::from_millis(1600), cx);
        cx.notify();
    }

    /// Runs a block of code from the conversation in the terminal of the window, in the
    /// session's folder on its host; an external terminal when that cannot start.
    fn run_block(&mut self, shell: launch::Shell, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_folder_gone(cx) {
            return;
        }
        let Some(open) = &self.open else { return };
        let Some(env) = self.env_for(&open.summary.key.env) else { return };
        let cwd = open.summary.cwd.clone();
        let line = launch::block_line(&*env, cwd.as_deref(), shell, text);
        let title = model::shorten(text.lines().next().unwrap_or_default().trim(), 80);
        if self.show_in_terminal(line, title, window, cx) {
            return;
        }
        let result = launch::run_in_terminal(&*env, cwd.as_deref(), shell, text);
        if result.is_ok() {
            self.status = Some(t("code.started").to_owned());
        }
        self.report(result, cx);
        cx.notify();
    }

    /// The open session resumed in its harness's own interface, in the terminal of the window.
    pub(super) fn resume_in_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_folder_gone(cx) {
            return;
        }
        let Some(open) = &self.open else { return };
        let Some(env) = self.env_for(&open.summary.key.env) else { return };
        let summary = open.summary.clone();
        if self.turn_drop(&summary.key).is_some() {
            self.status = Some(t("drop.terminal").to_owned());
            cx.notify();
            return;
        }
        let title = format!("{} · {}", summary.key.harness.label(), session_title(&summary));
        if self.show_in_terminal(launch::resume_line(&*env, &summary), title, window, cx) {
            if let Some(view) = self.terminals.last() {
                view.update(cx, |view, _| view.harness = true);
            }
        } else {
            let result = launch::resume_in_terminal(&*env, &summary);
            self.report(result, cx);
        }
    }

    fn markdown_view(&self, blocks: &[MdBlock], base: usize, find: Option<FindHighlight>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = *cx.global::<Theme>();
        let copied = self.copied.filter(|(_, at)| at.elapsed().as_millis() < 1500).map(|(id, _)| id);
        let buttons: Vec<Option<AnyElement>> = blocks
            .iter()
            .enumerate()
            .map(|(bi, block)| {
                let MdBlock::Code { language, text } = block else { return None };
                let id = base * 100 + bi;
                let shell = launch::Shell::of_tag(language);
                let button = |name: &str, label: &'static str| {
                    div()
                        .id(SharedString::from(format!("{name}-{id}")))
                        .flex()
                        .items_center()
                        .h(px(20.))
                        .px(px(7.))
                        .rounded(px(5.))
                        .text_size(px(11.))
                        .text_color(theme.text_secondary)
                        .hover(|style| style.bg(theme.hover).text_color(theme.text))
                        .child(label)
                };
                let copy_text = text.clone();
                let run_text = text.clone();
                Some(
                    div()
                        .flex()
                        .gap(px(2.))
                        .when_some(shell, |this, shell| {
                            this.child(button("run", t("code.run")).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.run_block(shell, &run_text, window, cx)
                            })))
                        })
                        .child(
                            button("copy", if copied == Some(id) { t("code.copied") } else { t("code.copy") }).on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| this.copy_block(id, &copy_text, cx),
                            )),
                        )
                        .into_any_element(),
                )
            })
            .collect();
        let selectable_rich = |this: &Self, key: usize, rich: &Rich, cx: &mut Context<Self>| {
            let range = this.selection.as_ref().and_then(|selection| selection.range_in((base, key), rich.text.len()));
            let links = rich.links.iter().filter(|(_, url)| crate::markdown::opens_in_browser(url)).cloned().collect();
            this.selectable((base, key), rich_text(rich, &theme, range, find), links, rich.paths(), cx)
        };
        // Each block's texts, drawn so they can be selected: one per cell for a table.
        let texts: Vec<Vec<AnyElement>> = blocks
            .iter()
            .enumerate()
            .map(|(bi, block)| {
                let key = bi * BLOCK_PIECES;
                match block {
                    MdBlock::Paragraph(rich) | MdBlock::Heading(_, rich) | MdBlock::Quote(rich) | MdBlock::Item { text: rich, .. } => {
                        vec![selectable_rich(self, key, rich, cx)]
                    }
                    MdBlock::Code { language, text } => {
                        let range = self.selection.as_ref().and_then(|selection| selection.range_in((base, key), text.len()));
                        vec![self.selectable((base, key), code_block_text(language, text, &theme, range, find), Vec::new(), Vec::new(), cx)]
                    }
                    MdBlock::Rule => Vec::new(),
                    MdBlock::Table { rows, .. } => rows
                        .iter()
                        .flatten()
                        .enumerate()
                        .map(|(i, cell)| selectable_rich(self, key + i.min(BLOCK_PIECES - 1), cell, cx))
                        .collect(),
                }
            })
            .collect();
        markdown_blocks(blocks, &theme, buttons, texts, find)
    }
}

fn markdown_blocks(blocks: &[MdBlock], theme: &Theme, buttons: Vec<Option<AnyElement>>, texts: Vec<Vec<AnyElement>>, find: Option<FindHighlight>) -> impl IntoElement + use<> {
    let theme = *theme;
    let theme = &theme;
    let mut buttons = buttons.into_iter();
    let mut texts = texts.into_iter();
    let elements: Vec<AnyElement> = blocks.iter().map(|block| {
        let button = buttons.next().flatten();
        let mut pieces = texts.next().unwrap_or_default();
        if let MdBlock::Table { aligns, rows } = block {
            return markdown_table(aligns, rows, pieces, theme, find);
        }
        let custom = (!pieces.is_empty()).then(|| pieces.remove(0));
        let rich_of = |custom: Option<AnyElement>, rich: &Rich| custom.unwrap_or_else(|| rich_text(rich, theme, None, find).into_any_element());
        match block {
            MdBlock::Paragraph(rich) => div().child(rich_of(custom, rich)).into_any_element(),
            MdBlock::Heading(level, rich) => div()
                .mt(px(4.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(match level {
                    1 => 19.,
                    2 => 16.5,
                    3 => 14.5,
                    _ => 13.5,
                }))
                .child(rich_of(custom, rich))
                .into_any_element(),
            MdBlock::Item { depth, marker, text } => div()
                .flex()
                .gap(px(8.))
                .pl(px(4. + *depth as f32 * 18.))
                .child(div().flex_none().min_w(px(14.)).text_color(theme.text_muted).child(marker.clone()))
                .child(div().flex_1().min_w_0().child(rich_of(custom, text)))
                .into_any_element(),
            MdBlock::Quote(rich) => div()
                .pl(px(12.))
                .border_l_2()
                .border_color(theme.accent.opacity(0.6))
                .text_color(theme.text_secondary)
                .child(rich_of(custom, rich))
                .into_any_element(),
            MdBlock::Code { language, text } => div()
                .flex()
                .flex_col()
                .rounded(px(10.))
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .bg(theme.main_bg)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pl(px(12.))
                        .pr(px(6.))
                        .py(px(3.))
                        .text_size(px(11.))
                        .text_color(theme.text_muted)
                        .border_b_1()
                        .border_color(theme.border)
                        .child(if language.is_empty() { "code".to_owned() } else { language.clone() })
                        .children(button),
                )
                .child(
                    div()
                        .p(px(12.))
                        .font_family(MONO)
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(theme.code)
                        .child(custom.unwrap_or_else(|| code_block_text(language, text, theme, None, find).into_any_element())),
                )
                .into_any_element(),
            MdBlock::Rule => div().h(px(1.)).bg(theme.border).my(px(4.)).into_any_element(),
            MdBlock::Table { .. } => unreachable!("drawn above"),
        }
    }).collect();
    div().flex().flex_col().gap(px(8.)).text_size(px(13.5)).line_height(px(21.)).children(elements)
}

/// Cells this short keep their column wide enough to stay on one line.
const TABLE_SHORT_CELL: usize = 16;

/// How each column of a table takes the width: its share of the room, by its longest cell
/// within bounds, so long text gets the room; and the least width it keeps, so a column of
/// short labels never wraps them.
fn table_columns(rows: &[Vec<Rich>]) -> Vec<(f32, f32)> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    (0..columns)
        .map(|c| {
            let longest = rows.iter().filter_map(|row| row.get(c)).map(|cell| cell.text.chars().count()).max().unwrap_or(0);
            let least = if longest <= TABLE_SHORT_CELL { longest as f32 * 7.8 + 26. } else { 0. };
            ((longest as f32).clamp(12., 48.), least)
        })
        .collect()
}

/// A table of an answer: a head row on a tinted band, lines between rows, columns that
/// line up across rows and wrap their text. `cells` are the drawn texts of its cells in
/// reading order; a cell without one is drawn plain.
fn markdown_table(aligns: &[crate::markdown::Align], rows: &[Vec<Rich>], cells: Vec<AnyElement>, theme: &Theme, find: Option<FindHighlight>) -> AnyElement {
    use crate::markdown::Align;
    let columns = table_columns(rows);
    let mut cells = cells.into_iter();
    let last = rows.len().saturating_sub(1);
    let row_elements: Vec<AnyElement> = rows
        .iter()
        .enumerate()
        .map(|(r, row)| {
            let head = r == 0;
            let row_cells: Vec<AnyElement> = columns
                .iter()
                .enumerate()
                .map(|(c, (weight, least))| {
                    let text = match row.get(c) {
                        Some(cell) => cells.next().unwrap_or_else(|| rich_text(cell, theme, None, find).into_any_element()),
                        None => div().into_any_element(),
                    };
                    let cell = div()
                        .flex_grow(*weight)
                        .flex_basis(px(0.))
                        .min_w(px(*least))
                        .px(px(12.))
                        .py(px(7.))
                        .when(c > 0, |this| this.border_l_1().border_color(theme.border.opacity(0.6)))
                        .when(head, |this| this.font_weight(FontWeight::SEMIBOLD).text_color(theme.text));
                    match aligns.get(c) {
                        Some(Align::Center) => cell.text_center(),
                        Some(Align::Right) => cell.text_right(),
                        _ => cell,
                    }
                    .child(text)
                    .into_any_element()
                })
                .collect();
            div()
                .flex()
                .w_full()
                .when(head, |this| this.bg(theme.hover))
                .when(r < last, |this| this.border_b_1().border_color(theme.border))
                .children(row_cells)
                .into_any_element()
        })
        .collect();
    div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(8.))
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .text_size(px(13.))
        .line_height(px(19.))
        .children(row_elements)
        .into_any_element()
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<Theme>();
        self.drawn_text.borrow_mut().clear();
        let left = (!self.left_hidden).then(|| self.render_left(window, cx));
        let center = self.render_center(window, cx);
        let right = (!self.right_hidden).then(|| self.render_right(window, cx));
        let left_stripe = self.left_hidden.then(|| self.render_stripe(Side::Left, cx));
        let right_stripe = self.right_hidden.then(|| self.render_stripe(Side::Right, cx));
        if let Some((key, call)) = self.attention.take()
            && !window.is_window_active()
        {
            window.request_attention();
            self.notify_attention(key, call);
        }
        let viewer = self.render_viewer(window, cx);
        let command_modal = self.render_command_modal(window, cx);
        let context_menu = self.render_context_menu(window, cx);
        let selection_bubble = self.render_selection_bubble(cx);
        let path_menu = self.render_path_menu(cx);
        let left_handle = self.render_handle(Side::Left, cx);
        let right_handle = self.render_handle(Side::Right, cx);
        let titlebar = self.render_titlebar(window, cx);
        let resize_border = self.render_resize_border(window);
        let settings = self.settings.map(|page| self.render_settings(page, window, cx));
        let new_session = self.render_new_session(window, cx);
        let transfer = self.render_transfer(window, cx);
        let ssh_dialog = self.render_ssh_dialog(window, cx);
        let skill_ask = self.render_skill_ask(cx);
        let quit_ask = self.render_quit_ask(cx);
        div()
            .id("shell")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::root_capture_key))
            .on_key_down(cx.listener(Self::root_key))
            .on_mouse_move(cx.listener(Self::resize_move))
            .on_mouse_move(cx.listener(Self::selection_drag_move))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_resize(cx)))
            .when(self.resizing.is_some(), |this| this.cursor_col_resize())
            .when(self.resizing_terminal, |this| this.cursor_row_resize())
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.main_bg)
            .text_color(theme.text)
            .font_family("Inter")
            .text_size(px(13.))
            .child(titlebar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .px(px(EDGE))
                    .pb(px(EDGE))
                    .children(left)
                    .children(left_stripe)
                    .when(!self.left_hidden, |this| this.child(left_handle))
                    .when(self.left_hidden, |this| this.child(div().flex_none().w(px(EDGE))))
                    .child(center)
                    .when(!self.right_hidden, |this| this.child(right_handle))
                    .when(self.right_hidden, |this| this.child(div().flex_none().w(px(EDGE))))
                    .children(right)
                    .children(right_stripe),
            )
            .children(settings)
            .children(resize_border)
            .children(viewer)
            .children(command_modal)
            .children(context_menu)
            .children(selection_bubble)
            .children(path_menu)
            .children(new_session)
            .children(transfer)
            .children(ssh_dialog)
            .children(skill_ask)
            .children(quit_ask)
    }
}

/// Why a session calls its user back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Waiting,
    YourTurn,
    /// The turn of the window asks a question or a permission.
    Asks,
    Done,
    Failed,
}

impl Call {
    fn text(self) -> &'static str {
        match self {
            Call::Waiting => t("notify.waiting"),
            Call::YourTurn => t("notify.your_turn"),
            Call::Asks => t("notify.asks"),
            Call::Done => t("notify.done"),
            Call::Failed => t("notify.failed"),
        }
    }
}

/// The Claude sessions of an SSH host a poll looks at.
struct WatchedHost {
    env: SharedEnv,
    /// The Claude projects folder on the host, from the sessions known there.
    root: Option<String>,
    /// Pinned session files, looked at whether written lately or not.
    pinned: Vec<String>,
    /// Every Claude session file known on the host, with its size; no size for the open
    /// session, which has a poll of its own.
    known: HashMap<String, (SessionKey, Option<u64>)>,
}

/// What the poll of a remote session saw.
struct WatchedRemote {
    size: u64,
    modified_ms: i64,
    turn: Option<TurnState>,
}

/// Polls between two looks at remote sessions.
const PINNED_POLL_TICKS: u64 = 5;
/// A remote session file written this many minutes ago or later is looked at.
const RECENT_MINUTES: u32 = 2;

/// The Claude projects folder of a session file: `…/.claude/projects`, where the
/// sessions are `<folder>/<id>.jsonl`.
fn claude_projects_root(path: &str) -> Option<String> {
    let end = path.find("/.claude/projects/")? + "/.claude/projects".len();
    Some(path[..end].to_owned())
}
/// The end of a pinned remote session read to see where its turn stands.
const PINNED_TAIL_BYTES: u64 = 64 * 1024;

/// Size and time of the last write of files on a Unix host, in one command, and of the
/// session files in the Claude projects folder `root` written in the last
/// [`RECENT_MINUTES`]; a missing file is left out.
fn remote_stats(env: &dyn Environment, root: Option<&str>, paths: &[&str]) -> std::io::Result<HashMap<String, (u64, i64)>> {
    let script = format!(
        r#"r=$1; shift; {{ for f; do printf '%s\n' "$f"; done; [ -n "$r" ] && find "$r" -mindepth 2 -maxdepth 2 -name '*.jsonl' -mmin -{RECENT_MINUTES} 2>/dev/null; }} | while IFS= read -r f; do stat -c '%s %Y %n' -- "$f" 2>/dev/null; done; true"#
    );
    let mut args = vec!["-c", script.as_str(), "sh", root.unwrap_or("")];
    args.extend_from_slice(paths);
    let out = env.run("sh", &args, None)?;
    Ok(parse_stats(&out))
}

/// When Codex, dsh, OpenCode, Pi and Antigravity last wrote their history on a host, for the harnesses
/// that wrote in the last [`RECENT_MINUTES`], in one command.
fn other_stamps(env: &dyn Environment) -> std::io::Result<Vec<(HarnessKind, i64)>> {
    let script = format!(
        r#"m() {{ k=$1; shift; t=$(find "$@" -mmin -{RECENT_MINUTES} -printf '%T@\n' 2>/dev/null | sort -n | tail -n 1); [ -n "$t" ] && printf '%s %s\n' "$k" "$t"; }}
m codex "$HOME/.codex/sessions" "$HOME/.codex/archived_sessions" -name '*.jsonl'
m deepseek "$HOME/.dsh/sessions" -name 'session.v*'
m opencode "$HOME/.local/share/opencode" -maxdepth 1 -name 'opencode.db*'
m pi "$HOME/.pi/agent/sessions" -name '*.jsonl'
m antigravity "$HOME/.gemini" -path '*/brain/*' -name 'transcript*.jsonl'
true"#
    );
    Ok(parse_stamps(&env.run("sh", &["-c", &script], None)?))
}

/// `harness seconds` lines of [`other_stamps`].
fn parse_stamps(out: &str) -> Vec<(HarnessKind, i64)> {
    out.lines()
        .filter_map(|line| {
            let (harness, seconds) = line.split_once(' ')?;
            let harness = match harness {
                "codex" => HarnessKind::Codex,
                "deepseek" => HarnessKind::DeepSeek,
                "opencode" => HarnessKind::OpenCode,
                "pi" => HarnessKind::Pi,
                "antigravity" => HarnessKind::Antigravity,
                _ => return None,
            };
            Some((harness, (seconds.trim().parse::<f64>().ok()? * 1000.0) as i64))
        })
        .collect()
}

/// `size seconds path` lines of `stat -c '%s %Y %n'`.
fn parse_stats(out: &str) -> HashMap<String, (u64, i64)> {
    out.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            let size = parts.next()?.parse().ok()?;
            let seconds: i64 = parts.next()?.parse().ok()?;
            Some((parts.next()?.to_owned(), (size, seconds * 1000)))
        })
        .collect()
}

#[cfg(test)]
mod tail_tests {
    #[test]
    fn only_the_end_of_a_growing_conversation_is_replaced() {
        assert_eq!(super::changed_tail(10, 12), (9..10, 3), "the last row and two new ones");
        assert_eq!(super::changed_tail(10, 10), (9..10, 1));
        assert_eq!(super::changed_tail(10, 8), (7..10, 1), "rows folded into the one before");
        assert_eq!(super::changed_tail(0, 5), (0..0, 5));
        assert_eq!(super::changed_tail(4, 0), (0..4, 0));
    }

    /// A message of today shows its hour; an older one its date too.
    #[test]
    fn a_message_time_names_the_day_only_when_it_is_not_today() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let at = |d: u32, h: u32, m: u32| today.with_day(d).unwrap().and_hms_opt(h, m, 5).unwrap();
        use chrono::Datelike as _;
        assert_eq!(super::clock_text(at(27, 9, 4), today), ("09:04".to_owned(), "2026-11-27 09:04:05".to_owned()));
        assert_eq!(super::clock_text(at(26, 23, 59), today).0, "2026-11-26 23:59");
        assert_eq!(super::clock(0), None, "a history without times shows none");
    }
}

#[cfg(test)]
mod command_tests {
    /// The detail under a command row previews a screenful of its output, not a whole log.
    #[test]
    fn a_command_output_preview_stops_after_a_screenful() {
        let output = (1..=40).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let preview = super::command_output_preview(&output);
        assert_eq!(preview.lines().count(), super::OUTPUT_PREVIEW_LINES + 1);
        assert!(preview.ends_with("\n…"));
        assert!(preview.starts_with("line 1\nline 2"));
        assert!(!preview.contains("line 13"), "the lines after the screenful stay out");
    }

    /// A single very long line is cut at a character, never inside one.
    #[test]
    fn a_command_output_preview_cuts_a_long_line_at_a_character() {
        let output = "я".repeat(super::OUTPUT_PREVIEW_CHARS);
        let preview = super::command_output_preview(&output);
        let body = preview.strip_suffix("\n…").unwrap();
        assert_eq!(body.chars().count() * "я".len(), body.len(), "the cut is on a character");
        assert!(body.len() <= super::OUTPUT_PREVIEW_CHARS);
    }

    /// A short output is shown as it is.
    #[test]
    fn a_short_command_output_is_shown_whole() {
        assert_eq!(super::command_output_preview("ok\n"), "ok");
        assert_eq!(super::command_output_preview("a\nb"), "a\nb");
    }

    #[test]
    fn resolving_command_modal_task_tracks_live_and_finished_runs() {
        let task = |id: &str, status: model::TaskStatus| model::TaskRun {
            id: id.into(),
            kind: model::ToolKind::Shell,
            title: id.into(),
            status,
            started_ms: 0,
            command: Some(format!("cmd {id}")),
            output: Some("ok".into()),
        };
        let live = vec![task("1", model::TaskStatus::Running)];
        let done = vec![task("1", model::TaskStatus::Done), task("2", model::TaskStatus::Failed)];

        assert_eq!(
            super::resolve_command_task("live:1", &live, &done).map(|t| t.status),
            Some(model::TaskStatus::Running)
        );
        assert_eq!(
            super::resolve_command_task("live:1", &[], &done).map(|t| t.status),
            Some(model::TaskStatus::Done)
        );
        assert_eq!(
            super::resolve_command_task("done:2", &live, &done).map(|t| t.status),
            Some(model::TaskStatus::Failed)
        );
    }

    #[test]
    fn modal_selection_slices_and_grows_across_words() {
        let text = "hello world\nsecond line";
        let mut sel = super::ModalSelection {
            field: super::ModalField::Output,
            anchor: 0,
            head: 5,
            dragging: true,
            unit: ui_kit::SelectUnit::Word,
            origin: (0, 5),
        };
        assert_eq!(sel.slice(text), Some("hello"));
        assert!(sel.drag_to(8, 7, text));
        assert_eq!(sel.slice(text), Some("hello world"));
    }
}

#[cfg(test)]
mod pinned_tests {
    /// A turn begun in a session the user had left is found in a history read mid-turn: the
    /// live items start after its own prompt, so the prompt and answer are not shown twice.
    #[test]
    fn a_live_turn_begun_in_a_closed_session_starts_after_its_own_prompt() {
        use model::{Block, Entry, Role, Transcript};
        let entry = |role: Role, text: &str, ms: i64| Entry {
            id: String::new(),
            role,
            timestamp_ms: ms,
            blocks: vec![Block::Text { text: text.into() }],
            model: None,
            usage: None,
            compact_summary: false,
        };
        let history = Transcript {
            entries: vec![
                entry(Role::User, "the turn", 1_000),
                entry(Role::Assistant, "an answer", 2_000),
                entry(Role::User, "the turn", 3_000),
                entry(Role::Assistant, "its answer", 4_000),
                entry(Role::User, "the turn", 5_000),
                entry(Role::Assistant, "its answer again", 6_000),
            ],
            ..Transcript::default()
        };
        let items = super::display::items(&history);
        assert_eq!(super::live_turn_start(&items, 2_500, "the turn"), Some(4), "the last prompt of the turn, not an older one");
        assert_eq!(super::live_turn_start(&items, 7_000, "the turn"), Some(4), "a clock a little behind, or whole seconds");
        assert_eq!(super::live_turn_start(&items, 10_500, "the turn"), None, "a prompt older than the turn is not its own");
        assert_eq!(super::live_turn_start(&items, 2_500, "another prompt"), None);
    }

    /// A group the library names itself takes its word from the translations of the window,
    /// also a project without a folder; a project's own name stays as it is.
    #[test]
    fn a_group_named_by_the_window_takes_its_word_from_the_translations() {
        let node = |kind: library::TreeNodeKind, label: &str| library::TreeNode {
            kind,
            label: label.into(),
            detail: None,
            collapsed: false,
            pinned: false,
            updated_ms: 0,
            children: Vec::new(),
            start: None,
            harness: None,
        };
        let group = |id: &str, label: &str| node(library::TreeNodeKind::Group(id.into()), label);
        assert_eq!(super::group_label_key(&group(library::PINNED_GROUP, "Pinned")), Some("group.pinned"));
        assert_eq!(super::group_label_key(&group(library::RECENT_GROUP, "Recent")), Some("group.recent"));
        assert_eq!(super::group_label_key(&group(model::EnvId::LOCAL, "local")), Some("group.local"));
        assert_eq!(super::group_label_key(&group("local|", library::NO_FOLDER)), Some("spend.no_folder"));
        assert_eq!(super::group_label_key(&group("local|/w/app", "app")), None);
        let mut named = group("local|/w/no folder", library::NO_FOLDER);
        named.detail = Some("/w/No folder".into());
        assert_eq!(super::group_label_key(&named), None, "a project folder of that name keeps it");
    }

    /// A session begun with a picture alone is named by a translated label and its day; one
    /// with a prompt keeps its prompt, and the fallback never becomes the summary's title.
    #[test]
    fn a_picture_alone_names_a_session_in_the_window() {
        let summary = |first_prompt: Option<&str>, first_attachment: bool| model::SessionSummary {
            key: model::SessionKey { env: model::EnvId::local(), harness: model::HarnessKind::Claude, id: "s1".into() },
            title: String::new(),
            first_prompt: first_prompt.map(str::to_owned),
            first_attachment,
            cwd: None,
            git_branch: None,
            model: None,
            // 2025-06-01: never today, so the date shows with the hour.
            created_ms: 1_748_772_000_000,
            updated_ms: 0,
            parent: None,
            source: model::SourceStamp::default(),
            turn: None,
        };
        let title = super::session_title(&summary(None, true));
        assert!(title.starts_with(&format!("{} · ", crate::i18n::t("tree.picture"))), "{title}");
        assert!(title.contains("2025-06-01"), "{title}");
        assert_eq!(super::session_title(&summary(Some("Fix the build"), true)), "Fix the build");
        assert_eq!(super::session_title(&summary(None, false)), "s1");
        assert!(super::is_picture_fallback(Some(&summary(None, true)), &title), "an unchanged rename stores no title");
        assert!(!super::is_picture_fallback(Some(&summary(None, true)), "Screenshot of the bug"));
    }

    /// The answer a turn showed live is found in the history with other spaces, and a
    /// history without it yet is told apart.
    #[test]
    fn a_live_answer_is_found_in_the_history_that_holds_it() {
        use model::{Block, Entry, Role, Transcript};
        let answer = |text: &str| Entry {
            id: "a".into(),
            role: Role::Assistant,
            timestamp_ms: 0,
            blocks: vec![Block::Thinking { text: "hm".into() }, Block::Text { text: text.into() }],
            model: None,
            usage: None,
            compact_summary: false,
        };
        let live = Transcript { entries: vec![answer("Checked  the browser tools:

Chrome is there.")], ..Transcript::default() };
        let mark = super::answer_mark(&live).unwrap();
        let written = Transcript { entries: vec![answer("Checked the browser tools:
Chrome is there.")], ..Transcript::default() };
        assert!(super::holds_answer(&written, &mark));
        let empty = Transcript { entries: vec![Entry { blocks: Vec::new(), ..answer("") }], ..Transcript::default() };
        assert!(!super::holds_answer(&empty, &mark), "an answer not written yet");
        let tools_only = Transcript { entries: vec![Entry { blocks: Vec::new(), ..answer("") }], ..Transcript::default() };
        assert_eq!(super::answer_mark(&tools_only), None, "a turn without text waits for nothing");
    }

    /// A host whose key changed takes one short line under the tree, not ssh's whole banner,
    /// and any other failure its last line.
    #[test]
    fn a_failed_scan_is_one_short_line() {
        let error = "dev-vm · Claude Code: dev-vm: @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                     @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                     IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
                     Host key for dev-vm.mshome.net has changed and you have requested strict checking.\n\
                     Host key verification failed.";
        let line = super::scan_problem(error);
        assert!(line.contains("ssh-keygen -R dev-vm.mshome.net"), "{line}");
        assert!(!line.contains('@') && !line.contains('\n'), "{line}");
        assert_eq!(
            super::scan_problem("box · Codex: ssh: connect to host box port 22: Connection timed out\r\n"),
            "ssh: connect to host box port 22: Connection timed out"
        );
        // The host's name the connection puts before ssh's words is not said twice.
        assert_eq!(
            super::scan_problem("box · Codex: box: ssh: Could not resolve hostname box: No such host is known.\r\n"),
            "ssh: Could not resolve hostname box: No such host is known."
        );
        // A local name that leads to the internet is told before the changed key it shows.
        let stray = format!(
            "dev-vm · Claude Code: dev-vm: dev-vm.mshome.net is a name of the local network, yet it resolves on the internet to 203.0.113.7; Bowyer does not connect there.\n{error}"
        );
        let line = super::scan_problem(&stray);
        assert!(line.contains("dev-vm.mshome.net") && line.contains("203.0.113.7"), "{line}");
        assert!(!line.contains("ssh-keygen"), "{line}");
        assert_eq!(cfg!(windows), line.contains("hosts.ics"), "{line}");
    }

    /// A failure ssh tells in one line is not told twice on a host's page, and the ones that
    /// do not say why get a hint.
    #[test]
    fn a_failure_is_told_once_with_a_hint() {
        let unresolved = "box · Pi: box: ssh: Could not resolve hostname box: No such host is known.\r\n";
        assert_eq!(super::scan_detail(unresolved), None);
        assert_eq!(super::scan_hint(unresolved), Some(crate::i18n::t("scan.hint_dns")));
        let blocked = "vm · Codex: vm: ssh: connect to host 192.0.2.10 port 22: Permission denied\r\n";
        assert_eq!(super::scan_hint(blocked), Some(crate::i18n::t("scan.hint_blocked")));
        assert_eq!(super::scan_hint("vm · Codex: ssh: connect to host vm port 22: Connection timed out"), Some(crate::i18n::t("scan.hint_timeout")));
        assert_eq!(super::scan_hint("vm · Codex: ssh: connect to host vm port 22: Connection refused"), Some(crate::i18n::t("scan.hint_refused")));
        // A refused sign-in says "Permission denied" too, and is not a blocked connection.
        assert_eq!(super::scan_hint("vm · Codex: vm: user@vm: Permission denied (publickey)."), None);
        // Several lines show whole, without the scan's prefix.
        let detail = super::scan_detail("vm · Codex: vm: Warning: something\nssh: the real reason").unwrap();
        assert_eq!(detail, "Warning: something\nssh: the real reason");
    }

    /// The order a model ranked a query in outlives the search done again for it.
    #[test]
    fn a_ranked_order_is_kept_when_the_query_is_searched_again() {
        let key = |id: &str| model::SessionKey { env: model::EnvId::local(), harness: model::HarnessKind::Claude, id: id.into() };
        let hit = |id: &str| library::SearchHit { key: key(id), title: id.into(), snippet: String::new() };
        let mut hits = vec![hit("a"), hit("b"), hit("c"), hit("new"), hit("d")];
        super::keep_ranking(&mut hits, &[key("c"), key("a"), key("gone")]);
        let ids: Vec<&str> = hits.iter().map(|hit| hit.key.id.as_str()).collect();
        assert_eq!(ids, ["c", "a", "b", "new", "d"]);
    }

    #[test]
    fn failures_are_tried_again_ever_later_up_to_five_minutes() {
        let mut retry = super::Retry::after(None);
        assert_eq!(retry.delay.as_secs(), 10);
        assert!(!retry.due(), "not at once");
        let mut delays = Vec::new();
        for _ in 0..7 {
            retry = super::Retry::after(Some(&retry));
            delays.push(retry.delay.as_secs());
        }
        assert_eq!(delays, [20, 40, 80, 160, 300, 300, 300]);
    }

    #[test]
    fn stat_lines_give_size_and_time() {
        let stats = super::parse_stats("120 1795000000 /home/u/.claude/projects/a b.jsonl\nbad line\n");
        assert_eq!(stats.get("/home/u/.claude/projects/a b.jsonl"), Some(&(120, 1_795_000_000_000)));
        assert_eq!(stats.len(), 1);
    }

    #[test]
    fn stamps_name_the_harness_that_wrote() {
        let stamps = super::parse_stamps("codex 1795263575.5\nopencode 1795263580\nnoise\nother 1\n");
        assert_eq!(stamps, [(model::HarnessKind::Codex, 1_795_263_575_500), (model::HarnessKind::OpenCode, 1_795_263_580_000)]);
    }

    #[test]
    fn the_projects_folder_comes_from_a_session_file() {
        assert_eq!(super::claude_projects_root("/home/u/.claude/projects/-w/s.jsonl").as_deref(), Some("/home/u/.claude/projects"));
        assert_eq!(super::claude_projects_root("/srv/other/s.jsonl"), None);
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::{SESSION_HISTORY, SessionHistory, step_prompt_index};
    use model::{EnvId, HarnessKind, SessionKey};

    fn key(id: &str) -> SessionKey {
        SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: id.into() }
    }

    /// A step up takes the prompt at or above the top of the view; a step down the one
    /// below it; with none in that direction the helper says so and the caller stays put.
    #[test]
    fn prompts_are_walked_in_both_directions() {
        let prompts = [0, 4, 9, 15];
        assert_eq!(step_prompt_index(&prompts, 9, -1), Some(4), "the prompt above the one at the top");
        assert_eq!(step_prompt_index(&prompts, 10, -1), Some(9), "the prompt the view starts inside of");
        assert_eq!(step_prompt_index(&prompts, 9, 1), Some(15), "the prompt after the one at the top");
        assert_eq!(step_prompt_index(&prompts, 5, 1), Some(9));
        assert_eq!(step_prompt_index(&prompts, 0, -1), None, "nothing before the first");
        assert_eq!(step_prompt_index(&prompts, 15, 1), None, "nothing after the last");
        assert_eq!(step_prompt_index(&prompts, 7, 0), None, "no step goes nowhere");
        assert_eq!(step_prompt_index(&[], 3, 1), None);
    }

    #[test]
    fn the_history_walks_back_and_forward() {
        let mut history = SessionHistory::default();
        for id in ["a", "b", "c"] {
            history.visit(key(id));
        }
        assert_eq!(history.go_back(), Some(key("b")));
        assert_eq!(history.go_back(), Some(key("a")));
        assert_eq!(history.go_back(), None, "the oldest place is the end");
        assert_eq!(history.go_forward(), Some(key("b")));
        assert_eq!(history.go_forward(), Some(key("c")));
        assert_eq!(history.go_forward(), None);
        assert_eq!(history.go_forward(), None, "still the newest place");
    }

    #[test]
    fn a_new_visit_gives_up_the_forward_places() {
        let mut history = SessionHistory::default();
        history.visit(key("a"));
        history.visit(key("b"));
        assert_eq!(history.go_back(), Some(key("a")));
        history.visit(key("c"));
        assert_eq!(history.go_forward(), None, "b was left behind");
        assert_eq!(history.go_back(), Some(key("a")));
        assert_eq!(history.go_forward(), Some(key("c")));
    }

    #[test]
    fn a_session_opened_twice_is_one_place() {
        let mut history = SessionHistory::default();
        history.visit(key("a"));
        history.visit(key("a"));
        history.visit(key("b"));
        history.visit(key("b"));
        assert_eq!(history.go_back(), Some(key("a")));
        assert_eq!(history.go_back(), None, "two visits of a are one place");
    }

    #[test]
    fn the_recent_sessions_toggle() {
        let mut history = SessionHistory::default();
        history.visit(key("a"));
        assert_eq!(history.previous(Some(&key("a"))), None, "one session has no other");
        history.visit(key("b"));
        assert_eq!(history.previous(Some(&key("b"))), Some(key("a")), "the last session before this one");
        assert_eq!(history.previous(Some(&key("a"))), Some(key("b")), "pressed again, it toggles back");
        assert_eq!(history.previous(None), Some(key("b")), "without a current session comes the latest one");
        assert_eq!(history.previous(Some(&key("x"))), Some(key("b")), "a session nobody visited is not current");
    }

    #[test]
    fn the_history_keeps_the_last_fifty_places() {
        let mut history = SessionHistory::default();
        for i in 0..SESSION_HISTORY + 10 {
            history.visit(key(&i.to_string()));
        }
        assert_eq!(history.previous(None), Some(key(&(SESSION_HISTORY + 9).to_string())), "the recent list is capped too");
        for _ in 1..SESSION_HISTORY {
            assert!(history.go_back().is_some(), "a place of the last fifty");
        }
        assert_eq!(history.go_back(), None, "the fifty-first is gone");
        assert_eq!(history.previous(None), Some(key("10")), "a place walked back to is the most recent");
    }
}

#[cfg(test)]
mod unread_tests {
    use super::{RowStatus, mark_read, mark_unread, unread_after};
    use model::{EnvId, HarnessKind, SessionKey};

    fn key(id: &str) -> SessionKey {
        SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: id.into() }
    }

    /// A session that stopped working waits for the user: with another session on screen it
    /// becomes unread, while the one on screen is read.
    #[test]
    fn a_finished_background_answer_becomes_unread() {
        assert!(unread_after(Some(Some(RowStatus::Working)), Some(RowStatus::YourTurn), false));
        assert!(unread_after(Some(Some(RowStatus::Working)), Some(RowStatus::Waiting), false));
        assert!(!unread_after(Some(Some(RowStatus::Working)), Some(RowStatus::YourTurn), true));
        assert!(!unread_after(Some(Some(RowStatus::Working)), Some(RowStatus::Waiting), true));
        assert!(!unread_after(Some(Some(RowStatus::Working)), Some(RowStatus::Working), false));
        assert!(!unread_after(Some(Some(RowStatus::YourTurn)), Some(RowStatus::Working), false));
    }

    /// The first look at a session, at the start or when it is watched anew, is no
    /// transition: nothing is unread.
    #[test]
    fn the_first_look_marks_nothing() {
        assert!(!unread_after(None, Some(RowStatus::YourTurn), false));
        assert!(!unread_after(None, Some(RowStatus::Waiting), false));
    }

    /// A live turn that ends while another session is on screen leaves its answer unread;
    /// opening that session clears the mark.
    #[test]
    fn a_turn_finished_elsewhere_is_unread_until_opened() {
        use std::collections::HashSet;
        let mut unread = HashSet::new();
        let (a, b) = (key("a"), key("b"));
        mark_unread(&mut unread, &b, Some(&a));
        assert!(unread.contains(&b), "the background session answered");
        assert!(!unread.contains(&a), "the session on screen is read");
        mark_unread(&mut unread, &a, Some(&a));
        assert!(!unread.contains(&a), "answering on screen changes nothing");
        mark_read(&mut unread, &b);
        assert!(!unread.contains(&b), "opening it clears the mark");
    }
}

#[cfg(test)]
mod token_tests {
    use super::{MIN_TOKEN_SLICE, TokenBucket, cache_hit_percent, share_text, token_slices, token_total};
    use model::Usage;

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
        Usage { input, output, cache_read, cache_write, cache_write_long: 0 }
    }

    /// A count of a few thousand beside millions still gets a visible sliver of the bar, and
    /// the segments together fill it exactly.
    #[test]
    fn every_nonzero_bucket_keeps_a_visible_slice() {
        let slices = token_slices(&usage(1_200, 26_000, 4_430_000, 0));
        let total = token_total(&usage(1_200, 26_000, 4_430_000, 0));
        assert_eq!(total, 4_457_200);
        let bar = |bucket: TokenBucket| slices.iter().find(|slice| slice.bucket == bucket).unwrap().bar;
        assert!(bar(TokenBucket::Output) >= MIN_TOKEN_SLICE - 1e-6, "26k beside 4.43M is not lost");
        assert!(bar(TokenBucket::Input) >= MIN_TOKEN_SLICE - 1e-6);
        assert_eq!(bar(TokenBucket::CacheWrite), 0.0, "an empty bucket takes no width");
        let sum: f32 = slices.iter().map(|slice| slice.bar).sum();
        assert!((sum - 1.0).abs() < 1e-4, "the segments fill the bar: {sum}");
        let share = |bucket: TokenBucket| slices.iter().find(|slice| slice.bucket == bucket).unwrap().share;
        assert!((share(TokenBucket::Output) - 26_000.0 / total as f32).abs() < 1e-5, "the table keeps the true share");
    }

    /// No tokens yet: no segments, no cache badge, and no division by zero.
    #[test]
    fn no_tokens_makes_an_empty_bar() {
        let slices = token_slices(&Usage::default());
        assert_eq!(token_total(&Usage::default()), 0);
        assert!(slices.iter().all(|slice| slice.bar == 0.0 && slice.share == 0.0));
        assert_eq!(cache_hit_percent(&Usage::default()), None);
    }

    /// The hit rate is of the prompt alone: what the model wrote back is not part of it.
    #[test]
    fn the_cache_hit_rate_counts_the_prompt_only() {
        assert_eq!(cache_hit_percent(&usage(10, 1_000, 90, 10)), Some(82), "90 of 110 prompt tokens");
        assert_eq!(cache_hit_percent(&usage(100, 0, 1, 0)), Some(1));
        assert_eq!(cache_hit_percent(&usage(100, 0, 0, 30)), None, "a write is no hit");
        assert_eq!(cache_hit_percent(&usage(0, 50, 0, 0)), None, "there is no prompt at all");
    }

    /// The percentage column stays short whatever the share.
    #[test]
    fn the_share_text_fits_the_narrow_column() {
        assert_eq!(share_text(0.0), "0%");
        assert_eq!(share_text(0.917), "92%");
        assert_eq!(share_text(0.004), "0.4%");
        assert_eq!(share_text(0.0001), "<0.1%");
        assert_eq!(share_text(1.0), "100%");
    }
}

#[cfg(test)]
mod group_card_tests {
    use std::collections::HashMap;

    use library::{Folder, TreeNodeKind};
    use model::{EnvId, HarnessKind, SessionKey};

    use super::{Block, Row, context_menu::ordered_group_rows, mark_blocks};

    fn row(depth: usize, kind: TreeNodeKind) -> Row {
        Row {
            depth,
            kind,
            label: "item".into(),
            detail: None,
            collapsed: false,
            expandable: false,
            pinned: false,
            count: 0,
            updated_ms: 0,
            turn: None,
            start: None,
            project: None,
            harness: None,
            block: None,
            recent: false,
        }
    }

    fn key(harness: HarnessKind, id: &str) -> SessionKey {
        SessionKey { env: EnvId::local(), harness, id: id.into() }
    }

    #[test]
    fn custom_groups_get_their_own_accented_cards() {
        let mut rows = vec![
            row(0, TreeNodeKind::Folder(42)),
            row(1, TreeNodeKind::Session(key(HarnessKind::Claude, "a"))),
            row(1, TreeNodeKind::Session(key(HarnessKind::OpenCode, "b"))),
            row(0, TreeNodeKind::Group(EnvId::LOCAL.to_owned())),
            row(1, TreeNodeKind::Session(key(HarnessKind::Codex, "c"))),
        ];
        mark_blocks(&mut rows);

        assert_eq!(rows[0].block, Some(Block { head: true, tail: false, by_env: false, custom: true }));
        assert_eq!(rows[1].block, Some(Block { head: false, tail: false, by_env: false, custom: true }));
        assert_eq!(rows[2].block, Some(Block { head: false, tail: true, by_env: false, custom: true }));
        assert_eq!(rows[3].block, Some(Block { head: true, tail: false, by_env: true, custom: false }));
        assert_eq!(rows[4].block, Some(Block { head: false, tail: true, by_env: true, custom: false }));
    }

    #[test]
    fn group_picker_orders_nested_groups_with_counts() {
        let folders = vec![
            Folder { id: 2, parent: None, name: "Beta".into(), position: 2.0, collapsed: false },
            Folder { id: 1, parent: None, name: "Alpha".into(), position: 1.0, collapsed: false },
            Folder { id: 3, parent: Some(1), name: "Sub".into(), position: 1.0, collapsed: false },
        ];
        let mut counts = HashMap::new();
        counts.insert(1, 3);
        counts.insert(3, 1);

        let ordered = ordered_group_rows(&folders, &counts);
        let summary: Vec<(&str, usize, usize)> = ordered.iter().map(|(f, d, c)| (f.name.as_str(), *d, *c)).collect();
        assert_eq!(summary, vec![("Alpha", 0, 3), ("Sub", 1, 1), ("Beta", 0, 0)]);
    }
}
