//! "Show in folder" and "open terminal here" for tabs and open documents.

use crate::{AppWindow, tab_manager::TabManager, win_path::display_path};
use slint::ComponentHandle;
use std::{cell::RefCell, path::Path, process::Command, rc::Rc};

const SHOW_IN_FOLDER: i32 = 0;

fn show_in_folder(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer parses its own command line: the quotes must surround the
        // path only. Windows file names cannot contain a quote.
        Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", display_path(path)))
            .spawn()
            .map(drop)
    }
    #[cfg(not(windows))]
    {
        let folder = path.parent().unwrap_or(path);
        Command::new("xdg-open").arg(folder).spawn().map(drop)
    }
}

fn open_terminal(path: &Path) -> std::io::Result<()> {
    // The folder is passed as the working directory, never as part of a command,
    // so a folder name cannot be executed.
    let folder = display_path(path.parent().unwrap_or(path));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        Command::new("powershell.exe")
            .arg("-NoExit")
            .current_dir(folder)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map(drop)
    }
    #[cfg(not(windows))]
    {
        Command::new("x-terminal-emulator")
            .current_dir(folder)
            .spawn()
            .map(drop)
    }
}

/// `tab` is a tab index, or -1 for the active document.
pub fn install(window: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = window.as_weak();
    let tabs = tabs.clone();
    window.on_file_action(move |tab, action| {
        let Some(ui) = weak.upgrade() else { return };
        let path = {
            let tabs = tabs.borrow();
            match usize::try_from(tab) {
                Ok(index) => tabs.session_at(index),
                Err(_) if tab == -2 => tabs.shown_note(),
                Err(_) => tabs.active(),
            }
            .map(|session| session.path.clone())
        };
        let Some(path) = path.filter(|path| path.is_file()) else {
            ui.set_status_text("Файл ещё не сохранён на диске".into());
            ui.set_status_alert(true);
            return;
        };
        let result = if action == SHOW_IN_FOLDER {
            show_in_folder(&path)
        } else {
            open_terminal(&path)
        };
        if let Err(error) = result {
            ui.set_status_text(format!("Не удалось открыть: {error}").into());
            ui.set_status_alert(true);
        }
    });
}
