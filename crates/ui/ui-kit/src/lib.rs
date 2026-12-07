//! The only crate that depends on GPUI. Everything above reaches it through this
//! crate: `use ui_kit::*; use ui_kit::prelude::*;`. A module that derives without the
//! glob needs `use ui_kit::gpui;`: GPUI macros expand to `gpui::` paths.

pub use gpui_kit as gpui;
pub use gpui_kit::*;

pub use ::theme::{metrics, motion, snapped_code_size};

mod dialog;
mod dialog_buttons;
mod embedded;
mod floating;
pub mod icon_sets;
mod motions;
mod palette;
mod popups;
mod rows;
mod scale;
mod script;
mod scrollbars;
#[cfg(any(test, feature = "test-support"))]
mod test_bounds;
mod text_field;
mod text_input;
mod widgets;

pub use dialog::{DialogSpec, dialog_window};
pub use dialog_buttons::{DialogButtons, dialog_button};
pub use embedded::{Assets, app, init};
pub use floating::{DialogPlace, DialogPlaces, PopupSpec, popup_drag_header, popup_window};
pub use icon_sets::{ARRO, INTELLIJ, IconCatalog, IconSet, icon_file};
pub use motions::{Slide, smoothstep};
pub use palette::{
    Theme, ThemeCatalog, ThemeDefinition, ThemeError, ThemeFile, ThemeLibrary, from_icls, slug,
    themes_folder,
};
pub use popups::*;
#[cfg(feature = "test-support")]
pub use scale::scale_test_window;
pub use scale::{set_ui_scale, window_scale};
// GPUI has a `surface` element of its own on macOS; the popup surface is the one meant.
pub use popups::surface;
pub use rows::*;
pub use script::*;
pub use scrollbars::*;
#[cfg(any(test, feature = "test-support"))]
pub use test_bounds::*;
pub use text_field::{
    TextField, text_field_children, text_field_children_named, text_field_lines,
    text_field_wrapped, index_at as text_index_at, letter_at as text_letter_at, SelectUnit, word_around, line_around, unit_around, grow_selection,
    text_field_lines_named,
};
pub use text_input::{TextFieldView, text_input};
pub use widgets::*;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static REVEALED: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static OPENED_FOLDERS: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Shows a file in the file manager through the platform. The test platform has no file
/// manager, so a test build records the call and starts nothing.
///
/// On Windows GPUI's own reveal goes through `SHOpenFolderAndSelectItems` on a background
/// thread that never initialized COM, so it fails, and the shell's parser refuses a path
/// with forward slashes (`cwd.join("docs/a.md")`). Explorer's `/select,` does the same job
/// without either trap.
pub fn reveal_path(cx: &App, path: &std::path::Path) {
    let path = native_path(path);
    #[cfg(any(test, feature = "test-support"))]
    {
        REVEALED.with(|paths| paths.borrow_mut().push(path));
        let _ = cx;
    }
    #[cfg(all(windows, not(any(test, feature = "test-support"))))]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = cx;
        // Explorer exits with 1 even when it did select the file, so it is not waited for;
        // a window that does not come up is all a failed start could report.
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(explorer_select_arg(&path))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(all(not(windows), not(any(test, feature = "test-support"))))]
    cx.reveal_path(&path);
}

/// Opens a folder in the system's file manager: Explorer on Windows, the Finder on macOS,
/// and whatever `xdg-open` starts on Linux. The test platform has no file manager, so a
/// test build records the call and starts nothing.
pub fn open_folder(path: &std::path::Path) {
    let path = native_path(path);
    #[cfg(any(test, feature = "test-support"))]
    {
        OPENED_FOLDERS.with(|paths| paths.borrow_mut().push(path));
    }
    #[cfg(all(windows, not(any(test, feature = "test-support"))))]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("explorer.exe")
            .arg(&path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(all(target_os = "macos", not(any(test, feature = "test-support"))))]
    {
        let _ = std::process::Command::new("open").arg(&path).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos"), not(any(test, feature = "test-support"))))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
    }
}

/// The path with the platform's own separators: on Windows `/` becomes `\`, which the shell
/// needs; elsewhere the path is left as it is.
pub fn native_path(path: &std::path::Path) -> std::path::PathBuf {
    if cfg!(windows) {
        std::path::PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

/// Explorer's argument that opens a file's folder with the file selected. Explorer reads
/// its own command line, so the path is quoted after the comma rather than as a whole.
pub fn explorer_select_arg(path: &std::path::Path) -> String {
    format!("/select,\"{}\"", path.display())
}

/// The paths a test build was asked to reveal, oldest first.
#[cfg(any(test, feature = "test-support"))]
pub fn revealed_paths() -> Vec<std::path::PathBuf> {
    REVEALED.with(|paths| paths.borrow().clone())
}

/// Forgets the paths a test build was asked to reveal.
#[cfg(any(test, feature = "test-support"))]
pub fn clear_revealed_paths() {
    REVEALED.with(|paths| paths.borrow_mut().clear());
}

/// The folders a test build was asked to open, oldest first.
#[cfg(any(test, feature = "test-support"))]
pub fn opened_folders() -> Vec<std::path::PathBuf> {
    OPENED_FOLDERS.with(|paths| paths.borrow().clone())
}

/// Forgets the folders a test build was asked to open.
#[cfg(any(test, feature = "test-support"))]
pub fn clear_opened_folders() {
    OPENED_FOLDERS.with(|paths| paths.borrow_mut().clear());
}

#[cfg(test)]
mod reveal_tests {
    use super::{clear_opened_folders, explorer_select_arg, native_path, open_folder, opened_folders};
    use std::path::Path;

    #[test]
    fn a_path_joined_with_forward_slashes_gets_the_platform_separators() {
        let joined = Path::new(r"C:\work\project").join("docs/media/post.html");
        let native = native_path(&joined);
        if cfg!(windows) {
            assert_eq!(native, Path::new(r"C:\work\project\docs\media\post.html"));
        } else {
            assert_eq!(native, joined);
        }
    }

    #[test]
    fn explorer_selects_a_path_quoted_after_the_comma() {
        assert_eq!(
            explorer_select_arg(Path::new(r"C:\My Files\target\release\app.exe")),
            r#"/select,"C:\My Files\target\release\app.exe""#
        );
    }

    #[test]
    fn an_opened_folder_keeps_the_platform_separators() {
        clear_opened_folders();
        open_folder(Path::new("C:/work/project"));
        let expected = if cfg!(windows) { Path::new(r"C:\work\project") } else { Path::new("C:/work/project") };
        assert_eq!(opened_folders(), vec![expected.to_path_buf()]);
    }
}
