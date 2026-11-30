//! One window with one [`TextField`] wired to the system's text input service, for the
//! checks only hands can make:
//!
//! ```text
//! cargo run -p ui-kit --example text_input
//! ```
//!
//! - Japanese, Chinese or Korean through the system IME: the reading shows underlined
//!   while it is open, the list of candidates should stand at the caret, and picking one
//!   should leave the chosen characters and no underline.
//! - Latin typing, to see that no character goes in twice.
//! - The caret and the selection in the Arabic and the Hebrew the window starts with.
//!
//! The line under the field shows what the field believes: the bytes, the UTF-16 units,
//! the caret and the open composition.

use ui_kit::prelude::*;
use ui_kit::*;

/// The text the window starts with: Latin, Arabic, Hebrew and a character outside the
/// BMP, so the counts under the field are worth reading.
const SEEDED: &str = "Latin, العربية, עברית, 😀\nType here: 日本語, 中文, 한국어";

struct Pad {
    field: TextField,
    focus: FocusHandle,
}

impl TextFieldView for Pad {
    fn text_field(&mut self) -> &mut TextField {
        &mut self.field
    }

    fn text_field_multiline(&self) -> bool {
        true
    }
}

impl Pad {
    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // The printable keys belong to the input service, which sends them as text.
        if self.field.key_as_text_input(event, true, cx) {
            cx.notify();
            cx.stop_propagation();
        }
    }
}

impl Render for Pad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<Theme>();
        let focused = self.focus.is_focused(window);
        let (text, layout) = text_field_wrapped(
            &self.field,
            theme.text,
            theme.over_accent,
            theme.selection,
            theme.caret,
            22.,
            focused,
        );
        let click_layout = layout.clone();
        let drag_layout = layout.clone();
        let marked = match self.field.marked_utf16() {
            Some(range) => format!("composing {}..{}", range.start, range.end),
            None => "no composition".to_owned(),
        };
        let state = format!(
            "{} bytes, {} UTF-16 units, caret at byte {}, {marked}",
            self.field.text.len(),
            self.field.utf16_len(),
            self.field.caret(),
        );

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .bg(theme.main_bg)
            .text_color(theme.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .child(
                div()
                    .id("pad")
                    .relative()
                    .flex_1()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(if focused { theme.caret } else { theme.border })
                    .bg(theme.editor_bg)
                    .cursor_text()
                    .child(text)
                    // Hands the window the input handler while painting, over the text, so
                    // the IME puts its list of candidates at the caret.
                    .child(text_input(&self.focus, cx.entity(), Some(layout)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            let at = text_index_at(&click_layout, event.position);
                            match event.click_count {
                                2 => this.field.select_word_at(at),
                                count if count >= 3 => this.field.select_line_at(at),
                                _ if event.modifiers.shift => this.field.select_to(at),
                                _ => this.field.set_caret(at),
                            }
                            this.focus.focus(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            let at = text_index_at(&drag_layout, event.position);
                            if at != this.field.caret() {
                                this.field.select_to(at);
                                cx.notify();
                            }
                        }
                    })),
            )
            .child(div().text_sm().text_color(theme.text_muted).child(state))
    }
}

fn main() {
    ui_kit::app().run(|cx: &mut App| {
        ui_kit::init(true, cx);
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Text input".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(200.), px(160.)),
                size: size(px(760.), px(420.)),
            })),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                Pad {
                    field: TextField::from_text(SEEDED),
                    focus,
                }
            })
        })
        .expect("the window opens");
        cx.activate(true);
    });
}
