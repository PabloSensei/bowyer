//! The settings of the window: one page over the three panes with its sections on the left.
//! Every value lives in the library (`Library::setting`), under the same keys the chips and
//! menus elsewhere in the window use, so both stay in step. Nothing here writes a file of a
//! harness.

use model::HarnessKind;
use ui_kit::prelude::*;
use ui_kit::*;

use super::{MONO, Shell, island, model_presets, switch, templates};
use crate::extensions;
use crate::i18n::{self, Lang, t};
use crate::{launch, tray};
use library::{Grouping, SortOrder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsPage {
    General,
    Appearance,
    Sessions,
    Prompts,
    Harnesses,
    Hosts,
    Terminal,
    Search,
    Memory,
    Updates,
    About,
}

impl SettingsPage {
    const ALL: [SettingsPage; 11] = [
        Self::General,
        Self::Appearance,
        Self::Sessions,
        Self::Prompts,
        Self::Harnesses,
        Self::Hosts,
        Self::Terminal,
        Self::Search,
        Self::Memory,
        Self::Updates,
        Self::About,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::General => "settings.general",
            Self::Appearance => "settings.appearance",
            Self::Sessions => "settings.sessions",
            Self::Prompts => "settings.prompts",
            Self::Harnesses => "settings.harnesses",
            Self::Hosts => "settings.hosts",
            Self::Terminal => "settings.terminal",
            Self::Search => "settings.search",
            Self::Memory => "settings.memory",
            Self::Updates => "settings.updates",
            Self::About => "settings.about",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::General => "general/settings",
            Self::Appearance => "general/editorAndPreview",
            Self::Sessions => "own/aiSessions",
            Self::Prompts => "general/tag",
            Self::Harnesses => "toolwindows/run",
            Self::Hosts => "toolwindows/services",
            Self::Terminal => "toolwindows/terminal",
            Self::Search => "general/search",
            Self::Memory => "toolwindows/database",
            Self::Updates => "general/download",
            Self::About => "toolwindows/notifications",
        }
    }
}

/// Where a program is on this computer's `PATH`, as a shell would find it.
fn find_program(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into()).split(';').map(str::to_lowercase).collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path)
        .find_map(|dir| extensions.iter().map(|ext| dir.join(format!("{name}{ext}"))).find(|candidate| live::is_executable(candidate)))
        // One its installer put where the window's PATH does not reach: the script a Node
        // shim runs, or the program.
        .or_else(|| live::resolve_program(name).map(|(program, prefix)| prefix.first().map_or(program, std::path::PathBuf::from)))
}

/// The program a harness runs as.
fn harness_program(harness: &HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::OpenCode => "opencode",
        HarnessKind::Pi => "pi",
        HarnessKind::Antigravity => "agy",
        _ => "dsh",
    }
}

/// The field of the template form that has the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TemplateField {
    Name,
    Body,
}

impl TemplateField {
    fn other(self) -> Self {
        match self {
            Self::Name => Self::Body,
            Self::Body => Self::Name,
        }
    }
}

/// The form of the Prompts page: what is being typed, which field has the keys, and the
/// template it edits when it was opened from the list.
#[derive(Default)]
pub(super) struct TemplateForm {
    pub name: TextField,
    pub body: TextField,
    pub field: Option<TemplateField>,
    /// The name the template had when Edit filled the form: a rename removes that one.
    pub original: Option<String>,
    /// Save was pressed with a name or a body still empty.
    pub error: bool,
}

impl TemplateForm {
    fn field_mut(&mut self, field: TemplateField) -> &mut TextField {
        match field {
            TemplateField::Name => &mut self.name,
            TemplateField::Body => &mut self.body,
        }
    }

    /// Puts `template` in the form, ready to be renamed or rewritten.
    fn edit(&mut self, template: &templates::PromptTemplate) {
        self.name = TextField::from_text(template.name.clone());
        self.name.select_all();
        self.body = TextField::from_text(template.body.clone());
        self.field = Some(TemplateField::Name);
        self.original = Some(template.name.clone());
        self.error = false;
    }

    fn clear(&mut self) {
        self.name = TextField::from_text("");
        self.body = TextField::from_text("");
        self.field = None;
        self.original = None;
        self.error = false;
    }
}

impl Shell {
    pub(super) fn open_settings(&mut self, page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = Some(page);
        // The field that had the keys may be gone with the panes: Esc goes to the window.
        self.focus.focus(window, cx);
        if page == SettingsPage::Search && self.ranker_menu.is_none() {
            self.toggle_ranker_menu(cx);
        }
        if page == SettingsPage::Terminal && self.shells.is_none() {
            self.shells = Some(terminal::available_shells());
        }
        if page == SettingsPage::Updates && self.updates_unchecked() {
            self.check_for_update(false, cx);
        }
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.settings = None;
        self.ranker_menu = None;
        cx.notify();
    }

    pub(super) fn notifications_enabled(&self) -> bool {
        self.lib().setting("notify.enabled").is_none_or(|value| value != "false")
    }

    /// Whether selecting text in a conversation shows the bubble with Ask about this and Copy.
    pub(super) fn selection_bubble_enabled(&self) -> bool {
        self.lib().setting("selection.bubble").is_none_or(|value| value != "false")
    }

    fn set_flag(&mut self, key: &str, on: bool, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting(key, if on { "true" } else { "false" });
        cx.notify();
    }

    fn set_language(&mut self, lang: Lang, cx: &mut Context<Self>) {
        i18n::set_lang(lang);
        let _ = self.lib().set_setting("language", lang.id());
        self.rebuild_rows();
        cx.notify();
    }

    fn set_theme(&mut self, id: &str, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting("theme", id);
        cx.set_global(self.catalog.theme(id));
        cx.notify();
    }

    fn set_recent_count(&mut self, count: usize, cx: &mut Context<Self>) {
        self.recent_count = count;
        let _ = self.lib().set_setting("tree.recent", &count.to_string());
        self.rebuild_rows();
        cx.notify();
    }

    pub(super) fn set_grouping(&mut self, grouping: Grouping, cx: &mut Context<Self>) {
        self.grouping = grouping;
        let _ = self.lib().set_setting("grouping", grouping.id());
        self.rebuild_rows();
        cx.notify();
    }

    fn set_model(&mut self, harness: &HarnessKind, model: Option<&str>, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting(&format!("model.{}", harness.id()), model.unwrap_or(""));
        cx.notify();
    }

    /// Whether a switch of a skill may change the project's shared Claude Code settings.
    fn set_shared_settings(&mut self, policy: extensions::SharedSettings, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting("claude.shared_settings", policy.id());
        cx.notify();
    }

    /// The shell of the terminal of the window: `None` lets Bowyer pick.
    fn set_terminal_shell(&mut self, command_line: Option<String>, cx: &mut Context<Self>) {
        let _ = self.lib().set_setting("terminal.shell", command_line.as_deref().unwrap_or(""));
        launch::set_local_shell(command_line);
        cx.notify();
    }

    /// Keeps the templates in the library, where the composer reads them at the next start
    /// and the settings page right away.
    fn save_templates(&self) {
        let _ = self.lib().set_setting(templates::SETTING, &templates::encode_templates(&self.templates));
    }

    fn edit_template_field(&mut self, field: TemplateField, window: &mut Window, cx: &mut Context<Self>) {
        self.template_form.field = Some(field);
        self.template_form.error = false;
        self.template_focus.focus(window, cx);
        cx.notify();
    }

    fn edit_template(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(template) = self.templates.iter().find(|template| template.name == name).cloned() else { return };
        self.template_form.edit(&template);
        self.template_focus.focus(window, cx);
        cx.notify();
    }

    fn delete_template(&mut self, name: &str, cx: &mut Context<Self>) {
        if !templates::remove_template(&mut self.templates, name) {
            return;
        }
        self.save_templates();
        if self.template_form.original.as_deref().is_some_and(|original| original.eq_ignore_ascii_case(name)) {
            self.template_form.clear();
        }
        cx.notify();
    }

    fn save_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.template_form.name.text.clone();
        let body = self.template_form.body.text.clone();
        let original = self.template_form.original.clone();
        let mut list = self.templates.clone();
        let normalized = templates::normalize_name(&name);
        // A rename takes the old name away before the new one is saved.
        if let Some(original) = &original
            && !original.eq_ignore_ascii_case(&normalized)
        {
            templates::remove_template(&mut list, original);
        }
        if !templates::upsert_template(&mut list, &name, &body) {
            self.template_form.error = true;
            cx.notify();
            return;
        }
        self.templates = list;
        self.save_templates();
        self.template_form.clear();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn clear_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.template_form.clear();
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Keys of the template form: Escape leaves it, Tab moves between its fields, Enter in
    /// the name goes to the body, Enter in the body saves (Shift+Enter puts a line break).
    fn template_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.template_form.field else { return };
        cx.stop_propagation();
        let stroke = &event.keystroke;
        let primary = stroke.modifiers.control || stroke.modifiers.platform;
        match stroke.key.as_str() {
            "escape" => {
                self.template_form.field = None;
                self.focus.focus(window, cx);
            }
            "tab" => {
                self.template_form.field = Some(field.other());
                self.template_focus.focus(window, cx);
            }
            "enter" if primary => self.save_template(window, cx),
            "enter" if field == TemplateField::Name => {
                self.template_form.field = Some(TemplateField::Body);
                self.template_focus.focus(window, cx);
            }
            "enter" if !stroke.modifiers.shift => self.save_template(window, cx),
            _ => {
                let multiline = field == TemplateField::Body;
                self.template_form.field_mut(field).key_with_clipboard(event, multiline, cx);
                self.template_form.error = false;
            }
        }
        cx.notify();
    }

    pub(super) fn render_settings(&mut self, page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let nav = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .w(px(210.))
            .flex_none()
            .p(px(10.))
            .border_r_1()
            .border_color(theme.border)
            .child(div().px(px(10.)).pt(px(6.)).pb(px(12.)).font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t("settings")))
            .children(SettingsPage::ALL.into_iter().map(|item| {
                let chosen = item == page;
                div()
                    .id(SharedString::from(format!("settings-nav-{}", item.key())))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .text_size(px(13.))
                    .when(chosen, |this| this.bg(theme.selection_inactive).font_weight(FontWeight::MEDIUM))
                    .when(!chosen, |this| this.hover(|style| style.bg(theme.hover)))
                    .child(icon(item.icon(), &theme))
                    .child(t(item.key()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.open_settings(item, window, cx)))
            }));
        let body = match page {
            SettingsPage::General => self.settings_general(&theme, cx),
            SettingsPage::Appearance => self.settings_appearance(&theme, cx),
            SettingsPage::Sessions => self.settings_sessions(&theme, cx),
            SettingsPage::Prompts => self.settings_prompts(&theme, cx),
            SettingsPage::Harnesses => self.settings_harnesses(&theme, cx),
            SettingsPage::Hosts => self.settings_hosts(&theme, cx),
            SettingsPage::Terminal => self.settings_terminal(&theme, cx),
            SettingsPage::Search => self.settings_search(&theme, cx),
            SettingsPage::Memory => self.settings_memory(&theme, cx),
            SettingsPage::Updates => self.settings_updates(&theme, cx),
            SettingsPage::About => self.settings_about(&theme, cx),
        };
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(44.))
            .px(px(20.))
            .border_b_1()
            .border_color(theme.border)
            .child(div().font_weight(FontWeight::SEMIBOLD).text_size(px(15.)).child(t(page.key())))
            .child(
                icon_button("settings-close", "general/close", t("settings.close"), Some("Esc".into()), &theme)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_settings(cx))),
            );
        let notice = (page == SettingsPage::Harnesses).then(|| self.harness_notice.clone()).flatten().map(|(text, jump)| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .mx(px(24.))
                .mt(px(14.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(theme.island_bg)
                .border_1()
                .border_color(theme.warning_mark)
                .text_size(px(12.5))
                .child(div().flex_none().size(px(8.)).rounded_full().bg(theme.warning_mark))
                .child(div().flex_1().min_w_0().text_color(theme.text).child(text))
                .when_some(jump, |this, key| {
                    this.child(button("settings-notice-open", t("path.open"), &theme).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| this.jump_to_busy_session(key.clone(), cx),
                    )))
                })
                .child(
                    icon_button("settings-notice-close", "general/close", t("settings.close"), None, &theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.harness_notice = None;
                            cx.notify();
                        })),
                )
        });
        let content = div()
            .id("settings-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.settings_scroll)
            .child(div().max_w(px(760.)).px(px(24.)).py(px(18.)).flex().flex_col().gap(px(22.)).children(body));
        // A dialog over the window: the sessions stay behind it, a click beside it closes it.
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - 80.).clamp(480., 1040.);
        let height = (f32::from(viewport.height) - 100.).clamp(360., 820.);
        div()
            .id("settings-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.45))
            .occlude()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_settings(cx)))
            .child(
                island(&theme)
                    .id("settings-dialog")
                    .w(px(width))
                    .h(px(height))
                    .flex()
                    .flex_row()
                    .bg(theme.editor_bg)
                    .shadow(popup_shadow(&theme))
                    .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx: &mut App| cx.stop_propagation())
                    .child(nav)
                    .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(header).children(notice).child(content)),
            )
            .into_any_element()
    }

    fn settings_general(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lang = i18n::lang();
        let languages = div().flex().flex_col().gap(px(2.)).children(Lang::ALL.into_iter().map(|option| {
            let selected = option == lang;
            div()
                .id(SharedString::from(format!("settings-lang-{}", option.id())))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(30.))
                .px(px(10.))
                .rounded(px(6.))
                .when(selected, |this| this.bg(theme.selection_inactive))
                .when(!selected, |this| this.hover(|style| style.bg(theme.hover)))
                .child(div().w(px(12.)).flex_none().text_color(theme.accent).child(if selected { "✓" } else { "" }))
                .child(div().flex_none().text_size(px(13.)).child(option.label()))
                .when(option != Lang::En, |this| {
                    this.child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme.text_muted).child(option.english_name()))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_language(option, cx)))
        }));
        let notify = self.notifications_enabled();
        let tray_close = tray::close_to_tray();
        let keep_awake = self.keep_awake_enabled();
        let selection_bubble = self.selection_bubble_enabled();
        let data = self.settings_dir.clone();
        let data_text = data.to_string_lossy().into_owned();
        vec![
            group(t("settings.language"), theme).child(languages).into_any_element(),
            group("", theme)
                .child(row(
                    t("settings.notify"),
                    Some(t("settings.notify_hint")),
                    toggle("notify", notify, theme, cx, |this, on, cx| this.set_flag("notify.enabled", on, cx)),
                    theme,
                ))
                .child(row(
                    t("settings.tray_close"),
                    Some(if tray::icon_up() { t("settings.tray_close_hint") } else { t("settings.tray_none") }),
                    toggle("tray-close", tray_close, theme, cx, |this, on, cx| {
                        tray::set_close_to_tray(on);
                        this.set_flag("tray.close", on, cx);
                    }),
                    theme,
                ))
                .child(row(
                    t("settings.keep_awake"),
                    Some(t("settings.keep_awake_hint")),
                    toggle("keep-awake", keep_awake, theme, cx, |this, on, cx| {
                        this.set_flag("power.keep_awake", on, cx);
                        this.keep_awake(cx);
                    }),
                    theme,
                ))
                .child(row(
                    t("settings.selection_bubble"),
                    Some(t("settings.selection_bubble_hint")),
                    toggle("selection-bubble", selection_bubble, theme, cx, |this, on, cx| {
                        this.set_flag("selection.bubble", on, cx);
                        if !on && let Some(selection) = &mut this.selection {
                            selection.bubble = None;
                        }
                    }),
                    theme,
                ))
                .into_any_element(),
            group(t("settings.data"), theme)
                .child(row(
                    t("settings.data_folder"),
                    Some(&data_text),
                    button("settings-reveal-data", t("settings.show"), theme).on_click(move |_: &ClickEvent, _, cx: &mut App| ui_kit::reveal_path(cx, &data)).into_any_element(),
                    theme,
                ))
                .into_any_element(),
        ]
    }

    fn settings_appearance(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let current = theme.id();
        let themes = self.catalog.library().themes();
        let list = div().flex().flex_col().gap(px(2.)).children(themes.iter().enumerate().map(|(ix, item)| {
            let chosen = item.id == current;
            let id = item.id.clone();
            div()
                .id(("settings-theme", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(30.))
                .px(px(10.))
                .rounded(px(6.))
                .text_size(px(13.))
                .when(chosen, |this| this.bg(theme.selection_inactive))
                .when(!chosen, |this| this.hover(|style| style.bg(theme.hover)))
                .child(div().w(px(12.)).flex_none().text_color(theme.accent).child(if chosen { "✓" } else { "" }))
                .child(div().flex_1().min_w_0().truncate().child(item.name.clone()))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_theme(&id, cx)))
        }));
        let actions = div()
            .flex()
            .gap(px(8.))
            .child(button("settings-theme-edit", t("theme.edit"), theme).on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.close_settings(cx);
                this.open_theme_editor(window, cx);
            })))
            .child(button("settings-theme-import", t("theme.import"), theme).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.pick_theme(cx))));
        vec![group(t("settings.themes"), theme).child(list).child(actions).into_any_element()]
    }

    fn settings_sessions(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let sort = self.sort;
        let sorts = choices(
            "sort",
            SortOrder::ALL.into_iter().map(|option| (t(&format!("sort.{}", option.id())).to_owned(), option == sort, option)).collect(),
            theme,
            cx,
            |this, option, cx| this.set_sort(option, cx),
        );
        let grouping = self.grouping;
        let groupings = choices(
            "grouping",
            Grouping::ALL.into_iter().map(|option| (t(&format!("group.{}", option.id())).to_owned(), option == grouping, option)).collect(),
            theme,
            cx,
            |this, option, cx| this.set_grouping(option, cx),
        );
        let recent_count = self.recent_count;
        let recents = choices(
            "recent",
            super::RECENT_CHOICES
                .into_iter()
                .map(|n| (if n == 0 { t("settings.recent_off").to_owned() } else { n.to_string() }, n == recent_count, n))
                .collect(),
            theme,
            cx,
            |this, n, cx| this.set_recent_count(n, cx),
        );
        let min = self.keep.min;
        let compacts = choices(
            "auto-compact",
            super::auto_compact::THRESHOLDS
                .into_iter()
                .map(|usd| (if usd <= 0.0 { t("settings.recent_off").to_owned() } else { format!("${usd:.2}") }, (usd - min).abs() < 1e-9, usd))
                .collect(),
            theme,
            cx,
            |this, usd, cx| this.set_auto_compact_min(usd, cx),
        );
        let compact = self.keep.compact;
        let then = choices(
            "keep-compact",
            vec![(t("keep.compact").to_owned(), compact, true), (t("keep.let_go").to_owned(), !compact, false)],
            theme,
            cx,
            |this, compact, cx| this.set_keep_compact(compact, cx),
        );
        vec![
            group(t("settings.sessions"), theme)
                .child(row(t("settings.sort"), None, sorts, theme))
                .child(row(t("settings.grouping"), Some(t("settings.grouping_hint")), groupings, theme))
                .child(row(t("settings.recent"), Some(t("settings.recent_hint")), recents, theme))
                .child(row(t("settings.auto_compact"), Some(t("settings.auto_compact_hint")), compacts, theme))
                .child(row(t("settings.keep_compact"), Some(t("settings.keep_compact_hint")), then, theme))
                .child(row(
                    t("tree.collapse_all"),
                    None,
                    button("settings-collapse", t("settings.apply"), theme).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_collapse_all(cx))).into_any_element(),
                    theme,
                ))
                .into_any_element(),
        ]
    }

    fn settings_prompts(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows = self.templates.iter().enumerate().map(|(ix, template)| {
            let edit_name = template.name.clone();
            let delete_name = template.name.clone();
            div()
                .id(("settings-template", ix))
                .flex()
                .items_center()
                .gap(px(8.))
                .min_h(px(34.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(7.))
                .hover(|style| style.bg(theme.hover))
                .child(div().flex_none().font_family(MONO).text_size(px(12.5)).child(format!("/{}", template.name)))
                .child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme.text_muted).child(templates::preview(&template.body)))
                .child(
                    button(SharedString::from(format!("settings-template-edit-{ix}")), t("settings.template_edit"), theme)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.edit_template(&edit_name, window, cx))),
                )
                .child(
                    button(SharedString::from(format!("settings-template-delete-{ix}")), t("settings.template_delete"), theme)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.delete_template(&delete_name, cx))),
                )
        });
        let list = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .when(self.templates.is_empty(), |this| {
                this.child(div().px(px(10.)).py(px(8.)).text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.template_empty")))
            })
            .children(rows);
        let form = &self.template_form;
        let name_focused = form.field == Some(TemplateField::Name);
        let body_focused = form.field == Some(TemplateField::Body);
        let name_box = div()
            .id("settings-template-name")
            .when(name_focused, |this| this.track_focus(&self.template_focus).on_key_down(cx.listener(Self::template_key)))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.edit_template_field(TemplateField::Name, window, cx)))
            .flex()
            .items_center()
            .h(px(32.))
            .px(px(8.))
            .rounded(px(7.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(if name_focused { theme.accent } else { theme.border })
            .text_size(px(13.))
            .when(form.name.text.is_empty() && !name_focused, |this| {
                this.child(div().text_color(theme.text_muted).child(t("settings.template_name_hint")))
            })
            .when(!form.name.text.is_empty() || name_focused, |this| {
                this.children(text_field_children(&form.name, theme.text, theme.text, super::text_selection(theme), theme.caret, 16., name_focused))
            });
        let body_box = div()
            .id("settings-template-body")
            .when(body_focused, |this| this.track_focus(&self.template_focus).on_key_down(cx.listener(Self::template_key)))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.edit_template_field(TemplateField::Body, window, cx)))
            .flex()
            .flex_col()
            .min_h(px(70.))
            .max_h(px(160.))
            .overflow_y_scroll()
            .px(px(8.))
            .py(px(6.))
            .rounded(px(7.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(if body_focused { theme.accent } else { theme.border })
            .text_size(px(13.))
            .when(form.body.text.is_empty() && !body_focused, |this| {
                this.child(div().text_color(theme.text_muted).child(t("settings.template_body_hint")))
            })
            .when(!form.body.text.is_empty() || body_focused, |this| {
                this.children(text_field_lines(&form.body, theme.text, theme.text, super::text_selection(theme), theme.caret, 18., body_focused))
            });
        let heading = match &form.original {
            Some(name) => t("settings.template_editing").replace("{name}", name),
            None => t("settings.template_new").to_owned(),
        };
        let form_box = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(10.))
            .rounded(px(8.))
            .bg(theme.main_bg)
            .border_1()
            .border_color(theme.border)
            .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(heading))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().text_size(px(11.5)).text_color(theme.text_muted).child(t("settings.template_name")))
                    .child(name_box),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().text_size(px(11.5)).text_color(theme.text_muted).child(t("settings.template_body")))
                    .child(body_box),
            )
            .when(form.error, |this| this.child(div().text_size(px(11.5)).text_color(theme.error).child(t("settings.template_invalid"))))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(button("settings-template-save", t("settings.template_save"), theme).on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.save_template(window, cx),
                    )))
                    .child(button("settings-template-clear", t("settings.template_cancel"), theme).on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| this.clear_template(window, cx),
                    ))),
            );
        vec![
            group(t("settings.prompts"), theme)
                .child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.prompts_hint")))
                .child(list)
                .child(form_box)
                .into_any_element(),
        ]
    }

    fn settings_harnesses(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let harnesses = super::new_session::HARNESSES;
        let local = model::EnvId::local();
        self.want_versions(&local, false, cx);
        self.watch_missing_harnesses(cx);
        let checking = self.versions_busy(&local);
        let check_label = if checking { t("harness.checking") } else { t("menu.check_versions") };
        let mut blocks: Vec<AnyElement> = vec![
            div()
                .flex()
                .justify_end()
                .child(
                    button("settings-harnesses-check", check_label, theme)
                        .when(!checking, |this| {
                            this.on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.check_versions(&model::EnvId::local(), cx)))
                        }),
                )
                .into_any_element(),
        ];
        blocks.extend(harnesses
            .into_iter()
            .map(|harness| {
                let found = find_program(harness_program(&harness));
                let place = match &found {
                    Some(path) => path.to_string_lossy().into_owned(),
                    None => t("settings.not_found").replace("{program}", harness_program(&harness)),
                };
                let current = self.default_model(&harness);
                let models: Vec<(String, bool, Option<&'static str>)> = model_presets(&harness)
                    .iter()
                    .map(|preset| (preset.unwrap_or(t("model.default")).to_owned(), preset.map(str::to_owned) == current, *preset))
                    .collect();
                let id: &'static str = match harness {
                    HarnessKind::Claude => "model-claude",
                    HarnessKind::Codex => "model-codex",
                    HarnessKind::OpenCode => "model-opencode",
                    HarnessKind::Pi => "model-pi",
                    HarnessKind::Antigravity => "model-antigravity",
                    _ => "model-deepseek",
                };
                let chooser = harness.clone();
                let version = self.version_mark(
                    &model::EnvId::local(),
                    &harness,
                    SharedString::from(format!("settings-update-{}", harness.id())),
                    true,
                    true,
                    cx,
                );
                let mut block = group(harness.label(), theme).child(row(
                    t("settings.program"),
                    None,
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .children(version)
                        .child(
                            div()
                                .max_w(px(300.))
                                .truncate()
                                .font_family(MONO)
                                .text_size(px(12.))
                                .text_color(if found.is_some() { theme.text_secondary } else { theme.warning_mark })
                                .child(place),
                        )
                        .into_any_element(),
                    theme,
                ));
                if models.len() > 1 {
                    block = block.child(row(
                        t("settings.model"),
                        Some(t("settings.model_hint")),
                        choices(id, models, theme, cx, move |this, model, cx| this.set_model(&chooser, model, cx)),
                        theme,
                    ));
                }
                block.into_any_element()
            }));
        let shared = extensions::SharedSettings::from_setting(self.lib().setting("claude.shared_settings").as_deref());
        let values = choices(
            "shared-settings",
            extensions::SharedSettings::ALL.into_iter().map(|policy| (t(policy.key()).to_owned(), policy == shared, policy)).collect(),
            theme,
            cx,
            |this, policy, cx| this.set_shared_settings(policy, cx),
        );
        blocks.push(
            group(t("settings.claude"), theme)
                .child(row(t("settings.shared_skill"), Some(t("settings.shared_skill_hint")), values, theme))
                .into_any_element(),
        );
        blocks
    }

    fn settings_hosts(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        // The hosts themselves are kept in their own dialog; here what Claude Code runs as on
        // this computer, and the way there.
        let here = self.login_line(&model::EnvId::local()).map(|who| (t("plan.login").replace("{who}", &who), self.pays_by_key(&model::EnvId::local())));
        let hosts: Vec<String> = self.ssh_hosts.iter().map(|ssh| ssh.host.clone()).collect();
        let summary = if hosts.is_empty() { t("settings.no_hosts").to_owned() } else { hosts.join(", ") };
        vec![
            group(t("settings.hosts"), theme)
                .child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.hosts_hint")))
                .children(here.map(|(line, keyed)| div().text_size(px(12.)).text_color(if keyed { theme.warning_mark } else { theme.text_secondary }).child(format!("{} — {line}", t("local")))))
                .child(div().text_size(px(12.5)).child(summary))
                .child(div().flex().child(button("settings-host-manage", t("settings.manage_hosts"), theme).on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.close_settings(cx);
                    this.open_ssh_hosts(false, window, cx);
                }))))
                .into_any_element(),
        ]
    }

    fn settings_terminal(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let chosen = self.lib().setting("terminal.shell").filter(|value| !value.is_empty());
        let mut options: Vec<(String, bool, Option<String>)> = vec![(t("settings.shell_auto").to_owned(), chosen.is_none(), None)];
        for shell in self.shells.clone().unwrap_or_default() {
            let selected = chosen.as_deref() == Some(shell.command_line.as_str());
            options.push((shell.name.clone(), selected, Some(shell.command_line.clone())));
        }
        let list = div().flex().flex_col().gap(px(2.)).children(options.into_iter().enumerate().map(|(ix, (label, selected, line))| {
            let detail = line.clone().unwrap_or_default();
            div()
                .id(("settings-shell", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .min_h(px(30.))
                .px(px(10.))
                .rounded(px(6.))
                .when(selected, |this| this.bg(theme.selection_inactive))
                .when(!selected, |this| this.hover(|style| style.bg(theme.hover)))
                .child(div().w(px(12.)).flex_none().text_color(theme.accent).child(if selected { "✓" } else { "" }))
                .child(div().flex_none().text_size(px(13.)).child(label))
                .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(11.)).text_color(theme.text_muted).child(detail))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_terminal_shell(line.clone(), cx)))
        }));
        vec![
            group(t("settings.shell"), theme)
                .child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.shell_hint")))
                .child(list)
                .into_any_element(),
        ]
    }

    fn settings_search(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            group(t("settings.ranker"), theme)
                .child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.ranker_hint")))
                .children(self.render_ranker_menu(theme, cx))
                .into_any_element(),
        ]
    }

    fn settings_memory(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let on = self.memory_enabled();
        let commands: Vec<AnyElement> = [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::OpenCode]
            .into_iter()
            .filter_map(|harness| super::memory_view::connect_command(&harness).map(|command| (harness.label().to_owned(), command)))
            .enumerate()
            .map(|(ix, (label, command))| {
                let copy = command.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(12.5))
                            .child(label)
                            .child(button(SharedString::from(format!("settings-mcp-copy-{ix}")), t("code.copy"), theme).on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                    this.status = Some(t("code.copied").to_owned());
                                    cx.notify();
                                },
                            ))),
                    )
                    .child(super::code_box(&command, theme))
                    .into_any_element()
            })
            .collect();
        vec![
            group(t("settings.memory"), theme)
                .child(row(
                    t("settings.memory_on"),
                    Some(t("settings.memory_hint")),
                    toggle("memory", on, theme, cx, |this, _, cx| this.toggle_memory(cx)),
                    theme,
                ))
                .child(row(
                    t("settings.digests"),
                    Some(t("settings.digests_hint")),
                    button("settings-digests", t("settings.digests_run"), theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.build_digests(cx)))
                        .into_any_element(),
                    theme,
                ))
                .into_any_element(),
            group(t("settings.mcp"), theme)
                .child(div().text_size(px(12.5)).text_color(theme.text_muted).child(t("settings.mcp_hint")))
                .children(commands)
                .into_any_element(),
        ]
    }

    fn settings_about(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let licenses = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("licenses"))).filter(|dir| dir.is_dir());
        let _ = cx;
        let mut block = group(super::APP_NAME, theme)
            .child(row(t("settings.version"), None, div().font_family(MONO).child(env!("CARGO_PKG_VERSION")).into_any_element(), theme))
            .child(row(t("settings.license"), Some(t("settings.license_hint")), div().child("GPL-3.0-or-later").into_any_element(), theme));
        if let Some(dir) = licenses {
            block = block.child(row(
                t("settings.notices"),
                None,
                button("settings-licenses", t("settings.show"), theme).on_click(move |_: &ClickEvent, _, cx: &mut App| ui_kit::reveal_path(cx, &dir)).into_any_element(),
                theme,
            ));
        }
        vec![block.into_any_element()]
    }
}

// Pieces ---------------------------------------------------------------------------------

/// A titled block of settings.
fn group(title: &str, theme: &Theme) -> Div {
    div().flex().flex_col().gap(px(12.)).when(!title.is_empty(), |this| {
        this.child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(theme.text).child(title.to_owned()))
    })
}

/// One setting: its name and hint on the left, its control on the right.
fn row(title: &str, hint: Option<&str>, control: AnyElement, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(16.))
        .py(px(4.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_size(px(13.)).child(title.to_owned()))
                .when_some(hint, |this, hint| this.child(div().text_size(px(11.5)).text_color(theme.text_muted).child(hint.to_owned()))),
        )
        .child(div().flex_none().child(control))
}

/// A plain button with a label.
fn button(id: impl Into<ElementId>, label: &str, theme: &Theme) -> Stateful<Div> {
    let hover = theme.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(26.))
        .px(px(12.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(12.5))
        .hover(move |style| style.bg(hover))
        .child(label.to_owned())
}

/// A switch that calls `set` with the new state.
fn toggle(
    id: &'static str,
    on: bool,
    theme: &Theme,
    cx: &mut Context<Shell>,
    set: impl Fn(&mut Shell, bool, &mut Context<Shell>) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(format!("settings-toggle-{id}")))
        .cursor_pointer()
        .child(switch(on, true, theme))
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| set(this, !on, cx)))
        .into_any_element()
}

/// One choice out of a few, as joined buttons.
fn choices<T: Clone + 'static>(
    id: &'static str,
    options: Vec<(String, bool, T)>,
    theme: &Theme,
    cx: &mut Context<Shell>,
    choose: impl Fn(&mut Shell, T, &mut Context<Shell>) + Clone + 'static,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(8.))
        .bg(theme.main_bg)
        .border_1()
        .border_color(theme.border)
        .children(options.into_iter().enumerate().map(|(ix, (label, selected, value))| {
            let choose = choose.clone();
            div()
                .id(SharedString::from(format!("settings-{id}-{ix}")))
                .h(px(24.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .text_size(px(12.))
                .when(selected, |this| this.bg(theme.accent).text_color(theme.over_accent))
                .when(!selected, |this| this.text_color(theme.text_secondary).hover(|style| style.bg(theme.hover)))
                .child(label)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| choose(this, value.clone(), cx)))
        }))
        .into_any_element()
}
