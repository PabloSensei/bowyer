//! The menu of a row of the tree, on a right click: what a folder or a session can do
//! besides being clicked and dragged. Deleting a folder or a session asks for a second
//! click.

use library::TreeNodeKind;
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
    /// A harness group: run the harness's update, or ask for versions again.
    UpdateHarness,
    CheckVersions,
}

impl Shell {
    pub(super) fn open_context_menu(&mut self, row: Row, position: Point<Pixels>, cx: &mut Context<Self>) {
        // Of the groups only a harness's has a menu: its version and update.
        if matches!(row.kind, TreeNodeKind::More(..)) || (matches!(row.kind, TreeNodeKind::Group(_)) && row.harness.is_none()) {
            return;
        }
        self.context_menu = Some(ContextMenu { position, row, confirm_delete: false });
        cx.notify();
    }

    fn menu_action(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.context_menu else { return };
        let row = menu.row.clone();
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
            (MenuAction::MoveOut, TreeNodeKind::Session(key)) => {
                let _ = self.lib().move_session(key, None, 0.);
                self.reload(cx);
            }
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

    pub(super) fn render_context_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = *cx.global::<Theme>();
        let menu = self.context_menu.as_ref()?;
        let mut entries: Vec<(MenuAction, &'static str, bool)> = Vec::new();
        match &menu.row.kind {
            TreeNodeKind::Folder(_) => {
                entries.push((MenuAction::Rename, t("menu.rename"), false));
                entries.push((MenuAction::NewSubfolder, t("menu.new_subfolder"), false));
                let label = if menu.confirm_delete { t("menu.confirm_delete") } else { t("menu.delete_folder") };
                entries.push((MenuAction::DeleteFolder, label, true));
            }
            TreeNodeKind::Session(key) => {
                let placement = self.placements.get(key).cloned().unwrap_or_default();
                entries.push((MenuAction::TogglePin, if placement.pinned { t("menu.unpin") } else { t("menu.pin") }, false));
                entries.push((MenuAction::Rename, t("menu.rename"), false));
                if placement.title.is_some() {
                    entries.push((MenuAction::ResetName, t("menu.reset_name"), false));
                }
                if placement.folder.is_some() {
                    entries.push((MenuAction::MoveOut, t("menu.move_out"), false));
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
        let list = div()
            .id("context-menu")
            .min_w(px(190.))
            .p(px(4.))
            .rounded(px(9.))
            .bg(theme.popup_bg)
            .border_1()
            .border_color(theme.popup_border)
            .shadow(popup_shadow(&theme))
            .text_size(px(12.5))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_menu = None;
                cx.notify();
            }))
            .children(entries.into_iter().enumerate().map(|(ix, (action, label, danger))| {
                div()
                    .id(("context-entry", ix))
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(danger && confirm, |this| this.bg(theme.error).text_color(theme.over_accent))
                    .when(danger && !confirm, |this| this.text_color(theme.error))
                    .when(!(danger && confirm), |this| this.hover(|style| style.bg(theme.selection_hover)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.menu_action(action, window, cx)))
            }));
        Some(deferred(anchored().position(menu.position).snap_to_window_with_margin(px(8.)).child(list)).with_priority(2).into_any_element())
    }
}
