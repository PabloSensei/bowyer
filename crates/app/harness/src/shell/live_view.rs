//! Live turns in the window: the composer under the transcript, sending a prompt to the
//! harness of the open session (or of a new one), the stream of the turn into the same
//! list, and stopping it.

use std::sync::Arc;

use futures::StreamExt;
use live::{LiveEvent, Permission, TurnSpec};
use model::{EnvId, HarnessKind, SessionKey, SessionSummary, SourceStamp, TaskRun, TaskStatus};
use ui_kit::prelude::*;
use ui_kit::*;

use super::{LiveRun, OpenSession, Shell, can_continue, chip, composer, critter, effort_presets, harness_color, ide_only, model_presets, now_ms, session_title};
use crate::display;
use crate::i18n::t;

/// A list of the composer: the model, the effort or the permissions of the next turns. The
/// value is the index of its button among the composer's anchors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComposerMenu {
    Model = 0,
    Effort = 1,
    Permission = 2,
}

/// The setting that keeps the model or the effort of one session.
fn choice_setting(kind: &str, key: &SessionKey) -> String {
    format!("choice.{kind}.{}", key.encode())
}

/// Whether a model picked in the composer becomes the one new sessions of `harness` start
/// with: a preset of the list does (the harness default among them), a session's own full
/// id does not, since the settings could not show it.
fn sets_default(harness: &HarnessKind, model: Option<&str>) -> bool {
    // A harness that lists its own models takes any of them for its new sessions.
    model_presets(harness).contains(&model) || Shell::lists_models(harness)
}

/// Whether `/model` with no argument opens the harness's own list instead of cycling the
/// presets: a harness that lists its models takes any of them, and a cycle would replace
/// the one picked from its list.
pub(super) fn opens_model_list(harness: &HarnessKind) -> bool {
    Shell::lists_models(harness)
}

/// The model a session's history names, as its next turn asks for it: the preset it is
/// (OpenCode's carry the provider in front), else the id itself for a harness that takes
/// any model id. `None` for a placeholder such as Claude Code's `<synthetic>`.
fn history_model(harness: &HarnessKind, used: &str) -> Option<String> {
    let used = used.trim();
    if used.is_empty() || used.starts_with('<') || foreign_model(harness, used) {
        return None;
    }
    let preset = model_presets(harness).iter().flatten().find(|preset| **preset == used || preset.ends_with(&format!("/{used}")));
    if let Some(preset) = preset {
        return Some((*preset).to_owned());
    }
    matches!(harness, HarnessKind::Claude | HarnessKind::Codex).then(|| used.to_owned())
}

/// A Claude model named the way one provider names it (Bedrock's `us.anthropic.…`, a
/// gateway's own names): passed back to the harness it can fail where another provider
/// serves the session, so the harness keeps its own choice instead.
/// Where the open session's turn is among the runs (id, session, finished): the one its
/// view started, else one of its session that still runs, else one that ended. A turn that
/// ended stays in the list until the history is read again, and must not hide the turn
/// that the queue started after it.
fn live_position<'a>(runs: impl Iterator<Item = (u64, &'a SessionKey, bool)> + Clone, open_run: Option<u64>, key: &SessionKey) -> Option<usize> {
    let of_session = |run_key: &SessionKey| !run_key.id.is_empty() && run_key == key;
    let mut runs = runs.enumerate();
    runs.clone()
        .find(|(_, (id, _, _))| open_run == Some(*id))
        .or_else(|| runs.clone().find(|(_, (_, run_key, finished))| !finished && of_session(run_key)))
        .or_else(|| runs.find(|(_, (_, run_key, _))| of_session(run_key)))
        .map(|(ix, _)| ix)
}

/// The turn the queue starts after one that ended: as that one was asked for, but with the
/// model and effort picked for the session meanwhile (`None`: none picked; an empty pick is
/// the harness default) and the permissions the composer shows now.
fn queued_spec(mut spec: TurnSpec, model: Option<String>, effort: Option<String>, permission: Permission) -> TurnSpec {
    if let Some(model) = model {
        spec.model = (!model.is_empty() && !foreign_model(&spec.harness, &model)).then_some(model);
    }
    if let Some(effort) = effort {
        spec.effort = (!effort.is_empty()).then_some(effort);
    }
    spec.permission = permission;
    // The turn before may have begun a branch, a new session of its own: this one goes on in
    // the session that branch became, not forked again from the line it started at.
    spec.fork_at = None;
    spec
}

/// The prompts of a queue as one, and all their files in order.
fn join_queued(queued: Vec<super::Queued>) -> (String, Vec<composer::Attached>) {
    let mut texts = Vec::new();
    let mut files = Vec::new();
    for item in queued {
        if !item.text.is_empty() {
            texts.push(item.text);
        }
        files.extend(item.attached);
    }
    (texts.join("\n\n"), files)
}

/// Whether the composer still holds the prompt a turn took from it, with nothing typed
/// since: only then does the turn clear it. A turn that starts after a wait (files going up
/// to a host, the memory's config placed there) leaves what the user typed meanwhile.
fn composer_holds(composer: &str, sent: &str) -> bool {
    composer.trim() == sent.trim()
}

/// A prompt whose turn could not start, put back before what was typed after it.
fn with_restored_prompt(sent: &str, typed: &str) -> String {
    let typed = typed.trim();
    if typed.is_empty() { sent.to_owned() } else { format!("{sent}\n\n{typed}") }
}

/// What a finished turn keeps as its error: none when it succeeded or the user stopped it,
/// else what the harness said or what it wrote to stderr.
fn finished_error(ok: bool, stopped: bool, error: Option<String>, stderr: &str) -> Option<String> {
    if ok || stopped {
        return None;
    }
    error.or_else(|| Some(stderr.to_owned()))
}

/// Whether the prompts queued during a finished turn go on as the next turn: only after one
/// that succeeded by itself in a named session. A turn the user stopped gives them back to
/// the composer, even when its harness still managed to end cleanly.
fn queue_goes_on(ok: bool, stopped: bool, queued: bool, named: bool) -> bool {
    ok && !stopped && queued && named
}

fn foreign_model(harness: &HarnessKind, model: &str) -> bool {
    *harness == HarnessKind::Claude && !model.starts_with("claude-") && !model_presets(harness).contains(&Some(model))
}

/// `effort: high`, or the harness default.
fn effort_label(effort: Option<&str>) -> String {
    match effort {
        Some(effort) => t("effort.level").replace("{level}", effort),
        None => t("effort.default").to_owned(),
    }
}

/// Where the composer and the terminals of a session wait while it is not open: a draft
/// by its folder (all drafts of one environment and harness have one key, with no id), any
/// other session by its key.
fn parked(summary: &SessionSummary) -> SessionKey {
    draft_slot(&summary.key, summary.cwd.as_deref())
}

/// [`parked`] of the session `key` in the folder `cwd`: what a turn knows of its session.
fn draft_slot(key: &SessionKey, cwd: Option<&str>) -> SessionKey {
    if !key.id.is_empty() {
        return key.clone();
    }
    SessionKey { id: format!("\u{0}draft:{}", cwd.unwrap_or_default()), ..key.clone() }
}


/// How long the memory's config put on a host is named again: the host drops the files of
/// runs after two days.
const PLACED_MCP_FOR: std::time::Duration = std::time::Duration::from_secs(12 * 3600);

/// The composer is the field the system's input service writes into: the handler is handed
/// to the window only while the composer has the focus (see `ui_kit::text_input`), so the
/// other fields of the window keep taking their text from the keys.
impl TextFieldView for Shell {
    fn text_field(&mut self) -> &mut TextField {
        &mut self.composer
    }

    fn text_field_multiline(&self) -> bool {
        true
    }

    fn text_field_changed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composer_typed(cx);
    }
}

impl Shell {
    /// Where the turn of the open session is in `runs`: the one started from this view, or
    /// one of the same session.
    pub(super) fn live_ix(&self) -> Option<usize> {
        let open = self.open.as_ref()?;
        live_position(self.runs.iter().map(|run| (run.id, &run.key, run.finished)), open.run, &open.summary.key)
    }

    /// The turn of the open session, running or just finished.
    pub(super) fn live(&self) -> Option<&LiveRun> {
        self.live_ix().map(|ix| &self.runs[ix])
    }

    /// Items of the open session's turn, after the items of the history.
    pub(super) fn live_items(&self) -> Option<Arc<Vec<display::Item>>> {
        self.live().map(|live| live.items.clone())
    }

    /// Whether the open session runs a turn.
    pub(super) fn live_running(&self) -> bool {
        self.live().is_some_and(|live| !live.finished)
    }

    /// Keeps what was typed for the session being left and brings back what was typed for
    /// `to`: every session has its own composer. A draft left keeps its terminals too, by
    /// its folder, and a draft of that folder gets them back. The session already open is
    /// left as it is: a refresh of the same session keeps the text the user is typing.
    pub(super) fn switch_composer(&mut self, to: Option<&SessionSummary>, cx: &mut Context<Self>) {
        let leaving = self.open.as_ref().map(|open| (open.summary.key.clone(), parked(&open.summary)));
        let to = to.map(|summary| (summary.key.clone(), parked(summary)));
        if leaving.as_ref().map(|(_, slot)| slot) == to.as_ref().map(|(_, slot)| slot) {
            return;
        }
        let text = std::mem::take(&mut self.composer.text);
        let attachments = std::mem::take(&mut self.attachments);
        if let Some((key, slot)) = leaving {
            self.composer_drafts.keep(slot.clone(), &text);
            if attachments.is_empty() {
                self.draft_attachments.remove(&slot);
            } else {
                self.draft_attachments.insert(slot.clone(), attachments);
            }
            if key != slot {
                self.rename_terminal_owner(&key, &slot, cx);
            }
        }
        if let Some((key, slot)) = &to
            && key != slot
        {
            self.rename_terminal_owner(slot, key, cx);
        }
        // Browsing the prompts began in the session left: the one coming back starts from
        // its newest prompt, while the prompts sent before stay for the next Up.
        self.prompt_history.reset();
        let draft = to.as_ref().and_then(|(_, slot)| self.composer_drafts.take(slot)).unwrap_or_default();
        self.composer = TextField::from_text(draft);
        if let Some(attachments) = to.as_ref().and_then(|(_, slot)| self.draft_attachments.remove(slot)) {
            self.attachments = attachments;
        }
        self.completion = None;
        self.composer_menu = None;
    }

    /// Tasks of the running turn, newest first, with the ones still running marked so.
    pub(super) fn live_tasks(&self) -> Vec<TaskRun> {
        let Some(live) = self.live() else { return Vec::new() };
        live.turn.as_ref().map(|turn| turn.tasks(!live.finished)).unwrap_or_default()
    }

    /// The model the next turn of the open session asks for: the one picked for this
    /// session, else the one its history used last, else the one picked for new sessions
    /// of `harness`. `None` is the harness default.
    pub(super) fn model_choice(&self, harness: &HarnessKind) -> Option<String> {
        if let Some(key) = self.open_session_key()
            && let Some(kept) = self.lib().setting(&choice_setting("model", &key))
        {
            // A provider's own name kept from the history: the harness picks on that host.
            return (!kept.is_empty() && !foreign_model(harness, &kept)).then_some(kept);
        }
        if let Some(open) = self.open.as_ref().filter(|open| open.summary.key.harness == *harness && !open.summary.key.id.is_empty())
            && let Some(used) = open.model.as_deref().or(open.summary.model.as_deref())
        {
            // A session another provider serves goes on with that host's own model.
            if foreign_model(harness, used.trim()) {
                return None;
            }
            if let Some(model) = history_model(harness, used) {
                return Some(model);
            }
        }
        self.default_model(harness)
    }

    /// The model new sessions of `harness` start with, as the settings keep it.
    pub(super) fn default_model(&self, harness: &HarnessKind) -> Option<String> {
        let value = self.lib().setting(&format!("model.{}", harness.id()))?;
        if Shell::lists_models(harness) {
            return (!value.is_empty()).then_some(value);
        }
        model_presets(harness).iter().flatten().find(|preset| **preset == value).map(|preset| (*preset).to_owned())
    }

    /// The key of the open session when the harness named it; a new session has none.
    fn open_session_key(&self) -> Option<SessionKey> {
        self.open.as_ref().map(|open| open.summary.key.clone()).filter(|key| !key.id.is_empty())
    }

    /// Remembers the model and the effort a session's turn ran with, for its next turns.
    pub(super) fn keep_choice(&self, key: &SessionKey, model: Option<&str>, effort: Option<&str>) {
        let library = self.lib();
        let _ = library.set_setting(&choice_setting("model", key), model.unwrap_or(""));
        let _ = library.set_setting(&choice_setting("effort", key), effort.unwrap_or(""));
    }

    pub(super) fn cycle_model(&mut self, harness: &HarnessKind, cx: &mut Context<Self>) {
        let presets = model_presets(harness);
        let current = self.model_choice(harness);
        let index = presets.iter().position(|p| p.map(str::to_owned) == current).unwrap_or(0);
        self.set_composer_model(harness, presets[(index + 1) % presets.len()]);
        cx.notify();
    }

    /// A model picked in the composer: for the open session, and for new sessions of
    /// `harness` too when it is one of the list's presets. The session's own full id (from
    /// its history) stays its own: new sessions keep the model they had.
    pub(super) fn set_composer_model(&self, harness: &HarnessKind, model: Option<&str>) {
        let library = self.lib();
        if let Some(key) = self.open_session_key() {
            let _ = library.set_setting(&choice_setting("model", &key), model.unwrap_or(""));
        }
        if sets_default(harness, model) {
            let _ = library.set_setting(&format!("model.{}", harness.id()), model.unwrap_or(""));
        }
    }

    pub(super) fn set_composer_effort(&self, harness: &HarnessKind, effort: Option<&str>) {
        let library = self.lib();
        if let Some(key) = self.open_session_key() {
            let _ = library.set_setting(&choice_setting("effort", &key), effort.unwrap_or(""));
        }
        let _ = library.set_setting(&format!("effort.{}", harness.id()), effort.unwrap_or(""));
    }

    pub(super) fn cycle_permission(&mut self, cx: &mut Context<Self>) {
        let index = Permission::ALL.iter().position(|p| *p == self.permission).unwrap_or(0);
        self.permission = Permission::ALL[(index + 1) % Permission::ALL.len()];
        cx.notify();
    }

    /// The effort turns of `harness` run at, kept per harness like the model; `None` is the
    /// harness default, and a harness without efforts has none.
    pub(super) fn effort_choice(&self, harness: &HarnessKind) -> Option<String> {
        let presets = effort_presets(harness);
        let kept = self.open_session_key().and_then(|key| self.lib().setting(&choice_setting("effort", &key)));
        let value = kept.or_else(|| self.lib().setting(&format!("effort.{}", harness.id())))?;
        presets.iter().flatten().find(|preset| **preset == value).map(|preset| (*preset).to_owned())
    }

    /// What a pick from a list of the composer does.
    fn pick(&mut self, menu: ComposerMenu, index: usize, harness: &HarnessKind, cx: &mut Context<Self>) {
        match menu {
            ComposerMenu::Model => {
                if let Some(model) = self.model_rows(harness).get(index) {
                    self.set_composer_model(harness, model.as_deref());
                }
            }
            ComposerMenu::Effort => {
                if let Some(effort) = effort_presets(harness).get(index) {
                    self.set_composer_effort(harness, *effort);
                }
            }
            ComposerMenu::Permission => {
                if let Some(permission) = Permission::ALL.get(index) {
                    self.permission = *permission;
                }
            }
        }
        self.composer_menu = None;
        cx.notify();
    }

    /// The models of the list: the presets, and the session's own model when it is none
    /// of them (a full model id from its history).
    fn model_rows(&self, harness: &HarnessKind) -> Vec<Option<String>> {
        let mut rows: Vec<Option<String>> = model_presets(harness).iter().map(|model| model.map(str::to_owned)).collect();
        let current = self.model_choice(harness);
        if !rows.contains(&current) {
            rows.push(current);
        }
        rows
    }

    /// The rows of a list of the composer: label and whether it is the current choice.
    fn menu_rows(&self, menu: ComposerMenu, harness: &HarnessKind) -> Vec<(String, bool)> {
        match menu {
            ComposerMenu::Model => {
                let current = self.model_choice(harness);
                self.model_rows(harness)
                    .into_iter()
                    .map(|model| {
                        let chosen = model == current;
                        (model.unwrap_or_else(|| t("model.default").to_owned()), chosen)
                    })
                    .collect()
            }
            ComposerMenu::Effort => {
                let current = self.effort_choice(harness);
                effort_presets(harness).iter().map(|effort| (effort_label(*effort), effort.map(str::to_owned) == current)).collect()
            }
            ComposerMenu::Permission => {
                Permission::ALL.iter().map(|permission| (t(&format!("permission.{}", permission.id())).to_owned(), *permission == self.permission)).collect()
            }
        }
    }

    /// The open list of the composer, above the button it belongs to.
    fn render_composer_menu(&self, harness: &HarnessKind, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let menu = self.composer_menu?;
        let bounds = self.composer_anchors[menu as usize].bounds()?;
        if menu == ComposerMenu::Model && Shell::lists_models(harness) {
            return Some(self.render_model_picker(harness, bounds, cx));
        }
        let rows = self.menu_rows(menu, harness);
        let list = div()
            .id("composer-menu")
            .min_w(bounds.size.width.max(px(180.)))
            .max_h(px(320.))
            .overflow_y_scroll()
            .p(px(4.))
            .rounded(px(9.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.composer_menu = None;
                cx.notify();
            }))
            .children(rows.into_iter().enumerate().map(|(ix, (label, chosen))| {
                let harness = harness.clone();
                div()
                    .id(("composer-menu-row", ix))
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(chosen, |this| this.bg(theme.selection).text_color(theme.text))
                    .when(!chosen, |this| this.text_color(theme.text_secondary).hover(|style| style.bg(theme.selection_hover)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick(menu, ix, &harness, cx)))
            }));
        // The composer sits at the bottom: the list opens upwards.
        let at = point(bounds.left(), bounds.top() - px(4.));
        Some(deferred(anchored().anchor(Anchor::BottomLeft).position(at).snap_to_window_with_margin(px(8.)).child(list)).with_priority(2).into_any_element())
    }

    /// A button of the composer that opens its list.
    fn menu_button(&self, menu: ComposerMenu, label: String, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = *cx.global::<Theme>();
        let id = match menu {
            ComposerMenu::Model => "model-chip",
            ComposerMenu::Effort => "effort-chip",
            ComposerMenu::Permission => "permission-chip",
        };
        let open = self.composer_menu == Some(menu);
        chip(id, format!("{label}  ▾"), &theme)
            .relative()
            .when(open, |this| this.bg(theme.hover))
            .child(self.composer_anchors[menu as usize].canvas())
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.composer_menu = if this.composer_menu == Some(menu) { None } else { Some(menu) };
                if this.composer_menu == Some(ComposerMenu::Model)
                    && let Some(key) = this.open.as_ref().map(|open| open.summary.key.clone())
                    && Shell::lists_models(&key.harness)
                {
                    this.open_model_picker(key.env, key.harness, window, cx);
                }
                // The composer around would take the focus back from the list's search.
                cx.stop_propagation();
                cx.notify();
            }))
    }

    /// A new session of `harness` in the folder of the open session, or the home folder.
    pub(super) fn start_draft(&mut self, harness: HarnessKind, window: &mut Window, cx: &mut Context<Self>) {
        let env = self.open.as_ref().map_or_else(EnvId::local, |open| open.summary.key.env.clone());
        let shared = self.env_for(&env);
        // The home folder of this computer only: a host's would be a round trip on the
        // window's thread.
        let cwd = self
            .open
            .as_ref()
            .and_then(|open| open.summary.cwd.clone())
            .or_else(|| shared.as_ref().filter(|_| env.is_local()).and_then(|env| env.home().ok()));
        self.open_draft(env, harness, cwd, window, cx);
    }

    /// A new session where the + of a project row says: its environment, folder and harness.
    pub(super) fn start_draft_at(&mut self, start: library::SessionStart, window: &mut Window, cx: &mut Context<Self>) {
        self.open_draft(start.env, start.harness, Some(start.cwd), window, cx);
    }

    pub(super) fn open_draft(&mut self, env: EnvId, harness: HarnessKind, cwd: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.mission = None;
        let shared = self.env_for(&env);
        let summary = SessionSummary {
            key: SessionKey { env, harness, id: String::new() },
            title: t("new_session").to_owned(),
            first_prompt: None,
            first_attachment: false,
            cwd,
            git_branch: None,
            model: None,
            created_ms: now_ms(),
            updated_ms: now_ms(),
            turn: None,
            parent: None,
            source: SourceStamp::default(),
        };
        self.selected = None;
        // A session still loading would replace the draft when it comes; a finished turn
        // would open its session over it.
        self.load_generation += 1;
        self.loading = false;
        self.pending_open = None;
        self.runs.retain(|run| !run.finished);
        self.forget_view_state();
        self.switch_composer(Some(&summary), cx);
        // A host's repository is asked about in the background, and shows when it answers.
        let local = summary.key.env.is_local();
        if !local
            && let (Some(cwd), Some(env)) = (summary.cwd.clone(), shared.clone())
        {
            let key = summary.key.clone();
            let task = cx.background_spawn({
                let cwd = cwd.clone();
                async move { env.git_info(&cwd) }
            });
            cx.spawn(async move |this, cx| {
                let git = task.await;
                this.update(cx, |this, cx| {
                    if let Some(open) = &mut this.open
                        && open.summary.key == key
                        && open.summary.cwd.as_deref() == Some(cwd.as_str())
                    {
                        open.git = git;
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        let list = super::conversation_list(0);
        self.watch_scroll(&list, cx);
        self.open = Some(OpenSession {
            git: summary.cwd.as_deref().filter(|_| local).and_then(|cwd| shared.as_ref().and_then(|env| env.git_info(cwd))),
            summary,
            model: None,
            usage: Default::default(),
            cost_usd: None,
            items: Arc::new(Vec::new()),
            list,
            breakdown: Default::default(),
            changes: Vec::new(),
            tasks: Vec::new(),
            turns: Default::default(),
            last_call_ms: None,
            last_request_ms: None,
            last_usage: None,
            usage_by_model: Vec::new(),
            follower: Default::default(),
            shown_offset: 0,
            // A new session is opened from the history once the harness names it.
            memory_tokens: 0,
            exact: None,
            exact_busy: false,
            run: None,
            failed: None,
        });
        self.composer_focus.focus(window, cx);
        cx.notify();
    }

    /// Asks Claude Code how it counts the context of the open session: its `/context` in a
    /// print-mode run answers from the session file without a call to the model, and
    /// without persistence it writes nothing to the session.
    pub(super) fn exact_context(&mut self, cx: &mut Context<Self>) {
        // A plain resume would read the prompt the user deleted.
        if let Some(key) = self.open.as_ref().map(|open| open.summary.key.clone())
            && self.turn_drop(&key).is_some()
        {
            self.status = Some(t("drop.first").to_owned());
            cx.notify();
            return;
        }
        let Some(open) = &self.open else { return };
        let summary = &open.summary;
        if open.exact_busy || summary.key.harness != HarnessKind::Claude || summary.key.id.is_empty() {
            return;
        }
        let Some(env) = self.env_for(&summary.key.env) else { return };
        let key = summary.key.clone();
        let cwd = summary.cwd.clone();
        let model = open.model.clone().or_else(|| summary.model.clone());
        let offset = open.shown_offset;
        if let Some(open) = &mut self.open {
            open.exact_busy = true;
        }
        let id = key.id.clone();
        let task = cx.background_spawn(async move {
            let mut args = vec!["-p", "--resume", id.as_str(), "--no-session-persistence", "--output-format", "json"];
            if let Some(model) = &model {
                args.extend(["--model", model.as_str()]);
            }
            args.push("/context");
            let out = if env.id().is_local() {
                crate::rerank::run_claude(&args, cwd.as_deref(), b"")
            } else {
                // On a host the harness is on the PATH of the login shell of the user.
                let script = r#"p=$1; shift; exec "${SHELL:-sh}" -lc 'exec "$0" "$@"' "$p" "$@""#;
                let mut remote = vec!["-c", script, "sh", "claude"];
                remote.extend(args);
                env.run_with_input("sh", &remote, cwd.as_deref(), b"")
            }
            .map_err(|error| error.to_string())?;
            let line = out.lines().rev().find(|line| line.trim_start().starts_with('{')).unwrap_or("");
            let report = serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|answer| answer.get("result").and_then(|result| result.as_str()).map(str::to_owned))
                .unwrap_or_else(|| out.clone());
            model::parse_claude_context(&report).ok_or_else(|| model::shorten(report.trim(), 200))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(open) = &mut this.open else { return };
                if open.summary.key != key {
                    return;
                }
                open.exact_busy = false;
                match result {
                    Ok(exact) => open.exact = Some((offset, exact)),
                    Err(error) => this.status = Some(format!("{}: {error}", t("context.exact_failed"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Whether `/compact` runs directly in the window as a turn instead of opening a terminal.
    pub(super) fn compacts_in_window(harness: &HarnessKind) -> bool {
        matches!(harness, HarnessKind::Claude | HarnessKind::Antigravity | HarnessKind::OpenCode)
    }

    /// Compacts the open session. Claude Code, Antigravity and OpenCode run `/compact` as a
    /// turn here, so the summary shows in the conversation; other harnesses get a terminal
    /// with their own command. The typed draft and the attachments stay. A draft of the
    /// harness has no history yet, so there is nothing to compact.
    pub(super) fn compact(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let summary = open.summary.clone();
        if summary.key.id.is_empty() {
            self.status = Some(t("compact.nothing").to_owned());
            cx.notify();
            return;
        }
        if !Self::compacts_in_window(&summary.key.harness) {
            if let Some(env) = self.env_for(&summary.key.env) {
                let result = crate::launch::compact_in_terminal(&*env, &summary);
                self.report(result, cx);
            }
            return;
        }
        if self.live_running() {
            return;
        }
        let draft = std::mem::replace(&mut self.composer, TextField::from_text("/compact"));
        let attachments = std::mem::take(&mut self.attachments);
        self.send(cx);
        self.composer = draft;
        self.attachments = attachments;
        cx.notify();
    }

    /// A turn in `summary` as the window would send it now: its host, folder, model, options.
    pub(super) fn spec_for(&mut self, summary: &SessionSummary, prompt: String, cx: &mut Context<Self>) -> Result<TurnSpec, String> {
        let ssh = match summary.key.env.ssh_host() {
            Some(host) => Some(self.ssh_env(host).ok_or_else(|| format!("{host}: {}", t("ssh.unknown")))?),
            None => None,
        };
        let cwd = summary.cwd.clone().ok_or_else(|| t("live.no_folder").to_owned())?;
        // Its branch was merged or thrown away with its folder: the session is history.
        if self.folder_gone(&summary.key, &cwd) {
            return Err(t("worktree.gone").to_owned());
        }
        let session = (!summary.key.id.is_empty()).then(|| summary.key.id.clone());
        let ide = if ssh.is_none() { self.ide_of(&cwd) } else { None };
        // Claude Code here gets the browser when the user has it on by default.
        let chrome = summary.key.harness == HarnessKind::Claude && ssh.is_none() && live::claude_chrome_default();
        // Claude Code on a host reaches Bowyer's memory through the window's tunnel.
        let mcp_config = if summary.key.harness == HarnessKind::Claude { self.turn_mcp_config(&summary.key.env, &cwd, cx) } else { None };
        let mcp_config = mcp_config.map(|text| match self.placed_mcp.get(&text).filter(|(_, at)| at.elapsed() < PLACED_MCP_FOR) {
            Some((path, _)) => live::McpConfig::Placed(path.clone()),
            None => live::McpConfig::Text(text),
        });
        Ok(TurnSpec {
            harness: summary.key.harness.clone(),
            session,
            cwd,
            prompt,
            model: self.model_choice(&summary.key.harness),
            effort: self.effort_choice(&summary.key.harness),
            permission: self.permission,
            ssh,
            attachments: Vec::new(),
            ide,
            drop_turn: if summary.key.harness == HarnessKind::Claude { self.turn_drop(&summary.key) } else { None },
            fork_at: None,
            mcp_config,
            chrome,
            ping: false,
        })
    }

    /// Remembers a prompt sent from the composer for Up and Down, and drops the draft of the
    /// open session it went out of: nothing of it waits for the user's return.
    fn note_prompt(&mut self, prompt: &str) {
        if prompt.is_empty() && self.attachments.is_empty() {
            return;
        }
        self.prompt_history.record(prompt);
        if let Some(slot) = self.open.as_ref().map(|open| parked(&open.summary)) {
            self.composer_drafts.forget(&slot);
        }
    }

    pub(super) fn send(&mut self, cx: &mut Context<Self>) {
        let prompt = self.composer.text.trim().to_owned();
        if self.can_say() {
            self.note_prompt(&prompt);
            self.say(prompt, cx);
            return;
        }
        if self.live_running() {
            self.note_prompt(&prompt);
            self.queue_prompt(prompt, cx);
            return;
        }
        if (prompt.is_empty() && self.attachments.is_empty()) || self.uploading {
            return;
        }
        self.note_prompt(&prompt);
        let Some(open) = &self.open else { return };
        let summary = open.summary.clone();
        if !can_continue(&summary) {
            let why = if ide_only(&summary) { t("live.ide_only") } else { t("live.unsupported") };
            self.status = Some(format!("{}: {why}", summary.key.harness));
            cx.notify();
            return;
        }
        let mut spec = match self.spec_for(&summary, prompt, cx) {
            Ok(spec) => spec,
            Err(why) => {
                self.status = Some(why);
                cx.notify();
                return;
            }
        };
        // A branch: a new session from the conversation before the prompt it was started
        // at, which the view leaves out from now on; this session stays as it is.
        let mut base = None;

        if let Some((_, at, cut)) = self.branch.take().filter(|(key, ..)| *key == summary.key)
            && summary.key.harness == HarnessKind::Claude
            && spec.session.is_some()
        {
            spec.fork_at = Some(at);
            spec.drop_turn = None;
            if let Some(open) = &mut self.open
                && cut <= open.items.len()
            {
                open.items = Arc::new(open.items[..cut].to_vec());
                open.list.reset_with_uniform_height(cut, super::ROW_HEIGHT_GUESS);
                base = Some(cut);
            }
        }
        let attached = std::mem::take(&mut self.attachments);
        self.start_with_files(summary.key.clone(), spec, attached, true, base, cx);
    }

    /// Starts a branch before the prompt at item `ix`: its text goes back into the composer
    /// (unless something is typed there), and the next message starts the new session.
    pub(super) fn start_branch(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let Some((at, text)) = open.items.get(ix).and_then(|item| item.branch.clone()) else { return };
        self.branch = Some((open.summary.key.clone(), at, ix));
        if self.composer.text.trim().is_empty() {
            self.composer = TextField::from_text(&text);
            self.prompt_history.edited();
        }
        self.composer_focus.focus(window, cx);
        cx.notify();
    }

    /// The bar over the composer while the next message starts a branch.
    fn render_branch_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.open.as_ref()?;
        self.branch.as_ref().filter(|(key, ..)| *key == open.summary.key)?;
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .mb(px(8.))
                .px(px(12.))
                .py(px(7.))
                .rounded(px(8.))
                .bg(theme.island_bg)
                .border_1()
                .border_color(theme.accent)
                .text_size(px(12.5))
                .child(div().flex_1().min_w_0().text_color(theme.text_secondary).child(t("branch.bar")))
                .child(
                    div()
                        .id("branch-cancel")
                        .flex_none()
                        .px(px(10.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .hover(|style| style.bg(theme.hover))
                        .child(t("branch.cancel"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.branch = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// Starts a turn with its files: on an SSH host they go up first (with the memory's
    /// config), off the window's thread; Claude takes pictures inline. A failed upload
    /// puts the files back where they were typed. `from_composer` and `base` are as for
    /// [`Self::start_turn_from`].
    pub(super) fn start_with_files(&mut self, key: SessionKey, mut spec: TurnSpec, attached: Vec<composer::Attached>, from_composer: bool, base: Option<usize>, cx: &mut Context<Self>) {
        let backup = attached.clone();
        let harness = spec.harness.clone();
        let slot = draft_slot(&key, Some(&spec.cwd));
        // Claude takes pictures inline; every other file must be on the machine of the turn.
        let inline = move |a: &composer::Attached| harness == HarnessKind::Claude && a.picture.is_some();
        let as_live = |a: composer::Attached, path: String| live::Attachment {
            path,
            image: a.picture.map(|(media, bytes, _)| (media, bytes)),
        };
        let files = attached.iter().any(|a| !inline(a));
        match spec.ssh.clone() {
            // Files and the memory's config go to the host first, off the window's thread:
            // a slow host would freeze the window.
            Some(ssh) if files || spec.mcp_config.is_some() => {
                self.uploading = true;
                self.status = Some(t(if files { "live.uploading" } else { "live.starting_host" }).to_owned());
                let placing = match &spec.mcp_config {
                    Some(live::McpConfig::Text(text)) => Some(text.clone()),
                    _ => None,
                };
                // A prompt of the queue was taken from it before: an upload that fails puts it
                // back where it was typed, with its files.
                let sent = spec.prompt.clone();
                let task = cx.background_spawn(async move {
                    let mut out = Vec::new();
                    for a in attached {
                        let path = if inline(&a) {
                            a.name.clone()
                        } else {
                            ssh.upload(&a.local, &format!("{}-{}", now_ms(), a.name))?
                        };
                        out.push(as_live(a, path));
                    }
                    spec.attachments = out;
                    live::place_mcp_config(&mut spec);
                    Ok::<_, std::io::Error>(spec)
                });
                cx.spawn(async move |this, cx| {
                    let uploaded = task.await;
                    this.update(cx, |this, cx| {
                        this.uploading = false;
                        this.status = None;
                        match uploaded {
                            Ok(spec) => {
                                if let (Some(text), Some(live::McpConfig::Placed(path))) = (placing, &spec.mcp_config) {
                                    this.placed_mcp.insert(text, (path.clone(), std::time::Instant::now()));
                                }
                                this.start_turn_from(key, spec, backup, from_composer, base, cx)
                            }
                            Err(error) => {
                                let queued = !from_composer && !this.keep.compacting.contains(&key);
                                this.keep.start_failed(&key);
                                this.restore_unsent(&slot, queued, &sent, backup);
                                this.status = Some(format!("{}: {error}", t("error")));
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                })
                .detach();
                cx.notify();
            }
            _ => {
                spec.attachments = attached
                    .into_iter()
                    .map(|a| {
                        let path = a.local.to_string_lossy().into_owned();
                        as_live(a, path)
                    })
                    .collect();
                self.start_turn_from(key, spec, backup, from_composer, base, cx);
            }
        }
    }

    /// Puts a prompt whose turn could not start back where it was typed: the composer of the
    /// open session, or the draft of the session `slot` belongs to. Only the text of a
    /// `queued` prompt goes back: one sent from the composer is still there, and a compaction
    /// the window ran by itself was typed by nobody.
    fn restore_unsent(&mut self, slot: &SessionKey, queued: bool, sent: &str, attached: Vec<composer::Attached>) {
        let here = self.open.as_ref().is_some_and(|open| parked(&open.summary) == *slot);
        let text = (queued && !sent.trim().is_empty()).then_some(sent);
        if here {
            if let Some(sent) = text {
                self.composer = TextField::from_text(&with_restored_prompt(sent, &self.composer.text));
                self.completion = None;
            }
            self.attachments.splice(0..0, attached);
        } else if text.is_some() || !attached.is_empty() {
            if let Some(sent) = text {
                let typed = self.composer_drafts.take(slot).unwrap_or_default();
                self.composer_drafts.keep(slot.clone(), &with_restored_prompt(sent, &typed));
            }
            if !attached.is_empty() {
                self.draft_attachments.entry(slot.clone()).or_default().splice(0..0, attached);
            }
        }
    }

    /// Whether a prompt typed now goes into the open session's running harness: Claude has
    /// answered and runs on only for what it left in the background.
    pub(super) fn can_say(&self) -> bool {
        self.live().is_some_and(|live| !live.finished && !live.saying && live.resting && !live.background.is_empty() && live.spec.harness == HarnessKind::Claude) && !self.uploading
    }

    /// Sends a prompt into the open session's running harness, its files first up to the
    /// host. The conversation shows it once the harness takes it; if the turn ends before,
    /// it goes as the next turn.
    fn say(&mut self, prompt: String, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        if prompt.is_empty() && self.attachments.is_empty() {
            return;
        }
        let attached = std::mem::take(&mut self.attachments);
        self.composer = TextField::from_text("");
        self.completion = None;
        let run = &self.runs[ix];
        let (id, stop) = (run.id, run.stop.clone());
        let mut spec = run.spec.clone();
        spec.prompt = prompt.clone();
        spec.attachments = Vec::new();
        let harness = spec.harness.clone();
        let inline = move |a: &composer::Attached| harness == HarnessKind::Claude && a.picture.is_some();
        let files = attached.clone();
        self.runs[ix].said.push(super::Queued { text: prompt, attached });
        self.runs[ix].saying = true;
        let task = cx.background_spawn(async move {
            let mut out = Vec::new();
            for a in files {
                let path = match &spec.ssh {
                    Some(ssh) if !inline(&a) => ssh.upload(&a.local, &format!("{}-{}", now_ms(), a.name))?,
                    _ if inline(&a) => a.name.clone(),
                    _ => a.local.to_string_lossy().into_owned(),
                };
                out.push(live::Attachment { path, image: a.picture.map(|(media, bytes, _)| (media, bytes)) });
            }
            spec.attachments = out;
            Ok::<_, std::io::Error>(stop.say(&spec))
        });
        cx.spawn(async move |this, cx| {
            let sent = task.await;
            this.update(cx, |this, cx| {
                let Some(run) = this.runs.iter_mut().find(|run| run.id == id) else { return };
                run.saying = false;
                match sent {
                    Ok(true) => {}
                    // The input closed meanwhile, or a file did not go up: the prompt waits
                    // for the end of the turn like a queued one.
                    Ok(false) | Err(_) => {
                        if let Some(prompt) = run.said.pop() {
                            run.queued.insert(0, prompt);
                        }
                        if let Err(error) = sent {
                            this.status = Some(format!("{}: {error}", t("error")));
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

    /// Stops one command of the open session's turn that runs in the background.
    fn stop_background(&mut self, task: String, cx: &mut Context<Self>) {
        let Some(live) = self.live() else { return };
        let stop = live.stop.clone();
        // Over SSH the request is a round trip to the host: off the window's thread.
        cx.background_spawn(async move { stop.stop_background(&task) }).detach();
    }

    /// What the open session's turn runs in the background, above the composer, each with
    /// how long it has run and a button that stops it.
    /// The bar over the composer while the harness cannot reach its model and tries again:
    /// without it a turn that waits looks frozen.
    fn render_retry(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let live = self.live().filter(|live| !live.finished)?;
        let Some((retry, since)) = live.retry.as_ref() else {
            // Not a word for a while: the harness may think, run a long command, or hang.
            if live.running_quietly_soon() {
                self.repaint_after(std::time::Duration::from_secs(1), cx);
            }
            let quiet = live.quiet_for()?;
            let text = t("live.quiet").replace("{harness}", live.spec.harness.label()).replace("{t}", &super::lasted(quiet));
            return Some(bar(theme.text_muted, text, theme));
        };
        // The countdown moves.
        self.repaint_after(std::time::Duration::from_secs(1), cx);
        let left = retry.delay_ms.saturating_sub(since.elapsed().as_millis() as u64).div_ceil(1000);
        // Nothing answered at all: the network, a proxy, the API's address.
        let why = match retry.status {
            Some(status) => format!("{} {status}", retry.error.replace('_', " ")),
            None if retry.error == "unknown" => t("live.no_connection").to_owned(),
            None => retry.error.replace('_', " "),
        };
        let attempt = if retry.max_retries > 0 { format!("{}/{}", retry.attempt, retry.max_retries) } else { retry.attempt.to_string() };
        // Codex does not say how long it waits.
        let when = if retry.delay_ms == 0 {
            String::new()
        } else if left > 0 {
            t("live.retry_in").replace("{s}", &left.to_string())
        } else {
            t("live.retry_now").to_owned()
        };
        let text = t("live.retrying").replace("{why}", &why).replace("{attempt}", &attempt).replace("{when}", &when);
        Some(bar(theme.warning_mark, text.trim_end().to_owned(), theme))
    }

    /// What the turn runs in the background, over the composer. Folded, it is one line of
    /// the same height however many commands and agents come and go: a list that grew and
    /// shrank with them moved the whole conversation up and down while it followed its end.
    fn render_background(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let live = self.live().filter(|live| !live.finished && !live.background.is_empty())?;
        // The times move: repaint every few seconds.
        self.repaint_after(std::time::Duration::from_secs(5), cx);
        let count = live.background.len();
        let open = self.background_open && count > 1;
        let label_of = |task: &live::BackgroundTask| if task.description.is_empty() { task.id.clone() } else { task.description.clone() };
        let age_of = |since: &std::time::Instant| {
            let minutes = since.elapsed().as_secs() / 60;
            if minutes == 0 { format!("{}s", since.elapsed().as_secs()) } else { format!("{minutes} min") }
        };
        let row = |id: ElementId| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(30.))
                .px(px(10.))
                .rounded(px(8.))
                .bg(theme.island_bg)
                .border_1()
                .border_color(theme.border)
                .text_size(px(12.5))
                .child(div().flex_none().size(px(6.)).rounded_full().bg(theme.accent))
        };
        let stop = |at: usize, id: String, cx: &mut Context<Self>| {
            div()
                .id(("background-stop", at))
                .flex_none()
                .px(px(6.))
                .rounded(px(5.))
                .text_color(theme.text_muted)
                .hover(|style| style.bg(theme.hover).text_color(theme.error))
                .child("×")
                .tooltip(|_, cx| tooltip(t("live.background_stop"), None, cx))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.stop_background(id.clone(), cx)))
        };
        let toggle = |this: &mut Self, cx: &mut Context<Self>| {
            this.background_open = !this.background_open;
            cx.notify();
        };
        let element = if count == 1 {
            let (task, since) = &live.background[0];
            row("background-one".into())
                .child(div().flex_1().min_w_0().truncate().child(label_of(task)))
                .child(div().flex_none().font_family(super::MONO).text_size(px(11.5)).text_color(theme.text_muted).child(age_of(since)))
                .child(stop(0, task.id.clone(), cx))
                .into_any_element()
        } else if !open {
            let names: Vec<String> = live.background.iter().map(|(task, _)| label_of(task)).collect();
            row("background-folded".into())
                .cursor_pointer()
                .hover(|style| style.bg(theme.hover))
                .child(div().flex_none().text_color(theme.text_muted).child(t("live.background").replace("{n}", &count.to_string())))
                .child(div().flex_1().min_w_0().truncate().child(names.join(" · ")))
                .child(div().flex_none().text_color(theme.text_muted).child("▾"))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| toggle(this, cx)))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .id("background-fold")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(theme.text_muted)
                        .hover(|style| style.text_color(theme.text))
                        .child(t("live.background").replace("{n}", &count.to_string()))
                        .child("▴")
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| toggle(this, cx))),
                )
                .children(live.background.iter().enumerate().map(|(at, (task, since))| {
                    row(("background", at).into())
                        .child(div().flex_1().min_w_0().truncate().child(label_of(task)))
                        .child(div().flex_none().font_family(super::MONO).text_size(px(11.5)).text_color(theme.text_muted).child(age_of(since)))
                        .child(stop(at, task.id.clone(), cx))
                }))
                .into_any_element()
        };
        Some(div().mb(px(8.)).child(element).into_any_element())
    }

    /// A prompt sent while the open session's turn runs: it waits for the end of the turn,
    /// with the files attached to it.
    fn queue_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        if prompt.is_empty() && self.attachments.is_empty() {
            return;
        }
        let attached = std::mem::take(&mut self.attachments);
        self.runs[ix].queued.push(super::Queued { text: prompt, attached });
        self.composer = TextField::from_text("");
        self.completion = None;
        cx.notify();
    }

    /// Takes a waiting prompt back into the composer, its files too.
    fn unqueue(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        let queued = &mut self.runs[ix].queued;
        if at >= queued.len() {
            return;
        }
        let super::Queued { text: prompt, attached } = queued.remove(at);
        let text = if self.composer.text.trim().is_empty() { prompt } else { format!("{prompt}\n\n{}", self.composer.text) };
        self.composer = TextField::from_text(&text);
        self.attachments.splice(0..0, attached);
        self.prompt_history.edited();
        cx.notify();
    }

    /// The prompts waiting for the end of the open session's turn, above the composer.
    fn render_queued(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let live = self.live().filter(|live| !live.finished && !live.queued.is_empty())?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .mb(px(8.))
                .child(div().text_size(px(11.5)).text_color(theme.text_muted).child(t("live.queued")))
                .children(live.queued.iter().enumerate().map(|(at, queued)| {
                    let files = queued.attached.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
                    div()
                        .id(("queued", at))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(8.))
                        .bg(theme.island_bg)
                        .border_1()
                        .border_color(theme.border)
                        .text_size(px(12.5))
                        .child(div().flex_1().min_w_0().truncate().child(queued.text.lines().next().unwrap_or("").to_owned()))
                        .when(!files.is_empty(), |this| {
                            this.child(div().flex_none().max_w(px(220.)).truncate().text_size(px(11.5)).text_color(theme.text_muted).child(files))
                        })
                        .child(
                            div()
                                .id(("unqueue", at))
                                .flex_none()
                                .px(px(6.))
                                .rounded(px(5.))
                                .text_color(theme.text_muted)
                                .hover(|style| style.bg(theme.hover).text_color(theme.text))
                                .child("×")
                                .tooltip(|_, cx| tooltip(t("live.unqueue"), None, cx))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.unqueue(at, cx))),
                        )
                }))
                .into_any_element(),
        )
    }

    /// The next turn of a session whose turn just ended, with the prompts sent meanwhile and
    /// their files.
    fn send_queued(&mut self, spec: TurnSpec, key: SessionKey, queued: Vec<super::Queued>, base: Option<usize>, cx: &mut Context<Self>) {
        let kept = |kind: &str| self.lib().setting(&choice_setting(kind, &key));
        let mut spec = queued_spec(spec, kept("model"), kept("effort"), self.permission);
        spec.session = Some(key.id.clone());
        let (texts, attached) = join_queued(queued);
        spec.prompt = texts;
        spec.attachments = Vec::new();
        if spec.ssh.is_none() {
            spec.ide = self.ide_of(&spec.cwd);
        }
        self.start_with_files(key, spec, attached, false, base, cx);
    }

    /// Starts a turn of the session `key`. `from_composer` empties the composer it was typed
    /// in; `base` is how many items of the history the turn follows, when it is not what
    /// the open view shows.
    fn start_turn_from(&mut self, key: SessionKey, spec: TurnSpec, attached: Vec<composer::Attached>, from_composer: bool, base: Option<usize>, cx: &mut Context<Self>) {
        // The upload of the attachments may end after the user went to another session, or
        // to a draft of another folder (drafts share their key).
        let slot = draft_slot(&key, Some(&spec.cwd));
        let here = self.open.as_ref().is_some_and(|open| parked(&open.summary) == slot);
        // After "Stop and quit" nothing starts: not a turn sent before it whose files were
        // still going up, nor the next message of a queue.
        if self.quitting() {
            if here {
                self.attachments.splice(0..0, attached);
            }
            return;
        }
        let choice = (spec.model.clone(), spec.effort.clone());
        let template = spec.clone();
        // What the composer held: a turn that starts after a wait clears only this, not what
        // was typed meanwhile (nor the draft `/compact` put back around a send).
        let sent = spec.prompt.clone();
        let started_ms = now_ms();
        let turn = match live::start(spec) {
            Ok(turn) => turn,
            Err(error) => {
                let queued = !from_composer && !self.keep.compacting.contains(&key);
                self.keep.start_failed(&key);
                self.restore_unsent(&slot, queued, &sent, attached);
                self.status = Some(format!("{}: {error}", t("error")));
                cx.notify();
                return;
            }
        };
        let id = self.next_run;
        self.next_run += 1;
        // Unknown when the turn began in a session the user had left.
        let mut base_items = usize::MAX;
        if here {
            if from_composer {
                if composer_holds(&self.composer.text, &sent) {
                    self.composer = TextField::from_text("");
                    self.completion = None;
                }
                // The prompt went out: the session has no draft waiting.
                self.composer_drafts.forget(&slot);
            }
            if let Some(open) = &mut self.open {
                open.run = Some(id);
                base_items = base.unwrap_or(open.items.len());
                // A sent message shows its answer: the view goes to the end and follows it.
                open.list.scroll_to_end();
            }
        } else if from_composer && self.composer_drafts.get(&slot).is_some_and(|draft| composer_holds(draft, &sent)) {
            self.composer_drafts.forget(&slot);
        }
        if !key.id.is_empty() {
            self.keep_choice(&key, choice.0.as_deref(), choice.1.as_deref());
        }
        let (stop, mut events) = turn.into_parts();
        self.runs.push(LiveRun {
            id,
            key,
            base_items,
            model: choice.0,
            effort: choice.1,
            spec: template,
            queued: Vec::new(),
            stop,
            items: Arc::new(Vec::new()),
            turn: None,
            started: std::time::Instant::now(),
            started_ms,
            asks: Vec::new(),
            resting: false,
            background: Vec::new(),
            said: Vec::new(),
            saying: false,
            stopping: Vec::new(),
            picks: Default::default(),
            texts: Default::default(),
            typing: None,
            answer_focus: cx.focus_handle(),
            finished: false,
            stopped: false,
            history_waits: 0,
            error: None,
            stderr: String::new(),
            retry: None,
            heard_at: std::time::Instant::now(),
        });
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let keep = this.update(cx, |this, cx| this.on_live_event(id, event, cx)).is_ok();
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Stops one command or agent of the running turn; the turn goes on.
    fn stop_command(&mut self, call: String, command: Option<String>, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        let live = &mut self.runs[ix];
        let run = live.id;
        if live.finished || live.stopping.contains(&call) {
            return;
        }
        live.stopping.push(call.clone());
        let stop = live.stop.clone();
        let target = call.clone();
        // A list of processes or a round trip to the host: off the window thread.
        let task = cx.background_spawn(async move { stop.stop_command(&target, command.as_deref()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                // A stopped command stays "stopping" until its result comes: a second click
                // would find nothing to stop.
                if let Err(error) = result {
                    if let Some(live) = this.runs.iter_mut().find(|live| live.id == run) {
                        live.stopping.retain(|id| *id != call);
                    }
                    this.status = Some(format!("{}: {error}", t("live.stop_command_failed")));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Answers the question of the harness about `tool_call_id` with an option it offered.
    fn answer_permission(&mut self, tool_call_id: &str, option: String, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        self.answer_permission_of(ix, tool_call_id, option, cx);
    }

    /// Answers a question about an action of the turn at `ix` of the runs.
    pub(super) fn answer_permission_of(&mut self, ix: usize, tool_call_id: &str, option: String, cx: &mut Context<Self>) {
        let Some(live) = self.runs.get_mut(ix) else { return };
        if let Some(at) = live.asks.iter().position(|ask| ask.tool_call_id == tool_call_id) {
            let ask = live.asks.remove(at);
            let _ = ask.reply.send(Some(option));
        }
        live.picks.remove(tool_call_id);
        live.texts.remove(tool_call_id);
        if live.typing.as_ref().is_some_and(|(call, _)| call == tool_call_id) {
            live.typing = None;
        }
        cx.notify();
    }

    /// Picks or unpicks a choice of a question with several answers.
    fn toggle_pick(&mut self, tool_call_id: &str, question: usize, choice: usize, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        let live = &mut self.runs[ix];
        let Some(ask) = live.asks.iter().find(|ask| ask.tool_call_id == tool_call_id) else { return };
        let Some(multi) = ask.questions.get(question).map(|q| q.multi) else { return };
        let count = ask.questions.len();
        let picks = live.picks.entry(tool_call_id.to_owned()).or_insert_with(|| vec![Vec::new(); count]);
        let picked = &mut picks[question];
        if let Some(at) = picked.iter().position(|&n| n == choice) {
            picked.remove(at);
        } else if multi {
            picked.push(choice);
            picked.sort_unstable();
        } else {
            *picked = vec![choice];
            // One answer: a choice takes the place of a text of the user's own.
            if let Some(field) = live.texts.get_mut(tool_call_id).and_then(|texts| texts.get_mut(question)) {
                *field = TextField::from_text("");
            }
        }
        cx.notify();
    }

    /// The answers given so far to a question of the harness, one per question (one for a
    /// question shown with buttons).
    fn answers_of(live: &LiveRun, ask: &live::PermissionAsk) -> Vec<live::Answer> {
        let picks = live.picks.get(&ask.tool_call_id);
        let texts = live.texts.get(&ask.tool_call_id);
        (0..ask.questions.len().max(1))
            .map(|q| live::Answer {
                picked: picks.and_then(|picks| picks.get(q)).cloned().unwrap_or_default(),
                text: texts.and_then(|texts| texts.get(q)).map(|field| field.text.clone()).unwrap_or_default(),
            })
            .collect()
    }

    /// Sends the answers once every question has one.
    fn send_answers(&mut self, tool_call_id: &str, cx: &mut Context<Self>) {
        let Some(live) = self.live() else { return };
        let Some(ask) = live.asks.iter().find(|ask| ask.tool_call_id == tool_call_id) else { return };
        let answers = Self::answers_of(live, ask);
        if answers.iter().any(live::Answer::is_empty) {
            return;
        }
        self.answer_permission(tool_call_id, live::PermissionAsk::answers(&answers), cx);
    }

    /// Puts the caret into the own answer to a question.
    fn start_typing(&mut self, tool_call_id: &str, question: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        let live = &mut self.runs[ix];
        let Some(ask) = live.asks.iter().find(|ask| ask.tool_call_id == tool_call_id) else { return };
        let count = ask.questions.len().max(1);
        let texts = live.texts.entry(tool_call_id.to_owned()).or_insert_with(|| vec![TextField::from_text(""); count]);
        if question >= texts.len() {
            return;
        }
        live.typing = Some((tool_call_id.to_owned(), question));
        live.answer_focus.focus(window, cx);
        cx.notify();
    }

    /// Keys of the own answer being typed: Enter sends the answers when every question
    /// has one, Escape leaves the field.
    fn answer_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.live_ix() else { return };
        let live = &mut self.runs[ix];
        let Some((call, question)) = live.typing.clone() else { return };
        match event.keystroke.key.as_str() {
            "enter" => {
                cx.stop_propagation();
                self.send_answers(&call, cx);
                return;
            }
            "escape" => {
                live.typing = None;
                self.focus.focus(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            _ => {}
        }
        let Some(field) = live.texts.get_mut(&call).and_then(|texts| texts.get_mut(question)) else { return };
        if !field.key_with_clipboard(event, false, cx) {
            return;
        }
        // One answer: a text of the user's own takes the place of a choice.
        let single = live.asks.iter().find(|ask| ask.tool_call_id == call).and_then(|ask| ask.questions.get(question)).is_some_and(|q| !q.multi);
        if single
            && !field.text.trim().is_empty()
            && let Some(picked) = live.picks.get_mut(&call).and_then(|picks| picks.get_mut(question))
        {
            picked.clear();
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The field for an answer of the user's own to question `q` of `ask`.
    fn own_answer_field(&self, ask: &live::PermissionAsk, ix: usize, q: usize, window: &Window, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(live) = self.live() else { return div().into_any_element() };
        let active = live.typing.as_ref().is_some_and(|(call, at)| *call == ask.tool_call_id && *at == q);
        let focused = active && live.answer_focus.is_focused(window);
        let field = live.texts.get(&ask.tool_call_id).and_then(|texts| texts.get(q));
        let text = field.map(|field| field.text.as_str()).unwrap_or("");
        let call = ask.tool_call_id.clone();
        div()
            .id(("ask-own", ix * 64 + q))
            .when(active, |this| this.track_focus(&live.answer_focus).on_key_down(cx.listener(Self::answer_key)))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.start_typing(&call, q, window, cx)))
            .flex()
            .items_center()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .text_size(px(12.))
            .bg(theme.editor_bg)
            .border_1()
            .border_color(if focused { theme.accent } else { theme.border })
            .child(match field {
                Some(field) if focused || !text.is_empty() => div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .children(text_field_children(field, theme.text, theme.text, super::text_selection(theme), theme.caret, 14., focused))
                    .into_any_element(),
                _ => div().text_color(theme.text_muted).child(t("ask.own")).into_any_element(),
            })
            .into_any_element()
    }

    /// The questions of the running turn, above the composer: what the harness wants to
    /// do and the answers it offers.
    fn render_asks(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Only above the session the turn runs in, like its items.
        let live = self.live()?;
        if live.asks.is_empty() {
            return None;
        }
        let harness = self.open.as_ref().map(|open| open.summary.key.harness.label()).unwrap_or("");
        Some(IntoElement::into_any_element(div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .mb(px(8.))
                .children(live.asks.iter().enumerate().map(|(ix, ask)| {
                    let what = match ask.kind.as_str() {
                        "execute" => t("ask.execute"),
                        "edit" | "delete" | "move" => t("ask.edit"),
                        "fetch" => t("ask.fetch"),
                        "question" => t("ask.question"),
                        _ => t("ask.other"),
                    };
                    // A question of the harness: its choices are the answers, in plain text.
                    let question = ask.kind == "question";
                    // Several questions or several answers: picked here, sent at once.
                    let form = !ask.questions.is_empty();
                    let picks = live.picks.get(&ask.tool_call_id);
                    let complete = Self::answers_of(live, ask).iter().all(|answer| !answer.is_empty());
                    let questions = ask.questions.iter().enumerate().map(|(q, item)| {
                        let picked = picks.and_then(|picks| picks.get(q));
                        let chips = item.choices.iter().enumerate().map(|(n, label)| {
                            let on = picked.is_some_and(|picked| picked.contains(&n));
                            let call = ask.tool_call_id.clone();
                            div()
                                .id(("ask-choice", ix * 4096 + q * 64 + n))
                                .flex()
                                .items_center()
                                .h(px(24.))
                                .px(px(10.))
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .border_1()
                                .when(on, |this| this.bg(theme.accent.opacity(0.18)).border_color(theme.accent).text_color(theme.text))
                                .when(!on, |this| this.border_color(theme.border).text_color(theme.text_secondary).hover(|s| s.bg(theme.hover)))
                                .child(if item.multi { format!("{} {label}", if on { "☑" } else { "☐" }) } else { label.clone() })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_pick(&call, q, n, cx)))
                        });
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .p(px(8.))
                            .rounded(px(6.))
                            .bg(theme.main_bg)
                            .child(
                                div()
                                    .flex()
                                    .gap(px(6.))
                                    .items_baseline()
                                    .when(!item.header.is_empty(), |this| {
                                        this.child(div().text_size(px(11.)).text_color(theme.text_secondary).child(item.header.clone()))
                                    })
                                    .child(div().text_size(px(13.)).child(item.text.clone())),
                            )
                            .when(!item.choices.is_empty(), |this| this.child(div().flex().flex_wrap().gap(px(6.)).children(chips)))
                            .child(self.own_answer_field(ask, ix, q, window, theme, cx))
                    });
                    let questions: Vec<AnyElement> = questions.map(IntoElement::into_any_element).collect();
                    // A question with buttons: an answer of the user's own goes under them.
                    let own = (question && !form).then(|| self.own_answer_field(ask, ix, 0, window, theme, cx));
                    let send_call = ask.tool_call_id.clone();
                    let send = (form || (question && complete)).then(|| {
                        div()
                            .id(("ask-send", ix))
                            .flex()
                            .items_center()
                            .h(px(26.))
                            .px(px(11.))
                            .rounded(px(6.))
                            .text_size(px(12.))
                            .when(complete, |this| this.bg(theme.accent).text_color(theme.over_accent))
                            .when(!complete, |this| this.border_1().border_color(theme.border).text_color(theme.text_secondary))
                            .child(if form { t("ask.send") } else { t("ask.send_one") })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.send_answers(&send_call, cx)))
                    });
                    let buttons = ask.options.iter().enumerate().map(|(n, (id, kind, name))| {
                        let label = option_label(kind, name, question);
                        let primary = kind == "allow_once";
                        let reject = kind.starts_with("reject");
                        let (call, option) = (ask.tool_call_id.clone(), id.clone());
                        div()
                            .id(("ask-option", ix * 16 + n))
                            .flex()
                            .items_center()
                            .h(px(26.))
                            .px(px(11.))
                            .rounded(px(6.))
                            .text_size(px(12.))
                            .when(primary, |this| this.bg(theme.accent).text_color(theme.over_accent))
                            .when(!primary, |this| {
                                this.border_1()
                                    .border_color(theme.border)
                                    .text_color(if reject { theme.error } else { theme.text_secondary })
                                    .hover(|s| s.bg(theme.hover))
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.answer_permission(&call, option.clone(), cx)))
                    });
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .p(px(12.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(theme.warning_mark)
                        .bg(theme.island_bg)
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text_secondary)
                                .child(format!("{harness} · {what}")),
                        )
                        .when(!form, |this| {
                            this.child(
                                div()
                                    .p(px(8.))
                                    .rounded(px(6.))
                                    .bg(theme.main_bg)
                                    .when(!question, |this| this.font_family(super::MONO))
                                    .text_size(if question { px(13.) } else { px(12.) })
                                    .child(ask.title.clone()),
                            )
                        })
                        .children(questions)
                        .children(own)
                        .child(div().flex().flex_wrap().gap(px(6.)).children(send).children(buttons))
                }))))
    }

    pub(super) fn stop_live(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.live_ix()
            && !self.runs[ix].finished
        {
            let live = &mut self.runs[ix];
            live.asks.clear();
            // The process dies with an error of its own: the turn is stopped all the same.
            live.stopped = true;
            let stop = live.stop.clone();
            // Over SSH the stop is a round trip to the host: off the window thread.
            cx.background_spawn(async move { stop.stop() }).detach();
            self.status = Some(t("live.stopping").to_owned());
            cx.notify();
        }
    }

    fn on_live_event(&mut self, run: u64, event: LiveEvent, cx: &mut Context<Self>) {
        let Some(ix) = self.runs.iter().position(|live| live.id == run) else { return };
        // Whether the conversation on screen is this run's session.
        let shown = self.live_ix() == Some(ix);
        let live = &mut self.runs[ix];
        live.heard_at = std::time::Instant::now();
        match event {
            LiveEvent::Session(id) => {
                let new = live.key.id.is_empty() || live.key.id != id;
                live.key.id = id.clone();
                // A new session on a host shows in the tree once its host is read again, and
                // hosts are read seldom: read this one now, when its file has its first lines.
                if new && !live.key.env.is_local() {
                    let (env, harness) = (live.key.env.clone(), live.key.harness.clone());
                    self.scan_soon(env, harness, cx);
                }
                let live = &mut self.runs[ix];
                let (key, model, effort) = (live.key.clone(), live.model.clone(), live.effort.clone());
                if let Some(open) = &mut self.open
                    && open.run == Some(run)
                    && open.summary.key.id.is_empty()
                {
                    let draft = open.summary.key.clone();
                    open.summary.key.id = id;
                    let named = open.summary.key.clone();
                    self.selected = Some(named.clone());
                    self.rename_terminal_owner(&draft, &named, cx);
                }
                self.keep_choice(&key, model.as_deref(), effort.as_deref());
            }
            LiveEvent::Update(turn) => {
                let items = Arc::new(display::items(&turn));
                let old = live.items.len();
                let new = items.len();
                live.items = items;
                live.turn = Some(turn);
                // The list follows the end by itself while the reader is there, and stays
                // where they read otherwise.
                if shown && let Some(open) = &self.open {
                    let base = open.items.len();
                    let (range, count) = super::changed_tail(old, new);
                    super::splice_in_place(&open.list, base + range.start..base + range.end, count);
                }
            }
            LiveEvent::Stderr(text) => live.stderr = text,
            LiveEvent::Retrying(retry) => live.retry = retry.map(|retry| (retry, std::time::Instant::now())),
            LiveEvent::Resting(now) => live.resting = now,
            LiveEvent::Call(_) => {}
            LiveEvent::Background(tasks) => {
                let known = std::mem::take(&mut live.background);
                live.background = tasks
                    .into_iter()
                    .map(|task| {
                        let since = known.iter().find(|(old, _)| old.id == task.id).map_or_else(std::time::Instant::now, |(_, since)| *since);
                        (task, since)
                    })
                    .collect();
            }
            LiveEvent::Heard => {
                if !live.said.is_empty() {
                    live.said.remove(0);
                }
            }
            LiveEvent::Permission(ask) => {
                live.asks.push(ask);
                let key = live.key.clone();
                // The turn waits for the user: call them back if they went elsewhere.
                self.call_attention(Some(key), super::Call::Asks);
            }
            LiveEvent::Finished { ok, error } => {
                let stopped = live.stopped;
                live.finished = true;
                self.harness_notice = None;
                live.retry = None;
                // Questions left open are cancelled with their senders.
                live.asks.clear();
                live.error = finished_error(ok, stopped, error, &live.stderr);
                let seconds = live.started.elapsed().as_secs_f32();
                let key = live.key.clone();
                // A turn that left a failed one out has done it: the ones after go on as usual.
                let dropped = ok && live.spec.drop_turn.take().is_some();
                let forget = dropped.then(|| key.clone());
                // A compaction before the cache goes, planned from this turn; one the window
                // ran by itself calls nobody back.
                let plan = ok.then(|| (key.clone(), live.spec.clone(), live.turn.clone()));
                let auto = self.keep.compacting.remove(&key);
                let mut queued = std::mem::take(&mut live.said);
                queued.append(&mut live.queued);
                let follow = queue_goes_on(ok, stopped, !queued.is_empty(), !key.id.is_empty()).then(|| live.spec.clone());
                // The turn after follows the history and this turn's items.
                let base = self.open.as_ref().filter(|_| shown).map(|open| open.items.len() + self.runs[ix].items.len());
                if follow.is_none() && !queued.is_empty() {
                    let (text, attached) = join_queued(std::mem::take(&mut queued));
                    if shown {
                        let typed = self.composer.text.trim();
                        let text = if typed.is_empty() { text } else { format!("{text}\n\n{typed}") };
                        self.composer = TextField::from_text(&text);
                        self.attachments.splice(0..0, attached);
                    } else {
                        let slot = draft_slot(&key, Some(&self.runs[ix].spec.cwd));
                        let typed = self.composer_drafts.take(&slot).unwrap_or_default();
                        let text = if typed.trim().is_empty() { text } else { format!("{text}\n\n{typed}") };
                        self.composer_drafts.keep(slot.clone(), &text);
                        if !attached.is_empty() {
                            self.draft_attachments.entry(slot).or_default().splice(0..0, attached);
                        }
                    }
                }
                let live = &mut self.runs[ix];
                if shown {
                    self.status = Some(if stopped {
                        t("live.stopped").to_owned()
                    } else {
                        match &live.error {
                            None => format!("{} · {seconds:.1}s", t("live.done")),
                            Some(error) => format!("{}: {}", t("error"), model::shorten(error, 300)),
                        }
                    });
                    // The harness wrote the turn into its own history: read it back from
                    // there, and open the session once the scan has it.
                    if !key.id.is_empty() {
                        self.pending_open = Some(key.clone());
                    }
                    // A session of a host the tree has not got yet: its host is read now.
                    if !key.id.is_empty() && !key.env.is_local() && !self.summaries.iter().any(|s| s.key == key) {
                        self.scan_soon(key.env.clone(), key.harness.clone(), cx);
                    }
                } else {
                    // Its session is read anew when it is opened.
                    self.runs.remove(ix);
                }
                if let Some(spec) = follow {
                    // The session goes on with what was sent meanwhile: nobody to call yet.
                    self.send_queued(spec, key, queued, base, cx);
                } else if auto {
                    if ok {
                        let title = self.summaries.iter().find(|s| s.key == key).map_or_else(|| key.id.clone(), |s| session_title(s));
                        self.status = Some(t("autocompact.done").replace("{title}", &title));
                    }
                } else {
                    // A turn of the window ended: call the user back if they went elsewhere.
                    // One the user stopped needs no call: they are the ones who stopped it.
                    if !stopped {
                        let key = (!key.id.is_empty()).then_some(key);
                        if let Some(key) = &key {
                            super::mark_unread(&mut self.unread, key, self.open.as_ref().map(|open| &open.summary.key));
                        }
                        self.call_attention(key, if ok { super::Call::Done } else { super::Call::Failed });
                    }
                }
                if let Some((key, spec, turn)) = plan {
                    self.plan_auto_compact(&key, &spec, turn.as_ref(), cx);
                }
                if self.right_tab == super::files_view::RightTab::Changes {
                    self.refresh_changes(cx);
                }
                // The turn may have written files: the Files tab reads its folders again.
                if shown {
                    self.files_changed();
                }
                if let Some(key) = forget {
                    self.forget_drop(&key);
                }
                // The turn used some of the plan.
                self.look_at_plan(true, cx);
                self.rescan(cx);
            }
        }
        cx.notify();
    }

    fn composer_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && self.viewer.take().is_some() {
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if self.completion_key(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        let stroke = &event.keystroke;
        // Tab in an empty composer takes the reply the last answer invites; while the input
        // service has a reading open, Tab is its own.
        let bare = !stroke.modifiers.shift && !stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.platform;
        if stroke.key == "tab" && bare && self.composer.text.is_empty() && !self.composer.composing()
            && let Some(reply) = self.quick_replies().into_iter().next()
        {
            self.composer = TextField::from_text(reply.text);
            self.composer_typed(cx);
            cx.stop_propagation();
            return;
        }
        // While the input service has a reading open, Enter picks a candidate and Escape
        // drops the reading: neither belongs to the message or to the run.
        let composing = self.composer.composing();
        if stroke.key == "enter" && !stroke.modifiers.shift && !stroke.modifiers.alt && !composing {
            if let Some(command) = composer::Command::parse(&self.composer.text) {
                self.composer = TextField::from_text("");
                self.completion = None;
                self.run_command(command, window, cx);
            } else {
                self.send(cx);
            }
            cx.stop_propagation();
            return;
        }
        let primary = stroke.modifiers.control || stroke.modifiers.platform;
        let paste = (primary && stroke.key == "v") || (stroke.modifiers.shift && stroke.key == "insert");
        if paste && !stroke.modifiers.alt && self.paste_attachments(cx) {
            cx.stop_propagation();
            return;
        }
        if stroke.key == "escape" && self.live_running() && !composing {
            self.stop_live(cx);
            cx.stop_propagation();
            return;
        }
        // Up and Down walk the prompts sent before while the composer is empty or already
        // shows one of them. A composer holding the user's own text keeps them for moving
        // the caret by its lines below.
        if self.completion.is_none() && !primary && !stroke.modifiers.alt && !composing {
            let next = match stroke.key.as_str() {
                "up" if self.prompt_history.browsing() => self.prompt_history.up(&self.composer.text),
                "up" if self.composer.text.is_empty() => self.prompt_history.up(""),
                "down" if self.prompt_history.browsing() => self.prompt_history.down(),
                _ => None,
            };
            if let Some(text) = next {
                self.composer = TextField::from_text(text);
                self.composer_scroll.scroll_to_bottom();
                self.completion = None;
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        // Up and Down go by the lines the text is drawn in: a long line wraps into several,
        // and the caret goes to the one below, not to the next line break.
        let step = match stroke.key.as_str() {
            "up" => Some(-1),
            "down" => Some(1),
            _ => None,
        };
        if let Some(step) = step
            && !primary
            && !stroke.modifiers.alt
            && !composing
            && let Some(layout) = self.composer_layout.borrow().clone()
            && self.composer.vertical_on_screen(&layout, step, stroke.modifiers.shift)
        {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // The printable keys are left to the system's input service, which sends them as
        // text to `TextFieldView::text_field` below; see `ui_kit::text_input`.
        if self.composer.key_as_text_input(event, true, cx) {
            self.composer_typed(cx);
            cx.stop_propagation();
        }
    }

    /// Catches up with a change of the composer, whichever way it came in.
    fn composer_typed(&mut self, cx: &mut Context<Self>) {
        // What the user types, pastes or deletes is theirs, not an older prompt.
        self.prompt_history.edited();
        // Typing at the end of a text taller than the field keeps the end in view.
        if self.composer.caret() == self.composer.text.len() {
            self.composer_scroll.scroll_to_bottom();
        }
        self.update_completion(cx);
        cx.notify();
    }

    pub(super) fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        // An arrow by the harness's name when a newer version of it is out where it runs.
        let place = self.open.as_ref().map(|open| (open.summary.key.env.clone(), open.summary.key.harness.clone()));
        if let Some((env, HarnessKind::Claude)) = &place {
            self.want_tunnel(env, cx);
        }
        let update_mark = place.and_then(|(env, harness)| self.version_mark(&env, &harness, "composer-update".into(), false, false, cx));
        let Some(open) = &self.open else { return div().into_any_element() };
        let harness = open.summary.key.harness.clone();
        let focused = self.composer_focus.is_focused(window);
        let running = self.live_running();
        let supported = can_continue(&open.summary);
        let model_label = self.model_choice(&harness).map_or_else(|| t("model.default").to_owned(), |id| self.model_label(&harness, &id));
        let permission_label = t(&format!("permission.{}", self.permission.id()));
        let placeholder = match supported {
            true => t("composer.placeholder"),
            false if ide_only(&open.summary) => t("live.ide_only"),
            false => t("live.unsupported"),
        };
        // The replies the last answer invites, while nothing is typed: the first one shows
        // greyed in the field.
        let replies = if self.composer.text.is_empty() { self.quick_replies() } else { Vec::new() };
        let ghost = replies.first().map(|reply| reply.text.clone());
        let ghost_shown = ghost.clone().map(|ghost| {
            div()
                .absolute()
                .top_0()
                .left(px(2.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_color(theme.text_muted)
                .child(ghost)
                .child(
                    div()
                        .px(px(5.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(theme.border)
                        .text_size(px(10.5))
                        .child("Tab"),
                )
        });
        // Lines wrap to the width of the field, and a text taller than it scrolls.
        let field = div()
            .id("composer-text")
            .min_h(px(44.))
            .max_h(px(220.))
            .overflow_y_scroll()
            .track_scroll(&self.composer_scroll)
            .flex()
            .flex_col()
            .text_size(px(13.5))
            .relative()
            .when(self.composer.text.is_empty() && ghost.is_none(), |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .line_height(px(20.))
                        .text_color(theme.text_muted)
                        .child(placeholder),
                )
            })
            .children(ghost_shown)
            .when(!self.composer.text.is_empty() || focused, |this| {
                let (text, layout) = text_field_wrapped(&self.composer, theme.text, theme.text, super::text_selection(&theme), theme.caret, 20., focused);
                let move_layout = layout.clone();
                self.composer_layout.replace(Some(layout.clone()));
                // What lets Japanese, Chinese and Korean be typed here: the window learns
                // which field the system's input service writes into, and where its list of
                // candidates goes. It has to be handed over while painting, so this is a
                // canvas over the text.
                let input = text_input(&self.composer_focus, cx.entity(), Some(layout.clone()));
                // The mouse places the caret and selects: a click, Shift+click, a double
                // click for a word, a triple one for the line, and a drag.
                this.child(
                    div()
                        .id("composer-input")
                        .relative()
                        .cursor_text()
                        .child(text)
                        .child(input)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                let at = text_index_at(&layout, event.position);
                                let letter = text_letter_at(&layout, event.position);
                                let unit = match event.click_count {
                                    2 => SelectUnit::Word,
                                    count if count >= 3 => SelectUnit::Line,
                                    _ => SelectUnit::Letter,
                                };
                                let taken = unit_around(&this.composer.text, letter, unit);
                                match unit {
                                    SelectUnit::Letter if event.modifiers.shift => this.composer.select_to(at),
                                    SelectUnit::Letter => this.composer.set_caret(at),
                                    _ => this.composer.select_range(taken.start, taken.end),
                                }
                                this.composer_selecting = Some((unit, taken));
                                this.composer_focus.focus(window, cx);
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                            if let Some((unit, taken)) = this.composer_selecting.clone()
                                && event.pressed_button == Some(MouseButton::Left)
                            {
                                let at = text_index_at(&move_layout, event.position);
                                let before = (this.composer.selection(), this.composer.caret());
                                if unit == SelectUnit::Letter {
                                    this.composer.select_to(at);
                                } else {
                                    let here = unit_around(&this.composer.text, text_letter_at(&move_layout, event.position), unit);
                                    let (anchor, caret) = grow_selection((taken.start, taken.end), (here.start, here.end));
                                    this.composer.select_range(anchor, caret);
                                }
                                if (this.composer.selection(), this.composer.caret()) != before {
                                    cx.notify();
                                }
                            }
                        }))
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.composer_selecting = None))
                        .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.composer_selecting = None)),
                )
            });
        let elapsed = self
            .live()
            .filter(|live| !live.finished)
            .map(|live| format!("{:.0}s", live.started.elapsed().as_secs_f32()));
        if running {
            // Repaint once a second for the timer.
            self.repaint_after(std::time::Duration::from_secs(1), cx);
        }
        // While a turn runs, a typed prompt can wait for its end beside the Stop button; once
        // the harness has answered and waits for its background work, it goes in at once.
        let typed = !self.composer.text.trim().is_empty() || !self.attachments.is_empty();
        let say = self.can_say();
        let queue = (running && typed).then(|| {
            div()
                .id("send-next")
                .flex()
                .items_center()
                .h(px(30.))
                .px(px(12.))
                .rounded(px(8.))
                .border_1()
                .border_color(theme.accent)
                .text_color(theme.accent)
                .font_weight(FontWeight::MEDIUM)
                .hover(|style| style.bg(theme.hover))
                .when(say, |this| this.bg(theme.accent).text_color(theme.over_accent))
                .child(t(if say { "live.send" } else { "live.queue" }))
                .tooltip(move |_, cx| tooltip(t(if say { "live.say_tip" } else { "live.queue_tip" }), Some("Enter".into()), cx))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.send(cx)))
        });
        let action = if running {
            div()
                .id("stop")
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(30.))
                .px(px(14.))
                .rounded(px(8.))
                .bg(theme.error)
                .text_color(theme.over_accent)
                .font_weight(FontWeight::MEDIUM)
                .child(t("live.stop"))
                .children(elapsed)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.stop_live(cx)))
        } else {
            div()
                .id("send")
                .flex()
                .items_center()
                .h(px(30.))
                .px(px(14.))
                .rounded(px(8.))
                .bg(if supported { theme.accent } else { theme.text_disabled })
                .text_color(theme.over_accent)
                .font_weight(FontWeight::MEDIUM)
                .child(t("live.send"))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.send(cx)))
        };
        let model_button = self.menu_button(ComposerMenu::Model, model_label, cx);
        // Only a harness whose effort Bowyer can set shows the list.
        let effort_button = (!effort_presets(&harness).is_empty())
            .then(|| self.menu_button(ComposerMenu::Effort, effort_label(self.effort_choice(&harness).as_deref()), cx));
        // Pi asks no permissions: every action goes through, so there is nothing to choose.
        let permission_button = (harness != HarnessKind::Pi).then(|| self.menu_button(ComposerMenu::Permission, permission_label.to_owned(), cx));
        // The IDE Claude Code works with, when one has the session's folder open.
        let ide = open.summary.cwd.as_deref().and_then(|cwd| self.ide_of(cwd)).map(|ide| {
            let tip = t("ide.connected").replace("{ide}", &ide.name);
            div()
                .id("ide-chip")
                .flex()
                .items_center()
                .gap(px(4.))
                .h(px(24.))
                .px(px(8.))
                .rounded(px(6.))
                .text_size(px(12.))
                .text_color(theme.text_secondary)
                .child(div().size(px(6.)).rounded_full().bg(theme.success))
                .child(ide.name.clone())
                .tooltip(move |_, cx| tooltip(tip.clone(), None, cx))
        });
        let menu = self.render_composer_menu(&harness, cx);
        let completion = self.render_completion(&theme, cx);
        let attachments = self.render_attachments(&theme, cx);
        let asks = self.render_asks(&theme, window, cx);
        let queued = self.render_queued(&theme, cx);
        let background = self.render_background(&theme, cx);
        let branch = self.render_branch_bar(&theme, cx);
        let failed = self.render_failed_turn(&theme, cx);
        let retry = self.render_retry(&theme, cx);
        let replies = self.render_replies(&replies, &theme, cx);
        div()
            .id("composer-area")
            .flex_none()
            .p(px(12.))
            .border_t_1()
            .border_color(theme.border)
            .children(asks)
            .children(retry)
            .children(failed)
            .children(branch)
            .children(background)
            .children(queued)
            .children(replies)
            .child(
                div()
                    .id("composer")
                    .track_focus(&self.composer_focus)
                    .on_key_down(cx.listener(Self::composer_key))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.composer_focus.focus(window, cx);
                        cx.notify();
                    }))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(10.))
                    .rounded(px(12.))
                    .bg(theme.island_bg)
                    .border_1()
                    .border_color(if focused { theme.accent } else { theme.border })
                    .children(completion)
                    .children(attachments)
                    .child(field)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .id("attach")
                                            .size(px(24.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(6.))
                                            .text_size(px(16.))
                                            .text_color(theme.text_muted)
                                            .hover(|style| style.bg(theme.hover).text_color(theme.text))
                                            .child("+")
                                            .tooltip(|_, cx| tooltip(t("composer.attach"), None, cx))
                                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.pick_files(cx))),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .px(px(4.))
                                            .text_size(px(12.))
                                            .text_color(theme.text_secondary)
                                            .child(critter(&harness, harness_color(&harness), 12.))
                                            .child(harness.label().to_owned())
                                            .children(update_mark),
                                    )
                                    .child(model_button)
                                    .children(effort_button)
                                    .children(permission_button)
                                    .children(ide)
                                    .children(menu),
                            )
                            .child(div().flex().items_center().gap(px(6.)).children(queue).child(action)),
                    ),
            )
            .into_any_element()
    }

    /// Running and finished commands of the live turn, for the right pane.
    pub(super) fn render_live_tasks(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let live = self.live()?;
        let tasks = self.live_tasks();
        let running = !live.finished;
        // While the harness asks, the command it asks about has not started yet.
        let stops = running && live.asks.is_empty() && live.stop.stops_commands();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(10.))
                .border_1()
                .border_color(if running { theme.accent } else { theme.border })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(12.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(if running { t("live.running") } else { t("live.done") }))
                        .when(running, |this| {
                            this.child(
                                div()
                                    .id("stop-turn")
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(theme.error.opacity(0.15))
                                    .text_color(theme.error)
                                    .child(t("live.stop"))
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.stop_live(cx))),
                            )
                        }),
                )
                .children(tasks.iter().rev().take(20).enumerate().map(|(ix, task)| {
                    // A running command or agent stops alone; the turn goes on.
                    let stoppable = stops && task.status == TaskStatus::Running;
                    let stopping = live.stopping.contains(&task.id);
                    let (call, command) = (task.id.clone(), task.command.clone());
                    let stop = stoppable.then(|| {
                        div()
                            .id(("stop-command", ix))
                            .flex_none()
                            .px(px(6.))
                            .rounded(px(5.))
                            .text_size(px(11.))
                            .text_color(if stopping { theme.text_secondary } else { theme.error })
                            .when(!stopping, |this| this.hover(|s| s.bg(theme.error.opacity(0.12))))
                            .child(if stopping { t("live.stopping_command") } else { t("live.stop_command") })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                // Stopping must not open or close the command's detail too.
                                cx.stop_propagation();
                                this.stop_command(call.clone(), command.clone(), cx);
                            }))
                            .into_any_element()
                    });
                    if task.kind == model::ToolKind::Shell {
                        self.command_row(task, true, stop, &theme, cx)
                    } else {
                        super::task_row(task, false, &theme).children(stop).into_any_element()
                    }
                }))
                .when_some(live.error.clone(), |this, error| {
                    this.child(div().text_size(px(11.5)).text_color(theme.error).child(model::shorten(&error, 400)))
                })
                .into_any_element(),
        )
    }
}

/// What the button of an option of a question says: the harness's kinds in the window's
/// words, its own name otherwise.
pub(super) fn option_label(kind: &str, name: &str, question: bool) -> String {
    match kind {
        "allow_once" => t("ask.allow_once").to_owned(),
        "allow_always" => t("ask.allow_always").to_owned(),
        "reject_once" if question => t("ask.dismiss").to_owned(),
        "reject_once" => t("ask.reject_once").to_owned(),
        "reject_always" => t("ask.reject_always").to_owned(),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{composer_holds, draft_slot, finished_error, foreign_model, history_model, live_position, opens_model_list, parked, queue_goes_on, queued_spec, sets_default, with_restored_prompt};
    use live::{Permission, TurnSpec};
    use model::{EnvId, HarnessKind, SessionKey};

    fn key(id: &str) -> SessionKey {
        SessionKey { env: EnvId::local(), harness: HarnessKind::Claude, id: id.into() }
    }

    fn summary(id: &str, cwd: &str) -> model::SessionSummary {
        model::SessionSummary {
            key: key(id),
            title: String::new(),
            first_prompt: None,
            first_attachment: false,
            cwd: Some(cwd.into()),
            git_branch: None,
            model: None,
            created_ms: 0,
            updated_ms: 0,
            turn: None,
            parent: None,
            source: Default::default(),
        }
    }

    /// A full model id picked for one session leaves the default of new sessions alone.
    #[test]
    fn only_a_preset_becomes_the_default_model() {
        assert!(sets_default(&HarnessKind::Claude, None), "the harness default is a preset");
        let preset = super::model_presets(&HarnessKind::Claude).iter().flatten().next().copied().expect("a preset");
        assert!(sets_default(&HarnessKind::Claude, Some(preset)));
        assert!(!sets_default(&HarnessKind::Claude, Some("claude-sonnet-4-5-20250929")));
    }

    /// `/model` without a name opens the list of the harness's models where there is one:
    /// cycling its two presets would replace the model picked from that list.
    #[test]
    fn the_model_command_opens_the_list_of_a_harness_that_has_one() {
        for harness in [HarnessKind::OpenCode, HarnessKind::Codex, HarnessKind::Antigravity, HarnessKind::Pi] {
            assert!(opens_model_list(&harness), "{harness:?} lists its models");
        }
        for harness in [HarnessKind::Claude, HarnessKind::DeepSeek] {
            assert!(!opens_model_list(&harness), "{harness:?} cycles its presets");
        }
    }

    /// Drafts of one environment and harness share a key; what is typed in one, and its
    /// terminals, wait by its folder and never reach a draft of another folder.
    #[test]
    fn drafts_wait_by_their_folder() {
        assert_ne!(parked(&summary("", "/a")), parked(&summary("", "/b")));
        assert_eq!(parked(&summary("", "/a")), parked(&summary("", "/a")));
        assert_ne!(parked(&summary("", "/a")), key(""), "a draft left is not the open draft's key");
        assert_eq!(parked(&summary("s1", "/a")), key("s1"), "a session waits by its own key");
        // What a turn knows (its key and folder) finds the same place.
        assert_eq!(draft_slot(&key(""), Some("/a")), parked(&summary("", "/a")));
    }

    /// A turn that ended, still listed until the history is read again, does not hide the
    /// turn the queue started after it.
    #[test]
    fn the_running_turn_of_a_session_is_found_before_the_one_that_ended() {
        let (a, b) = (key("a"), key("b"));
        let runs = [(1, &a, true), (2, &b, false), (3, &a, false)];
        assert_eq!(live_position(runs.into_iter(), None, &a), Some(2));
        assert_eq!(live_position(runs.into_iter(), Some(1), &a), Some(0), "the one the view started");
        assert_eq!(live_position([(1, &a, true)].into_iter(), None, &a), Some(0));
        assert_eq!(live_position(runs.into_iter(), None, &key("c")), None);
    }

    /// The turn after the queue runs with what was picked while the last one ran.
    #[test]
    fn a_queued_turn_takes_the_picks_made_meanwhile() {
        let spec = TurnSpec {
            harness: HarnessKind::Claude,
            session: Some("a".into()),
            cwd: "/w".into(),
            prompt: "first".into(),
            model: Some("claude-opus-5-5".into()),
            effort: Some("high".into()),
            permission: Permission::Settings,
            ssh: None,
            attachments: Vec::new(),
            ide: None,
            drop_turn: None,
            fork_at: None,
            mcp_config: None,
            chrome: false,
            ping: false,
        };
        let next = queued_spec(spec.clone(), Some("claude-haiku-5-5".into()), Some(String::new()), Permission::Bypass);
        assert_eq!(next.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(next.effort, None, "the harness default was picked");
        assert_eq!(next.permission, Permission::Bypass);
        let same = queued_spec(spec, None, None, Permission::Settings);
        assert_eq!((same.model.as_deref(), same.effort.as_deref()), (Some("claude-opus-5-5"), Some("high")));
    }

    /// A prompt typed while a branched turn ran goes on in the session the branch became:
    /// the line it was forked at belongs to the session before, and resuming there forks
    /// again from a session that has no such line, so the prompt would fail.
    #[test]
    fn a_queued_prompt_after_a_branch_goes_on_in_the_new_session() {
        let spec = TurnSpec {
            harness: HarnessKind::Claude,
            session: Some("branch-session".into()),
            cwd: "/w".into(),
            prompt: "first".into(),
            model: None,
            effort: None,
            permission: Permission::Settings,
            ssh: None,
            attachments: Vec::new(),
            ide: None,
            drop_turn: None,
            fork_at: Some("line-of-the-session-before".into()),
            mcp_config: None,
            chrome: false,
            ping: false,
        };
        let next = queued_spec(spec, None, None, Permission::Settings);
        assert_eq!(next.session.as_deref(), Some("branch-session"));
        assert_eq!(next.fork_at, None, "not forked again");
    }

    /// A turn that starts after a wait (files going up to a host, the memory's config placed
    /// there) clears the composer only while it still holds what was sent: what the user
    /// typed meanwhile, and the draft `/compact` puts back around its own send, stay.
    #[test]
    fn only_the_sent_prompt_leaves_the_composer_when_a_turn_starts() {
        assert!(composer_holds("say hi", "say hi"));
        assert!(composer_holds("  say hi\n", "say hi"));
        assert!(!composer_holds("say hi and more", "say hi"), "typed while it started");
        assert!(!composer_holds("a draft of the next prompt", "/compact"), "the draft stays");
        assert!(!composer_holds("", "say hi"), "cleared meanwhile: nothing to clear");
    }

    /// A prompt whose turn could not start goes back into the field before what was typed
    /// after it, so neither is lost.
    #[test]
    fn an_unsent_prompt_comes_back_before_what_was_typed_after_it() {
        assert_eq!(with_restored_prompt("queued prompt", ""), "queued prompt");
        assert_eq!(with_restored_prompt("queued prompt", "  typed later\n"), "queued prompt\n\ntyped later");
    }

    /// A turn the user stopped ends with nothing to show in red, though its process was
    /// killed and said so; a turn that failed by itself keeps its error.
    #[test]
    fn a_stopped_turn_keeps_no_error() {
        let killed = Some("the harness exited with code 1".to_owned());
        assert_eq!(finished_error(false, true, killed.clone(), ""), None, "stopped by the user");
        assert_eq!(finished_error(false, true, None, "stderr text"), None);
        assert_eq!(finished_error(false, false, killed, ""), Some("the harness exited with code 1".to_owned()));
        assert_eq!(finished_error(false, false, None, "stderr text"), Some("stderr text".to_owned()));
        assert_eq!(finished_error(true, false, None, "stderr text"), None);
    }

    /// Prompts queued during a turn the user stopped come back to the composer, also when
    /// the harness ended that turn cleanly before the stop reached it.
    #[test]
    fn a_stopped_turn_sends_none_of_its_queue() {
        assert!(queue_goes_on(true, false, true, true), "a turn that went well sends the queue on");
        assert!(!queue_goes_on(true, true, true, true), "stopped, though it ended cleanly");
        assert!(!queue_goes_on(false, true, true, true), "stopped and killed");
        assert!(!queue_goes_on(false, false, true, true), "failed by itself");
        assert!(!queue_goes_on(true, false, true, false), "a session the harness never named");
        assert!(!queue_goes_on(true, false, false, true), "nothing queued");
    }

    #[test]
    fn a_session_goes_on_with_the_model_its_history_used() {
        assert_eq!(history_model(&HarnessKind::Claude, "claude-opus-5-5").as_deref(), Some("claude-opus-5-5"));
        assert_eq!(history_model(&HarnessKind::Claude, "claude-opus-5-6").as_deref(), Some("claude-opus-5-6"));
        assert_eq!(history_model(&HarnessKind::Claude, "claude-sonnet-5-6").as_deref(), Some("claude-sonnet-5-6"));
        assert_eq!(history_model(&HarnessKind::Claude, "fable").as_deref(), Some("fable"));
        assert_eq!(history_model(&HarnessKind::Claude, "haiku").as_deref(), Some("haiku"));
        assert_eq!(history_model(&HarnessKind::Claude, "<synthetic>"), None);
        assert_eq!(history_model(&HarnessKind::Claude, "us.anthropic.claude-sonnet-5-5"), None, "a provider's own name stays with its host");
        assert!(foreign_model(&HarnessKind::Claude, "us.anthropic.claude-sonnet-5-5"));
        assert!(!foreign_model(&HarnessKind::Claude, "sonnet") && !foreign_model(&HarnessKind::Claude, "fable") && !foreign_model(&HarnessKind::Claude, "claude-opus-5-6"));
        assert!(!foreign_model(&HarnessKind::Codex, "gpt-5.5-codex"));
        assert_eq!(history_model(&HarnessKind::OpenCode, "deepseek-v4.1-flash").as_deref(), Some("opencode-go/deepseek-v4.1-flash"));
        assert_eq!(history_model(&HarnessKind::OpenCode, "some-other-model"), None, "OpenCode needs its provider");
        assert_eq!(history_model(&HarnessKind::Codex, "gpt-5.5-codex").as_deref(), Some("gpt-5.5-codex"));
        assert_eq!(history_model(&HarnessKind::Codex, " "), None);
    }

    #[test]
    fn opencode_compacts_in_window() {
        assert!(super::Shell::compacts_in_window(&HarnessKind::Claude));
        assert!(super::Shell::compacts_in_window(&HarnessKind::Antigravity));
        assert!(super::Shell::compacts_in_window(&HarnessKind::OpenCode));
        assert!(!super::Shell::compacts_in_window(&HarnessKind::Codex));
    }
}

/// A line over the composer about the state of the turn, with a dot of its colour.
fn bar(color: Hsla, text: String, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .mb(px(8.))
        .px(px(12.))
        .py(px(7.))
        .rounded(px(8.))
        .bg(theme.island_bg)
        .border_1()
        .border_color(color)
        .text_size(px(12.5))
        .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
        .child(div().flex_1().min_w_0().truncate().text_color(theme.text_secondary).child(text))
        .into_any_element()
}
