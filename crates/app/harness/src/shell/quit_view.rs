//! Quitting while sessions run: the window asks first, then stops every turn it runs and
//! every terminal it holds, waits for them to end, and only then quits. It asks only when
//! something goes on: a turn at work, or a terminal running a program. A harness that has
//! answered and waits for the user, in a turn or in a terminal, and a shell at its prompt
//! are stopped without a question.

use std::time::{Duration, Instant};

use model::SessionKey;
use ui_kit::prelude::*;
use ui_kit::*;

use super::update_view::PendingUpdate;
use super::{Shell, session_title};
use crate::i18n::t;

/// How long the window waits for the stopped turns before it quits anyway.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The programs of the harnesses, as a terminal names what its shell runs.
const HARNESSES: &[&str] = &["claude", "codex", "opencode", "dsh"];

/// How long a terminal writes nothing before a shell or a harness in it counts as waiting
/// for the user: a harness at work redraws its spinner many times a second, and a command
/// the shell runs itself (a cmdlet, a builtin) shows no program of its own.
const QUIET: Duration = Duration::from_secs(5);

/// Whether something goes on in a terminal, from what its shell runs (`programs`, `None`
/// when that is not known) and how long it has written nothing. A shell at its prompt or
/// a harness that has been quiet a while waits for the user; any other program is at work,
/// silent or not. `harness` says a harness was resumed here, which an npm install runs as
/// `node`.
pub(super) fn terminal_busy(programs: Option<&[String]>, quiet: Duration, harness: bool) -> bool {
    let Some(programs) = programs else { return true };
    let waits = programs.iter().all(|program| HARNESSES.contains(&program.as_str()) || (harness && program == "node"));
    !waits || quiet < QUIET
}

/// Whether a turn of the window is at work: not ended, and not resting after its answer
/// unless something it left in the background still runs.
pub(super) fn run_at_work(finished: bool, resting: bool, background: bool) -> bool {
    !finished && (!resting || background)
}

/// A terminal that was busy when the close dialog opened, with its owner session and tab id
/// so the user can jump straight to it from the dialog.
#[derive(Clone)]
pub(super) struct BusyTerminal {
    owner: Option<SessionKey>,
    terminal: EntityId,
    label: String,
}

/// The question shown before quitting; `stopping` once the user chose to quit.
#[derive(Default)]
pub(super) struct QuitAsk {
    stopping: bool,
    /// Nothing went on: everything stops without a question.
    silent: bool,
    /// The terminals where something went on when the question came, with jump targets.
    terminals: Vec<BusyTerminal>,
    /// The update that goes in once everything has stopped, when installing it asked.
    update: Option<PendingUpdate>,
}

#[derive(Clone)]
enum QuitItemTarget {
    Session(SessionKey),
    Terminal { owner: Option<SessionKey>, terminal: EntityId },
}

pub(super) fn quit_title_text(renamed: Option<&str>, harness_title: Option<String>, fallback: &str) -> String {
    renamed
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .or(harness_title)
        .unwrap_or_else(|| fallback.to_owned())
}

impl Shell {
    /// The Bowyer name the user gave the session when renamed, otherwise the harness title.
    pub(super) fn quit_session_title(&self, key: &SessionKey) -> String {
        quit_title_text(
            self.placements.get(key).and_then(|placement| placement.title.as_deref()),
            self.summary(key).map(session_title),
            t("new_session"),
        )
    }

    /// The running sessions' Bowyer titles (renamed title when set) and keys: those whose
    /// turns are at work, plus those that answered while a command or agent runs on.
    fn running_turns(&self) -> Vec<(SessionKey, String)> {
        self.runs
            .iter()
            .filter(|run| run_at_work(run.finished, run.resting, !run.background.is_empty()))
            .map(|run| {
                let title = self.quit_session_title(&run.key);
                let label = match run.background.first().filter(|_| run.resting) {
                    Some((task, _)) => format!("{title} · {}", task.description),
                    None => title,
                };
                (run.key.clone(), label)
            })
            .collect()
    }

    /// The busy terminals when asking to quit, prefixed with their owning session's Bowyer
    /// title when attached to a session. Reads the process table.
    fn busy_terminals(&self, cx: &App) -> Vec<BusyTerminal> {
        self.terminals
            .iter()
            .filter_map(|view| {
                let term = view.read(cx);
                term.busy().then(|| {
                    let owner = term.owner.clone();
                    let label = match &owner {
                        Some(key) => format!("{} · {}", self.quit_session_title(key), term.title()),
                        None => term.title().to_owned(),
                    };
                    BusyTerminal { owner, terminal: view.entity_id(), label }
                })
            })
            .collect()
    }

    /// Whether a turn's harness or a terminal's program still runs, at work or not.
    fn anything_alive(&self, cx: &App) -> bool {
        self.runs.iter().any(|run| !run.finished) || self.terminals.iter().any(|term| !term.read(cx).is_closed())
    }

    /// Whether the app may quit now. With turns at work or busy terminals it asks the user
    /// instead and says no; their answer quits later. With harnesses and shells that only
    /// wait it says no too, stops them without asking, and quits once they have ended.
    pub(crate) fn may_quit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quitting() {
            return false;
        }
        // A question already up keeps the update it waits with.
        if self.quit_ask.is_some() {
            cx.notify();
            return false;
        }
        let terminals = self.busy_terminals(cx);
        if self.running_turns().is_empty() && terminals.is_empty() {
            if !self.anything_alive(cx) {
                return true;
            }
            self.quit_ask = Some(QuitAsk { silent: true, ..QuitAsk::default() });
            // The caller may put an update behind it first: the stop comes a moment later.
            cx.spawn(async move |this, cx| {
                this.update(cx, |this, cx| this.stop_all_and_quit(cx)).ok();
            })
            .detach();
            return false;
        }
        self.quit_ask = Some(QuitAsk { terminals, ..QuitAsk::default() });
        cx.notify();
        false
    }

    /// Whether the window shows the question: it does not when nothing went on.
    pub(crate) fn asking(&self) -> bool {
        self.quit_ask.as_ref().is_some_and(|ask| !ask.silent)
    }

    /// Whether the user chose to stop everything and quit: no turn starts any more.
    pub(super) fn quitting(&self) -> bool {
        self.quit_ask.as_ref().is_some_and(|ask| ask.stopping)
    }

    /// Puts an update behind the open question: its answer installs it.
    pub(super) fn set_quit_update(&mut self, update: PendingUpdate) {
        if let Some(ask) = &mut self.quit_ask {
            ask.update = Some(update);
        }
    }

    /// Closes the question without quitting; an update waiting behind it is given up.
    fn cancel_quit(&mut self, cx: &mut Context<Self>) {
        if self.quit_ask.take().is_some_and(|ask| ask.update.is_some()) {
            self.update_given_up();
        }
        cx.notify();
    }

    /// Cancels closing and jumps directly to a running session or busy terminal from the list.
    fn jump_from_quit(&mut self, target: QuitItemTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_quit(cx);
        self.mission = None;
        self.settings = None;
        match target {
            QuitItemTarget::Session(key) => {
                self.open_session(key, cx);
                self.show_selected_in_tree();
            }
            QuitItemTarget::Terminal { owner, terminal } => {
                if let Some(key) = owner.clone() {
                    self.open_session(key, cx);
                    self.show_selected_in_tree();
                }
                self.terminal_shown.insert(owner.clone());
                self.active_terminal.insert(owner, terminal);
                if let Some(ix) = self.terminals.iter().position(|view| view.entity_id() == terminal) {
                    self.terminals[ix].read(cx).focus_handle().focus(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// Stops every turn and terminal, waits until the turns have ended, then quits, or
    /// installs the update the question was for (which quits).
    fn stop_all_and_quit(&mut self, cx: &mut Context<Self>) {
        let (update, silent) = self.quit_ask.take().map_or((None, false), |ask| (ask.update, ask.silent));
        self.quit_ask = Some(QuitAsk { stopping: true, silent, ..QuitAsk::default() });
        for run in self.runs.iter_mut().filter(|run| !run.finished) {
            run.asks.clear();
            let stop = run.stop.clone();
            // Over SSH the stop is a round trip to the host: off the window thread.
            cx.background_spawn(async move { stop.stop() }).detach();
        }
        for term in &self.terminals {
            term.read(cx).terminate();
        }
        cx.notify();
        let started = Instant::now();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let ended = this.update(cx, |this, _| this.runs.iter().all(|run| run.finished)).unwrap_or(true);
                if ended || started.elapsed() >= STOP_WAIT {
                    break;
                }
            }
            match update {
                None => cx.update(|cx| cx.quit()),
                Some(update) => {
                    this.update(cx, |this, cx| {
                        this.quit_ask = None;
                        this.apply_update(update, cx);
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// The question over the window, while there is one.
    pub(super) fn render_quit_ask(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ask = self.quit_ask.as_ref().filter(|ask| !ask.silent)?;
        let theme = *cx.global::<Theme>();
        let stopping = ask.stopping;
        let turns: Vec<(String, QuitItemTarget)> = self
            .running_turns()
            .into_iter()
            .map(|(key, label)| (label, QuitItemTarget::Session(key)))
            .collect();
        let terminals: Vec<(String, QuitItemTarget)> = ask
            .terminals
            .iter()
            .cloned()
            .map(|term| (term.label, QuitItemTarget::Terminal { owner: term.owner, terminal: term.terminal }))
            .collect();
        let list = |section: &'static str, title: &str, items: Vec<(String, QuitItemTarget)>| {
            (!items.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().text_size(px(12.)).text_color(theme.text_muted).child(title.replace("{n}", &items.len().to_string())))
                    .children(items.into_iter().take(8).enumerate().map(|(ix, (label, target))| {
                        let row = div()
                            .id((section, ix))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .child(div().flex_1().min_w_0().text_size(px(12.5)).truncate().child(format!("•  {label}")));
                        if stopping {
                            row.into_any_element()
                        } else {
                            row.cursor_pointer()
                                .hover(|style| style.bg(theme.hover))
                                .child(
                                    div()
                                        .flex_none()
                                        .px(px(8.))
                                        .py(px(2.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(theme.border)
                                        .text_size(px(11.5))
                                        .text_color(theme.text_secondary)
                                        .child(t("path.open")),
                                )
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.jump_from_quit(target.clone(), window, cx);
                                    cx.stop_propagation();
                                }))
                                .into_any_element()
                        }
                    }))
            })
        };
        let button = |id: &'static str, label: &str, danger: bool| {
            div()
                .id(id)
                .h(px(30.))
                .px(px(14.))
                .flex()
                .items_center()
                .rounded(px(7.))
                .text_size(px(13.))
                .when(danger, |this| this.bg(theme.error).text_color(white()).hover(|style| style.opacity(0.9)))
                .when(!danger, |this| this.border_1().border_color(theme.border).hover(|style| style.bg(theme.hover)))
                .child(label.to_owned())
        };
        let actions = if ask.stopping {
            div().text_size(px(12.5)).text_color(theme.text_muted).child(t("quit.stopping")).into_any_element()
        } else {
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(button("quit-cancel", t("quit.cancel"), false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cancel_quit(cx))))
                .child(button("quit-stop", t("quit.stop"), true).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.stop_all_and_quit(cx))))
                .into_any_element()
        };
        Some(
            div()
                .id("quit-backdrop")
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
                        .id("quit-dialog")
                        .w(px(440.))
                        .p(px(20.))
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .bg(theme.editor_bg)
                        .shadow(popup_shadow(&theme))
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t("quit.title")))
                        .child(div().text_size(px(12.5)).text_color(theme.text_secondary).child(t("quit.text")))
                        .when(ask.update.is_some(), |this| {
                            this.child(div().text_size(px(12.5)).text_color(theme.text_secondary).child(t("quit.update")))
                        })
                        .children(list("quit-turn", t("quit.turns"), turns))
                        .children(list("quit-term", t("quit.terminals"), terminals))
                        .child(actions),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{quit_title_text, run_at_work, terminal_busy};

    #[test]
    fn quit_dialog_prefers_bowyer_rename_over_harness_title() {
        assert_eq!(quit_title_text(Some("Checkout v2"), Some("Raw prompt".into()), "New"), "Checkout v2");
        assert_eq!(quit_title_text(None, Some("Raw prompt".into()), "New"), "Raw prompt");
        assert_eq!(quit_title_text(None, None, "New"), "New");
    }

    #[test]
    fn a_turn_is_at_work_until_it_rests_with_nothing_in_the_background() {
        assert!(run_at_work(false, false, false), "answering");
        assert!(run_at_work(false, true, true), "answered, a command of it runs on");
        assert!(!run_at_work(false, true, false), "answered, it only waits");
        assert!(!run_at_work(true, false, true), "ended");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_terminal_is_busy_only_while_something_goes_on() {
        let (quiet, writing) = (Duration::from_secs(60), Duration::from_millis(200));
        assert!(!terminal_busy(Some(&[]), quiet, false), "a shell at its prompt");
        assert!(terminal_busy(Some(&[]), writing, false), "a shell that prints runs a command of its own");
        assert!(terminal_busy(Some(&names(&["cargo"])), quiet, false), "a silent command is still at work");
        assert!(!terminal_busy(Some(&names(&["claude"])), quiet, false), "a quiet harness waits for the user");
        assert!(terminal_busy(Some(&names(&["claude"])), writing, false), "a harness that draws its spinner works");
        assert!(terminal_busy(Some(&names(&["claude", "cargo"])), quiet, false), "a harness beside a command");
        assert!(terminal_busy(Some(&names(&["node"])), quiet, false), "node alone may be anything");
        assert!(!terminal_busy(Some(&names(&["node"])), quiet, true), "but a resumed npm harness runs as node");
        assert!(terminal_busy(Some(&names(&["ssh"])), quiet, false), "what runs on a host is not seen");
        assert!(terminal_busy(None, quiet, false), "not known: ask");
    }
}
