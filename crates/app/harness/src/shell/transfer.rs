//! Transfers a session across harnesses and models: optionally compacts (or summarizes)
//! the current session first, then starts a fresh session in the chosen harness, model,
//! and effort with that compact handoff prompt.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use live::models::matches as model_matches;
use live::LiveEvent;
use model::{Block, FileChange, HarnessKind, Role, SessionKey, SessionSummary, Transcript};
use ui_kit::prelude::*;
use ui_kit::*;

use super::new_session::HARNESSES;
use super::{Shell, can_continue, composer, critter, effort_presets, harness_color, model_presets};
use crate::display::Item;
use crate::i18n::t;

/// Maximum length of the offline Markdown digest assembled from transcript items.
const OFFLINE_DIGEST_BYTES: usize = 12_000;
/// Maximum number of listed models shown in the picker list before filtering.
const MODELS_SHOWN: usize = 120;

static TRANSFERS: AtomicU64 = AtomicU64::new(1);

/// How the source session context is summarized for the target harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferMode {
    /// Run `/compact` (Claude Code, Antigravity) or a read-only summarization turn first.
    Compact,
    /// Reuse the compact summary already at the end of the session.
    ReuseCompact,
    /// Build a compact digest locally from the session history without calling a model.
    OfflineDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusTarget {
    Dialog,
    Model,
    Note,
}

enum TransferStage {
    Picking,
    Compacting { attempt: u64, started: Instant, stop: Option<live::StopHandle> },
    Error(String),
}

pub(super) struct TransferDialog {
    pub(super) summary: SessionSummary,
    source_model: Option<String>,
    existing_compact: Option<String>,
    offline_digest: String,
    target_harness: HarnessKind,
    target_model: Option<String>,
    target_effort: Option<String>,
    model_input: TextField,
    note: TextField,
    mode: TransferMode,
    send_immediately: bool,
    focus_target: FocusTarget,
    pub(super) focus: FocusHandle,
    model_focus: FocusHandle,
    note_focus: FocusHandle,
    stage: TransferStage,
}

impl TransferDialog {
    pub(super) fn has_key_focus(&self, window: &Window) -> bool {
        self.focus.is_focused(window) || self.model_focus.is_focused(window) || self.note_focus.is_focused(window)
    }

    pub(super) fn set_error(&mut self, message: String) {
        if !matches!(self.stage, TransferStage::Compacting { .. }) {
            self.stage = TransferStage::Error(message);
        }
    }
}

/// Prompt sent to the source session when compacting via Stage 1.
pub(crate) fn compact_prompt_for(harness: &HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Claude | HarnessKind::Antigravity => "/compact",
        _ => concat!(
            "Create a concise, complete technical handoff summary of this entire session so another coding agent can continue seamlessly from zero context. ",
            "Include: (1) main goal and requirements, (2) key decisions, (3) files created or modified and important symbols, ",
            "(4) commands/tests run and their results, (5) unresolved issues and exact next steps. ",
            "Do NOT run any tools, commands, or file edits — reply only with the handoff summary."
        ),
    }
}

/// Joins text blocks of an entry, ignoring empty segments.
fn entry_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text { text } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Extracts the compact summary produced by Stage 1 from a single-turn transcript.
pub(crate) fn extract_compact_summary(transcript: &Transcript) -> Option<String> {
    if let Some(text) = transcript
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.compact_summary)
        .map(|entry| entry_text(&entry.blocks))
        .find(|text| !text.is_empty())
    {
        return Some(text);
    }
    transcript
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.role == Role::Assistant)
        .map(|entry| entry_text(&entry.blocks))
        .find(|text| !text.is_empty())
}

/// Extracts a trailing compact summary recorded on disk after a `/compact` turn,
/// without falling back to pre-compact assistant messages or stale earlier summaries.
pub(crate) fn extract_stored_compact(transcript: &Transcript) -> Option<String> {
    let last = transcript
        .entries
        .iter()
        .rev()
        .find(|entry| entry.role != Role::System || entry.compact_summary)?;
    if !last.compact_summary {
        return None;
    }
    let text = entry_text(&last.blocks);
    (!text.is_empty()).then_some(text)
}

/// If the session already ends with a compact summary entry, returns its text.
pub(crate) fn trailing_compact(items: &[Item]) -> Option<String> {
    let last = items.iter().rev().find(|item| item.role != Role::System || item.compact_summary)?;
    if !last.compact_summary {
        return None;
    }
    let text = last.text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Builds a bounded Markdown handoff digest locally from display items and changed files.
pub(crate) fn digest_from_items(summary: &SessionSummary, model: Option<&str>, items: &[Item], changes: &[FileChange]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut header = format!("Title: {}\nSource: {}", summary.title.trim(), summary.key.harness.label());
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        header.push_str(&format!(" ({m})"));
    }
    if let Some(cwd) = &summary.cwd {
        header.push_str(&format!("\nFolder: {cwd}"));
    }
    parts.push(header);

    // Keep the initial prompt, any latest compact summary, and the most recent turns.
    let mut messages: Vec<String> = Vec::new();
    let mut last_compact_ix = None;
    for (ix, item) in items.iter().enumerate() {
        if item.compact_summary {
            last_compact_ix = Some(ix);
        }
    }
    let start = last_compact_ix.unwrap_or(0);
    if start > 0
        && let Some(first_user) = items.iter().find(|item| item.role == Role::User && !item.compact_summary)
    {
        let text = first_user.text.trim();
        if !text.is_empty() {
            messages.push(format!("Initial request:\n{}", model::shorten(text, 600)));
        }
    }
    for item in &items[start..] {
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        let label = if item.compact_summary {
            "Previous compact summary"
        } else {
            match item.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
                Role::System => continue,
            }
        };
        messages.push(format!("**{label}:**\n{}", model::shorten(text, 1600)));
    }

    // Fit within OFFLINE_DIGEST_BYTES, preferring the newest messages.
    let mut budget = OFFLINE_DIGEST_BYTES.saturating_sub(parts[0].len() + 400);
    let mut kept = Vec::new();
    for msg in messages.into_iter().rev() {
        if msg.len() + 2 > budget && !kept.is_empty() {
            break;
        }
        budget = budget.saturating_sub(msg.len() + 2);
        kept.push(msg);
    }
    kept.reverse();
    parts.extend(kept);

    if !changes.is_empty() {
        let files: Vec<String> = changes
            .iter()
            .take(30)
            .map(|c| format!("- `{}` (+{} -{})", c.path, c.added, c.removed))
            .collect();
        parts.push(format!("Changed files:\n{}", files.join("\n")));
    }
    parts.join("\n\n")
}

/// Formats the handoff prompt sent to the target harness.
pub(crate) fn build_handoff_prompt(summary: &SessionSummary, source_model: Option<&str>, compact_text: &str, note: &str) -> String {
    let mut origin = summary.key.harness.label().to_owned();
    if let Some(m) = source_model.map(str::trim).filter(|m| !m.is_empty()) {
        origin.push_str(&format!(" ({m})"));
    }
    let place = summary.cwd.as_deref().filter(|c| !c.is_empty()).map_or_else(String::new, |c| format!(" in `{c}`"));
    let mut out = format!(
        "Continuing session \"{}\" transferred from {origin}{place}:\n\n{}\n",
        summary.title.trim(),
        compact_text.trim()
    );
    let note = note.trim();
    out.push_str("\n---\n");
    if note.is_empty() {
        out.push_str("Continue from this handoff: briefly confirm what you see and proceed with the next steps (or ask if anything is unclear).");
    } else {
        out.push_str(&format!("Next task:\n{note}"));
    }
    out
}

/// Chooses the rejection option when a headless compact/summary turn unexpectedly asks for permission.
fn reject_option(ask: &live::PermissionAsk) -> Option<String> {
    ask.options
        .iter()
        .find(|(_, kind, _)| kind == "reject_once" || kind.starts_with("reject"))
        .map(|(id, _, _)| id.clone())
}

/// Picks the default target harness: the first installed alternative harness, else the next in `HARNESSES`.
fn default_target_harness(source: &HarnessKind, installed: Option<&[HarnessKind]>) -> HarnessKind {
    if let Some(list) = installed
        && let Some(other) = HARNESSES.iter().find(|h| *h != source && list.contains(*h))
    {
        return other.clone();
    }
    HARNESSES.iter().find(|h| *h != source).cloned().unwrap_or_else(|| source.clone())
}

/// Default effort for a target harness from saved settings (`effort.<harness>`), validated against presets.
fn default_effort_of(library: &library::Library, harness: &HarnessKind) -> Option<String> {
    let presets = effort_presets(harness);
    if presets.is_empty() {
        return None;
    }
    let saved = library.setting(&format!("effort.{}", harness.id()))?;
    presets.iter().flatten().find(|p| **p == saved).map(|p| (*p).to_owned())
}

fn small_button(id: &'static str, label: &str, theme: &Theme) -> Stateful<Div> {
    let hover = theme.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(26.))
        .px(px(10.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(12.))
        .hover(move |style| style.bg(hover))
        .child(label.to_owned())
}

impl Shell {
    /// Opens the Transfer dialog for the currently open session.
    pub(super) fn open_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let summary = open.summary.clone();
        if summary.key.id.is_empty() {
            self.status = Some(t("compact.nothing").to_owned());
            cx.notify();
            return;
        }
        if self.live_running() {
            self.status = Some(t("transfer.wait_running").to_owned());
            cx.notify();
            return;
        }
        let source_model = open.model.clone().or_else(|| summary.model.clone());
        let existing_compact = trailing_compact(&open.items);
        let offline_digest = digest_from_items(&summary, source_model.as_deref(), &open.items, &open.changes);
        self.open_transfer_with(summary, source_model, existing_compact, offline_digest, window, cx);
    }

    /// Opens the Transfer dialog for a session picked from the tree context menu.
    pub(super) fn open_transfer_for(&mut self, key: SessionKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.as_ref().is_some_and(|open| open.summary.key == key) {
            self.open_transfer(window, cx);
            return;
        }
        let Some(summary) = self.summary(&key).cloned() else { return };
        let source_model = summary.model.clone();
        let offline_digest = digest_from_items(&summary, source_model.as_deref(), &[], &[]);
        self.open_transfer_with(summary, source_model, None, offline_digest, window, cx);
    }

    fn open_transfer_with(
        &mut self,
        summary: SessionSummary,
        source_model: Option<String>,
        existing_compact: Option<String>,
        offline_digest: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let installed: Option<Vec<HarnessKind>> = self.harness_versions.found(&summary.key.env).map(|found| found.keys().cloned().collect());
        if installed.is_none() && self.env_for(&summary.key.env).is_some() {
            self.check_versions(&summary.key.env, cx);
        }
        let target_harness = default_target_harness(&summary.key.harness, installed.as_deref());
        let target_model = self.default_model(&target_harness);
        let target_effort = default_effort_of(&self.lib(), &target_harness);
        if Shell::lists_models(&target_harness) {
            self.want_models(summary.key.env.clone(), target_harness.clone(), cx);
        }
        let mode = if existing_compact.is_some() {
            TransferMode::ReuseCompact
        } else if can_continue(&summary) {
            TransferMode::Compact
        } else {
            TransferMode::OfflineDigest
        };
        let focus = cx.focus_handle();
        let model_focus = cx.focus_handle();
        let note_focus = cx.focus_handle();
        focus.focus(window, cx);
        self.transfer = Some(TransferDialog {
            summary,
            source_model,
            existing_compact,
            offline_digest,
            target_harness,
            target_model,
            target_effort,
            model_input: TextField::from_text(""),
            note: TextField::from_text(""),
            mode,
            send_immediately: true,
            focus_target: FocusTarget::Dialog,
            focus,
            model_focus,
            note_focus,
            stage: TransferStage::Picking,
        });
        cx.notify();
    }

    fn cancel_transfer(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.transfer.take()
            && let TransferStage::Compacting { stop: Some(stop), .. } = dialog.stage
        {
            cx.background_spawn(async move { stop.stop() }).detach();
        }
        cx.notify();
    }

    fn choose_transfer_harness(&mut self, harness: HarnessKind, cx: &mut Context<Self>) {
        let env = self.transfer.as_ref().map(|d| d.summary.key.env.clone());
        let target_model = self.default_model(&harness);
        let target_effort = default_effort_of(&self.lib(), &harness);
        if let Some(env) = env
            && Shell::lists_models(&harness)
        {
            self.want_models(env, harness.clone(), cx);
        }
        if let Some(dialog) = &mut self.transfer {
            dialog.target_harness = harness;
            dialog.target_model = target_model;
            dialog.target_effort = target_effort;
            dialog.model_input = TextField::from_text("");
            if matches!(dialog.stage, TransferStage::Error(_)) {
                dialog.stage = TransferStage::Picking;
            }
        }
        cx.notify();
    }

    fn start_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.transfer else { return };
        if matches!(dialog.stage, TransferStage::Compacting { .. }) {
            return;
        }
        match dialog.mode {
            TransferMode::ReuseCompact => {
                if let Some(text) = dialog.existing_compact.clone() {
                    self.complete_transfer(text, window, cx);
                }
            }
            TransferMode::OfflineDigest => {
                let summary = dialog.summary.clone();
                let source_model = dialog.source_model.clone();
                let cached_open = self.open.as_ref().is_some_and(|open| open.summary.key == summary.key);
                if cached_open {
                    let digest = dialog.offline_digest.clone();
                    self.complete_transfer(digest, window, cx);
                    return;
                }
                // Context-menu transfer for an unopened session: load its transcript locally first.
                let Some(env) = self.env_for(&summary.key.env) else { return };
                let cache = self.cache_dir.join("remote");
                let attempt = TRANSFERS.fetch_add(1, Ordering::Relaxed);
                if let Some(dialog) = &mut self.transfer {
                    dialog.stage = TransferStage::Compacting { attempt, started: Instant::now(), stop: None };
                }
                let task = cx.background_spawn(async move {
                    let source = history::source_for(&summary.key.harness).ok_or_else(|| t("live.unsupported").to_owned())?;
                    let transcript = source.load(&*env, &summary, &cache).map_err(|e| e.to_string())?;
                    let items = crate::display::items(&transcript);
                    let changes = transcript.changes();
                    let model = source_model.or(transcript.model);
                    Ok::<_, String>(digest_from_items(&summary, model.as_deref(), &items, &changes))
                });
                let window_handle = window.window_handle();
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = cx.update_window(window_handle, |_, window, cx| {
                        this.update(cx, |this, cx| {
                            let same = this
                                .transfer
                                .as_ref()
                                .is_some_and(|d| matches!(d.stage, TransferStage::Compacting { attempt: id, .. } if id == attempt));
                            if !same {
                                return;
                            }
                            match result {
                                Ok(digest) => this.complete_transfer(digest, window, cx),
                                Err(err) => {
                                    if let Some(dialog) = &mut this.transfer {
                                        dialog.stage = TransferStage::Error(err);
                                    }
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                    });
                })
                .detach();
                cx.notify();
            }
            TransferMode::Compact => {
                let summary = dialog.summary.clone();
                if !can_continue(&summary) {
                    if let Some(dialog) = &mut self.transfer {
                        dialog.stage = TransferStage::Error(t("live.unsupported").to_owned());
                    }
                    cx.notify();
                    return;
                }
                if self.runs.iter().any(|run| !run.finished && run.key == summary.key) {
                    if let Some(dialog) = &mut self.transfer {
                        dialog.stage = TransferStage::Error(t("transfer.wait_running").to_owned());
                    }
                    cx.notify();
                    return;
                }
                let prompt = compact_prompt_for(&summary.key.harness).to_owned();
                let mut spec = match self.spec_for(&summary, prompt, cx) {
                    Ok(spec) => spec,
                    Err(err) => {
                        if let Some(dialog) = &mut self.transfer {
                            dialog.stage = TransferStage::Error(err);
                        }
                        cx.notify();
                        return;
                    }
                };
                spec.drop_turn = None;
                spec.fork_at = None;
                spec.attachments.clear();
                let turn = match live::start(spec) {
                    Ok(turn) => turn,
                    Err(err) => {
                        if let Some(dialog) = &mut self.transfer {
                            dialog.stage = TransferStage::Error(err.to_string());
                        }
                        cx.notify();
                        return;
                    }
                };
                let (stop, mut events) = turn.into_parts();
                let attempt = TRANSFERS.fetch_add(1, Ordering::Relaxed);
                if let Some(dialog) = &mut self.transfer {
                    dialog.stage = TransferStage::Compacting { attempt, started: Instant::now(), stop: Some(stop) };
                }
                let env = self.env_for(&summary.key.env);
                let cache = self.cache_dir.join("remote");
                let window_handle = window.window_handle();
                cx.spawn(async move |this, cx| {
                    let mut last_turn: Option<Transcript> = None;
                    let mut stderr = String::new();
                    let mut finished_ok = false;
                    let mut finished_err: Option<String> = None;
                    while let Some(event) = events.next().await {
                        match event {
                            LiveEvent::Update(turn) => last_turn = Some(turn),
                            LiveEvent::Stderr(text) => stderr = text,
                            LiveEvent::Permission(ask) => {
                                let _ = ask.reply.send(reject_option(&ask));
                            }
                            LiveEvent::Finished { ok, error } => {
                                finished_ok = ok;
                                finished_err = error;
                                break;
                            }
                            _ => {}
                        }
                    }
                    let result = if !finished_ok {
                        Err(finished_err.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
                            if stderr.trim().is_empty() { t("transfer.compact_failed").to_owned() } else { stderr }
                        }))
                    } else if let Some(text) = last_turn.as_ref().and_then(extract_compact_summary) {
                        Ok(text)
                    } else if let (Some(env), Some(source)) = (env, history::source_for(&summary.key.harness)) {
                        // Some CLI runs write the compact summary to history without streaming it on stdout.
                        cx.background_spawn(async move {
                            source
                                .load(&*env, &summary, &cache)
                                .ok()
                                .as_ref()
                                .and_then(extract_stored_compact)
                                .ok_or_else(|| t("transfer.empty_compact").to_owned())
                        })
                        .await
                    } else {
                        Err(t("transfer.empty_compact").to_owned())
                    };
                    let _ = cx.update_window(window_handle, |_, window, cx| {
                        this.update(cx, |this, cx| {
                            let same = this
                                .transfer
                                .as_ref()
                                .is_some_and(|d| matches!(d.stage, TransferStage::Compacting { attempt: id, .. } if id == attempt));
                            if !same {
                                return;
                            }
                            match result {
                                Ok(text) => this.complete_transfer(text, window, cx),
                                Err(err) => {
                                    if let Some(dialog) = &mut this.transfer {
                                        dialog.stage = TransferStage::Error(model::shorten(&err, 300));
                                    }
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    /// Stage 2: opens a new session draft in the target harness/model/effort with the handoff prompt.
    fn complete_transfer(&mut self, compact_text: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.transfer.take() else { return };
        let typed_model = dialog.model_input.text.trim();
        let target_model = if !Shell::lists_models(&dialog.target_harness) && !typed_model.is_empty() {
            Some(typed_model.to_owned())
        } else {
            dialog.target_model.clone()
        };
        let target_effort = dialog.target_effort.clone();
        let handoff = build_handoff_prompt(&dialog.summary, dialog.source_model.as_deref(), &compact_text, &dialog.note.text);
        self.open_draft(dialog.summary.key.env.clone(), dialog.target_harness.clone(), dialog.summary.cwd.clone(), window, cx);
        self.set_composer_model(&dialog.target_harness, target_model.as_deref());
        self.set_composer_effort(&dialog.target_harness, target_effort.as_deref());
        if !dialog.send_immediately {
            self.composer = TextField::from_text(&handoff);
            self.composer_focus.focus(window, cx);
            self.status = Some(t("transfer.ready").to_owned());
            cx.notify();
            return;
        }
        let Some(draft_summary) = self.open.as_ref().map(|open| open.summary.clone()) else { return };
        if !can_continue(&draft_summary) {
            self.composer = TextField::from_text(&handoff);
            self.composer_focus.focus(window, cx);
            self.status = Some(format!("{}: {}", draft_summary.key.harness, t("live.unsupported")));
            cx.notify();
            return;
        }
        let mut spec = match self.spec_for(&draft_summary, handoff.clone(), cx) {
            Ok(spec) => spec,
            Err(why) => {
                self.composer = TextField::from_text(&handoff);
                self.composer_focus.focus(window, cx);
                self.status = Some(why);
                cx.notify();
                return;
            }
        };
        spec.model = target_model;
        spec.effort = target_effort;
        self.start_with_files(draft_summary.key.clone(), spec, Vec::<composer::Attached>::new(), true, None, cx);
        self.status = Some(t("transfer.started").replace("{harness}", dialog.target_harness.label()));
        cx.notify();
    }

    fn transfer_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.transfer.as_ref() else { return };
        let stroke = &event.keystroke;
        match stroke.key.as_str() {
            "escape" => {
                self.cancel_transfer(cx);
                cx.stop_propagation();
            }
            "enter" if !stroke.modifiers.shift && (dialog.focus_target == FocusTarget::Dialog || stroke.modifiers.control || stroke.modifiers.platform) => {
                self.start_transfer(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn transfer_model_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.cancel_transfer(cx);
            cx.stop_propagation();
            return;
        }
        let Some(dialog) = &mut self.transfer else { return };
        if event.keystroke.key == "enter" && (event.keystroke.modifiers.control || event.keystroke.modifiers.platform) {
            self.start_transfer(window, cx);
            cx.stop_propagation();
            return;
        }
        if dialog.model_input.key_with_clipboard(event, false, cx) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn transfer_note_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.cancel_transfer(cx);
            cx.stop_propagation();
            return;
        }
        let Some(dialog) = &mut self.transfer else { return };
        if event.keystroke.key == "enter" && !event.keystroke.modifiers.shift {
            self.start_transfer(window, cx);
            cx.stop_propagation();
            return;
        }
        if dialog.note.key_with_clipboard(event, false, cx) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn render_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let dialog = self.transfer.as_ref()?;
        let env_id = dialog.summary.key.env.clone();
        let target_harness = dialog.target_harness.clone();
        let target_model = dialog.target_model.clone();
        let target_effort = dialog.target_effort.clone();
        let mode = dialog.mode;
        let send_immediately = dialog.send_immediately;
        let has_existing_compact = dialog.existing_compact.is_some();
        let model_query = dialog.model_input.text.trim().to_owned();
        let focused_model = dialog.model_focus.is_focused(window);
        let focused_note = dialog.note_focus.is_focused(window);

        let mut marks: HashMap<HarnessKind, AnyElement> = HashMap::new();
        for harness in HARNESSES.iter() {
            let id = SharedString::from(format!("transfer-ver-{}", harness.id()));
            if let Some(mark) = self.version_mark(&env_id, harness, id, true, false, cx) {
                marks.insert(harness.clone(), mark);
            }
        }
        let installed: Option<Vec<HarnessKind>> = self.harness_versions.found(&env_id).map(|found| found.keys().cloned().collect());
        let unknown = self.harness_versions.unknown(&env_id);
        let target_ready = unknown || installed.as_ref().is_none_or(|list| list.contains(&target_harness));

        let dialog = self.transfer.as_ref()?;
        let (compacting, elapsed_s, error) = match &dialog.stage {
            TransferStage::Picking => (false, 0, None),
            TransferStage::Compacting { started, .. } => {
                self.repaint_after(Duration::from_secs(1), cx);
                (true, started.elapsed().as_secs(), None)
            }
            TransferStage::Error(err) => (false, 0, Some(err.clone())),
        };

        let section = |title: &'static str| div().mt(px(4.)).text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(theme.text_secondary).child(t(title));
        let option = |id: SharedString, chosen: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(28.))
                .px(px(10.))
                .rounded(px(6.))
                .border_1()
                .border_color(if chosen { theme.accent } else { theme.border })
                .when(chosen, |this| this.bg(theme.selection))
                .when(!chosen, |this| this.hover(|style| style.bg(theme.selection_hover)))
        };

        let source_line = {
            let folder = dialog.summary.cwd.as_deref().filter(|s| !s.is_empty()).unwrap_or("");
            let subtitle = if folder.is_empty() {
                dialog.summary.title.clone()
            } else {
                format!("{} · {folder}", dialog.summary.title)
            };
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(7.))
                .bg(theme.island_bg)
                .border_1()
                .border_color(theme.border)
                .child(critter(&dialog.summary.key.harness, harness_color(&dialog.summary.key.harness), 12.))
                .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(theme.text_secondary).child(subtitle))
        };

        let harness_row = div().flex().flex_wrap().gap(px(6.)).children(HARNESSES.iter().map(|harness| {
            let chosen = *harness == target_harness;
            let state = match &installed {
                None if unknown => "",
                None => "",
                Some(list) if list.contains(harness) => "",
                Some(_) => t("new.not_installed"),
            };
            let next = harness.clone();
            let mark = marks.remove(harness);
            option(SharedString::from(format!("transfer-harness-{}", harness.id())), chosen)
                .child(critter(harness, harness_color(harness), 12.))
                .child(harness.label().to_owned())
                .when(!state.is_empty(), |this| this.child(div().text_size(px(11.)).text_color(theme.text_muted).child(state)))
                .children(mark)
                .when(!compacting, |this| {
                    this.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.choose_transfer_harness(next.clone(), cx);
                    }))
                })
        }));

        // Target model UI: searchable list for OpenCode / Antigravity / Pi, presets + optional custom id otherwise.
        let listed = Shell::lists_models(&target_harness);
        let model_section = if listed {
            let state = self.model_lists.get(&(env_id.clone(), target_harness.clone()));
            let entries = match state {
                Some(super::model_picker::ModelList::Ready(models)) => models.as_slice(),
                _ => &[],
            };
            let mut rows: Vec<(Option<String>, String, Option<String>)> = Vec::new();
            if model_query.is_empty() {
                rows.push((None, t("model.default").to_owned(), None));
            }
            rows.extend(
                entries
                    .iter()
                    .filter(|m| model_matches(m, &model_query))
                    .take(MODELS_SHOWN)
                    .map(|m| (Some(m.id.clone()), m.label.clone(), m.provider.clone())),
            );
            if !model_query.is_empty() && !model_query.contains(char::is_whitespace) && !entries.iter().any(|m| m.id == model_query) {
                rows.push((Some(model_query.clone()), t("models.use").replace("{id}", &model_query), None));
            }
            let status_note = match state {
                Some(super::model_picker::ModelList::Loading) => Some(t("models.loading").to_owned()),
                Some(super::model_picker::ModelList::Failed(err)) => Some(err.clone()),
                _ => None,
            };
            let filter_field = div()
                .id("transfer-model-filter")
                .track_focus(&dialog.model_focus)
                .on_key_down(cx.listener(Self::transfer_model_key))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    if let Some(d) = &mut this.transfer {
                        d.focus_target = FocusTarget::Model;
                        d.model_focus.focus(window, cx);
                    }
                    cx.notify();
                }))
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(7.))
                .bg(theme.editor_bg)
                .border_1()
                .border_color(if focused_model { theme.accent } else { theme.border })
                .overflow_hidden()
                .child(icon("general/search", &theme))
                .child(if dialog.model_input.text.is_empty() && !focused_model {
                    div().text_size(px(12.)).text_color(theme.text_muted).child(t("models.search")).into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .text_size(px(12.5))
                        .children(text_field_children(&dialog.model_input, theme.text, theme.text_muted, super::text_selection(&theme), theme.caret, 15., focused_model))
                        .into_any_element()
                });
            let list = div()
                .id("transfer-model-list")
                .flex()
                .flex_col()
                .gap(px(2.))
                .max_h(px(136.))
                .overflow_y_scroll()
                .children(rows.into_iter().enumerate().map(|(ix, (id, label, provider))| {
                    let chosen = id == target_model;
                    let pick = id.clone();
                    div()
                        .id(("transfer-model-row", ix))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(6.))
                        .text_size(px(12.5))
                        .when(chosen, |this| this.bg(theme.selection).text_color(theme.text))
                        .when(!chosen, |this| this.text_color(theme.text_secondary).hover(|s| s.bg(theme.selection_hover)))
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .children(provider.map(|p| div().flex_none().text_size(px(11.)).text_color(theme.text_muted).child(p)))
                        .when(!compacting, |this| {
                            this.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if let Some(d) = &mut this.transfer {
                                    d.target_model = pick.clone();
                                }
                                cx.notify();
                            }))
                        })
                }))
                .children(status_note.map(|msg| div().px(px(10.)).py(px(4.)).text_size(px(11.5)).text_color(theme.text_muted).child(msg)));
            div().flex().flex_col().gap(px(4.)).child(filter_field).child(list)
        } else {
            let presets = model_presets(&target_harness);
            let preset_chips = div().flex().flex_wrap().gap(px(6.)).children(presets.iter().enumerate().map(|(ix, preset)| {
                let model_opt = preset.map(str::to_owned);
                let chosen = target_model == model_opt && model_query.is_empty();
                let label = preset.map_or_else(|| t("model.default").to_owned(), str::to_owned);
                option(SharedString::from(format!("transfer-preset-{ix}")), chosen)
                    .child(label)
                    .when(!compacting, |this| {
                        this.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if let Some(d) = &mut this.transfer {
                                d.target_model = model_opt.clone();
                                d.model_input = TextField::from_text("");
                            }
                            cx.notify();
                        }))
                    })
            }));
            let custom_field = div()
                .id("transfer-custom-model")
                .track_focus(&dialog.model_focus)
                .on_key_down(cx.listener(Self::transfer_model_key))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    if let Some(d) = &mut this.transfer {
                        d.focus_target = FocusTarget::Model;
                        d.model_focus.focus(window, cx);
                    }
                    cx.notify();
                }))
                .flex()
                .items_center()
                .h(px(28.))
                .px(px(8.))
                .rounded(px(7.))
                .bg(theme.editor_bg)
                .border_1()
                .border_color(if focused_model { theme.accent } else { theme.border })
                .overflow_hidden()
                .child(if dialog.model_input.text.is_empty() && !focused_model {
                    div().text_size(px(12.)).text_color(theme.text_muted).child(t("transfer.custom_model")).into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .text_size(px(12.5))
                        .children(text_field_children(&dialog.model_input, theme.text, theme.text_muted, super::text_selection(&theme), theme.caret, 15., focused_model))
                        .into_any_element()
                });
            div().flex().flex_col().gap(px(6.)).child(preset_chips).child(custom_field)
        };

        let efforts = effort_presets(&target_harness);
        let effort_section = (!efforts.is_empty()).then(|| {
            let row = div().flex().flex_wrap().gap(px(6.)).children(efforts.iter().enumerate().map(|(ix, eff)| {
                let eff_opt = eff.map(str::to_owned);
                let chosen = target_effort == eff_opt;
                let label = eff.map_or_else(|| t("effort.default").to_owned(), str::to_owned);
                option(SharedString::from(format!("transfer-effort-{ix}")), chosen)
                    .child(label)
                    .when(!compacting, |this| {
                        this.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if let Some(d) = &mut this.transfer {
                                d.target_effort = eff_opt.clone();
                            }
                            cx.notify();
                        }))
                    })
            }));
            div().flex().flex_col().gap(px(4.)).child(section("transfer.effort")).child(row)
        });

        let mut modes = vec![(TransferMode::Compact, t("transfer.mode_compact"))];
        if has_existing_compact {
            modes.push((TransferMode::ReuseCompact, t("transfer.mode_reuse")));
        }
        modes.push((TransferMode::OfflineDigest, t("transfer.mode_offline")));
        let mode_row = div().flex().flex_wrap().gap(px(6.)).children(modes.into_iter().enumerate().map(|(ix, (m, label))| {
            let chosen = mode == m;
            option(SharedString::from(format!("transfer-mode-{ix}")), chosen)
                .child(label)
                .when(!compacting, |this| {
                    this.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if let Some(d) = &mut this.transfer {
                            d.mode = m;
                            if matches!(d.stage, TransferStage::Error(_)) {
                                d.stage = TransferStage::Picking;
                            }
                        }
                        cx.notify();
                    }))
                })
        }));

        let note_field = div()
            .id("transfer-note")
            .track_focus(&dialog.note_focus)
            .on_key_down(cx.listener(Self::transfer_note_key))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                if let Some(d) = &mut this.transfer {
                    d.focus_target = FocusTarget::Note;
                    d.note_focus.focus(window, cx);
                }
                cx.notify();
            }))
            .flex()
            .items_center()
            .min_h(px(32.))
            .px(px(8.))
            .py(px(5.))
            .rounded(px(7.))
            .bg(theme.editor_bg)
            .border_1()
            .border_color(if focused_note { theme.accent } else { theme.border })
            .overflow_hidden()
            .child(if dialog.note.text.is_empty() && !focused_note {
                div().text_size(px(12.5)).text_color(theme.text_muted).child(t("transfer.note_hint")).into_any_element()
            } else {
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .text_size(px(12.5))
                    .children(text_field_children(&dialog.note, theme.text, theme.text_muted, super::text_selection(&theme), theme.caret, 15., focused_note))
                    .into_any_element()
            });

        let send_row = checkbox_row("transfer-send-now", t("transfer.send_now"), send_immediately, &theme).when(!compacting, |this| {
            this.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                if let Some(d) = &mut this.transfer {
                    d.send_immediately = !d.send_immediately;
                }
                cx.notify();
            }))
        });

        let status_row = compacting.then(|| {
            let msg = t("transfer.compacting").replace("{s}", &elapsed_s.to_string());
            div().text_size(px(12.)).text_color(theme.accent).child(msg)
        });
        let can_start = target_ready && !compacting;
        let start = div()
            .id("transfer-start")
            .flex()
            .items_center()
            .h(px(30.))
            .px(px(14.))
            .rounded(px(8.))
            .bg(if can_start { theme.accent } else { theme.text_disabled })
            .text_color(theme.over_accent)
            .font_weight(FontWeight::MEDIUM)
            .child(if compacting { t("transfer.working") } else { t("transfer.start") })
            .when(can_start, |this| this.on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.start_transfer(window, cx))));
        let cancel = small_button("transfer-cancel", t("theme.cancel"), &theme)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cancel_transfer(cx)));

        let panel = div()
            .id("transfer-dialog")
            .track_focus(&dialog.focus)
            .on_key_down(cx.listener(Self::transfer_key))
            .w(px(580.))
            .max_w(relative(0.92))
            .max_h(relative(0.9))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(16.))
            .rounded(px(12.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(13.))
            .occlude()
            .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t("transfer.title")))
            .child(source_line)
            .child(section("transfer.target_harness"))
            .child(harness_row)
            .child(section("transfer.target_model"))
            .child(model_section)
            .children(effort_section)
            .child(section("transfer.mode"))
            .child(mode_row)
            .child(section("transfer.note"))
            .child(note_field)
            .child(send_row)
            .children(status_row)
            .children(error.map(|err| div().text_size(px(12.)).text_color(theme.error).child(err)))
            .child(div().flex().justify_end().gap(px(8.)).mt(px(4.)).child(cancel).child(start));

        Some(
            div()
                .id("transfer-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(0., 0., 0., 0.45))
                .occlude()
                .child(panel)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use model::{Block, Entry, FileChange, HarnessKind, Role, SessionKey, SessionSummary, SourceStamp, Transcript};

    use super::{build_handoff_prompt, compact_prompt_for, default_target_harness, digest_from_items, extract_compact_summary, extract_stored_compact, trailing_compact};
    use crate::display::Item;

    fn sample_summary(harness: HarnessKind) -> SessionSummary {
        SessionSummary {
            key: SessionKey { env: model::EnvId::local(), harness, id: "s1".into() },
            title: "Add rate limiting".into(),
            first_prompt: None,
            first_attachment: false,
            cwd: Some("/work/shop-api".into()),
            git_branch: None,
            model: Some("claude-opus-5-5".into()),
            created_ms: 1,
            updated_ms: 2,
            turn: None,
            parent: None,
            source: SourceStamp::default(),
        }
    }

    #[test]
    fn compact_summary_extracts_compact_marker_before_assistant_fallback() {
        let mut t = Transcript::default();
        t.entries.push(Entry {
            id: "1".into(),
            role: Role::User,
            timestamp_ms: 1,
            blocks: vec![Block::Text { text: "Compacted history summary.".into() }],
            model: None,
            usage: None,
            compact_summary: true,
        });
        t.entries.push(Entry {
            id: "2".into(),
            role: Role::Assistant,
            timestamp_ms: 2,
            blocks: vec![Block::Text { text: "Compacted!".into() }],
            model: None,
            usage: None,
            compact_summary: false,
        });
        assert_eq!(extract_compact_summary(&t).as_deref(), Some("Compacted history summary."));
        assert_eq!(extract_stored_compact(&t), None, "stored compact must not grab pre-compact or non-trailing entries");
        t.entries.push(Entry {
            id: "3".into(),
            role: Role::User,
            timestamp_ms: 3,
            blocks: vec![Block::Text { text: "Fresh checkpoint.".into() }],
            model: None,
            usage: None,
            compact_summary: true,
        });
        t.entries.push(Entry {
            id: "4".into(),
            role: Role::System,
            timestamp_ms: 4,
            blocks: vec![Block::Notice { text: "Context compacted".into() }],
            model: None,
            usage: None,
            compact_summary: false,
        });
        assert_eq!(extract_stored_compact(&t).as_deref(), Some("Fresh checkpoint."));
    }

    fn item(role: Role, text: &str, compact_summary: bool) -> Item {
        Item {
            role,
            timestamp_ms: 1,
            end_ms: 1,
            model: None,
            compact_summary,
            pieces: Vec::new(),
            branch: None,
            prompt: None,
            text: text.into(),
        }
    }

    #[test]
    fn trailing_compact_detects_summary_at_end() {
        let items = vec![item(Role::User, "Previous turn summary", true)];
        assert_eq!(trailing_compact(&items).as_deref(), Some("Previous turn summary"));
    }

    #[test]
    fn offline_digest_and_handoff_prompt_carry_origin_and_changes() {
        let summary = sample_summary(HarnessKind::Claude);
        let items = vec![
            item(Role::User, "Implement rate limit", false),
            item(Role::Assistant, "Added RateLimit middleware.", false),
        ];
        let changes = vec![FileChange {
            path: "src/rate_limit.rs".into(),
            kind: model::ChangeKind::Created,
            added: 42,
            removed: 0,
            edits: 1,
        }];
        let digest = digest_from_items(&summary, Some("claude-opus-5-5"), &items, &changes);
        assert!(digest.contains("Implement rate limit"));
        assert!(digest.contains("src/rate_limit.rs"));

        let prompt = build_handoff_prompt(&summary, Some("claude-opus-5-5"), "Ready to write tests.", "Add integration tests");
        assert!(prompt.contains("Claude Code (claude-opus-5-5)"));
        assert!(prompt.contains("/work/shop-api"));
        assert!(prompt.contains("Ready to write tests."));
        assert!(prompt.contains("Add integration tests"));
    }

    #[test]
    fn compact_prompt_distinguishes_slash_compact_and_summary_prompt() {
        assert_eq!(compact_prompt_for(&HarnessKind::Claude), "/compact");
        assert_eq!(compact_prompt_for(&HarnessKind::Antigravity), "/compact");
        assert!(compact_prompt_for(&HarnessKind::Codex).contains("handoff summary"));
        assert_ne!(default_target_harness(&HarnessKind::Claude, None), HarnessKind::Claude);
    }
}
