//! The prompt templates the user saves: whole prompts the composer offers after `/`.
//! They are kept in the library as JSON, under a setting of their own, and never in the
//! files of a harness.

use serde::{Deserialize, Serialize};

/// The library setting the templates are kept under: a JSON array of [`PromptTemplate`].
pub(super) const SETTING: &str = "prompt.templates";

/// A prompt the user saved, offered in the composer's `/` menu by its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PromptTemplate {
    pub name: String,
    pub body: String,
}

/// How many characters of a body a list shows beside its name.
const PREVIEW_CHARS: usize = 80;

/// A name as the menu and the library keep it: no surrounding space and no leading slash.
pub(super) fn normalize_name(raw: &str) -> String {
    raw.trim().trim_start_matches('/').trim().to_owned()
}

/// The template `name` and `body` make, when both are filled: a name without its slash and
/// a body with no surrounding space. `None` for an empty name or body.
pub(super) fn normalize(name: &str, body: &str) -> Option<PromptTemplate> {
    let name = normalize_name(name);
    let body = body.trim();
    (!name.is_empty() && !body.is_empty()).then(|| PromptTemplate { name, body: body.to_owned() })
}

/// The templates a library value holds. A broken, empty or missing value is no template at
/// all; entries without a name or body are skipped, and a name saved twice keeps the last.
pub(super) fn parse_templates(raw: Option<&str>) -> Vec<PromptTemplate> {
    let parsed: Vec<PromptTemplate> = raw.and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
    let mut list = Vec::new();
    for template in parsed {
        upsert_template(&mut list, &template.name, &template.body);
    }
    list
}

/// The JSON a library setting holds.
pub(super) fn encode_templates(list: &[PromptTemplate]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_owned())
}

/// Adds `name` and `body` to `list`, or replaces the template of that name. A name matches
/// whatever its case. Returns whether both were filled, in which case `list` changed.
pub(super) fn upsert_template(list: &mut Vec<PromptTemplate>, name: &str, body: &str) -> bool {
    let Some(template) = normalize(name, body) else { return false };
    match list.iter_mut().find(|saved| saved.name.eq_ignore_ascii_case(&template.name)) {
        Some(saved) => *saved = template,
        None => list.push(template),
    }
    true
}

/// Removes the template of `name`, whatever its case. Returns whether one was there.
pub(super) fn remove_template(list: &mut Vec<PromptTemplate>, name: &str) -> bool {
    let name = normalize_name(name);
    let before = list.len();
    list.retain(|saved| !saved.name.eq_ignore_ascii_case(&name));
    list.len() != before
}

/// One line of `body`, shortened to [`PREVIEW_CHARS`], for the menus that show it beside a
/// name. Line breaks become spaces.
pub(super) fn preview(body: &str) -> String {
    let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    model::shorten(&line, PREVIEW_CHARS)
}

/// The templates that answer a query typed after `/`, those whose name starts with it first
/// and the others whose name or body contains it after them. The order saved is kept inside
/// each group. Matching ignores case.
pub(super) fn matching<'a>(list: &'a [PromptTemplate], query: &str) -> Vec<&'a PromptTemplate> {
    let query = query.to_lowercase();
    let mut found: Vec<(bool, &PromptTemplate)> = list
        .iter()
        .filter_map(|template| {
            let name = template.name.to_lowercase();
            let starts = name.starts_with(&query);
            let answers = query.is_empty() || starts || name.contains(&query) || template.body.to_lowercase().contains(&query);
            answers.then_some((!starts, template))
        })
        .collect();
    // A stable sort keeps the saved order inside the two groups.
    found.sort_by_key(|(not_starts, _)| *not_starts);
    found.into_iter().map(|(_, template)| template).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        PromptTemplate, encode_templates, matching, normalize_name, parse_templates, preview, remove_template, upsert_template,
    };

    fn template(name: &str, body: &str) -> PromptTemplate {
        PromptTemplate { name: name.into(), body: body.into() }
    }

    #[test]
    fn templates_round_trip_through_json() {
        let list = vec![template("review", "Check this diff line by line"), template("tests", "Write tests for")];
        assert_eq!(parse_templates(Some(&encode_templates(&list))), list);
    }

    #[test]
    fn a_broken_or_empty_value_has_no_templates() {
        assert!(parse_templates(None).is_empty());
        assert!(parse_templates(Some("")).is_empty());
        assert!(parse_templates(Some("not json")).is_empty());
        assert!(parse_templates(Some("null")).is_empty());
        assert!(parse_templates(Some("{}")).is_empty());
    }

    #[test]
    fn parsing_cleans_names_and_drops_unfilled_entries() {
        let raw = r#"[
            {"name": " /review ", "body": " Check this diff "},
            {"name": "", "body": "no name"},
            {"name": "empty", "body": "   "}
        ]"#;
        assert_eq!(parse_templates(Some(raw)), vec![template("review", "Check this diff")]);
    }

    #[test]
    fn a_name_saved_twice_keeps_the_last() {
        let raw = r#"[{"name":"review","body":"first"},{"name":"Review","body":"second"}]"#;
        assert_eq!(parse_templates(Some(raw)), vec![template("Review", "second")]);
    }

    #[test]
    fn a_slash_goes_and_an_empty_name_does_not() {
        assert_eq!(normalize_name(" /review "), "review");
        assert_eq!(normalize_name("//tests"), "tests");
        assert_eq!(normalize_name(" / "), "");
    }

    #[test]
    fn upsert_adds_a_new_name_and_updates_the_one_saved() {
        let mut list = vec![template("review", "first")];
        assert!(upsert_template(&mut list, "tests", "Write tests"));
        assert_eq!(list, vec![template("review", "first"), template("tests", "Write tests")]);
        assert!(upsert_template(&mut list, " /Review ", "second"));
        assert_eq!(list, vec![template("Review", "second"), template("tests", "Write tests")], "a name matches by case");
        assert!(!upsert_template(&mut list, "  ", "no name"));
        assert!(!upsert_template(&mut list, "empty", "   "));
        assert_eq!(list.len(), 2, "an unfilled template is not kept");
    }

    #[test]
    fn remove_takes_the_template_of_a_name() {
        let mut list = vec![template("review", "first"), template("tests", "second")];
        assert!(remove_template(&mut list, " /REVIEW "));
        assert_eq!(list, vec![template("tests", "second")]);
        assert!(!remove_template(&mut list, "review"), "nothing left to remove");
    }

    #[test]
    fn a_preview_is_one_short_line() {
        let body = "Line one\nline two\twith   spaces";
        assert_eq!(preview(body), "Line one line two with spaces");
        let long = "x".repeat(120);
        let shown = preview(&long);
        assert_eq!(shown.chars().count(), 81);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn a_query_matches_names_first_and_then_bodies() {
        let list = vec![
            template("notes", "Some notes about tests"),
            template("tests", "Write tests for the change"),
            template("review", "Check this diff"),
        ];
        let names = |query: &str| matching(&list, query).into_iter().map(|template| template.name.clone()).collect::<Vec<_>>();
        assert_eq!(names("test"), vec!["tests", "notes"], "the name that starts with it comes first");
        assert_eq!(names("diff"), vec!["review"], "a body answers too");
        assert_eq!(names("REV"), vec!["review"]);
        assert!(names("nothing like it").is_empty());
        assert_eq!(names("").len(), 3, "the empty query shows them all");
    }

    #[test]
    fn the_composer_inserts_the_body_and_leaves_the_caret_after_it() {
        let list = vec![template("review", "Check this diff\nline by line")];
        let template = matching(&list, "rev")[0];
        let (text, caret) = crate::shell::composer::insert_at("/rev please", 0..4, &template.body).expect("a range on character edges");
        assert_eq!(text, "Check this diff\nline by line please");
        assert_eq!(caret, template.body.len(), "the caret follows the body, ready for more typing");
    }
}
