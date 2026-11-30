//! Replies a finished answer invites. When it ends with a question, a button for each option
//! of the list the question follows, or yes and no for a question that takes them; the first
//! one shows greyed in the empty composer, and Tab puts it there. Nothing asks a model for
//! them: the answer's own text is all they come from, for every harness.

use model::Role;
use ui_kit::prelude::*;
use ui_kit::*;

use super::Shell;
use crate::display::Piece;
use crate::i18n::t;

/// A reply the answer invites: what its button shows and what it sends.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Reply {
    pub label: String,
    pub text: String,
}

/// More options than this are a list to read, not a choice to click.
const MAX_OPTIONS: usize = 6;
const LABEL_CHARS: usize = 48;
/// An option longer than this goes as its number.
const SENT_CHARS: usize = 160;

/// Words a question that does not take yes or no starts with.
const OPEN_WORDS: &[&str] = &[
    "what", "which", "who", "whom", "whose", "where", "when", "why", "how", "что", "чего", "чем", "чём", "какой", "какая", "какое", "какие", "каким", "каких", "какую", "как", "где", "куда", "откуда", "когда",
    "кто", "кого", "кому", "почему", "зачем", "сколько", "чей", "чья", "чьё", "чьи",
];

/// The paragraphs of a text: runs of lines between empty ones, outside code blocks.
fn paragraphs(text: &str) -> Vec<Vec<&str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        if fenced {
            continue;
        }
        if line.trim().is_empty() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() && !fenced {
        out.push(current);
    }
    out
}

/// A line without Markdown's emphasis and code marks.
fn clean(line: &str) -> String {
    line.replace("**", "").replace("__", "").replace('`', "").trim().to_owned()
}

/// An item of a list: its number when it has one, and its text.
fn list_item(line: &str) -> Option<(Option<String>, String)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() >= 2 {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).or_else(|| trimmed.strip_prefix("• ")) {
        return Some((None, clean(rest)));
    }
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if (1..=2).contains(&digits.len()) {
        let rest = &trimmed[digits.len()..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((Some(digits), clean(rest)));
        }
    }
    None
}

/// The items of the list at the end of `lines`; lines indented under an item go with it.
fn trailing_items(lines: &[&str]) -> Vec<(Option<String>, String)> {
    let mut items = Vec::new();
    for line in lines.iter().rev() {
        match list_item(line) {
            Some(item) => items.push(item),
            None if line.starts_with("  ") || line.starts_with('\t') => continue,
            None => break,
        }
    }
    items.reverse();
    items
}

fn shortened(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let cut: String = text.chars().take(chars - 1).collect();
    format!("{}…", cut.trim_end())
}

/// The replies `answer` invites; none when it does not end with a question.
pub(super) fn replies(answer: &str) -> Vec<Reply> {
    let paragraphs = paragraphs(answer);
    let Some(last) = paragraphs.last() else { return Vec::new() };
    let Some(question_line) = last.last().map(|line| clean(line)) else { return Vec::new() };
    if !(question_line.ends_with('?') || question_line.ends_with('？')) {
        return Vec::new();
    }
    // The options: the list right before the question, in its paragraph or the one before.
    let mut items = trailing_items(&last[..last.len() - 1]);
    if items.is_empty() && last.len() == 1 && paragraphs.len() >= 2 {
        items = trailing_items(&paragraphs[paragraphs.len() - 2]);
    }
    if items.len() > MAX_OPTIONS {
        return Vec::new();
    }
    if items.len() >= 2 {
        return items
            .into_iter()
            .map(|(number, text)| {
                let text = text.trim_end_matches(['.', ';', ',']).to_owned();
                let label = match &number {
                    Some(number) => format!("{number}. {}", shortened(&text, LABEL_CHARS)),
                    None => shortened(&text, LABEL_CHARS),
                };
                let sent = match number {
                    Some(number) if text.chars().count() > SENT_CHARS => number,
                    _ => text,
                };
                Reply { label, text: sent }
            })
            .collect();
    }
    // A question that takes yes or no: its last sentence starts with no question word and
    // offers no choice of its own.
    let sentence = question_line.rsplit([',', '.', '!', ':', ';', '—']).find(|part| !part.trim().is_empty()).unwrap_or(&question_line).trim();
    let sentence = sentence.rsplit(". ").next().unwrap_or(sentence).to_lowercase();
    let first = sentence.split(|c: char| !c.is_alphanumeric()).find(|word| !word.is_empty()).unwrap_or("");
    let choice = sentence.contains(" or ") || sentence.contains(" или ");
    if OPEN_WORDS.contains(&first) || choice {
        return Vec::new();
    }
    let cyrillic = question_line.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c));
    let (yes, no) = if cyrillic { ("Да", "Нет") } else { ("Yes", "No") };
    [yes, no].map(|word| Reply { label: word.to_owned(), text: word.to_owned() }).into()
}

impl Shell {
    /// The replies the open session's last answer invites, when a prompt can go now.
    pub(super) fn quick_replies(&self) -> Vec<Reply> {
        let Some(open) = &self.open else { return Vec::new() };
        if self.live_running() || !super::can_continue(&open.summary) || open.failed.is_some() || self.live().is_some_and(|live| !live.asks.is_empty()) {
            return Vec::new();
        }
        let Some(last) = open.items.last() else { return Vec::new() };
        // An answer that ended in words, not in a call it was making.
        if last.role != Role::Assistant || !matches!(last.pieces.last(), Some(Piece::Markdown(_))) {
            return Vec::new();
        }
        replies(&last.text)
    }

    /// The buttons over the composer: one sends its reply.
    pub(super) fn render_replies(&self, replies: &[Reply], theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if replies.is_empty() {
            return None;
        }
        let theme = *theme;
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .mb(px(8.))
                .children(replies.iter().enumerate().map(|(ix, reply)| {
                    let text = reply.text.clone();
                    let tip = if reply.text == reply.label { t("replies.tip").to_owned() } else { reply.text.clone() };
                    div()
                        .id(("reply", ix))
                        .flex()
                        .items_center()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(13.))
                        .border_1()
                        .border_color(theme.border)
                        .text_size(px(12.5))
                        .text_color(theme.text_secondary)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.hover).text_color(theme.text))
                        .child(reply.label.clone())
                        .tooltip(move |_, cx| tooltip(tip.clone(), None, cx))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.composer = TextField::from_text(text.clone());
                            this.send(cx);
                        }))
                }))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Reply, replies};

    fn labels(answer: &str) -> Vec<String> {
        replies(answer).into_iter().map(|reply| reply.label).collect()
    }

    #[test]
    fn a_question_that_takes_yes_or_no_gets_them_in_its_language() {
        assert_eq!(labels("Готово, тесты проходят.\n\nСделать это в той же ветке?"), vec!["Да", "Нет"]);
        assert_eq!(labels("All set.\n\nShall I merge it into main?"), vec!["Yes", "No"]);
        assert_eq!(labels("Это стоит одного вызова модели на ход. Включить?"), vec!["Да", "Нет"]);
    }

    #[test]
    fn an_open_question_or_no_question_gets_nothing() {
        assert!(labels("Как назвать новую ветку?").is_empty());
        assert!(labels("What should the button say?").is_empty());
        assert!(labels("Оставить как есть или убрать?").is_empty(), "a choice of its own");
        assert!(labels("Done: the build is in target/test-build.").is_empty());
        assert!(labels("Here is the code:\n\n```rust\nfn main() { dbg!(1); } // ok?\n```").is_empty());
        assert!(labels("").is_empty());
    }

    #[test]
    fn the_options_of_a_list_before_the_question_are_its_replies() {
        let answer = "Есть два пути.\n\n1. **Вынести** окно в отдельный модуль.\n2. Оставить в `shell.rs`;\n\nКакой берём?";
        assert_eq!(
            replies(answer),
            vec![
                Reply { label: "1. Вынести окно в отдельный модуль".into(), text: "Вынести окно в отдельный модуль".into() },
                Reply { label: "2. Оставить в shell.rs".into(), text: "Оставить в shell.rs".into() },
            ]
        );
        let same_paragraph = "Options:\n- keep the cache\n- drop the cache\nWhich one?";
        assert_eq!(labels(same_paragraph), vec!["keep the cache", "drop the cache"]);
    }

    #[test]
    fn a_long_option_goes_as_its_number_and_a_long_list_gives_nothing() {
        let long = "x".repeat(200);
        let answer = format!("1. {long}\n2. short\n\nWhich?");
        let got = replies(&answer);
        assert_eq!(got[0].text, "1");
        assert!(got[0].label.ends_with('…') && got[0].label.chars().count() <= 52);
        assert_eq!(got[1].text, "short");
        let many = (1..=8).map(|n| format!("{n}. item {n}")).collect::<Vec<_>>().join("\n");
        assert!(labels(&format!("{many}\n\nWhich one?")).is_empty());
    }
}
