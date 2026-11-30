//! A session in a branch of its own: a git worktree that Bowyer makes beside the repository's
//! main checkout, merges back into whatever branch that checkout is on, or throws away.
//!
//! The worktrees live in `<main checkout>/.bowyer-worktrees/<name>` on branches named
//! `bowyer/<name>`; the folder is left out of the repository through `.git/info/exclude`, so
//! the main checkout stays clean. Only branches with that prefix are merged or discarded: a
//! worktree an agent or the user made is not Bowyer's to remove.

use std::io;

use envs::Environment;

/// The prefix of the branches Bowyer makes.
pub const BRANCH_PREFIX: &str = "bowyer/";

/// The folder of the main checkout that holds Bowyer's worktrees.
pub const FOLDER: &str = ".bowyer-worktrees";

/// What keeps git from waiting for anybody: no terminal questions and no editor (a merge
/// commit takes its message from the command line).
const QUIET: [(&str, &str); 4] = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", "true"), ("GIT_MERGE_AUTOEDIT", "no"), ("GIT_SEQUENCE_EDITOR", "true")];

fn git(env: &dyn Environment, cwd: &str, args: &[&str]) -> io::Result<String> {
    let mut all = vec!["-c", "core.quotepath=off"];
    all.extend_from_slice(args);
    env.run_with_vars("git", &all, Some(cwd), &QUIET)
}

fn fail(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

/// A worktree made for a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    /// The main checkout of the repository.
    pub root: String,
    /// The worktree's own folder.
    pub path: String,
    pub branch: String,
    /// Where the session starts: the same subfolder of the worktree the chosen folder was
    /// of its checkout.
    pub cwd: String,
}

/// A worktree of Bowyer's as it stands now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub root: String,
    pub path: String,
    pub branch: String,
    /// The branch the main checkout is on: what a merge goes into. `None` on a detached head.
    pub target: Option<String>,
    /// Changed, added or deleted files the worktree has not committed.
    pub uncommitted: usize,
    /// Commits of the branch the target does not have.
    pub ahead: usize,
}

/// How a merge ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    /// Files committed in the worktree before the merge.
    pub committed: usize,
    /// The worktree's folder and branch are gone; or why they are not (a process still in
    /// the folder, say): the merge itself is done either way.
    pub removed: Result<(), String>,
}

/// The main checkout of the repository that holds `cwd`, from any of its worktrees.
pub fn main_root(env: &dyn Environment, cwd: &str) -> io::Result<String> {
    let common = git(env, cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).map_err(|_| fail("not a git repository"))?;
    let common = common.trim().trim_end_matches(['/', '\\']);
    match common.strip_suffix("/.git").or_else(|| common.strip_suffix("\\.git")) {
        Some(root) if !root.is_empty() => Ok(root.to_owned()),
        _ => Err(fail("a bare repository has no checkout to start from")),
    }
}

/// Makes a worktree on a new branch `bowyer/<name>` from the commit the checkout of `cwd`
/// is at. Uncommitted changes and ignored files of that checkout are not in it.
pub fn create(env: &dyn Environment, cwd: &str, name: &str) -> io::Result<Created> {
    if name.is_empty() || name.starts_with(['-', '.']) || name.contains(['/', '\\', ' ', ':', '~', '^', '?', '*', '[']) || name.contains("..") {
        return Err(fail(format!("not a name for a branch: {name}")));
    }
    let root = main_root(env, cwd)?;
    let top = git(env, cwd, &["rev-parse", "--show-toplevel"])?.trim().to_owned();
    let prefix = git(env, cwd, &["rev-parse", "--show-prefix"])?.trim().trim_end_matches('/').to_owned();
    git(env, &top, &["rev-parse", "--verify", "--quiet", "HEAD"]).map_err(|_| fail("the repository has no commit yet to start a branch from"))?;
    let branch = format!("{BRANCH_PREFIX}{name}");
    let path = format!("{root}/{FOLDER}/{name}");
    exclude(env, &root)?;
    git(env, &top, &["worktree", "add", "--quiet", "-b", &branch, &path, "HEAD"])?;
    let cwd = if prefix.is_empty() { path.clone() } else { format!("{path}/{prefix}") };
    let native = |path: String| if env.is_windows() { path.replace('/', "\\") } else { path };
    Ok(Created { root: native(root), path: native(path), branch, cwd: native(cwd) })
}

/// Leaves the worktrees' folder out of the repository, in `.git/info/exclude` (which is
/// the user's own and not committed), unless something ignores it already.
fn exclude(env: &dyn Environment, root: &str) -> io::Result<()> {
    if git(env, root, &["check-ignore", "-q", &format!("{FOLDER}/x")]).is_ok() {
        return Ok(());
    }
    let file = git(env, root, &["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"])?.trim().to_owned();
    let line = format!("\n# Worktrees of Bowyer's sessions\n/{FOLDER}/\n");
    if env.id().is_local() {
        use std::io::Write;
        if let Some(parent) = std::path::Path::new(&file).parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new().create(true).append(true).open(&file)?.write_all(line.as_bytes())
    } else {
        env.run_with_input("sh", &["-c", "mkdir -p \"$(dirname \"$1\")\" && cat >> \"$1\"", "sh", &file], None, line.as_bytes()).map(|_| ())
    }
}

/// The worktree of Bowyer's that holds `cwd`, if it is one.
pub fn info(env: &dyn Environment, cwd: &str) -> io::Result<Option<Info>> {
    let Ok(branch) = git(env, cwd, &["symbolic-ref", "--short", "-q", "HEAD"]) else { return Ok(None) };
    let branch = branch.trim().to_owned();
    if !branch.starts_with(BRANCH_PREFIX) {
        return Ok(None);
    }
    let path = git(env, cwd, &["rev-parse", "--show-toplevel"])?.trim().to_owned();
    let root = main_root(env, cwd)?;
    if same_folder(&path, &root) {
        // The main checkout itself is on a branch of that name: nothing of Bowyer's to merge.
        return Ok(None);
    }
    let uncommitted = git(env, &path, &["status", "--porcelain=v1", "--untracked-files=all"])?.lines().filter(|line| !line.trim().is_empty()).count();
    let target = git(env, &root, &["symbolic-ref", "--short", "-q", "HEAD"]).ok().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let ahead = match &target {
        Some(target) => git(env, &root, &["rev-list", "--count", &format!("{target}..{branch}")])?.trim().parse().unwrap_or(0),
        None => 0,
    };
    Ok(Some(Info { root, path, branch, target, uncommitted, ahead }))
}

fn same_folder(a: &str, b: &str) -> bool {
    let plain = |path: &str| path.replace('\\', "/").trim_end_matches('/').to_lowercase();
    plain(a) == plain(b)
}

/// Whether the main checkout is in the middle of a merge, a rebase, a cherry-pick or a
/// revert: a merge into it then is not the window's to start.
fn busy(env: &dyn Environment, root: &str) -> io::Result<Option<&'static str>> {
    for (name, what) in [("MERGE_HEAD", "a merge"), ("rebase-merge", "a rebase"), ("rebase-apply", "a rebase"), ("CHERRY_PICK_HEAD", "a cherry-pick"), ("REVERT_HEAD", "a revert")] {
        let path = git(env, root, &["rev-parse", "--path-format=absolute", "--git-path", name])?.trim().to_owned();
        let there = if env.id().is_local() { std::path::Path::new(&path).exists() } else { env.run("test", &["-e", &path], None).is_ok() };
        if there {
            return Ok(Some(what));
        }
    }
    Ok(None)
}

/// Commits what the worktree has not (all of it, as `message`), merges its branch into the
/// branch of the main checkout with a merge commit, then removes the worktree and its
/// branch. A conflict leaves the main checkout as it was and the worktree in place.
pub fn merge(env: &dyn Environment, info: &Info, message: &str) -> io::Result<Merged> {
    let Some(target) = &info.target else {
        return Err(fail("the main checkout is on no branch (a detached head): switch it to the branch to merge into"));
    };
    if let Some(what) = busy(env, &info.root)? {
        return Err(fail(format!("the main checkout is in the middle of {what}: finish or abort it first")));
    }
    let mut committed = 0;
    let status = git(env, &info.path, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    let changed = status.lines().filter(|line| !line.trim().is_empty()).count();
    if changed > 0 {
        git(env, &info.path, &["add", "-A"])?;
        env.run_with_input("git", &["-c", "core.quotepath=off", "commit", "-q", "-F", "-"], Some(&info.path), message.as_bytes())
            .map_err(|error| fail(format!("the changes of the worktree could not be committed: {}", error.to_string().trim())))?;
        committed = changed;
    }
    let subject = format!("Merge {} into {target}", info.branch);
    if let Err(error) = git(env, &info.root, &["merge", "--no-ff", "--no-edit", "-m", &subject, &info.branch]) {
        let conflict = busy(env, &info.root)? == Some("a merge");
        if conflict {
            let _ = git(env, &info.root, &["merge", "--abort"]);
            return Err(fail(format!(
                "{} and {target} change the same lines: nothing was merged; merge by hand or ask the agent to rebase its branch",
                info.branch
            )));
        }
        return Err(fail(format!("git did not merge: {}", error.to_string().trim())));
    }
    let removed = remove(env, info, false);
    Ok(Merged { committed, removed })
}

/// Throws the worktree away with its branch and every change and commit in it.
pub fn discard(env: &dyn Environment, info: &Info) -> io::Result<()> {
    remove(env, info, true).map_err(fail)
}

fn remove(env: &dyn Environment, info: &Info, force: bool) -> Result<(), String> {
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&info.path);
    git(env, &info.root, &args).map_err(|error| format!("the folder {} stays: {}", info.path, error.to_string().trim()))?;
    let delete = if force { "-D" } else { "-d" };
    git(env, &info.root, &["branch", delete, &info.branch]).map_err(|error| format!("the branch {} stays: {}", info.branch, error.to_string().trim()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use envs::LocalEnvironment;
    use std::path::Path;
    use test_support::TempDir;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A repository on `main` with one commit, its folder as git names it.
    fn repo(dir: &TempDir) -> String {
        let root = dir.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        git_ok(root, &["config", "user.email", "test@example.com"]);
        git_ok(root, &["config", "user.name", "Test"]);
        // Files as written, whatever the machine's own setting.
        git_ok(root, &["config", "core.autocrlf", "false"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "one\ntwo\nthree\n").unwrap();
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-q", "-m", "Start"]);
        git_ok(root, &["rev-parse", "--show-toplevel"]).trim().to_owned()
    }

    fn has_git() -> bool {
        std::process::Command::new("git").arg("--version").output().is_ok()
    }

    #[test]
    fn a_session_branch_is_made_merged_and_gone() {
        if !has_git() {
            return;
        }
        let dir = TempDir::new("wt_merge");
        let top = repo(&dir);
        let env = LocalEnvironment::new();
        // Started from a subfolder: the session starts in the same subfolder of the worktree.
        let made = create(&env, &format!("{top}/src"), "fix-one").unwrap();
        assert_eq!(made.branch, "bowyer/fix-one");
        assert!(Path::new(&made.cwd).is_dir() && made.cwd.replace('\\', "/").ends_with(".bowyer-worktrees/fix-one/src"), "{made:?}");
        let main_status = git_ok(dir.path(), &["status", "--porcelain"]);
        assert!(main_status.trim().is_empty(), "the worktrees' folder is left out: {main_status}");
        assert!(create(&env, &top, "fix-one").is_err(), "the same name twice");
        assert!(create(&env, &top, "../out").is_err());

        // From inside the worktree, the main checkout is still the root: no nesting.
        assert!(same_folder(&main_root(&env, &made.cwd).unwrap(), &top));

        std::fs::write(Path::new(&made.cwd).join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::write(Path::new(&made.cwd).join("new.txt"), "new\n").unwrap();
        let info = info(&env, &made.cwd).unwrap().unwrap();
        assert_eq!((info.uncommitted, info.ahead, info.target.as_deref()), (2, 0, Some("main")));

        let merged = merge(&env, &info, "Fix one\n\nFrom the session").unwrap();
        assert_eq!(merged.committed, 2);
        assert_eq!(merged.removed, Ok(()));
        assert_eq!(std::fs::read_to_string(dir.path().join("src/a.txt")).unwrap(), "one\nTWO\nthree\n");
        assert!(dir.path().join("src/new.txt").is_file());
        assert!(!Path::new(&made.path).exists());
        assert!(git_ok(dir.path(), &["branch", "--list", "bowyer/*"]).trim().is_empty());
        assert!(git_ok(dir.path(), &["log", "-1", "--format=%s"]).contains("Merge bowyer/fix-one into main"));
    }

    #[test]
    fn a_conflict_merges_nothing_and_keeps_the_worktree() {
        if !has_git() {
            return;
        }
        let dir = TempDir::new("wt_conflict");
        let top = repo(&dir);
        let env = LocalEnvironment::new();
        let made = create(&env, &top, "clash").unwrap();
        std::fs::write(Path::new(&made.cwd).join("src/a.txt"), "one\nTHEIRS\nthree\n").unwrap();
        std::fs::write(dir.path().join("src/a.txt"), "one\nOURS\nthree\n").unwrap();
        git_ok(dir.path(), &["commit", "-qam", "Ours"]);
        let info = info(&env, &made.cwd).unwrap().unwrap();
        let error = merge(&env, &info, "Theirs").unwrap_err().to_string();
        assert!(error.contains("same lines"), "{error}");
        assert_eq!(std::fs::read_to_string(dir.path().join("src/a.txt")).unwrap(), "one\nOURS\nthree\n", "the main checkout as it was");
        assert!(git_ok(dir.path(), &["status", "--porcelain"]).trim().is_empty(), "no merge left half done");
        assert!(Path::new(&made.path).is_dir(), "the worktree stays");
        let after = info_of(&env, &made.cwd);
        assert_eq!((after.uncommitted, after.ahead), (0, 1), "its change is committed on its branch");

        // A merge already under way in the main checkout: the window does not start another.
        let head = git_ok(dir.path(), &["rev-parse", "HEAD"]);
        let merge_head = git_ok(dir.path(), &["rev-parse", "--git-path", "MERGE_HEAD"]);
        std::fs::write(dir.path().join(merge_head.trim()), head).unwrap();
        assert!(merge(&env, &after, "x").unwrap_err().to_string().contains("middle of a merge"));
    }

    fn info_of(env: &LocalEnvironment, cwd: &str) -> Info {
        info(env, cwd).unwrap().unwrap()
    }

    #[test]
    fn uncommitted_work_of_the_main_checkout_in_the_way_stops_the_merge() {
        if !has_git() {
            return;
        }
        let dir = TempDir::new("wt_dirty_main");
        let top = repo(&dir);
        let env = LocalEnvironment::new();
        let made = create(&env, &top, "edit").unwrap();
        std::fs::write(Path::new(&made.cwd).join("src/a.txt"), "one\nTWO\nthree\n").unwrap();
        // The user edits the same file in the main checkout and has not committed it.
        std::fs::write(dir.path().join("src/a.txt"), "one\ntwo\nthree\nmine\n").unwrap();
        let info = info_of(&env, &made.cwd);
        let error = merge(&env, &info, "Edit").unwrap_err().to_string();
        assert!(error.starts_with("git did not merge"), "{error}");
        assert_eq!(std::fs::read_to_string(dir.path().join("src/a.txt")).unwrap(), "one\ntwo\nthree\nmine\n", "the user's work is untouched");
        assert!(Path::new(&made.path).is_dir());
    }

    #[test]
    fn a_discarded_worktree_takes_its_branch_and_changes_along() {
        if !has_git() {
            return;
        }
        let dir = TempDir::new("wt_discard");
        let top = repo(&dir);
        let env = LocalEnvironment::new();
        let made = create(&env, &top, "try").unwrap();
        std::fs::write(Path::new(&made.cwd).join("junk.txt"), "junk\n").unwrap();
        git_ok(Path::new(&made.cwd), &["add", "-A"]);
        git_ok(Path::new(&made.cwd), &["commit", "-qm", "Junk"]);
        std::fs::write(Path::new(&made.cwd).join("more.txt"), "more\n").unwrap();
        let info = info_of(&env, &made.cwd);
        assert_eq!((info.uncommitted, info.ahead), (1, 1));
        discard(&env, &info).unwrap();
        assert!(!Path::new(&made.path).exists());
        assert!(git_ok(dir.path(), &["branch", "--list", "bowyer/*"]).trim().is_empty());
        assert!(!dir.path().join("junk.txt").exists());
    }

    #[test]
    fn only_bowyers_worktrees_are_offered() {
        if !has_git() {
            return;
        }
        let dir = TempDir::new("wt_foreign");
        let top = repo(&dir);
        let env = LocalEnvironment::new();
        assert_eq!(info(&env, &top).unwrap(), None, "the main checkout");
        let theirs = format!("{top}/.claude/worktrees/agent");
        git_ok(dir.path(), &["worktree", "add", "-q", "-b", "agent-work", &theirs]);
        assert_eq!(info(&env, &theirs).unwrap(), None, "a worktree an agent made");
        let outside = TempDir::new("wt_none");
        assert!(create(&env, &outside.path().to_string_lossy(), "x").is_err(), "not a repository");
    }
}
