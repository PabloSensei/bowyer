//! The first screen of a window that has no sessions yet: what Bowyer is, which harnesses
//! this computer has (with the command that installs one that is missing), and the way to a
//! first session or a first SSH host.

use model::EnvId;
use ui_kit::prelude::*;
use ui_kit::*;

use super::new_session::{HARNESSES, install_command};
use super::{APP_NAME, MONO, Shell, critter, harness_color, logo};
use crate::i18n::t;

impl Shell {
    /// Whether the window shows the welcome: no session anywhere, and no scan still looking.
    pub(super) fn shows_welcome(&self) -> bool {
        self.open.is_none() && !self.loading && self.load_error.is_none() && self.summaries.is_empty() && self.scanning == 0
    }

    pub(super) fn render_welcome(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.global::<Theme>();
        let local = EnvId::local();
        self.want_versions(&local, false, cx);
        let found = self.harness_versions.found(&local).cloned();
        let rows = HARNESSES.iter().enumerate().map(|(ix, harness)| {
            let state = found.as_ref().map(|found| found.get(harness));
            let (status, color) = match state {
                None => (t("welcome.looking").to_owned(), theme.text_muted),
                Some(Some(version)) => (version.as_deref().map_or_else(|| t("welcome.installed").to_owned(), |v| format!("{} {v}", t("welcome.installed"))), theme.success),
                Some(None) => (t("welcome.missing").to_owned(), theme.text_muted),
            };
            let command = matches!(state, Some(None)).then(|| install_command(harness, cfg!(windows))).flatten();
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(30.))
                .child(critter(harness, harness_color(harness), 14.))
                .child(div().w(px(120.)).flex_none().text_size(px(13.)).child(harness.label().to_owned()))
                .child(div().w(px(150.)).flex_none().truncate().text_size(px(12.)).text_color(color).child(status))
                .when_some(command, |this, command| {
                    this.child(
                        div()
                            .id(("welcome-install", ix))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(5.))
                            .bg(theme.island_bg)
                            .font_family(MONO)
                            .text_size(px(11.5))
                            .text_color(theme.text_secondary)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.hover))
                            .tooltip(|_, cx| tooltip(t("welcome.copy_install"), None, cx))
                            .child(command)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(command.to_owned()));
                                this.status = Some(t("code.copied").to_owned());
                                cx.notify();
                            })),
                    )
                })
        });
        let action = |id: &'static str, label: &str, primary: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .h(px(32.))
                .px(px(16.))
                .rounded(px(7.))
                .text_size(px(13.))
                .cursor_pointer()
                .when(primary, |this| this.bg(theme.accent).text_color(theme.over_accent).font_weight(FontWeight::SEMIBOLD))
                .when(!primary, |this| this.border_1().border_color(theme.border).hover(|style| style.bg(theme.hover)))
                .child(label.to_owned())
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(
                div()
                    .max_w(px(560.))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .child(div().flex().items_center().gap(px(14.)).child(logo(48.)).child(
                        div().text_size(px(22.)).font_weight(FontWeight::SEMIBOLD).child(t("welcome.title").replace("{app}", APP_NAME)),
                    ))
                    .child(div().text_color(theme.text_secondary).child(t("welcome.text")))
                    .child(div().flex().flex_col().children(rows))
                    .child(
                        div()
                            .flex()
                            .gap(px(10.))
                            .child(action("welcome-new", t("welcome.new"), true).on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_new_session(window, cx))))
                            .child(action("welcome-ssh", t("welcome.ssh"), false).on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                if this.ssh_form.is_none() {
                                    this.toggle_ssh_form(window, cx);
                                }
                            }))),
                    )
                    .child(div().text_size(px(12.)).text_color(theme.text_muted).child(t("welcome.later"))),
            )
            .into_any_element()
    }
}

