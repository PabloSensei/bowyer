//! Finding text in the open conversation: the bar under its header, its query, the items
//! that match it and the one of them shown, and the keys that walk and close it.

use std::ops::Range;

use ui_kit::prelude::*;
use ui_kit::*;

use super::{Shell, text_selection};
use crate::display::{Item, Piece};
use crate::i18n::t;
use crate::markdown::{MdBlock, Rich};

/// The find bar of the conversation: open or not, what was typed, and where the matches
/// are. It is drawn under the conversation header while it is open.
pub(super) struct FindBar {
    pub(super) open: bool,
    pub(super) query: TextField,
    pub(super) focus: FocusHandle,
    /// The places in the conversation whose text holds the query, in reading order.
    matches: Vec<usize>,
    /// Which of the matches is the one shown.
    current: usize,
}

impl FindBar {
    pub(super) fn new(focus: FocusHandle) -> Self {
        Self { open: false, query: TextField::from_text(""), focus, matches: Vec::new(), current: 0 }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// The query to paint in the conversation: what was typed without its ends, while
    /// the bar is open and something is typed.
    pub(super) fn active_query(&self) -> Option<&str> {
        let query = self.query.text.trim();
        (self.open && !query.is_empty()).then_some(query)
    }

    /// Finds the query in the items again: a typed letter, a new session or a session read
    /// again starts from its first match.
    pub(super) fn recompute(&mut self, items: &[Item]) {
        self.matches = matches_items(items, &self.query.text);
        self.current = 0;
    }

    /// `2 / 7` for the shown match and how many there are, `0 / 0` with none.
    fn counter(&self) -> String {
        let shown = if self.matches.is_empty() { 0 } else { self.current + 1 };
        format!("{shown} / {}", self.matches.len())
    }

    /// Whether the item at `ix` is the match shown now.
    pub(super) fn is_current(&self, ix: usize) -> bool {
        self.open && self.matches.get(self.current).is_some_and(|at| *at == ix)
    }

    /// Whether the item at `ix` is one of the matches, the shown one included.
    pub(super) fn is_match(&self, ix: usize) -> bool {
        self.open && self.matches.binary_search(&ix).is_ok()
    }

    fn current_item(&self) -> Option<usize> {
        self.matches.get(self.current).copied()
    }

    fn next(&mut self) {
        self.current = step_index(self.current, self.matches.len(), 1);
    }

    fn previous(&mut self) {
        self.current = step_index(self.current, self.matches.len(), -1);
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.matches.clear();
        self.current = 0;
    }
}

/// The next (`step` above zero) or previous match, wrapping around the ends. A list with
/// no match keeps its place at zero.
fn step_index(current: usize, len: usize, step: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let current = current.min(len - 1);
    if step < 0 { (current + len - 1) % len } else { (current + 1) % len }
}

/// The byte ranges of `text` that `query` matches, ignoring case and never overlapping.
/// The ranges are byte offsets in `text` itself: a lowercased copy can be longer or
/// shorter than the text it came from (some letters lowercase to two), so every byte of
/// it is mapped back to the letter it belongs to.
pub(super) fn find_match_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let (lowered, origins) = lower_with_origins(text);
    let mut ranges = Vec::new();
    let mut from = 0;
    while from < lowered.len() {
        let Some(at) = lowered[from..].find(&needle) else { break };
        let start = from + at;
        let end = start + needle.len();
        let (orig_start, orig_end) = (origins[start], origins[end]);
        if orig_start < orig_end {
            ranges.push(orig_start..orig_end);
        }
        from = end;
    }
    ranges
}

/// `text` in lowercase, with the original byte offset of each of its bytes: an offset
/// inside a letter that lowercase expands points at that letter's start, and the end
/// points at the end of the text.
fn lower_with_origins(text: &str) -> (String, Vec<usize>) {
    let mut lowered = String::with_capacity(text.len());
    let mut origins = Vec::with_capacity(text.len() + 1);
    for (start, ch) in text.char_indices() {
        for lower in ch.to_lowercase() {
            lowered.push(lower);
        }
        origins.resize(lowered.len(), start);
    }
    origins.push(text.len());
    (lowered, origins)
}

/// The items of a conversation whose text holds the query, ignoring case.
pub(super) fn matches_items(items: &[Item], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item_text(item).to_lowercase().contains(&needle))
        .map(|(ix, _)| ix)
        .collect()
}

/// The text of an item a search reads: its prompt or answer as written, every Markdown
/// block it draws, thinking, notices, and the calls with their names, summaries, inputs
/// and what they answered.
pub(super) fn item_text(item: &Item) -> String {
    let mut parts: Vec<String> = Vec::new();
    match &item.prompt {
        Some((_, text)) if !text.trim().is_empty() => parts.push(text.clone()),
        _ if !item.text.is_empty() => parts.push(item.text.clone()),
        _ => {}
    }
    for piece in &item.pieces {
        match piece {
            Piece::Markdown(blocks) => {
                for block in blocks {
                    push_block(&mut parts, block);
                }
            }
            Piece::Thinking(text) | Piece::Notice(text) => parts.push(text.clone()),
            Piece::Tools(run) => {
                for tool in run {
                    parts.push(tool.name.clone());
                    parts.push(tool.summary.clone());
                    if let Some((old, new)) = &tool.diff {
                        parts.push(old.clone());
                        parts.push(new.clone());
                    }
                    parts.push(tool.input.clone());
                    if let Some(result) = &tool.result {
                        parts.push(result.text.clone());
                    }
                }
            }
            Piece::Image(media, _) => parts.push(media.clone()),
        }
    }
    parts.join("\n")
}

fn push_block(parts: &mut Vec<String>, block: &MdBlock) {
    match block {
        MdBlock::Paragraph(rich) | MdBlock::Heading(_, rich) | MdBlock::Quote(rich) => push_rich(parts, rich),
        MdBlock::Item { marker, text, .. } => {
            parts.push(marker.clone());
            push_rich(parts, text);
        }
        MdBlock::Code { language, text } => {
            if !language.is_empty() {
                parts.push(language.clone());
            }
            parts.push(text.clone());
        }
        MdBlock::Rule => {}
        MdBlock::Table { rows, .. } => {
            for row in rows {
                for cell in row {
                    push_rich(parts, cell);
                }
            }
        }
    }
}

fn push_rich(parts: &mut Vec<String>, rich: &Rich) {
    if !rich.text.is_empty() {
        parts.push(rich.text.clone());
    }
}

impl Shell {
    /// Whether a find bar can open or close here: a conversation is shown and no dialog
    /// or menu over it holds the keys.
    pub(super) fn find_bar_available(&self) -> bool {
        self.open.is_some() && self.find_bar_keys_free()
    }

    /// Whether no dialog or menu over the conversation holds the keys.
    pub(super) fn find_bar_keys_free(&self) -> bool {
        self.settings.is_none()
            && self.new_session.is_none()
            && self.ssh_form.is_none()
            && self.viewer.is_none()
            && self.mission.is_none()
            && self.quit_ask.is_none()
            && self.skill_ask.is_none()
    }

    /// Opens the find bar over the conversation, finds the query again and puts the focus
    /// in it, the query selected so typing replaces it.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(items) = self.open.as_ref().map(|open| open.items.clone()) else {
            return;
        };
        self.find_bar.open = true;
        self.find_bar.recompute(&items);
        self.find_bar.query.select_all();
        self.find_bar.focus.focus(window, cx);
        self.scroll_to_find(cx);
    }

    /// Closes the find bar and gives the conversation the keys back.
    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_bar.close();
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Brings the match shown now into view, leaving the end of the conversation where new
    /// text would otherwise pull it.
    pub(super) fn scroll_to_find(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.find_bar.current_item() else {
            cx.notify();
            return;
        };
        if let Some(open) = &self.open {
            open.list.pause_following_tail();
            open.list.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    /// The keys of the find bar: Escape closes it, Enter walks to the next match and
    /// Shift+Enter to the previous one, and typing finds again.
    pub(super) fn find_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => self.close_find(window, cx),
            "enter" => {
                if event.keystroke.modifiers.shift {
                    self.find_bar.previous();
                } else {
                    self.find_bar.next();
                }
                self.scroll_to_find(cx);
            }
            _ => {
                let before = self.find_bar.query.text.clone();
                if !self.find_bar.query.key_with_clipboard(event, false, cx) {
                    return;
                }
                if self.find_bar.query.text != before {
                    let Some(items) = self.open.as_ref().map(|open| open.items.clone()) else {
                        return;
                    };
                    self.find_bar.recompute(&items);
                    self.scroll_to_find(cx);
                }
            }
        }
        cx.stop_propagation();
    }

    /// The bar under the conversation header, while it is open.
    pub(super) fn render_find_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.find_bar.open {
            return None;
        }
        let theme = *cx.global::<Theme>();
        let focused = self.find_bar.focus.is_focused(window);
        let empty = self.find_bar.query.text.is_empty();
        let counter = self.find_bar.counter();
        let counter_color = if !empty && self.find_bar.matches.is_empty() { theme.warning_mark } else { theme.text_muted };
        let input = div()
            .id("find-input")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .bg(theme.editor_bg)
            .border_1()
            .border_color(if focused { theme.accent } else { theme.border })
            .overflow_hidden()
            .cursor_text()
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.find_bar.focus.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .when(empty, |this| {
                        this.child(div().absolute().left_0().top_0().text_color(theme.text_muted).child(t("find.placeholder")))
                    })
                    .child(
                        div().flex().items_center().min_w_0().children(text_field_children(
                            &self.find_bar.query,
                            theme.text,
                            theme.text,
                            text_selection(&theme),
                            theme.caret,
                            16.,
                            focused,
                        )),
                    ),
            );
        Some(
            div()
                .id("find-bar")
                .track_focus(&self.find_bar.focus)
                .on_key_down(cx.listener(Self::find_key))
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(40.))
                .px(px(16.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.hover.opacity(0.35))
                .child(icon("general/search", &theme))
                .child(input)
                .child(div().text_size(px(11.5)).text_color(counter_color).child(counter))
                .child(
                    icon_button("find-prev", "general/arrowUp", t("find.previous"), None, &theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.find_bar.previous();
                            this.scroll_to_find(cx);
                        })),
                )
                .child(
                    icon_button("find-next", "general/arrowDown", t("find.next"), None, &theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.find_bar.next();
                            this.scroll_to_find(cx);
                        })),
                )
                .child(
                    icon_button("find-close", "general/close", t("find.close"), Some("Esc".into()), &theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.close_find(window, cx))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{find_match_ranges, item_text, matches_items, step_index};
    use crate::display::{Item, Piece, ToolView};
    use crate::markdown;
    use model::{Role, ToolKind, ToolResult};

    fn item(role: Role, text: &str, pieces: Vec<Piece>) -> Item {
        Item {
            role,
            timestamp_ms: 0,
            end_ms: 0,
            model: None,
            compact_summary: false,
            pieces,
            branch: None,
            prompt: (role == Role::User).then(|| ("p".to_owned(), text.to_owned())),
            text: text.to_owned(),
        }
    }

    fn answer(markdown: &str) -> Item {
        // No raw text: what is found comes from the Markdown blocks alone.
        item(Role::Assistant, "", vec![Piece::Markdown(markdown::parse(markdown))])
    }

    /// The query is found in a prompt and in every block Markdown draws, whatever its case.
    #[test]
    fn a_query_matches_prompts_answers_and_markdown_blocks() {
        let items = vec![
            item(Role::User, "Deploy the ORANGE build", vec![Piece::Markdown(markdown::parse_prompt("Deploy the ORANGE build"))]),
            answer("## Lemon notes\n\nA quiet *paragraph*.\n\n- banana item\n\n```rust\nlet grape = 1;\n```\n\n| fruit | size |\n|---|---|\n| cherry | big |\n"),
        ];
        assert_eq!(matches_items(&items, "orange"), vec![0], "the prompt");
        for query in ["LEMON", "paragraph", "banana", "grape", "cherry", "rust"] {
            assert_eq!(matches_items(&items, query), vec![1], "{query} is in the answer");
        }
    }

    /// Calls are searched by their names, summaries, inputs and what they answered.
    #[test]
    fn a_query_matches_tool_calls_and_their_results() {
        let tool = ToolView {
            name: "Grep".into(),
            kind: ToolKind::Read,
            summary: "src/needle.rs".into(),
            diff: Some(("old peach".into(), "new pear".into())),
            input: "{\"query\": \"watermelon\"}".into(),
            result: Some(ToolResult { text: "kiwi output".into(), is_error: false }),
        };
        let items = vec![item(Role::Assistant, "", vec![Piece::Tools(vec![tool])])];
        for query in ["grep", "needle", "peach", "watermelon", "kiwi"] {
            assert_eq!(matches_items(&items, query), vec![0], "{query} is in the call");
        }
        assert!(!item_text(&items[0]).is_empty());
    }

    /// An empty query finds nothing, and a word no item holds finds nothing.
    #[test]
    fn an_empty_or_unknown_query_has_no_matches() {
        let items = vec![answer("Some words.")];
        assert!(matches_items(&items, "").is_empty());
        assert!(matches_items(&items, "   ").is_empty());
        assert!(matches_items(&items, "absent").is_empty());
    }

    /// Next and previous walk the matches and wrap around their ends.
    #[test]
    fn next_and_previous_wrap_around() {
        assert_eq!(step_index(0, 3, 1), 1);
        assert_eq!(step_index(1, 3, 1), 2);
        assert_eq!(step_index(2, 3, 1), 0, "past the last comes the first");
        assert_eq!(step_index(0, 3, -1), 2, "before the first comes the last");
        assert_eq!(step_index(2, 3, -1), 1);
        assert_eq!(step_index(0, 1, 1), 0, "one match stays itself");
        assert_eq!(step_index(4, 0, 1), 0, "no match stays at zero");
    }

    /// A query is found whatever its case, every time it occurs, and an empty one nowhere.
    #[test]
    fn a_query_is_found_ignoring_case_and_at_every_place() {
        assert_eq!(find_match_ranges("Deploy the Orange build", "orange"), vec![11..17]);
        assert_eq!(find_match_ranges("abcABC", "abc"), vec![0..3, 3..6]);
        assert_eq!(find_match_ranges("the cat sat", "the"), vec![0..3]);
        assert!(find_match_ranges("Some words.", "").is_empty());
        assert!(find_match_ranges("Some words.", "   ").is_empty());
        assert!(find_match_ranges("Some words.", "absent").is_empty());
    }

    /// Cyrillic text is found whatever its case, and the ranges are the bytes of the
    /// original text.
    #[test]
    fn a_query_is_found_in_cyrillic_text() {
        let text = "Могу помочь. МОГУ и могу.";
        let ranges = find_match_ranges(text, "могу");
        assert_eq!(ranges, vec![0..8, 23..31, 35..43]);
        let found: Vec<&str> = ranges.iter().map(|range| &text[range.clone()]).collect();
        assert_eq!(found, vec!["Могу", "МОГУ", "могу"]);
        assert_eq!(find_match_ranges(text, "МОГУ"), ranges, "the query's case changes nothing");
        assert_eq!(find_match_ranges(text, "мОгУ"), ranges);
    }

    /// A letter whose lowercase is longer or shorter than itself still yields ranges on
    /// the letters of the original text.
    #[test]
    fn a_lowercase_that_changes_length_keeps_the_original_bytes() {
        // `İ` is two bytes, its lowercase `i` and a combining dot is three.
        let text = "İstanbul";
        assert_eq!(find_match_ranges(text, "İ"), vec![0..2]);
        // `ẞ` is three bytes, its lowercase `ß` two.
        let text = "ẞtraße";
        assert_eq!(find_match_ranges(text, "ß"), vec![0..3, 6..8]);
        for range in find_match_ranges(text, "ß") {
            assert!(text.is_char_boundary(range.start) && text.is_char_boundary(range.end));
        }
    }

    /// Matches never overlap: the search goes on after the end of the one it found.
    #[test]
    fn matches_do_not_overlap() {
        assert_eq!(find_match_ranges("aaaa", "aa"), vec![0..2, 2..4]);
        assert_eq!(find_match_ranges("aAaA", "aa"), vec![0..2, 2..4]);
        assert_eq!(find_match_ranges("banana", "ana"), vec![1..4]);
    }
}
