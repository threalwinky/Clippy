mod app;
mod clipboard;
mod install;
mod store;
mod ui;

use std::process::ExitCode;

const USAGE: &str = "\
clippy-history - clipboard history for Linux (X11)

Usage: clippy-history <command>

  daemon      watch the clipboard (runs in the foreground)
  toggle      show or hide the popup
  clear       delete all unpinned entries
  install     install for this user: autostart and, on Cinnamon, Super+V
  uninstall   undo install (history is kept)";

fn main() -> ExitCode {
    let arg = std::env::args().nth(1);
    let result = match arg.as_deref() {
        Some("daemon") => app::run(),
        Some("toggle") => app::send(app::CMD_TOGGLE),
        Some("clear") => app::send(app::CMD_CLEAR),
        Some("install") => install::install(),
        Some("uninstall") => install::uninstall(),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("clippy-history: {e:#}");
            ExitCode::FAILURE
        }
    }
}
