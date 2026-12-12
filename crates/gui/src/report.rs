//! Where `main()` reports a failure. A release build on Windows has no
//! console, so text written to stderr there goes nowhere and a right-click
//! run that fails would just disappear; it shows a dialog instead.

use crate::platform;

#[derive(Debug, PartialEq, Eq)]
enum Sink {
    Stderr,
    Dialog,
}

/// The installers run `--register-shell` and `--unregister-shell` hidden and
/// wait for them, so a dialog there would hang a silent install.
fn sink(console: bool, installer: bool) -> Sink {
    if console || installer {
        Sink::Stderr
    } else {
        Sink::Dialog
    }
}

/// Reports an error that ended the app. The text is the core's English, as
/// the command line prints it.
pub fn report(error: &anyhow::Error, installer: bool) {
    let text = format!("{error:#}");
    match sink(platform::HAS_CONSOLE, installer) {
        Sink::Stderr => eprintln!("hatchzip-gui: {text}"),
        Sink::Dialog => {
            rfd::MessageDialog::new()
                .set_title("HatchZip")
                .set_description(text)
                .set_level(rfd::MessageLevel::Error)
                .set_buttons(rfd::MessageButtons::Ok)
                .show();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_with_a_console_writes_to_stderr() {
        assert_eq!(sink(true, false), Sink::Stderr);
        assert_eq!(sink(true, true), Sink::Stderr);
    }

    #[test]
    fn a_build_without_a_console_shows_a_dialog() {
        assert_eq!(sink(false, false), Sink::Dialog);
    }

    #[test]
    fn an_installer_run_never_shows_a_dialog() {
        assert_eq!(sink(false, true), Sink::Stderr);
    }
}
