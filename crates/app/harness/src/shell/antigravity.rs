//! Antigravity's CLI checks for its own update every fifteen minutes and opens a console
//! window for the check's background process. A probe of the harness, run by the window
//! for the plan or a version, must not open a window over the work: it holds the lock of
//! that update, and the check steps aside. Nothing is written, and the user's own runs of
//! the CLI still check as they did.

use std::path::Path;

use envs::Environment;

/// Antigravity's updater lock, held for as long as a probe of its CLI runs.
pub(super) struct Locked(#[allow(dead_code)] std::fs::File);

/// Holds the updater lock of Antigravity when `env` is this computer: a host's windows are
/// not ours to hide. `None` when the CLI has not left its lock file yet, or elsewhere.
pub(super) fn without_update_check(env: &dyn Environment) -> Option<Locked> {
    if !env.id().is_local() {
        return None;
    }
    let home = env.home().ok()?;
    lock(&Path::new(&home).join(".gemini/antigravity-cli/updater/update.lock"))
}

#[cfg(windows)]
fn lock(path: &Path) -> Option<Locked> {
    use std::os::windows::fs::OpenOptionsExt;
    // No sharing: the CLI's own open of the file fails and it skips the update check.
    std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path).ok().map(Locked)
}

#[cfg(not(windows))]
fn lock(_path: &Path) -> Option<Locked> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use std::os::windows::fs::OpenOptionsExt;

    use super::lock;

    /// The lock keeps another handle away until it is let go.
    #[test]
    fn a_held_lock_keeps_the_cli_away() {
        let dir = std::env::temp_dir().join(format!("bowyer-agy-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("update.lock");
        std::fs::write(&path, b"").unwrap();
        let held = lock(&path).expect("the lock is taken");
        let second = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&path);
        assert!(second.is_err(), "another handle must not get in while it is held");
        drop(held);
        let third = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&path);
        assert!(third.is_ok(), "and gets in once it is let go");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
