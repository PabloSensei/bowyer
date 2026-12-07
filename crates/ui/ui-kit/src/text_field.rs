//! A one-line edit: text, a caret and a selection. Tool windows and the find bar use it,
//! so Ctrl+A, the shift keys, Backspace and the clipboard behave the same everywhere.

use std::ops::Range;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;

/// Typed text with a caret and an anchor. Offsets are bytes on character boundaries.
#[derive(Clone, Debug, Default)]
pub struct TextField {
    pub text: String,
    caret: usize,
    /// The other end of the selection; equal to `caret` when nothing is selected.
    anchor: usize,
    /// The states before the edits, the latest last, for Ctrl+Z; and the ones undone, for
    /// Ctrl+Y.
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The kind of the last edit: typing and deleting in a row undo together.
    last_edit: Option<EditKind>,
    /// The bytes of the text the input service has put in but not confirmed: the reading an
    /// IME is composing. `None` while no composition is open. See [`TextField::input_mark`].
    marked: Option<Range<usize>>,
    /// Where Up and Down aim on screen: the caret they left and the x they keep, so a run of
    /// them over shorter lines comes back to the same column.
    goal: Option<(usize, Pixels)>,
}

/// The text, caret and anchor of a field at one moment.
#[derive(Clone, Debug)]
struct Snapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

/// Edits that run together into one step of undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    Other,
}

/// How many steps of undo a field keeps.
const UNDO_STEPS: usize = 200;

impl TextField {
    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let caret = text.len();
        Self {
            text,
            caret,
            anchor: caret,
            ..Default::default()
        }
    }

    /// Keeps the state before an edit of `kind`. A run of typing (up to a space or a new
    /// line) or of deleting is one step.
    fn record(&mut self, kind: EditKind) {
        let joins = kind != EditKind::Other && self.last_edit == Some(kind) && !self.has_selection();
        self.last_edit = Some(kind);
        self.redo.clear();
        if joins {
            return;
        }
        self.undo.push(Snapshot {
            text: self.text.clone(),
            caret: self.caret,
            anchor: self.anchor,
        });
        if self.undo.len() > UNDO_STEPS {
            self.undo.remove(0);
        }
    }

    fn restore(&mut self, snapshot: Snapshot) -> Snapshot {
        let now = Snapshot {
            text: std::mem::replace(&mut self.text, snapshot.text),
            caret: self.caret,
            anchor: self.anchor,
        };
        self.caret = snapshot.caret.min(self.text.len());
        self.anchor = snapshot.anchor.min(self.text.len());
        self.last_edit = None;
        self.marked = None;
        now
    }

    /// Takes back the last edit; false when there is none.
    pub fn undo(&mut self) -> bool {
        let Some(before) = self.undo.pop() else {
            return false;
        };
        let now = self.restore(before);
        self.redo.push(now);
        true
    }

    /// Makes the last undone edit again; false when there is none.
    pub fn redo(&mut self) -> bool {
        let Some(after) = self.redo.pop() else {
            return false;
        };
        let now = self.restore(after);
        self.undo.push(now);
        true
    }

    /// Moves the caret and keeps the anchor: a drag of the mouse, or Shift+click.
    pub fn select_to(&mut self, caret: usize) {
        self.caret = self.boundary(caret);
        self.last_edit = None;
        self.marked = None;
    }

    /// Selects the word around `at`, or the one character there when it is no word.
    pub fn select_word_at(&mut self, at: usize) {
        let word = word_around(&self.text, at);
        self.select_range(word.start, word.end);
    }

    /// Selects the line around `at`.
    pub fn select_line_at(&mut self, at: usize) {
        let line = line_around(&self.text, at);
        self.select_range(line.start, line.end);
    }

    /// Selects from `anchor` to `caret`, the caret where it is drawn.
    pub fn select_range(&mut self, anchor: usize, caret: usize) {
        self.anchor = self.boundary(anchor);
        self.caret = self.boundary(caret);
        self.last_edit = None;
        self.marked = None;
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn set_caret(&mut self, caret: usize) {
        let caret = self.boundary(caret);
        self.caret = caret;
        self.anchor = caret;
        self.last_edit = None;
        self.marked = None;
    }

    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.caret
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
        self.marked = None;
    }

    /// Replaces the selection, or puts `text` at the caret, and leaves the caret after it.
    /// One step of undo.
    pub fn insert_text(&mut self, text: &str) {
        self.record(EditKind::Other);
        self.insert(text);
    }

    /// Typed text: a run of it is one step of undo, up to a space or a new line.
    fn type_text(&mut self, text: &str) {
        let breaks = text.chars().any(char::is_whitespace);
        self.record(if breaks { EditKind::Other } else { EditKind::Typing });
        self.insert(text);
        if breaks {
            self.last_edit = None;
        }
    }

    fn insert(&mut self, text: &str) {
        self.marked = None;
        let range = self.selection();
        self.text.replace_range(range.clone(), text);
        self.caret = range.start + text.len();
        self.anchor = self.caret;
    }

    /// Removes the selection, or one character before the caret.
    pub fn backspace(&mut self, word: bool) {
        if self.caret == 0 && !self.has_selection() {
            return;
        }
        self.record(if word || self.has_selection() { EditKind::Other } else { EditKind::Deleting });
        if self.delete_selection() {
            return;
        }
        let start = if word {
            self.previous_word(self.caret)
        } else {
            self.previous_boundary(self.caret)
        };
        self.marked = None;
        self.text.replace_range(start..self.caret, "");
        self.caret = start;
        self.anchor = start;
    }

    /// Removes the selection, or one character after the caret.
    pub fn delete(&mut self, word: bool) {
        if self.caret == self.text.len() && !self.has_selection() {
            return;
        }
        self.record(if word || self.has_selection() { EditKind::Other } else { EditKind::Deleting });
        if self.delete_selection() {
            return;
        }
        let end = if word {
            self.next_word(self.caret)
        } else {
            self.next_boundary(self.caret)
        };
        self.marked = None;
        self.text.replace_range(self.caret..end, "");
        self.anchor = self.caret;
    }

    fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        self.marked = None;
        let range = self.selection();
        self.text.replace_range(range.clone(), "");
        self.caret = range.start;
        self.anchor = range.start;
        true
    }

    fn boundary(&self, at: usize) -> usize {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    fn previous_boundary(&self, at: usize) -> usize {
        self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self, at: usize) -> usize {
        at + self.text[at..].chars().next().map_or(0, char::len_utf8)
    }

    fn word_char(character: char) -> bool {
        word_char(character)
    }

    /// The start of the word before `at`, skipping the spaces between words.
    fn previous_word(&self, at: usize) -> usize {
        let mut at = at;
        while at > 0 {
            let previous = self.previous_boundary(at);
            let character = self.text[previous..at].chars().next().unwrap_or(' ');
            if Self::word_char(character) {
                break;
            }
            at = previous;
        }
        while at > 0 {
            let previous = self.previous_boundary(at);
            let character = self.text[previous..at].chars().next().unwrap_or(' ');
            if !Self::word_char(character) {
                break;
            }
            at = previous;
        }
        at
    }

    /// The end of the word after `at`, skipping the characters between words.
    fn next_word(&self, at: usize) -> usize {
        let mut at = at;
        while at < self.text.len() {
            let character = self.text[at..].chars().next().unwrap_or(' ');
            if Self::word_char(character) {
                break;
            }
            at = self.next_boundary(at);
        }
        while at < self.text.len() {
            let character = self.text[at..].chars().next().unwrap_or(' ');
            if !Self::word_char(character) {
                break;
            }
            at = self.next_boundary(at);
        }
        at
    }

    fn move_to(&mut self, to: usize, shift: bool) {
        if !shift {
            self.anchor = to;
        }
        self.caret = to;
        self.last_edit = None;
        self.marked = None;
    }

    fn move_left(&mut self, word: bool, shift: bool) {
        if !shift && self.has_selection() {
            let start = self.selection().start;
            self.move_to(start, false);
            return;
        }
        let to = if word {
            self.previous_word(self.caret)
        } else {
            self.previous_boundary(self.caret)
        };
        self.move_to(to, shift);
    }

    fn move_right(&mut self, word: bool, shift: bool) {
        if !shift && self.has_selection() {
            let end = self.selection().end;
            self.move_to(end, false);
            return;
        }
        let to = if word {
            self.next_word(self.caret)
        } else {
            self.next_boundary(self.caret)
        };
        self.move_to(to, shift);
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |index| index + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |index| at + index)
    }

    /// Editing keys. `multiline` lets Enter add a line and Up/Down move between lines.
    /// Clipboard keys are in [`TextField::key_with_clipboard`]. Returns whether the key
    /// was taken.
    pub fn key(&mut self, event: &KeyDownEvent, multiline: bool) -> bool {
        self.keys(event, multiline, false)
    }

    /// `text_input` is for a field an input handler drives (see [`crate::text_input`]): the
    /// printable keys are left to the platform, which sends them as text.
    fn keys(&mut self, event: &KeyDownEvent, multiline: bool, text_input: bool) -> bool {
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        let primary = modifiers.control || modifiers.platform;
        let shift = modifiers.shift;
        match stroke.key.as_str() {
            "backspace" if !modifiers.alt => self.backspace(primary),
            "delete" if !modifiers.alt => self.delete(primary),
            "left" if !modifiers.alt => self.move_left(primary, shift),
            "right" if !modifiers.alt => self.move_right(primary, shift),
            "home" if !modifiers.alt => {
                let to = self.line_start(self.caret);
                self.move_to(to, shift);
            }
            "end" if !modifiers.alt => {
                let to = self.line_end(self.caret);
                self.move_to(to, shift);
            }
            "up" if multiline && !primary && !modifiers.alt => {
                self.vertical(-1, shift);
            }
            "down" if multiline && !primary && !modifiers.alt => {
                self.vertical(1, shift);
            }
            "a" if primary && !modifiers.alt => self.select_all(),
            "z" if primary && !modifiers.alt && !shift => {
                self.undo();
            }
            "z" | "y" if primary && !modifiers.alt => {
                self.redo();
            }
            "enter" if multiline && !primary && !modifiers.alt => {
                self.type_text("\n");
            }
            _ => {
                if primary || modifiers.alt {
                    return false;
                }
                let Some(text) = &stroke.key_char else {
                    return false;
                };
                // The platform sends every printable key of a field with an input handler to
                // [`TextField::input_replace`] as well. Taking it here too would double the
                // character on Windows, where it comes whether or not the key was taken, and
                // would keep it from the IME on macOS and Linux, which ask the input handler
                // only about the keys no one took.
                if text_input {
                    return false;
                }
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                if text.is_empty() || text.chars().any(char::is_control) && !multiline {
                    return false;
                }
                self.type_text(&text);
            }
        }
        true
    }

    /// The field as a password field shows it: a `•` for every character, with the caret
    /// and the selection where they are in the text.
    pub fn masked(&self) -> TextField {
        let dots = |byte: usize| self.text[..byte].chars().count() * '•'.len_utf8();
        TextField {
            text: "•".repeat(self.text.chars().count()),
            caret: dots(self.caret),
            anchor: dots(self.anchor),
            ..Default::default()
        }
    }

    /// [`TextField::key`] plus Ctrl+C, Ctrl+X and Ctrl+V through the clipboard.
    pub fn key_with_clipboard(
        &mut self,
        event: &KeyDownEvent,
        multiline: bool,
        cx: &mut App,
    ) -> bool {
        self.clipboard_keys(event, multiline, cx, false)
    }

    /// [`TextField::key_with_clipboard`] for a field whose text the platform's input service
    /// puts in, through a handler the window was handed (see [`crate::text_input`]). The
    /// printable keys are left to that service, so what is typed goes in once; the editing
    /// keys, the shift keys and the clipboard work as they do everywhere else.
    pub fn key_as_text_input(
        &mut self,
        event: &KeyDownEvent,
        multiline: bool,
        cx: &mut App,
    ) -> bool {
        self.clipboard_keys(event, multiline, cx, true)
    }

    fn clipboard_keys(
        &mut self,
        event: &KeyDownEvent,
        multiline: bool,
        cx: &mut App,
        text_input: bool,
    ) -> bool {
        let stroke = &event.keystroke;
        let modifiers = stroke.modifiers;
        if (modifiers.control || modifiers.platform) && !modifiers.alt {
            match stroke.key.as_str() {
                "c" => {
                    if self.has_selection() {
                        let text = self.selected_text().to_owned();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    return true;
                }
                "x" => {
                    if self.has_selection() {
                        let text = self.selected_text().to_owned();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.backspace(false);
                    }
                    return true;
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        if !multiline {
                            let line = text.lines().next().unwrap_or("");
                            self.insert_text(line);
                        } else {
                            let text = text.replace("\r\n", "\n").replace('\r', "\n");
                            self.insert_text(&text);
                        }
                    }
                    return true;
                }
                _ => {}
            }
        }
        self.keys(event, multiline, text_input)
    }

    // The platform's input service: an IME composing Japanese, Chinese or Korean, a
    // handwriting panel, and on Windows ordinary typing as well. It speaks offsets in UTF-16
    // code units into the whole text, while a field keeps bytes of UTF-8, so every offset
    // that crosses the border is converted. A handler handed to the window calls these; see
    // [`crate::text_input`].

    /// The whole text in UTF-16 code units.
    pub fn utf16_len(&self) -> usize {
        self.text.encode_utf16().count()
    }

    /// The UTF-16 offset of a byte. A byte inside a character counts as its end, so no half
    /// of a surrogate pair can come out of this.
    pub fn byte_to_utf16(&self, byte: usize) -> usize {
        utf16_of_byte(&self.text, byte)
    }

    /// The byte at a UTF-16 offset, which is the end of the character the offset falls
    /// inside: the two halves of a surrogate pair share one range of bytes.
    pub fn utf16_to_byte(&self, units: usize) -> usize {
        byte_of_utf16(&self.text, units)
    }

    /// The bytes of the text the input service has put in but not confirmed, while a
    /// composition is open. [`text_field_wrapped`] draws them underlined.
    pub fn marked(&self) -> Option<Range<usize>> {
        self.marked.clone().map(|range| self.clamped(range))
    }

    /// [`TextField::marked`] in UTF-16 code units, for the platform.
    pub fn marked_utf16(&self) -> Option<Range<usize>> {
        self.marked().map(|range| self.byte_to_utf16(range.start)..self.byte_to_utf16(range.end))
    }

    /// Whether the input service has a composition open in this field.
    pub fn composing(&self) -> bool {
        self.marked.is_some()
    }

    /// The selection in UTF-16 code units, for the platform.
    pub fn selection_utf16(&self) -> Range<usize> {
        let selection = self.selection();
        self.byte_to_utf16(selection.start)..self.byte_to_utf16(selection.end)
    }

    /// Whether the caret is at the start of the selection rather than at its end.
    pub fn selection_reversed(&self) -> bool {
        self.caret < self.anchor
    }

    /// The text of a UTF-16 range and the range it really covers. The platform asks for this
    /// to read the words around a composition.
    pub fn input_text(&self, range_utf16: Range<usize>) -> Option<(String, Range<usize>)> {
        let start = self.utf16_to_byte(range_utf16.start);
        let end = self.utf16_to_byte(range_utf16.end).max(start);
        let text = self.text.get(start..end)?.to_owned();
        Some((text, self.byte_to_utf16(start)..self.byte_to_utf16(end)))
    }

    /// Confirmed text from the input service: an IME committing what was chosen, and on
    /// Windows every printable key. `range_utf16` is what it replaces; `None` means the open
    /// composition, or the selection when none is open.
    ///
    /// A run of this is one step of undo, as typing on the keys is, and a composition is one
    /// step counted from where it opened.
    pub fn input_replace(&mut self, range_utf16: Option<Range<usize>>, text: &str, multiline: bool) {
        let text = clean_input(text, multiline);
        // An IME that ends a composition with nothing in it sends an empty replacement of no
        // range; with no composition open that must not eat the selection.
        if text.is_empty() && range_utf16.is_none() && self.marked.is_none() {
            return;
        }
        let range = self.input_range(range_utf16);
        let composing = self.marked.take().is_some();
        self.anchor = range.start;
        self.caret = range.end;
        if composing {
            // The step of undo was taken when the composition opened.
            self.redo.clear();
            self.insert(&text);
            self.last_edit = None;
        } else {
            self.type_text(&text);
        }
    }

    /// Unconfirmed text from the input service: the reading an IME is composing, which the
    /// field holds and shows underlined until it is confirmed. `range_utf16` is what it
    /// replaces, `None` being the open composition or else the selection, and
    /// `selected_utf16` where the caret goes inside `text`, in UTF-16 units of `text`.
    ///
    /// An empty `text` closes the composition and leaves nothing behind.
    pub fn input_mark(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected_utf16: Option<Range<usize>>,
        multiline: bool,
    ) {
        let text = clean_input(text, multiline);
        let range = self.input_range(range_utf16);
        if self.marked.is_none() {
            // The whole composition undoes in one step, back to the text and the selection it
            // opened over.
            self.anchor = range.start;
            self.caret = range.end;
            self.record(EditKind::Other);
        } else {
            self.redo.clear();
        }
        self.text.replace_range(range.clone(), &text);
        let end = range.start + text.len();
        self.marked = (!text.is_empty()).then_some(range.start..end);
        let (anchor, caret) = match selected_utf16 {
            Some(selected) => (
                range.start + byte_of_utf16(&text, selected.start),
                range.start + byte_of_utf16(&text, selected.end),
            ),
            None => (end, end),
        };
        self.anchor = self.boundary(anchor);
        self.caret = self.boundary(caret);
        self.last_edit = None;
    }

    /// The composition ends and what it put in stays, confirmed: the platform's `unmarkText`.
    /// An IME that throws a composition away empties it through [`TextField::input_replace`]
    /// instead, so nothing unconfirmed is left either way.
    pub fn input_unmark(&mut self) {
        self.marked = None;
        self.last_edit = None;
    }

    /// The bytes an input service means: the range it named, or else the open composition, or
    /// else the selection.
    fn input_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        match range_utf16 {
            Some(range) => {
                let start = self.utf16_to_byte(range.start);
                start..self.utf16_to_byte(range.end).max(start)
            }
            None => self
                .marked
                .clone()
                .map(|range| self.clamped(range))
                .unwrap_or_else(|| self.selection()),
        }
    }

    /// A range inside the text, on character boundaries and the right way round.
    fn clamped(&self, range: Range<usize>) -> Range<usize> {
        let start = self.boundary(range.start);
        start..self.boundary(range.end).max(start)
    }

    /// Up or Down by the lines the text is drawn in, a long line wrapped into several among
    /// them: the caret goes to the letter above or below it. False when no drawn line is
    /// there, or `layout` is not of this text (laid out before the last edit).
    pub fn vertical_on_screen(&mut self, layout: &TextLayout, step: isize, shift: bool) -> bool {
        if layout.len() != self.text.len() || layout.text() != self.text {
            return false;
        }
        let Some(at) = layout.position_for_index(self.caret) else { return false };
        let line = layout.line_height();
        let bounds = layout.bounds();
        let y = at.y + line * step as f32 + line / 2.;
        if line <= px(0.) || y < bounds.top() || y >= bounds.bottom() {
            return false;
        }
        let x = self.goal.filter(|(caret, _)| *caret == self.caret).map_or(at.x, |(_, x)| x);
        let to = floor_boundary(&self.text, index_at(layout, point(x, y)));
        self.move_to(to, shift);
        self.goal = Some((self.caret, x));
        true
    }

    fn vertical(&mut self, step: isize, shift: bool) {
        let line = self.text[..self.caret]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        // The column is counted in characters, not bytes: a Cyrillic letter or an emoji
        // takes several bytes, and a byte column would land inside a word on another line.
        let column = self.text[self.line_start(self.caret)..self.caret].chars().count();
        let target_line = line as isize + step;
        if target_line < 0 {
            return;
        }
        let mut start = 0;
        for _ in 0..target_line {
            match self.text[start..].find('\n') {
                Some(index) => start += index + 1,
                None => return,
            }
        }
        let end = self.line_end(start);
        let mut to = start;
        for _ in 0..column.min(self.text[start..end].chars().count()) {
            to += self.text[to..].chars().next().map_or(0, char::len_utf8);
        }
        self.move_to(to, shift);
    }
}

/// The text an input service sent, as a field can hold it: the line endings of the platform
/// become `\n`, and a control character that is no new line goes away. A one-line field
/// keeps no new lines either.
fn clean_input(text: &str, multiline: bool) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|character| !character.is_control() || (multiline && *character == '\n'))
        .collect()
}

/// The UTF-16 offset of a byte of `text`. A byte inside a character counts as its end.
fn utf16_of_byte(text: &str, byte: usize) -> usize {
    let mut byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte += 1;
    }
    text[..byte].encode_utf16().count()
}

/// The byte of `text` at a UTF-16 offset: the end of the character the offset falls inside,
/// so an offset between the halves of a surrogate pair lands after the pair.
fn byte_of_utf16(text: &str, units: usize) -> usize {
    let mut seen = 0;
    for (byte, character) in text.char_indices() {
        if seen >= units {
            return byte;
        }
        seen += character.len_utf16();
    }
    text.len()
}

/// The parts of a field for drawing: its text split at the selection, with the caret bar
/// between them. `text_color` is the colour of the unselected text.
#[allow(clippy::too_many_arguments)]
pub fn text_field_children(
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    range_children(
        None,
        field,
        0..field.text.len(),
        text_color,
        selected_color,
        selection_color,
        caret_color,
        caret_height,
        show_caret,
    )
}

/// [`text_field_children`] with the caret and the selected text named in the render tree
/// as `<name>-caret` and `<name>-selection`, so a test of a window sees the caret of the
/// field it focused.
#[allow(clippy::too_many_arguments)]
pub fn text_field_children_named(
    name: &'static str,
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    range_children(
        Some(name),
        field,
        0..field.text.len(),
        text_color,
        selected_color,
        selection_color,
        caret_color,
        caret_height,
        show_caret,
    )
}

/// The lines of a multiline field: one row per line, with the caret on its own line. A
/// line is `caret_height` tall, so a caret and the text next to it share the row.
#[allow(clippy::too_many_arguments)]
pub fn text_field_lines(
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    lines_children(
        None,
        field,
        text_color,
        selected_color,
        selection_color,
        caret_color,
        caret_height,
        show_caret,
    )
}

/// [`text_field_lines`] with the named parts of [`text_field_children_named`].
#[allow(clippy::too_many_arguments)]
pub fn text_field_lines_named(
    name: &'static str,
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    lines_children(
        Some(name),
        field,
        text_color,
        selected_color,
        selection_color,
        caret_color,
        caret_height,
        show_caret,
    )
}

#[allow(clippy::too_many_arguments)]
fn lines_children(
    name: Option<&'static str>,
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    let mut children = Vec::new();
    let mut start = 0;
    loop {
        let end = field.text[start..]
            .find('\n')
            .map_or(field.text.len(), |index| start + index);
        children.push(
            div()
                .flex()
                .items_center()
                .flex_none()
                .h(px(caret_height))
                .whitespace_nowrap()
                .children(range_children(
                    name,
                    field,
                    start..end,
                    text_color,
                    selected_color,
                    selection_color,
                    caret_color,
                    caret_height,
                    show_caret,
                ))
                .into_any_element(),
        );
        if end == field.text.len() {
            return children;
        }
        start = end + 1;
    }
}

/// The text of a field of many lines, wrapped to the width it gets (and again whenever
/// that width changes), with the selection and the caret drawn where the text laid out.
/// `line_height` is the height of a line and of the caret. The layout it returns turns a
/// point of the window into a byte of the text once the element is drawn (see
/// [`index_at`]), for placing the caret and selecting with the mouse.
pub fn text_field_wrapped(
    field: &TextField,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    line_height: f32,
    show_caret: bool,
) -> (AnyElement, TextLayout) {
    let selection = field.selection();
    // While a composition is open the underline under it is the only mark: the selection the
    // IME keeps inside the reading would overlap it, and the caret shows it anyway.
    let highlights = if let Some(marked) = field.marked() {
        vec![(
            marked,
            HighlightStyle {
                underline: Some(UnderlineStyle { thickness: px(1.), color: Some(text_color), wavy: false }),
                ..Default::default()
            },
        )]
    } else if selection.is_empty() {
        Vec::new()
    } else {
        vec![(
            selection,
            HighlightStyle {
                color: Some(selected_color),
                background_color: Some(selection_color),
                ..Default::default()
            },
        )]
    };
    let styled = StyledText::new(field.text.clone()).with_highlights(highlights);
    let layout = styled.layout().clone();
    let returned = layout.clone();
    let caret_at = field.caret;
    let element = div()
        .relative()
        .w_full()
        .min_w_0()
        .line_height(px(line_height))
        .text_color(text_color)
        .child(styled)
        .when(show_caret, |this| {
            // Painted after the text, which has its layout by then.
            this.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                let at = layout.position_for_index(caret_at).unwrap_or(bounds.origin);
                                window.paint_quad(fill(
                                    Bounds::new(at, size(px(1.5), px(line_height))),
                                    caret_color,
                                ));
                            },
                        )
                        .size_full(),
                    )
                    .with_animation(
                        "text-field-wrapped-caret",
                        caret_animation(),
                        |this, delta| this.opacity(delta),
                    ),
            )
        })
        .into_any_element();
    (element, returned)
}

/// What a drag of the mouse selects by: letters after one click, whole words after a
/// double click, whole lines (or the whole text) after a triple one, as in an editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectUnit {
    #[default]
    Letter,
    Word,
    Line,
    All,
}

fn word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The word of `text` the letter at the byte `at` belongs to, or that one letter when it is
/// no word (a space, a mark); the last word at the end of the text.
pub fn word_around(text: &str, at: usize) -> Range<usize> {
    let at = floor_boundary(text, at);
    let after = |at: usize| text[at..].chars().next();
    let before = |at: usize| text[..at].chars().next_back();
    let in_word = match after(at) {
        Some(letter) => word_char(letter),
        None => before(at).is_some_and(word_char),
    };
    if !in_word {
        return at..at + after(at).map_or(0, char::len_utf8);
    }
    let mut start = at;
    while let Some(character) = before(start).filter(|c| word_char(*c)) {
        start -= character.len_utf8();
    }
    let mut end = at;
    while let Some(character) = after(end).filter(|c| word_char(*c)) {
        end += character.len_utf8();
    }
    start..end
}

/// The line of `text` around the byte `at`, without its line break.
pub fn line_around(text: &str, at: usize) -> Range<usize> {
    let at = floor_boundary(text, at);
    let start = text[..at].rfind('\n').map_or(0, |index| index + 1);
    let end = text[at..].find('\n').map_or(text.len(), |index| at + index);
    start..end
}

/// The `unit` of `text` around the byte `at`.
pub fn unit_around(text: &str, at: usize, unit: SelectUnit) -> Range<usize> {
    match unit {
        SelectUnit::Letter => {
            let at = floor_boundary(text, at);
            at..at
        }
        SelectUnit::Word => word_around(text, at),
        SelectUnit::Line => line_around(text, at),
        SelectUnit::All => 0..text.len(),
    }
}

/// The anchor and the head of a selection that began on `origin` (the word or line clicked
/// first) and is dragged over `here` (the one under the mouse now): it takes both whole,
/// and the anchor goes to the far end of the origin when the drag goes back before it.
/// Places are anything ordered: bytes of one text, or places in many.
pub fn grow_selection<P: Ord + Copy>(origin: (P, P), here: (P, P)) -> (P, P) {
    if here.0 < origin.0 { (origin.1, here.0) } else { (origin.0, here.1.max(origin.1)) }
}

/// The letter of a drawn text under `position`, the nearest one when it is beside the text:
/// what a click hits, the word a double click takes.
pub fn letter_at(layout: &TextLayout, position: Point<Pixels>) -> usize {
    layout.index_for_position(position).unwrap_or_else(|index| index)
}

/// The boundary between letters of a drawn text nearest to `position`: the caret a click
/// there leaves, or the end of a selection dragged there. GPUI gives the letter under the
/// point, so a point on the right half of a letter goes past it here, as in any editor.
pub fn index_at(layout: &TextLayout, position: Point<Pixels>) -> usize {
    let index = match layout.index_for_position(position) {
        Ok(index) => index,
        Err(index) => return index,
    };
    let text = layout.text();
    let Some(letter) = text.get(index..).and_then(|rest| rest.chars().next()) else { return index };
    let next = index + letter.len_utf8();
    match (layout.position_for_index(index), layout.position_for_index(next)) {
        // The letter's both edges on one line: not one a line wraps after.
        (Some(start), Some(end)) if start.y == end.y => nearer_edge(index, next, start.x, end.x, position.x),
        _ => index,
    }
}

/// `before` or `after` a letter drawn from `left` to `right`, whichever `x` is nearer.
fn nearer_edge(before: usize, after: usize, left: Pixels, right: Pixels, x: Pixels) -> usize {
    if right > left && x - left > right - x { after } else { before }
}

/// The parts of the field that lie on one line. The caret is placed only when it belongs
/// to this line, and the fallback at the end keeps it on an empty line.
#[allow(clippy::too_many_arguments)]
fn range_children(
    name: Option<&'static str>,
    field: &TextField,
    line: Range<usize>,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
    caret_color: Hsla,
    caret_height: f32,
    show_caret: bool,
) -> Vec<AnyElement> {
    let selection = field.selection();
    let selected_start = selection.start.clamp(line.start, line.end);
    let selected_end = selection.end.clamp(line.start, line.end);
    let mut parts: Vec<(Range<usize>, bool)> = Vec::new();
    if selected_start > line.start {
        parts.push((line.start..selected_start, false));
    }
    if selected_start < selected_end {
        parts.push((selected_start..selected_end, true));
    }
    if selected_end < line.end {
        parts.push((selected_end..line.end, false));
    }
    let caret_in_line = show_caret && field.caret >= line.start && field.caret <= line.end;
    let mut children = Vec::new();
    let mut caret_placed = false;
    for (range, selected) in parts {
        let caret_here = caret_in_line
            && !caret_placed
            && field.caret >= range.start
            && field.caret <= range.end;
        let split = if caret_here { field.caret } else { range.end };
        if split > range.start {
            children.push(segment(
                name,
                &field.text[range.start..split],
                selected,
                text_color,
                selected_color,
                selection_color,
            ));
        }
        if caret_here {
            children.push(caret(caret_color, caret_height, name));
            caret_placed = true;
            if range.end > split {
                children.push(segment(
                    name,
                    &field.text[split..range.end],
                    selected,
                    text_color,
                    selected_color,
                    selection_color,
                ));
            }
        }
    }
    if caret_in_line && !caret_placed {
        children.push(caret(caret_color, caret_height, name));
    }
    children
}

fn segment(
    name: Option<&'static str>,
    text: &str,
    selected: bool,
    text_color: Hsla,
    selected_color: Hsla,
    selection_color: Hsla,
) -> AnyElement {
    div()
        .whitespace_nowrap()
        .text_color(if selected { selected_color } else { text_color })
        .when(selected, |this| this.bg(selection_color))
        .when_some(name.filter(|_| selected), |this, name| {
            this.debug_selector(move || format!("{name}-selection"))
        })
        .child(text.to_owned())
        .into_any_element()
}

/// Caret opacity across a normalized blink cycle `[0, 1]`. Starts at `1.0` so reduced
/// motion and headless tests see a steady visible caret, then fades smoothly off and back.
fn caret_blink_opacity(delta: f32) -> f32 {
    let d = delta.clamp(0.0, 1.0);
    let raw = if d < 0.45 {
        1.0
    } else if d < 0.55 {
        1.0 - (d - 0.45) / 0.10
    } else if d < 0.90 {
        0.0
    } else {
        (d - 0.90) / 0.10
    };
    raw.clamp(0.0, 1.0)
}

fn caret_animation() -> Animation {
    Animation::new(Duration::from_millis(1060))
        .repeat_synced()
        .with_easing(caret_blink_opacity)
        .with_max_fps(24.0)
}

fn caret(color: Hsla, height: f32, name: Option<&'static str>) -> AnyElement {
    let id = ElementId::Name(name.unwrap_or("text-field-caret").into());
    div()
        .flex_none()
        .w(px(1.5))
        .h(px(height))
        .rounded(px(0.75))
        .bg(color)
        .when_some(name, |this, name| {
            this.debug_selector(move || format!("{name}-caret"))
        })
        .with_animation(id, caret_animation(), |this, delta| this.opacity(delta))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::{KeyDownEvent, Keystroke, Modifiers, px};

    use super::TextField;

    /// A double click takes the word, Cyrillic too, or the one mark that is no word; a
    /// triple one the line.
    #[test]
    fn a_click_finds_its_word_and_its_line() {
        let text = "Мы прошли мимо, snake_case!\nВторая строка";
        let word = |at: usize| &text[super::word_around(text, at)];
        let at = |part: &str| text.find(part).unwrap();
        assert_eq!(word(at("шли")), "прошли");
        assert_eq!(word(at("ли мимо") + 1), "прошли", "inside a two-byte letter");
        assert_eq!(word(at(" мимо") + 1), "мимо", "at the start of a word");
        assert_eq!(word(at("case")), "snake_case");
        assert_eq!(word(at("!")), "!");
        assert_eq!(word(at(", ") + 1), " ");
        assert_eq!(word(text.len()), "строка", "past the end: the last word");
        assert_eq!(&text[super::line_around(text, at("рая"))], "Вторая строка");
        assert_eq!(&text[super::line_around(text, 0)], "Мы прошли мимо, snake_case!");
        assert_eq!(super::unit_around(text, 5, super::SelectUnit::All), 0..text.len());
    }

    /// A drag after a double click grows by whole words both ways and keeps the first one.
    #[test]
    fn a_drag_by_words_keeps_the_first_word_whole() {
        let first = (10, 16);
        assert_eq!(super::grow_selection(first, (10, 16)), (10, 16));
        assert_eq!(super::grow_selection(first, (17, 22)), (10, 22), "forward to the end of a later word");
        assert_eq!(super::grow_selection(first, (3, 9)), (16, 3), "back: the anchor goes to the far end");
        assert_eq!(super::grow_selection(first, (12, 16)), (10, 16), "inside the first word");
    }

    /// A point on the right half of a letter is past it; on the left half, before it.
    #[test]
    fn a_point_goes_to_the_nearer_edge_of_its_letter() {
        let edge = |x: f32| super::nearer_edge(8, 10, px(40.), px(48.), px(x));
        assert_eq!(edge(41.), 8);
        assert_eq!(edge(43.9), 8);
        assert_eq!(edge(44.), 8, "the middle stays before");
        assert_eq!(edge(44.5), 10);
        assert_eq!(edge(47.9), 10);
        assert_eq!(super::nearer_edge(8, 10, px(40.), px(40.), px(40.)), 8, "a letter of no width");
    }

    fn press(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.into(),
                key_char: key_char.map(Into::into),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    fn control() -> Modifiers {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    }

    fn shift() -> Modifiers {
        Modifiers {
            shift: true,
            ..Modifiers::default()
        }
    }

    fn control_shift() -> Modifiers {
        Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        }
    }

    #[test]
    fn typing_goes_in_at_the_caret_and_backspace_takes_it_back() {
        let mut field = TextField::default();
        assert!(field.key(&press("a", Some("a"), Modifiers::default()), false));
        assert!(field.key(&press("b", Some("b"), Modifiers::default()), false));
        assert!(field.key(&press("left", None, Modifiers::default()), false));
        assert!(field.key(&press("x", Some("x"), Modifiers::default()), false));
        assert_eq!(field.text, "axb");
        assert!(field.key(&press("backspace", None, Modifiers::default()), false));
        assert_eq!(field.text, "ab");
        assert_eq!(field.caret(), 1);
    }

    #[test]
    fn ctrl_a_selects_all_and_typing_replaces_it() {
        let mut field = TextField::from_text("alpha");
        assert!(field.key(&press("a", Some("a"), control()), false));
        assert_eq!(field.selected_text(), "alpha");
        assert!(field.key(&press("b", Some("b"), Modifiers::default()), false));
        assert_eq!(field.text, "b");
        assert_eq!(field.caret(), 1);
    }

    #[test]
    fn shift_and_ctrl_shift_move_the_end_of_the_selection() {
        let mut field = TextField::from_text("one two");
        assert!(field.key(&press("home", None, Modifiers::default()), false));
        assert!(field.key(&press("right", None, shift()), false));
        assert_eq!(field.selected_text(), "o");
        assert!(field.key(&press("right", None, control_shift()), false));
        assert_eq!(field.selected_text(), "one");
        assert!(field.key(&press("end", None, shift()), false));
        assert_eq!(field.selected_text(), "one two");
    }

    #[test]
    fn ctrl_z_takes_back_a_word_at_a_time_and_ctrl_y_makes_it_again() {
        let mut field = TextField::from_text("");
        let typed = |field: &mut TextField, text: &str| {
            for character in text.chars() {
                let key = character.to_string();
                assert!(field.key(&press(&key, Some(&key), Modifiers::default()), true));
            }
        };
        typed(&mut field, "hello world");
        assert!(field.key(&press("backspace", None, Modifiers::default()), true));
        assert!(field.key(&press("backspace", None, Modifiers::default()), true));
        assert_eq!(field.text, "hello wor");
        assert!(field.key(&press("z", Some("z"), control()), true));
        assert_eq!(field.text, "hello world", "the two deletions are one step");
        assert!(field.key(&press("z", Some("z"), control()), true));
        assert_eq!(field.text, "hello ", "the typing of a word is one step");
        assert!(field.key(&press("z", Some("z"), control()), true));
        assert_eq!(field.text, "hello");
        assert!(field.key(&press("y", Some("y"), control()), true));
        assert_eq!(field.text, "hello ");
        assert!(field.key(&press("z", Some("Z"), control_shift()), true));
        assert_eq!(field.text, "hello world");
        assert_eq!(field.caret(), field.text.len());
        // A new edit drops what was undone.
        assert!(field.key(&press("z", Some("z"), control()), true));
        typed(&mut field, "x");
        assert!(!field.redo());
        while field.undo() {}
        assert_eq!(field.text, "");
    }

    #[test]
    fn a_double_click_selects_a_word_and_a_drag_moves_the_end() {
        let mut field = TextField::from_text("say héllo_wörld, now\nnext line");
        field.select_word_at(7);
        assert_eq!(field.selected_text(), "héllo_wörld");
        field.select_word_at(field.text.find(", ").unwrap() + 1);
        assert_eq!(field.selected_text(), " ", "outside a word, the character");
        field.set_caret(0);
        field.select_to(3);
        assert_eq!(field.selected_text(), "say");
        field.select_line_at(field.text.len() - 1);
        assert_eq!(field.selected_text(), "next line");
    }

    // The platform's input service. The calls below are the ones the platform makes, in the
    // order it makes them: `vendor/gpui-pre-windows/src/events.rs` composes with `input_mark`
    // on every `WM_IME_COMPOSITION` and confirms with `input_replace`.

    #[test]
    fn a_composition_grows_in_place_and_the_commit_confirms_it() {
        let mut field = TextField::from_text("");
        field.input_mark(None, "n", None, true);
        assert_eq!(field.text, "n");
        assert_eq!(field.marked(), Some(0..1), "the reading is in, unconfirmed");
        field.input_mark(None, "に", None, true);
        assert_eq!(field.text, "に", "a new reading replaces the one before it");
        assert_eq!(field.marked(), Some(0..3));
        field.input_mark(None, "にほん", None, true);
        assert_eq!(field.text, "にほん");
        assert_eq!(field.marked_utf16(), Some(0..3), "three units, nine bytes");
        // The IME keeps the caret inside the reading, in UTF-16 units of the reading.
        field.input_mark(None, "にほん", Some(1..1), true);
        assert_eq!(field.caret(), 3);
        // Picking a candidate confirms it.
        field.input_replace(None, "日本", true);
        assert_eq!(field.text, "日本");
        assert_eq!(field.marked(), None);
        assert!(!field.composing());
        assert_eq!(field.caret(), field.text.len());
    }

    #[test]
    fn a_thrown_away_composition_leaves_nothing_and_unmark_confirms_what_is_there() {
        // The Windows way: `WM_IME_COMPOSITION` with no composition string at all.
        let mut field = TextField::from_text("ab");
        field.input_mark(None, "に", None, true);
        assert_eq!(field.text, "abに");
        field.input_replace(None, "", true);
        assert_eq!(field.text, "ab", "nothing unconfirmed is left");
        assert!(!field.composing());
        // The Linux way: the marked range emptied by name.
        field.input_mark(None, "ほ", None, true);
        let marked = field.marked_utf16().expect("a composition is open");
        field.input_replace(Some(marked), "", true);
        assert_eq!(field.text, "ab");
        assert!(!field.composing());
        // An empty composition closes itself too.
        field.input_mark(None, "ん", None, true);
        field.input_mark(None, "", None, true);
        assert_eq!(field.text, "ab");
        assert!(!field.composing());
        // `unmarkText` means the opposite: the composition ends and its text stays.
        field.input_mark(None, "ん", None, true);
        field.input_unmark();
        assert_eq!(field.text, "abん");
        assert!(!field.composing());
        assert_eq!(field.marked(), None);
        // With no composition open, an empty replacement must not eat the selection.
        field.select_all();
        field.input_replace(None, "", true);
        assert_eq!(field.text, "abん");
        assert_eq!(field.selected_text(), "abん");
    }

    #[test]
    fn typing_through_the_input_service_goes_in_once() {
        let mut field = TextField::from_text("");
        // Windows sends the key and then the character: the key must leave the text to the
        // character, or every letter would go in twice.
        assert!(
            !field.keys(&press("a", Some("a"), Modifiers::default()), false, true),
            "a printable key is left to the input service"
        );
        assert_eq!(field.text, "");
        field.input_replace(None, "a", false);
        field.input_replace(None, "b", false);
        assert_eq!(field.text, "ab");
        assert_eq!(field.caret(), 2);
        // The editing keys stay on the key path.
        assert!(field.keys(&press("backspace", None, Modifiers::default()), false, true));
        assert_eq!(field.text, "a");
        assert!(field.keys(&press("a", Some("a"), control()), false, true));
        assert_eq!(field.selected_text(), "a");
        // A run of typed characters is one step of undo, as on the key path.
        let mut field = TextField::from_text("");
        field.input_replace(None, "h", false);
        field.input_replace(None, "i", false);
        assert!(field.undo());
        assert_eq!(field.text, "");
        // A one-line field takes no new line from the service.
        let mut field = TextField::from_text("");
        field.input_replace(None, "one\ntwo", false);
        assert_eq!(field.text, "onetwo");
        let mut field = TextField::from_text("");
        field.input_replace(None, "one\r\ntwo", true);
        assert_eq!(field.text, "one\ntwo");
    }

    #[test]
    fn utf16_offsets_count_the_halves_of_a_surrogate_pair() {
        let field = TextField::from_text("a😀b");
        assert_eq!(field.text.len(), 6, "one, four and one bytes");
        assert_eq!(field.utf16_len(), 4, "one, two and one units");
        assert_eq!(field.byte_to_utf16(1), 1);
        assert_eq!(field.byte_to_utf16(5), 3, "after the emoji");
        assert_eq!(field.byte_to_utf16(3), 3, "inside it counts as its end");
        assert_eq!(field.utf16_to_byte(1), 1);
        assert_eq!(field.utf16_to_byte(3), 5);
        assert_eq!(field.utf16_to_byte(2), 5, "between the halves lands after the pair");
        assert_eq!(field.utf16_to_byte(99), 6, "past the end is the end");
        assert_eq!(field.input_text(1..3), Some(("😀".to_owned(), 1..3)));
        // The platform names the emoji by its UTF-16 range and replaces it.
        let mut field = TextField::from_text("a😀b");
        field.input_replace(Some(1..3), "x", false);
        assert_eq!(field.text, "axb");
        // A composition after an emoji reports UTF-16 offsets counted past it.
        let mut field = TextField::from_text("😀");
        field.set_caret(field.text.len());
        field.input_mark(None, "に", None, false);
        assert_eq!(field.marked_utf16(), Some(2..3));
        assert_eq!(field.selection_utf16(), 3..3);
    }

    #[test]
    fn a_composition_over_a_selection_replaces_it_and_undoes_in_one_step() {
        let mut field = TextField::from_text("hello world");
        field.set_caret(6);
        field.select_to(11);
        assert_eq!(field.selected_text(), "world");
        field.input_mark(None, "せ", None, true);
        assert_eq!(field.text, "hello せ", "the reading took the place of the selection");
        assert_eq!(field.marked(), Some(6..9));
        field.input_mark(None, "せかい", None, true);
        assert_eq!(field.text, "hello せかい");
        field.input_replace(None, "世界", true);
        assert_eq!(field.text, "hello 世界");
        assert!(!field.composing());
        // The whole composition is one step: back to the text and the selection it took.
        assert!(field.undo());
        assert_eq!(field.text, "hello world");
        assert_eq!(field.selected_text(), "world");
    }

    #[test]
    fn an_edit_of_its_own_ends_a_composition() {
        let mut field = TextField::from_text("");
        field.input_mark(None, "に", None, true);
        field.backspace(false);
        assert!(!field.composing(), "backspace confirms or drops it, nothing stays marked");
        field.input_mark(None, "に", None, true);
        field.insert_text("x");
        assert!(!field.composing());
        field.input_mark(None, "に", None, true);
        field.set_caret(0);
        assert!(!field.composing());
    }

    /// Up and Down keep the column of non-ASCII lines: a byte column would land inside a
    /// Cyrillic letter when the line above is shorter.
    #[test]
    fn up_and_down_keep_the_column_of_non_ascii_lines() {
        let mut field = TextField::from_text("Привет\nworld\nЕщё");
        field.set_caret(12);
        assert!(field.key(&press("down", None, Modifiers::default()), true));
        assert_eq!(field.caret(), 18, "the end of the shorter line");
        assert!(field.key(&press("up", None, Modifiers::default()), true));
        assert_eq!(field.caret(), 10, "five characters into the first line, not five bytes");
        assert!(field.key(&press("down", None, Modifiers::default()), true));
        assert_eq!(field.caret(), 18);
        assert!(field.key(&press("down", None, Modifiers::default()), true));
        assert_eq!(field.caret(), 25, "the end of the last line");
    }

    #[test]
    fn shift_and_delete_replace_the_selection() {
        let mut field = TextField::from_text("abcd");
        assert!(field.key(&press("left", None, shift()), false));
        assert!(field.key(&press("backspace", None, Modifiers::default()), false));
        assert_eq!(field.text, "abc");
        assert!(field.key(&press("left", None, shift()), false));
        assert!(field.key(&press("delete", None, Modifiers::default()), false));
        assert_eq!(field.text, "ab");
    }

    #[test]
    fn caret_blink_starts_visible_and_pulses_in_unit_range() {
        assert_eq!(super::caret_blink_opacity(0.0), 1.0);
        assert_eq!(super::caret_blink_opacity(0.25), 1.0);
        assert_eq!(super::caret_blink_opacity(0.70), 0.0);
        assert_eq!(super::caret_blink_opacity(1.0), 1.0);
        for step in 0..=20 {
            let v = super::caret_blink_opacity(step as f32 / 20.0);
            assert!((0.0..=1.0).contains(&v), "{v}");
        }
    }
}
