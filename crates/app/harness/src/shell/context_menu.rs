//! The menu of a row of the tree, on a right click: what a folder or a session can do
//! besides being clicked and dragged. Deleting a folder or a session asks for a second
//! click.

use std::collections::HashMap;

use library::{Folder, FolderId, TreeNodeKind};
use model::SessionKey;
use ui_kit::prelude::*;
use ui_kit::*;

use super::{RenameTarget, Row, Shell};
use crate::i18n::t;

pub(super) struct ContextMenu {
    position: Point<Pixels>,
    row: Row,
    /// "Delete folder" or "Delete session" was clicked once and waits for the second click.
    confirm_delete: bool,
    /// The group-picker submenu for a session row is open.
    group_open: bool,
    /// Name for a brand-new group typed directly inside the group picker.
    new_group: TextField,
}

/// What a row of the menu does.
#[derive(Clone, Copy)]
enum MenuAction {
    Rename,
    NewSubfolder,
    DeleteFolder,
    TogglePin,
    ResetName,
    MoveOut,
    CopyId,
    Transfer,
    Export,
    DeleteSession,
    /// Opens the group-picker submenu for a session.
    OpenGroups,
    /// A harness group: run the harness's update, or ask for versions again.
    UpdateHarness,
    CheckVersions,
}

/// Flattens `folders` in display order (`position`, then name) with tree depth and session count.
pub(super) fn ordered_group_rows(folders: &[Folder], counts: &HashMap<FolderId, usize>) -> Vec<(Folder, usize, usize)> {
    fn walk(parent: Option<FolderId>, depth: usize, folders: &[Folder], counts: &HashMap<FolderId, usize>, out: &mut Vec<(Folder, usize, usize)>) {
        let mut level: Vec<&Folder> = folders.iter().filter(|f| f.parent == parent).collect();
        level.sort_by(|a, b| a.position.total_cmp(&b.position).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        for folder in level {
            let count = counts.get(&folder.id).copied().unwrap_or(0);
            out.push((folder.clone(), depth, count));
            walk(Some(folder.id), depth + 1, folders, counts, out);
        }
    }
    let mut out = Vec::with_capacity(folders.len());
    walk(None, 0, folders, counts, &mut out);
    out
}

impl Shell {
    pub(super) fn open_context_menu(&mut self, row: Row, position: Point<Pixels>, cx: &mut Context<Self>) {
        // Of the groups only a harness's has a menu: its version and update.
        if matches!(row.kind, TreeNodeKind::More(..)) || (matches!(row.kind, TreeNodeKind::Group(_)) && row.harness.is_none()) {
            return;
        }
        self.context_menu = Some(ContextMenu {
            position,
            row,
            confirm_delete: false,
            group_open: false,
            new_group: TextField::from_text(""),
        });
        cx.notify();
    }

    /// Moves a session into `folder` (or removes it from its current group when `folder` is `None`).
    /// Unpins the session when adding to a group so it immediately appears inside the group card.
    fn assign_session_group(&mut self, key: &SessionKey, folder: Option<FolderId>, cx: &mut Context<Self>) {
        if folder.is_some() && self.placements.get(key).is_some_and(|p| p.pinned) {
            let _ = self.lib().set_pinned(key, false);
        }
        let position = if folder.is_some() { -(super::now_ms() as f64) } else { 0. };
        let _ = self.lib().move_session(key, folder, position);
        if let Some(folder_id) = folder {
            let _ = self.lib().set_folder_collapsed(folder_id, false);
        }
        self.reload(cx);
    }

    fn create_group_for_session(&mut self, key: &SessionKey, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let created = self.lib().create_folder(None, name);
        if let Ok(folder_id) = created {
            self.context_menu = None;
            self.assign_session_group(key, Some(folder_id), cx);
            self.status = Some(format!("{}: {name}", t("menu.moved_to_group")));
            cx.notify();
        }
    }

    fn context_group_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                self.context_menu = None;
                cx.notify();
                cx.stop_propagation();
            }
            "enter" => {
                if let Some(menu) = &self.context_menu
                    && let TreeNodeKind::Session(key) = &menu.row.kind
                {
                    let key = key.clone();
                    let name = menu.new_group.text.clone();
                    self.create_group_for_session(&key, &name, cx);
                }
                cx.stop_propagation();
            }
            _ => {
                if let Some(menu) = &mut self.context_menu
                    && menu.new_group.key_with_clipboard(event, false, cx)
                {
                    cx.notify();
                }
                cx.stop_propagation();
            }
        }
    }

    fn menu_action(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.context_menu else { return };
        let row = menu.row.clone();
        if matches!(action, MenuAction::OpenGroups) {
            menu.group_open = true;
            self.context_group_focus.focus(window, cx);
            cx.notify();
            return;
        }
        if matches!(action, MenuAction::DeleteFolder | MenuAction::DeleteSession) && !menu.confirm_delete {
            menu.confirm_delete = true;
            cx.notify();
            return;
        }
        self.context_menu = None;
        match (action, &row.kind) {
            (MenuAction::Rename, _) => self.start_rename(&row, window, cx),
            (MenuAction::NewSubfolder, TreeNodeKind::Folder(parent)) => {
                let created = self.lib().create_folder(Some(*parent), t("new_folder"));
                if let Ok(id) = created {
                    let _ = self.lib().set_folder_collapsed(*parent, false);
                    self.reload(cx);
                    let mut field = TextField::from_text(t("new_folder"));
                    field.select_all();
                    self.renaming = Some((RenameTarget::Folder(id), field));
                    self.rename_focus.focus(window, cx);
                }
            }
            (MenuAction::DeleteFolder, TreeNodeKind::Folder(id)) => {
                let _ = self.lib().delete_folder(*id);
                self.status = Some(format!("{}: {}", t("menu.folder_deleted"), row.label));
                self.reload(cx);
            }
            (MenuAction::TogglePin, TreeNodeKind::Session(key)) => self.toggle_pin(key, cx),
            (MenuAction::ResetName, TreeNodeKind::Session(key)) => {
                let _ = self.lib().rename_session(key, None);
                self.reload(cx);
            }
            (MenuAction::MoveOut, TreeNodeKind::Session(key)) => self.assign_session_group(key, None, cx),
            (MenuAction::CopyId, TreeNodeKind::Session(key)) => {
                cx.write_to_clipboard(ClipboardItem::new_string(key.id.clone()));
                self.status = Some(format!("{}: {}", t("code.copied"), key.id));
            }
            (MenuAction::DeleteSession, TreeNodeKind::Session(key)) => self.delete_session(key.clone(), cx),
            (MenuAction::Transfer, TreeNodeKind::Session(key)) => self.open_transfer_for(key.clone(), window, cx),
            (MenuAction::Export, TreeNodeKind::Session(key)) => self.export_session(key.clone(), cx),
            (MenuAction::UpdateHarness, _) => {
                if let Some((env, harness)) = row.harness.clone() {
                    self.update_harness(env, harness, window, cx);
                }
            }
            (MenuAction::CheckVersions, _) => {
                if let Some((env, _)) = &row.harness {
                    self.check_versions(env, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// Deletes a session the user asked to delete: its files go to the trash of its
    /// machine. A session inside a store other sessions share is only hidden here.
    /// Reads a session and writes it as Markdown where the user says, on this computer.
    pub(super) fn export_session(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        let (Some(summary), Some(env)) = (self.summary(&key).cloned(), self.env_for(&key.env)) else { return };
        let title = self.placements.get(&key).and_then(|placement| placement.title.clone()).unwrap_or_else(|| summary.display_title());
        let cache = self.cache_dir.join("remote");
        let dropped = self.dropped_prompt(&key);
        self.status = Some(t("export.reading").to_owned());
        let task = cx.background_spawn(async move {
            let source = history::source_for(&summary.key.harness).ok_or_else(|| "no reader for this harness".to_owned())?;
            let mut transcript = source.load(&*env, &summary, &cache).map_err(|e| e.to_string())?;
            if let Some(prompt) = &dropped {
                transcript.hide_failed_turn(prompt);
            }
            let mut summary = summary;
            summary.title = title;
            let labels = history::ExportLabels {
                you: t("export.you"),
                computer: t("local"),
                folder: t("export.folder"),
                model: t("export.model"),
                started: t("export.started"),
                updated: t("export.updated"),
                session: t("export.session"),
                summary: t("export.summary"),
                picture: t("export.picture"),
            };
            Ok::<_, String>((history::export_file_name(&summary.title), history::export_markdown(&summary, &transcript, &labels)))
        });
        cx.spawn(async move |this, cx| {
            let (name, text) = match task.await {
                Ok(done) => done,
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.status = Some(format!("{}: {error}", t("export.failed")));
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(std::path::PathBuf::from).unwrap_or_default();
            let downloads = home.join("Downloads");
            let folder = if downloads.is_dir() { downloads } else { home };
            let Ok(chosen) = this.update(cx, |this, cx| {
                this.status = None;
                cx.notify();
                cx.prompt_for_new_path(&folder, Some(&name))
            }) else {
                return;
            };
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let written = std::fs::write(&path, text);
            this.update(cx, |this, cx| {
                this.status = Some(match written {
                    Ok(()) => t("export.done").replace("{path}", &path.to_string_lossy()),
                    Err(error) => format!("{}: {error}", t("export.failed")),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn delete_session(&mut self, key: SessionKey, cx: &mut Context<Self>) {
        let running = self.runs_turn_of(&key);
        if running {
            self.status = Some(t("menu.delete_running").to_owned());
            return;
        }
        let (Some(summary), Some(env)) = (self.summary(&key).cloned(), self.env_for(&key.env)) else { return };
        let Some(files) = history::session_files(&summary) else {
            let _ = self.lib().set_hidden(&key, true);
            self.forget_session(&key);
            self.status = Some(t("menu.session_hidden").to_owned());
            self.reload(cx);
            return;
        };
        self.status = Some(t("menu.deleting").to_owned());
        // A `claude --resume` left in one of its terminals would bring it back from the trash.
        self.close_terminals_of(|owner| *owner == key, cx);
        let harness = key.harness.clone();
        let task = cx.background_spawn(async move { history::move_to_trash(&*env, &harness, &files) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.forget_session(&key);
                        this.status = Some(format!("{} ~/{}/{}", t("menu.session_deleted"), history::TRASH_DIR, key.harness.id()));
                        this.rebuild_rows();
                        this.rescan(cx);
                    }
                    Err(error) => this.status = Some(format!("{}: {error}", t("error"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drops a deleted session from what the window shows; the open one closes.
    fn forget_session(&mut self, key: &SessionKey) {
        self.summaries.retain(|summary| summary.key != *key);
        self.unread.remove(key);
        if self.open.as_ref().is_some_and(|open| open.summary.key == *key) {
            self.open = None;
        }
        if self.selected.as_ref() == Some(key) {
            self.selected = None;
        }
    }

    fn render_group_submenu(&self, key: SessionKey, current_folder: Option<FolderId>, new_group: &TextField, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let mut counts: HashMap<FolderId, usize> = HashMap::new();
        for summary in &self.summaries {
            if let Some(placement) = self.placements.get(&summary.key)
                && !placement.pinned
                && !placement.hidden
                && let Some(folder_id) = placement.folder
            {
                *counts.entry(folder_id).or_default() += 1;
            }
        }
        let rows = ordered_group_rows(&self.folders, &counts);
        let focused = self.context_group_focus.is_focused(window);
        let typed = !new_group.text.trim().is_empty();
        let draft_name = new_group.text.clone();
        let key_for_submit = key.clone();
        let key_for_add = key.clone();
        let input_row = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .mb(px(4.))
            .child(
                div()
                    .id("context-new-group")
                    .track_focus(&self.context_group_focus)
                    .on_key_down(cx.listener(Self::context_group_key))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.context_group_focus.focus(window, cx);
                        cx.notify();
                    }))
                    .flex_1()
                    .min_w_0()
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(theme.editor_bg)
                    .border_1()
                    .border_color(if focused { theme.accent } else { theme.border })
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .when(new_group.text.is_empty(), |this| {
                                this.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .whitespace_nowrap()
                                        .text_size(px(12.))
                                        .text_color(theme.text_muted)
                                        .child(t("menu.new_group_placeholder")),
                                )
                            })
                            .when(!new_group.text.is_empty() || focused, |this| {
                                this.children(text_field_children(
                                    new_group,
                                    theme.text,
                                    theme.text,
                                    super::text_selection(&theme),
                                    theme.caret,
                                    14.,
                                    focused,
                                ))
                            }),
                    ),
            )
            .child(
                div()
                    .id("context-new-group-add")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(26.))
                    .rounded(px(6.))
                    .when(typed, |this| {
                        this.bg(theme.accent)
                            .text_color(theme.over_accent)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.create_group_for_session(&key_for_submit, &draft_name, cx);
                            }))
                    })
                    .when(!typed, |this| {
                        this.text_color(theme.text_muted)
                            .hover(|style| style.bg(theme.selection_hover))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.context_group_focus.focus(window, cx);
                                cx.notify();
                            }))
                    })
                    .child("+"),
            );
        let group_list = if rows.is_empty() {
            div()
                .px(px(8.))
                .py(px(6.))
                .text_size(px(11.5))
                .text_color(theme.text_muted)
                .child(t("menu.no_groups_yet"))
                .into_any_element()
        } else {
            div()
                .id("context-group-list")
                .max_h(px(260.))
                .overflow_y_scroll()
                .children(rows.into_iter().enumerate().map(|(ix, (folder, depth, count))| {
                    let chosen = current_folder == Some(folder.id);
                    let target_key = key_for_add.clone();
                    let folder_id = folder.id;
                    let folder_name = folder.name.clone();
                    div()
                        .id(("context-group-item", ix))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .h(px(28.))
                        .pl(px(8. + depth as f32 * 12.))
                        .pr(px(8.))
                        .rounded(px(6.))
                        .when(chosen, |this| this.bg(theme.selection).text_color(theme.text))
                        .when(!chosen, |this| this.text_color(theme.text_secondary).hover(|style| style.bg(theme.selection_hover)))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .flex_1()
                                .min_w_0()
                                .child(icon_sized("general/folder", 13., &theme))
                                .child(div().min_w_0().truncate().child(folder.name)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(11.))
                                .text_color(theme.text_muted)
                                .child(count.to_string())
                                .when(chosen, |this| this.child(icon_sized("general/check", 12., &theme))),
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.context_menu = None;
                            this.assign_session_group(&target_key, Some(folder_id), cx);
                            this.status = Some(format!("{}: {folder_name}", t("menu.moved_to_group")));
                            cx.notify();
                        }))
                }))
                .into_any_element()
        };
        let remove_row = current_folder.map(|_| {
            let remove_key = key;
            div()
                .mt(px(4.))
                .pt(px(4.))
                .border_t_1()
                .border_color(theme.border)
                .child(
                    div()
                        .id("context-group-remove")
                        .flex()
                        .items_center()
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(6.))
                        .text_color(theme.text_secondary)
                        .hover(|style| style.bg(theme.selection_hover))
                        .child(t("menu.move_out"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.context_menu = None;
                            this.assign_session_group(&remove_key, None, cx);
                            cx.notify();
                        })),
                )
        });
        div()
            .id("context-group-menu")
            .w(px(230.))
            .p(px(6.))
            .rounded(px(9.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .child(input_row)
            .child(div().border_t_1().border_color(theme.border).pt(px(4.)).child(group_list))
            .children(remove_row)
            .into_any_element()
    }

    pub(super) fn render_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let menu = self.context_menu.as_ref()?;
        let mut entries: Vec<(MenuAction, &'static str, bool)> = Vec::new();
        let mut session_group: Option<(SessionKey, Option<FolderId>)> = None;
        match &menu.row.kind {
            TreeNodeKind::Folder(_) => {
                entries.push((MenuAction::Rename, t("menu.rename"), false));
                entries.push((MenuAction::NewSubfolder, t("menu.new_subfolder"), false));
                let label = if menu.confirm_delete { t("menu.confirm_delete") } else { t("menu.delete_folder") };
                entries.push((MenuAction::DeleteFolder, label, true));
            }
            TreeNodeKind::Session(key) => {
                let placement = self.placements.get(key).cloned().unwrap_or_default();
                let current_folder = placement.folder.filter(|id| self.folders.iter().any(|f| f.id == *id));
                session_group = Some((key.clone(), current_folder));
                entries.push((MenuAction::TogglePin, if placement.pinned { t("menu.unpin") } else { t("menu.pin") }, false));
                entries.push((MenuAction::OpenGroups, t("menu.add_to_group"), false));
                if current_folder.is_some() {
                    entries.push((MenuAction::MoveOut, t("menu.move_out"), false));
                }
                entries.push((MenuAction::Rename, t("menu.rename"), false));
                if placement.title.is_some() {
                    entries.push((MenuAction::ResetName, t("menu.reset_name"), false));
                }
                entries.push((MenuAction::CopyId, t("menu.copy_id"), false));
                entries.push((MenuAction::Transfer, t("menu.transfer"), false));
                entries.push((MenuAction::Export, t("menu.export"), false));
                let own_files = self.summary(key).and_then(history::session_files).is_some();
                let label = match (menu.confirm_delete, own_files) {
                    (true, true) => t("menu.confirm_delete_session"),
                    (true, false) => t("menu.confirm_hide_session"),
                    (false, true) => t("menu.delete_session"),
                    (false, false) => t("menu.hide_session"),
                };
                entries.push((MenuAction::DeleteSession, label, true));
            }
            TreeNodeKind::Group(_) => {
                let (env, harness) = menu.row.harness.as_ref()?;
                if self.harness_versions.newer(env, harness).is_some() && super::harness_view::update_args(harness).is_some() {
                    entries.push((MenuAction::UpdateHarness, t("menu.update_harness"), false));
                }
                entries.push((MenuAction::CheckVersions, t("menu.check_versions"), false));
            }
            TreeNodeKind::More(..) => return None,
        }
        let confirm = menu.confirm_delete;
        let group_open = menu.group_open;
        let position = menu.position;
        let submenu = session_group.filter(|_| group_open).map(|(key, folder)| self.render_group_submenu(key, folder, &menu.new_group, window, cx));
        let list = div()
            .id("context-menu")
            .min_w(px(195.))
            .p(px(4.))
            .rounded(px(9.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .children(entries.into_iter().enumerate().map(|(ix, (action, label, danger))| {
                let is_groups = matches!(action, MenuAction::OpenGroups);
                div()
                    .id(("context-entry", ix))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(danger && confirm, |this| this.bg(theme.error).text_color(theme.over_accent))
                    .when(danger && !confirm, |this| this.text_color(theme.error))
                    .when(is_groups && group_open, |this| this.bg(theme.selection_hover))
                    .when(!(danger && confirm), |this| this.hover(|style| style.bg(theme.selection_hover)))
                    .when(is_groups, |this| {
                        this.on_hover(cx.listener(|this, &hovered, _, cx| {
                            if hovered
                                && let Some(menu) = &mut this.context_menu
                                && !menu.group_open
                            {
                                menu.group_open = true;
                                cx.notify();
                            }
                        }))
                    })
                    .child(label)
                    .when(is_groups, |this| this.child(icon_sized("general/chevronRight", 12., &theme)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.menu_action(action, window, cx)))
            }));
        let wrapper = div()
            .flex()
            .items_start()
            .gap(px(4.))
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                cx.notify();
            }))
            .child(list)
            .children(submenu);
        Some(deferred(anchored().position(position).snap_to_window_with_margin(px(8.)).child(wrapper)).with_priority(2).into_any_element())
    }
}
