//! A session in a branch of its own (`vcs::worktree`): its branch in the header of the
//! conversation, and a menu that merges the branch into the main checkout or throws it away.

use model::SessionKey;
use ui_kit::prelude::*;
use ui_kit::*;
use vcs::worktree::Info;

use super::Shell;
use crate::i18n::t;

/// The marker of the folders Bowyer makes worktrees in.
const MARKER: &str = ".bowyer-worktrees";

/// The branch of the open session, as last read.
pub(super) struct Worktree {
    key: SessionKey,
    /// `None` once read and found not to be a worktree of Bowyer's.
    info: Option<Info>,
    menu: Menu,
}

#[derive(Clone, PartialEq, Eq)]
enum Menu {
    Closed,
    Open,
    ConfirmMerge,
    ConfirmDiscard,
    Busy,
    Failed(String),
}

/// Whether `cwd` is in a folder of Bowyer's worktrees.
pub(super) fn in_worktree(cwd: &str) -> bool {
    cwd.replace('\\', "/").contains(&format!("/{MARKER}/"))
}

/// Whether `path` is `folder` or below it, compared by whole path components: a folder
/// `/a/task-1` is not above `/a/task-10`. Both are plain paths, written with `/`.
fn inside(path: &str, folder: &str) -> bool {
    let folder = folder.trim_end_matches('/');
    path == folder || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

impl Shell {
    /// Reads the branch of the open session in the background when it is in a worktree of
    /// Bowyer's and has not been read yet (`force` reads it again).
    pub(super) fn want_worktree(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let Some(cwd) = open.summary.cwd.clone().filter(|cwd| in_worktree(cwd)) else { return };
        let key = open.summary.key.clone();
        if !force && self.worktree.as_ref().is_some_and(|known| known.key == key) {
            return;
        }
        if self.removed_worktrees.iter().any(|gone| inside(&cwd.replace('\\', "/"), &gone.replace('\\', "/"))) {
            return;
        }
        let Some(env) = self.env_for(&key.env) else { return };
        let menu = self.worktree.as_ref().filter(|known| known.key == key).map_or(Menu::Closed, |known| known.menu.clone());
        self.worktree = Some(Worktree { key: key.clone(), info: None, menu });
        let task = cx.background_spawn(async move { vcs::worktree::info(&*env, &cwd).ok().flatten() });
        cx.spawn(async move |this, cx| {
            let info = task.await;
            this.update(cx, |this, cx| {
                if let Some(known) = this.worktree.as_mut().filter(|known| known.key == key) {
                    known.info = info;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The branch of the open session in its header: a click opens the menu.
    pub(super) fn render_worktree_chip(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.want_worktree(false, cx);
        let open = self.open.as_ref()?;
        let known = self.worktree.as_ref().filter(|known| known.key == open.summary.key)?;
        let info = known.info.as_ref()?;
        let color = theme.success;
        Some(
            div()
                .id("worktree-chip")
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
                .cursor_pointer()
                .hover(|style| style.bg(theme.hover))
                .child("⎇")
                .child(info.branch.clone())
                .child("▾")
                .tooltip(|_, cx| tooltip(t("worktree.tip"), None, cx))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let opening = this.worktree.as_ref().is_some_and(|known| known.menu == Menu::Closed);
                    if let Some(known) = this.worktree.as_mut() {
                        known.menu = if opening { Menu::Open } else { Menu::Closed };
                    }
                    // The counts are of now.
                    if opening {
                        this.want_worktree(true, cx);
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// The menu of the branch, over the top of the conversation.
    pub(super) fn render_worktree_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.open.as_ref()?;
        let known = self.worktree.as_ref().filter(|known| known.key == open.summary.key && known.menu != Menu::Closed)?;
        let menu = known.menu.clone();
        let theme = *theme;
        let body: AnyElement = match (&menu, known.info.as_ref()) {
            (Menu::Busy, _) => div().text_color(theme.text_secondary).child(t("worktree.working")).into_any_element(),
            (_, None) => div().text_color(theme.text_muted).child(t("worktree.reading")).into_any_element(),
            (Menu::Failed(error), Some(_)) => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(div().text_color(theme.error).child(error.clone()))
                .child(div().flex().justify_end().child(button("worktree-back", t("worktree.back"), false, &theme).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_worktree_menu(Menu::Open, cx)))))
                .into_any_element(),
            (_, Some(info)) => {
                let target = info.target.clone();
                let counts = t("worktree.counts").replace("{commits}", &info.ahead.to_string()).replace("{files}", &info.uncommitted.to_string());
                let (question, confirm, danger): (Option<String>, Option<&'static str>, bool) = match &menu {
                    Menu::ConfirmMerge => (
                        Some(
                            t("worktree.merge_question")
                                .replace("{files}", &info.uncommitted.to_string())
                                .replace("{target}", target.as_deref().unwrap_or("?")),
                        ),
                        Some("worktree.merge_yes"),
                        false,
                    ),
                    Menu::ConfirmDiscard => (
                        Some(t("worktree.discard_question").replace("{commits}", &info.ahead.to_string()).replace("{files}", &info.uncommitted.to_string())),
                        Some("worktree.discard_yes"),
                        true,
                    ),
                    _ => (None, None, false),
                };
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().text_color(theme.text_secondary).child(t("worktree.from").replace("{root}", &info.root)))
                    .child(div().text_color(theme.text_muted).text_size(px(12.)).child(counts));
                body = match (question, confirm) {
                    (Some(question), Some(confirm)) => body.child(div().text_color(theme.text).child(question)).child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(button("worktree-cancel", t("theme.cancel"), false, &theme).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_worktree_menu(Menu::Open, cx))))
                            .child(button("worktree-confirm", t(confirm), true, &theme).when(danger, |this| this.bg(theme.error)).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                if danger {
                                    this.discard_worktree(window, cx);
                                } else {
                                    this.merge_worktree(window, cx);
                                }
                            }))),
                    ),
                    _ => body.child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(button("worktree-discard", t("worktree.discard"), false, &theme).text_color(theme.error).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_worktree_menu(Menu::ConfirmDiscard, cx))))
                            .child(match &target {
                                Some(target) => button("worktree-merge", t("worktree.merge").replace("{target}", target), true, &theme)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_worktree_menu(Menu::ConfirmMerge, cx)))
                                    .into_any_element(),
                                None => div().text_size(px(12.)).text_color(theme.warning_mark).child(t("worktree.detached")).into_any_element(),
                            }),
                    ),
                };
                body.into_any_element()
            }
        };
        Some(
            div()
                .id("worktree-menu")
                .absolute()
                .top(px(8.))
                .left(px(16.))
                .w(px(420.))
                .max_w(relative(0.9))
                .p(px(14.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .rounded(px(10.))
                .bg(theme.popup_bg)
                .border_1()
                .border_color(theme.popup_border)
                .shadow(popup_shadow(&theme))
                .text_size(px(13.))
                .occlude()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(known.info.as_ref().map_or_else(String::new, |info| info.branch.clone())))
                        .child(
                            div()
                                .id("worktree-close")
                                .px(px(6.))
                                .rounded(px(5.))
                                .text_color(theme.text_muted)
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.hover))
                                .child("×")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_worktree_menu(Menu::Closed, cx))),
                        ),
                )
                .child(body)
                .into_any_element(),
        )
    }

    fn set_worktree_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        if let Some(known) = self.worktree.as_mut() {
            known.menu = menu;
        }
        cx.notify();
    }

    /// The branch can be merged or thrown away only while nothing runs in its folder: a turn
    /// at work, or one resting for its background work, keeps files open there (on Windows
    /// the folder could not even be removed).
    fn worktree_busy(&self, info: &Info) -> bool {
        let path = info.path.replace('\\', "/").to_lowercase();
        self.runs.iter().any(|run| !run.finished && inside(&run.spec.cwd.replace('\\', "/").to_lowercase(), &path))
    }

    /// What is ready for a merge or a discard: the branch, the environment, and the key.
    fn worktree_ready(&mut self, cx: &mut Context<Self>) -> Option<(Info, envs::SharedEnv, SessionKey)> {
        let known = self.worktree.as_ref()?;
        let info = known.info.clone()?;
        let key = known.key.clone();
        if self.worktree_busy(&info) {
            self.set_worktree_menu(Menu::Failed(t("worktree.running").to_owned()), cx);
            return None;
        }
        let env = self.env_for(&key.env)?;
        // Its terminals have their working folder there.
        let path = info.path.replace('\\', "/").to_lowercase();
        let in_folder: Vec<SessionKey> = self
            .summaries
            .iter()
            .filter(|summary| summary.cwd.as_deref().is_some_and(|cwd| inside(&cwd.replace('\\', "/").to_lowercase(), &path)))
            .map(|summary| summary.key.clone())
            .collect();
        self.close_terminals_of(|owner| in_folder.contains(owner) || *owner == key, cx);
        self.set_worktree_menu(Menu::Busy, cx);
        Some((info, env, key))
    }

    fn merge_worktree(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some((info, env, key)) = self.worktree_ready(cx) else { return };
        let title = self.open.as_ref().map(|open| self.placements.get(&open.summary.key).and_then(|p| p.title.clone()).unwrap_or_else(|| open.summary.display_title())).unwrap_or_default();
        let message = format!("{title}\n\nThe work of a Bowyer session on {}.", info.branch);
        let task = cx.background_spawn(async move { vcs::worktree::merge(&*env, &info, &message).map(|merged| (info, merged)) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok((info, merged)) => {
                    let target = info.target.clone().unwrap_or_default();
                    this.status = Some(match &merged.removed {
                        Ok(()) => t("worktree.merged").replace("{branch}", &info.branch).replace("{target}", &target),
                        Err(why) => format!("{} {why}", t("worktree.merged_kept").replace("{branch}", &info.branch).replace("{target}", &target)),
                    });
                    if merged.removed.is_ok() {
                        this.worktree_gone(&key, &info.path);
                    } else {
                        this.set_worktree_menu(Menu::Closed, cx);
                        this.want_worktree(true, cx);
                    }
                    cx.notify();
                }
                Err(error) => this.set_worktree_menu(Menu::Failed(error.to_string()), cx),
            })
            .ok();
        })
        .detach();
    }

    fn discard_worktree(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some((info, env, key)) = self.worktree_ready(cx) else { return };
        let task = cx.background_spawn(async move { vcs::worktree::discard(&*env, &info).map(|()| info) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok(info) => {
                    this.status = Some(t("worktree.discarded").replace("{branch}", &info.branch));
                    this.worktree_gone(&key, &info.path);
                    cx.notify();
                }
                Err(error) => this.set_worktree_menu(Menu::Failed(error.to_string()), cx),
            })
            .ok();
        })
        .detach();
    }

    /// The worktree is gone: its sessions are history now, read but not continued.
    fn worktree_gone(&mut self, key: &SessionKey, path: &str) {
        self.removed_worktrees.push(path.to_owned());
        if self.worktree.as_ref().is_some_and(|known| &known.key == key) {
            self.worktree = None;
        }
    }

    /// Whether `cwd` was in a worktree the window removed, or a local folder that is gone:
    /// a turn there would fail with the system's message.
    /// The open session's folder went with its branch: says so instead of starting anything
    /// there (a terminal, a resume, a block of code).
    pub(super) fn open_folder_gone(&mut self, cx: &mut Context<Self>) -> bool {
        let gone = self.open.as_ref().is_some_and(|open| open.summary.cwd.as_deref().is_some_and(|cwd| self.folder_gone(&open.summary.key, cwd)));
        if gone {
            self.status = Some(t("worktree.gone").to_owned());
            cx.notify();
        }
        gone
    }

    pub(super) fn folder_gone(&self, key: &SessionKey, cwd: &str) -> bool {
        let plain = cwd.replace('\\', "/").to_lowercase();
        self.removed_worktrees.iter().any(|gone| inside(&plain, &gone.replace('\\', "/").to_lowercase()))
            || (key.env.is_local() && in_worktree(cwd) && !std::path::Path::new(cwd).is_dir())
    }
}

/// A button of the menu: the main one filled with the accent.
fn button(id: &'static str, label: impl Into<SharedString>, main: bool, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(28.))
        .px(px(12.))
        .rounded(px(7.))
        .cursor_pointer()
        .when(main, |this| this.bg(theme.accent).text_color(theme.over_accent).font_weight(FontWeight::MEDIUM))
        .when(!main, |this| this.border_1().border_color(theme.border).hover(|style| style.bg(theme.hover)))
        .child(label.into())
}

#[cfg(test)]
mod tests {
    use super::inside;

    #[test]
    fn a_folder_is_matched_by_whole_path_components() {
        assert!(inside("/a/task-1", "/a/task-1"));
        assert!(inside("/a/task-1/src", "/a/task-1"));
        assert!(!inside("/a/task-10", "/a/task-1"));
        assert!(!inside("/a/task-1-old/x", "/a/task-1"));
        assert!(!inside("/a/task-1", "/a/task-10"));
        assert!(inside("c:/w/task/src", "c:/w/task"));
        assert!(!inside("c:/w/task-10", "c:/w/task"));
    }
}
