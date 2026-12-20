//! The daemon's log. It is written to stderr, which systemd sends to the journal.

use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Writes log lines to stderr. Under systemd, each line starts with its level, such as `<4>` for a
/// warning, so that `journalctl -p` can filter lines by level.
struct Journal {
    under_systemd: bool,
}

impl Log for Journal {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Info
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let text = lines(
                record.level(),
                &record.args().to_string(),
                self.under_systemd,
            );
            // Ignore write errors, because a failed log write must not stop the daemon.
            let _ = io::stderr().lock().write_all(text.as_bytes());
        }
    }

    fn flush(&self) {}
}

/// Splits `message` into log lines. Under systemd, every line starts with the level, because the
/// journal reads the level of each line separately.
fn lines(level: Level, message: &str, under_systemd: bool) -> String {
    let prefix = match (under_systemd, level) {
        (true, Level::Error) => "<3>",
        (true, Level::Warn) => "<4>",
        (true, Level::Info) => "<6>",
        (true, Level::Debug | Level::Trace) => "<7>",
        (false, Level::Error) => "error: ",
        (false, Level::Warn) => "warning: ",
        (false, _) => "",
    };
    let mut text = String::new();
    for (number, line) in message.lines().enumerate() {
        // In a terminal, only the first line starts with the level.
        if under_systemd || number == 0 {
            text.push_str(prefix);
        }
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// True if stderr goes to the journal. systemd sets `JOURNAL_STREAM` to the device and inode
/// numbers of the journal's stream. Child processes inherit this variable, so its numbers must be
/// compared with those of stderr.
fn stderr_is_the_journal() -> bool {
    let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(stderr) = std::fs::metadata("/dev/stderr") else {
        return false;
    };
    stream.to_str() == Some(&format!("{}:{}", stderr.dev(), stderr.ino()))
}

pub(super) fn start() {
    let journal = Journal {
        under_systemd: stderr_is_the_journal(),
    };
    if log::set_boxed_logger(Box::new(journal)).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_systemd_each_line_starts_with_its_level_for_the_journal() {
        assert_eq!(
            lines(Level::Info, "grabbed the keyboard", true),
            "<6>grabbed the keyboard\n"
        );
        assert_eq!(lines(Level::Warn, "save failed", true), "<4>save failed\n");
        assert_eq!(
            lines(Level::Error, "line 1\nline 2", true),
            "<3>line 1\n<3>line 2\n"
        );
    }

    #[test]
    fn in_a_terminal_warnings_and_errors_say_what_they_are() {
        assert_eq!(
            lines(Level::Info, "grabbed the keyboard", false),
            "grabbed the keyboard\n"
        );
        assert_eq!(
            lines(Level::Warn, "save failed", false),
            "warning: save failed\n"
        );
        assert_eq!(
            lines(Level::Error, "no keyboard", false),
            "error: no keyboard\n"
        );
    }
}
