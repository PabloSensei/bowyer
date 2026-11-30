//! The bridge between a [`TextField`] and the platform's text input service, which is
//! what lets Japanese, Chinese and Korean be composed in a field: the system collects the
//! keys, offers a list of candidates, and sends the text, not the keys.
//!
//! A view with a field puts [`text_input`] over the area its text occupies and implements
//! [`TextFieldView`]. Two things follow from that and are easy to get wrong:
//!
//! - The window has to be handed the handler while it paints, which is why [`text_input`]
//!   is a canvas and not a plain element.
//! - The field must then take its text from the service only: use
//!   [`TextField::key_as_text_input`] in place of [`TextField::key_with_clipboard`], or
//!   what is typed goes in twice on Windows.

use std::ops::Range;

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::text_field::TextField;

/// A view with one text field that the platform's input service writes into.
pub trait TextFieldView: 'static + Sized {
    /// The field the service writes into: the focused one, when the view has several.
    fn text_field(&mut self) -> &mut TextField;

    /// Whether that field takes new lines.
    fn text_field_multiline(&self) -> bool {
        false
    }

    /// Runs after the service changed the text. A redraw is already asked for, so this is
    /// for what else the view keeps in step: a list of completions, the scroll.
    fn text_field_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
}

/// Hands the window the input handler of `view`'s text field. Put it over the area the
/// text occupies, as that area is where the IME shows its list of candidates, and give it
/// the layout of [`crate::text_field_wrapped`] so the list can go at the caret rather than
/// at a corner.
///
/// ```ignore
/// let (text, layout) = text_field_wrapped(&self.field, …);
/// div()
///     .relative()
///     .track_focus(&self.focus)
///     .child(text)
///     .child(text_input(&self.focus, cx.entity(), Some(layout)))
/// ```
pub fn text_input<V: TextFieldView>(
    focus: &FocusHandle,
    view: Entity<V>,
    layout: Option<TextLayout>,
) -> impl IntoElement {
    let focus = focus.clone();
    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            window.handle_input(
                &focus,
                TextFieldInput {
                    view,
                    bounds,
                    layout,
                },
                cx,
            );
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The platform's side of a [`TextField`]: offsets in UTF-16 code units, text instead of
/// keys, and a composition that stays unconfirmed until the IME says otherwise. Built by
/// [`text_input`] for one frame.
struct TextFieldInput<V: TextFieldView> {
    view: Entity<V>,
    /// The area the text occupies, for the fallback position of the candidate list.
    bounds: Bounds<Pixels>,
    /// The layout of the drawn text, for the position of the caret in the window.
    layout: Option<TextLayout>,
}

impl<V: TextFieldView> TextFieldInput<V> {
    /// Reads the field. The platform asks about it outside any edit, so nothing is
    /// notified here.
    fn read<R>(&mut self, cx: &mut App, read: impl FnOnce(&mut TextField) -> R) -> R {
        self.view.update(cx, |view, _| read(view.text_field()))
    }

    /// Changes the field and tells the view, which redraws and catches up.
    fn edit(&mut self, window: &mut Window, cx: &mut App, edit: impl FnOnce(&mut TextField, bool)) {
        self.view.update(cx, |view, cx| {
            let multiline = view.text_field_multiline();
            edit(view.text_field(), multiline);
            cx.notify();
            view.text_field_changed(window, cx);
        });
    }
}

impl<V: TextFieldView> InputHandler for TextFieldInput<V> {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.read(cx, |field| {
            Some(UTF16Selection {
                range: field.selection_utf16(),
                reversed: field.selection_reversed(),
            })
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.read(cx, |field| field.marked_utf16())
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let (text, range) = self.read(cx, |field| field.input_text(range_utf16))?;
        adjusted.replace(range);
        Some(text)
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let text = text.to_owned();
        self.edit(window, cx, move |field, multiline| {
            field.input_replace(range_utf16, &text, multiline);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let text = text.to_owned();
        self.edit(window, cx, move |field, multiline| {
            field.input_mark(range_utf16, &text, selected_utf16, multiline);
        });
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.edit(window, cx, |field, _| field.input_unmark());
    }

    /// Where the IME puts its list of candidates: at the caret, so the list follows what
    /// is being typed instead of sitting in a corner of the field.
    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let byte = self.read(cx, |field| field.utf16_to_byte(range_utf16.start));
        let Some(layout) = &self.layout else {
            return Some(Bounds::new(
                self.bounds.origin,
                size(px(2.), self.bounds.size.height),
            ));
        };
        let line_height = layout.line_height();
        let at = layout
            .position_for_index(byte)
            .unwrap_or(self.bounds.origin);
        Some(Bounds::new(at, size(px(2.), line_height)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        let byte = self.layout.as_ref()?.index_for_position(point).ok()?;
        Some(self.read(cx, |field| field.byte_to_utf16(byte)))
    }

    fn text_length_utf16(&mut self, _: &mut Window, cx: &mut App) -> Option<usize> {
        Some(self.read(cx, |field| field.utf16_len()))
    }
}
