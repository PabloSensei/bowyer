//! The changed files of a session as a tree of folders. Chains of folders with one folder
//! inside and no files show as one row (`.claude/worktrees`), as file trees of editors do.
//! Folders stay closed to one line with their totals until the user opens them. Files out of
//! the session's folder go under one group at the end, with the temporary ones in a group of
//! their own inside it and the user's home as `~`.

use std::collections::HashSet;

use model::FileChange;
use ui_kit::prelude::*;
use ui_kit::*;

use super::{MONO, Shell};

/// A folder of changed files.
#[derive(Debug, Default, PartialEq)]
pub(super) struct ChangeDir<'a> {
    /// The name shown: one folder or a chain of them, `a/b`.
    pub name: String,
    /// The path from the session's folder, the key of its open state.
    pub path: String,
    pub dirs: Vec<ChangeDir<'a>>,
    pub files: Vec<(String, &'a FileChange)>,
    /// A group the tree makes, not a folder: it keeps its name and goes last.
    pub group: bool,
}

impl ChangeDir<'_> {
    pub fn file_count(&self) -> usize {
        self.files.len() + self.dirs.iter().map(ChangeDir::file_count).sum::<usize>()
    }

    pub fn totals(&self) -> (u64, u64) {
        let own = self.files.iter().fold((0, 0), |(a, r), (_, change)| (a + u64::from(change.added), r + u64::from(change.removed)));
        self.dirs.iter().map(ChangeDir::totals).fold(own, |(a, r), (da, dr)| (a + da, r + dr))
    }
}

/// `path` from the session's folder when it lies inside it, with `/` for separators.
pub(super) fn relative_path(path: &str, cwd: &str) -> String {
    let normalized = path.replace('\\', "/");
    let base = cwd.replace('\\', "/");
    let base = base.trim_end_matches('/');
    let cut = base.len();
    // Only the comparison ignores case; the cut is the one of the original spelling. A case
    // mapping may change the byte length (`ẞ` and `ß`), so a cut taken from the other
    // spelling could fall inside a character of the path.
    let inside = !base.is_empty()
        && normalized.len() > cut
        && normalized.is_char_boundary(cut)
        && normalized.as_bytes()[cut] == b'/'
        && if cfg!(windows) { normalized[..cut].to_lowercase() == base.to_lowercase() } else { &normalized[..cut] == base };
    if inside { normalized[cut + 1..].to_owned() } else { normalized }
}

/// Where a file out of the session's folder lies.
#[derive(Debug, PartialEq)]
enum Outside {
    /// Under the system's folder of temporary files, with the path from there.
    Temp(String),
    /// Elsewhere, with the path from the user's home as `~/…`, or the whole path.
    Other(String),
}

/// The length of the user's home at the start of `path` (`/`-separated): `C:/Users/<name>`,
/// `/home/<name>`, `/Users/<name>` or `/root`.
fn home_len(path: &str) -> Option<usize> {
    let lower = path.to_ascii_lowercase();
    let after = |prefix: &str| -> Option<usize> {
        let rest = lower.strip_prefix(prefix)?;
        let name = rest.split('/').next().filter(|name| !name.is_empty())?;
        Some(prefix.len() + name.len())
    };
    if lower.len() > 3 && lower.as_bytes()[1] == b':' && lower[2..].starts_with("/users/") {
        return after(&lower[..9]);
    }
    after("/home/").or_else(|| after("/users/")).or_else(|| (lower == "/root" || lower.starts_with("/root/")).then_some(5))
}

fn outside(path: &str) -> Outside {
    let lower = path.to_ascii_lowercase();
    if let Some(home) = home_len(path) {
        let rest = &path[home..];
        if lower[home..].starts_with("/appdata/local/temp/") {
            return Outside::Temp(rest["/appdata/local/temp/".len()..].to_owned());
        }
        return Outside::Other(format!("~{rest}"));
    }
    for temp in ["/tmp/", "/var/tmp/"] {
        if let Some(rest) = lower.strip_prefix(temp) {
            return Outside::Temp(path[path.len() - rest.len()..].to_owned());
        }
    }
    // Windows' own temporary folder, and macOS's per-user one.
    if let Some(at) = lower.find("/windows/temp/").filter(|&at| at <= 2) {
        return Outside::Temp(path[at + "/windows/temp/".len()..].to_owned());
    }
    if let Some(at) = lower.strip_prefix("/private").unwrap_or(&lower).strip_prefix("/var/folders/").map(|rest| lower.len() - rest.len()) {
        let rest = &path[at..];
        // `/var/folders/<xx>/<id>/T/…`
        let parts: Vec<&str> = rest.splitn(4, '/').collect();
        if parts.len() == 4 && parts[2] == "T" {
            return Outside::Temp(parts[3].to_owned());
        }
    }
    Outside::Other(path.to_owned())
}

/// The group named `name` under `dir`, made when it is not there.
fn group<'d, 'a>(dir: &'d mut ChangeDir<'a>, key: &str, name: &str) -> &'d mut ChangeDir<'a> {
    let path = if dir.path.is_empty() { key.to_owned() } else { format!("{}/{key}", dir.path) };
    let at = match dir.dirs.iter().position(|d| d.group && d.path == path) {
        Some(at) => at,
        None => {
            dir.dirs.push(ChangeDir { name: name.to_owned(), path, group: true, ..Default::default() });
            dir.dirs.len() - 1
        }
    };
    &mut dir.dirs[at]
}

/// The tree of `changes`, folders and files by name.
pub(super) fn build<'a>(changes: &'a [FileChange], cwd: &str) -> ChangeDir<'a> {
    let mut root = ChangeDir::default();
    for change in changes {
        let path = relative_path(&change.path, cwd);
        // A session without a folder has no "out of it".
        let inside = cwd.trim().is_empty() || (!path.starts_with('/') && !(path.len() > 1 && path.as_bytes()[1] == b':'));
        let (mut dir, path) = if inside {
            (&mut root, path)
        } else {
            let out = group(&mut root, "\u{1}outside", crate::i18n::t("changes.outside"));
            match outside(&path) {
                Outside::Temp(rest) => (group(out, "\u{1}temp", crate::i18n::t("changes.temp")), rest),
                Outside::Other(rest) => (out, rest),
            }
        };
        let mut parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let Some(name) = parts.pop() else { continue };
        for part in parts {
            let at = match dir.dirs.iter().position(|d| !d.group && d.name == part) {
                Some(at) => at,
                None => {
                    let path = if dir.path.is_empty() { part.to_owned() } else { format!("{}/{part}", dir.path) };
                    dir.dirs.push(ChangeDir { name: part.to_owned(), path, ..Default::default() });
                    dir.dirs.len() - 1
                }
            };
            dir = &mut dir.dirs[at];
        }
        dir.files.push((name.to_owned(), change));
    }
    sort_and_join(&mut root);
    root
}

fn sort_and_join(dir: &mut ChangeDir<'_>) {
    for child in &mut dir.dirs {
        sort_and_join(child);
        while !child.group && child.files.is_empty() && child.dirs.len() == 1 && !child.dirs[0].group {
            let inner = child.dirs.pop().unwrap_or_default();
            child.name = format!("{}/{}", child.name, inner.name);
            child.path = inner.path;
            child.dirs = inner.dirs;
            child.files = inner.files;
        }
    }
    dir.dirs.sort_by_key(|d| (d.group, d.name.to_lowercase()));
    dir.files.sort_by_key(|f| f.0.to_lowercase());
}

/// The rows of the tree; files of the session's own folder first.
pub(super) fn render(changes: &[FileChange], cwd: &str, opened: &HashSet<String>, theme: &Theme, cx: &mut Context<Shell>) -> impl IntoElement {
    let root = build(changes, cwd);
    let mut rows = Vec::new();
    push_files(&root, 0, &mut rows, theme, cx);
    push_dirs(&root, 0, opened, &mut rows, theme, cx);
    div()
        .flex()
        .flex_col()
        .gap(px(1.))
        .children(rows)
        .child(div().pt(px(6.)).text_size(px(11.)).text_color(theme.text_muted).child(crate::i18n::t("changes.counted")))
}

const INDENT: f32 = 14.;

fn counts(added: u64, removed: u64, theme: &Theme) -> [Div; 2] {
    [
        div().flex_none().text_color(theme.success).font_family(MONO).text_size(px(11.)).child(format!("+{added}")),
        div().flex_none().text_color(theme.error).font_family(MONO).text_size(px(11.)).child(format!("−{removed}")),
    ]
}

fn push_dirs(dir: &ChangeDir<'_>, depth: usize, opened: &HashSet<String>, rows: &mut Vec<AnyElement>, theme: &Theme, cx: &mut Context<Shell>) {
    for child in &dir.dirs {
        let open = opened.contains(&child.path);
        let (added, removed) = child.totals();
        let toggle = child.path.clone();
        rows.push(
            div()
                .id(SharedString::from(format!("change-dir-{}", child.path)))
                .flex()
                .items_center()
                .gap(px(4.))
                .h(px(22.))
                .pl(px(depth as f32 * INDENT))
                .rounded(px(5.))
                .hover(|style| style.bg(theme.hover))
                .text_size(px(12.))
                .text_color(theme.text_secondary)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if !this.opened_change_folders.remove(&toggle) {
                        this.opened_change_folders.insert(toggle.clone());
                    }
                    cx.notify();
                }))
                .child(icon_sized(if open { "general/chevronDown" } else { "general/chevronRight" }, 12., theme))
                .child(icon_sized("general/folder", 14., theme))
                .child(div().flex_1().min_w_0().truncate().when(child.group, |this| this.italic()).child(child.name.clone()))
                .child(div().flex_none().text_color(theme.text_muted).text_size(px(11.)).child(child.file_count().to_string()))
                .when(!open, |this| this.children(counts(added, removed, theme)))
                .into_any_element(),
        );
        if open {
            push_dirs(child, depth + 1, opened, rows, theme, cx);
            push_files(child, depth + 1, rows, theme, cx);
        }
    }
}

fn push_files(dir: &ChangeDir<'_>, depth: usize, rows: &mut Vec<AnyElement>, theme: &Theme, cx: &mut Context<Shell>) {
    for (name, change) in &dir.files {
        let path = change.path.clone();
        let kind_color = match change.kind {
            model::ChangeKind::Created => theme.success,
            model::ChangeKind::Modified => theme.info,
            model::ChangeKind::Deleted => theme.error,
        };
        rows.push(
            div()
                .id(SharedString::from(format!("change-{path}")))
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(22.))
                .pl(px(depth as f32 * INDENT + if depth > 0 { 16. } else { 0. }))
                .rounded(px(5.))
                .hover(|style| style.bg(theme.hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.open_preview(path.clone(), cx)))
                .text_size(px(12.))
                .child(div().size(px(6.)).flex_none().rounded_full().bg(kind_color))
                .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                .children(counts(u64::from(change.added), u64::from(change.removed), theme))
                .into_any_element(),
        );
    }
}

#[cfg(test)]
mod tests {
    use model::FileChange;

    use super::{build, relative_path};

    fn change(path: &str, added: u32) -> FileChange {
        FileChange { path: path.into(), kind: model::ChangeKind::Modified, added, removed: 1, edits: 1 }
    }

    /// A folder of another spelling is inside only where the file system ignores case, and
    /// a case mapping that changes the byte length never cuts a path in the middle.
    #[test]
    fn a_folder_is_inside_by_the_file_systems_rule_for_case() {
        assert_eq!(relative_path("/w/project/a.rs", "/w/project"), "a.rs");
        let sibling = relative_path("/w/Project/a.rs", "/w/project");
        assert_eq!(sibling == "a.rs", cfg!(windows), "{sibling}");
        for (path, cwd) in [("/ẞ/é", "/ß"), ("/ß/é", "/ẞ")] {
            assert!(!relative_path(path, cwd).is_empty(), "{path} under {cwd}");
        }
    }

    #[test]
    fn single_folder_chains_join_and_totals_add_up() {
        let changes = vec![
            change("C:\\w\\ide\\NOTES.md", 10),
            change("C:/w/ide/.claude/worktrees/t1/src/a.rs", 2),
            change("C:/w/ide/.claude/worktrees/t2/src/b.rs", 3),
            change("C:/w/ide/.claude/worktrees/t2/README.md", 4),
        ];
        let root = build(&changes, "C:\\w\\ide");
        assert_eq!(root.files.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), vec!["NOTES.md"]);
        let names: Vec<&str> = root.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec![".claude/worktrees"]);
        let worktrees = &root.dirs[0];
        assert_eq!(worktrees.path, ".claude/worktrees");
        assert_eq!(worktrees.file_count(), 3);
        assert_eq!(worktrees.totals(), (9, 3));
        assert_eq!(worktrees.dirs[0].name, "t1/src");
        assert_eq!(worktrees.dirs[0].path, ".claude/worktrees/t1/src");
        assert_eq!(worktrees.dirs[1].name, "t2", "a folder with a file of its own stays");
        assert_eq!(worktrees.dirs[1].dirs[0].name, "src");
    }

    /// Files out of the session's folder go under one group at the end: the temporary ones in
    /// a group of their own, the others from the home as `~`, and the rest whole.
    #[test]
    fn files_out_of_the_folder_go_last_in_a_group() {
        let changes = vec![
            change("C:/w/ide/zeta/a.rs", 1),
            change("C:\\Users\\me\\AppData\\Local\\Temp\\claude\\s1\\scratchpad\\seed.py", 2),
            change("C:/Users/me/AppData/Local/Temp/blocks.py", 3),
            change("C:/Users/me/site/assets/a.png", 4),
            change("/tmp/x/notes.txt", 5),
            change("D:/demo/main.rs", 6),
        ];
        let root = build(&changes, "C:\\w\\ide");
        let names: Vec<&str> = root.dirs.iter().map(|d| d.name.as_str()).collect();
        let outside = crate::i18n::t("changes.outside");
        assert_eq!(names, vec!["zeta", outside], "a group goes after the folders, even one named later");
        let group = &root.dirs[1];
        assert!(group.group);
        assert_eq!(group.file_count(), 5);
        let inner: Vec<&str> = group.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(inner, vec!["D:/demo", "~/site/assets", crate::i18n::t("changes.temp")]);
        let temp = &group.dirs[2];
        assert_eq!(temp.files.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), vec!["blocks.py"]);
        let temp_dirs: Vec<&str> = temp.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(temp_dirs, vec!["claude/s1/scratchpad", "x"]);
        assert_eq!(temp.totals(), (10, 3));
    }

    #[test]
    fn a_session_without_a_folder_has_nothing_outside_it() {
        let changes = vec![change("C:/w/a.rs", 1), change("/tmp/b.rs", 1)];
        let root = build(&changes, "");
        assert!(root.dirs.iter().all(|d| !d.group), "{:?}", root.dirs.iter().map(|d| &d.name).collect::<Vec<_>>());
        assert_eq!(root.file_count(), 2);
    }

    #[test]
    fn homes_and_temporary_folders_are_told_apart() {
        use super::{Outside, outside};
        assert_eq!(outside("C:/Users/me/AppData/Local/Temp/a/b.py"), Outside::Temp("a/b.py".into()));
        assert_eq!(outside("C:/Users/me/.claude/x.md"), Outside::Other("~/.claude/x.md".into()));
        assert_eq!(outside("/home/u/p/x.rs"), Outside::Other("~/p/x.rs".into()));
        assert_eq!(outside("/root/x.rs"), Outside::Other("~/x.rs".into()));
        assert_eq!(outside("/Users/u/x.rs"), Outside::Other("~/x.rs".into()));
        assert_eq!(outside("/tmp/a.txt"), Outside::Temp("a.txt".into()));
        assert_eq!(outside("/private/var/folders/ab/xyz/T/t.py"), Outside::Temp("t.py".into()));
        assert_eq!(outside("C:/Windows/Temp/w.log"), Outside::Temp("w.log".into()));
        assert_eq!(outside("/etc/hosts"), Outside::Other("/etc/hosts".into()));
    }
}
