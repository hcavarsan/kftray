use std::env;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Command;

use crossterm::{
    execute,
    terminal::{
        EnterAlternateScreen,
        LeaveAlternateScreen,
        disable_raw_mode,
        enable_raw_mode,
    },
};
use ratatui::{
    Terminal,
    backend::Backend,
};

use crate::tui::input::App;
use crate::tui::input::file_explorer::{
    show_confirmation_popup,
    show_error_popup,
};

/// Opens a file in `$EDITOR`, then `$VISUAL`, then the default application.
///
/// The variables usually name a terminal program, so kftui gives the terminal
/// up and waits for it. The default application has a window of its own.
pub async fn open_http_log_file<B: Backend>(
    terminal: &mut Terminal<B>, app: &mut App, path: &Path,
) -> io::Result<()>
where
    io::Error: From<B::Error>,
{
    let editors = editors_from_env();
    let opened = (!editors.is_empty() && edit_in_terminal(terminal, &editors, path).await?)
        || open_with_default_app(path);

    if opened {
        let name = path.file_name().unwrap_or(path.as_os_str());
        show_confirmation_popup(app, format!("Opened HTTP log file: {}", name.display()));
    } else {
        show_error_popup(
            app,
            "Failed to open HTTP log file: no editor or default application could be started"
                .to_string(),
        );
    }
    Ok(())
}

fn editors_from_env() -> Vec<OsString> {
    ["EDITOR", "VISUAL"]
        .into_iter()
        .filter_map(env::var_os)
        .filter(|editor| !editor.is_empty())
        .collect()
}

async fn edit_in_terminal<B: Backend>(
    terminal: &mut Terminal<B>, editors: &[OsString], path: &Path,
) -> io::Result<bool>
where
    io::Error: From<B::Error>,
{
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    let started = run_first_editor(editors, path).await;

    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    // Also forgets the last frame, so the next one is drawn in full.
    terminal.clear()?;
    Ok(started)
}

/// Runs the first editor that starts until it exits. Returns whether one did.
pub(crate) async fn run_first_editor(editors: &[OsString], path: &Path) -> bool {
    #[cfg(unix)]
    let _signals = KeyboardSignalsForEditor::new();

    for editor in editors {
        match tokio::process::Command::new(editor)
            .arg(path)
            .status()
            .await
        {
            Ok(status) => {
                log::debug!("{} ended with {status}", editor.display());
                return true;
            }
            Err(e) => log::warn!("Failed to start {}: {e}", editor.display()),
        }
    }
    false
}

/// Keeps Ctrl+C and Ctrl+\ in the editor from ending kftui, which gets the same
/// signals from the terminal once raw mode is off.
///
/// An empty handler rather than `SIG_IGN`, which the editor would inherit.
#[cfg(unix)]
pub(crate) struct KeyboardSignalsForEditor([(libc::c_int, libc::sighandler_t); 2]);

#[cfg(unix)]
impl KeyboardSignalsForEditor {
    pub(crate) fn new() -> Self {
        extern "C" fn leave_to_editor(_: libc::c_int) {}

        let handler = leave_to_editor as extern "C" fn(libc::c_int) as libc::sighandler_t;
        Self([libc::SIGINT, libc::SIGQUIT].map(|signal| {
            // SAFETY: the handler does nothing, so it is async-signal-safe.
            (signal, unsafe { libc::signal(signal, handler) })
        }))
    }
}

#[cfg(unix)]
impl Drop for KeyboardSignalsForEditor {
    fn drop(&mut self) {
        for (signal, previous) in self.0 {
            if previous != libc::SIG_ERR {
                // SAFETY: puts back what `signal` returned for this signal.
                unsafe { libc::signal(signal, previous) };
            }
        }
    }
}

fn open_with_default_app(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg("-t");
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = Command::new("notepad");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = Command::new("xdg-open");

    command.arg(path).spawn().is_ok()
}
