//! Records startup problems and notifies the desktop user.
//!
//! When the daemon fails to start, systemd restarts it a few seconds later. The problem file stores
//! the number of failed starts across restarts.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::{fs, io, thread};

use serde::{Deserialize, Serialize};

use super::desktop::Desktop;

/// Why the daemon couldn't start, or had to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
    /// The error from an invalid settings file.
    BadSettings(String),
    /// The keyboard wasn't found. This contains the `device` setting.
    KeyboardNotFound(String),
    /// The error from any other problem.
    Failed(String),
}

impl Problem {
    /// Identifies the problem in the problem file. When the problem changes, the count starts over.
    fn key(&self) -> String {
        match self {
            Problem::BadSettings(what) => format!("settings:{what}"),
            Problem::KeyboardNotFound(device) => format!("not-found:{device}"),
            Problem::Failed(error) => format!("failed:{error}"),
        }
    }

    fn message(&self) -> String {
        match self {
            Problem::BadSettings(what) => {
                format!("The kbd-rgb daemon's settings file doesn't work. {what}")
            }
            Problem::KeyboardNotFound(device) => {
                format!("The kbd-rgb daemon can't find the keyboard \"{device}\".")
            }
            Problem::Failed(error) => format!("The kbd-rgb daemon stopped: {error}."),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    key: String,
    /// The number of consecutive failed starts with this problem.
    count: u32,
    notified: bool,
}

/// Reads the problem file. Returns `None` if it's missing or can't be read.
fn load(file: &Path) -> Option<Record> {
    serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
}

fn save(file: &Path, record: &Record) -> io::Result<()> {
    if let Some(directory) = file.parent() {
        fs::create_dir_all(directory)?;
    }
    fs::write(file, serde_json::to_string(record)?)
}

/// Records a failed start in `file`. After `report_after` consecutive failed starts with the same
/// problem, it notifies the desktop user once. If the notification fails, the next failed start
/// tries again.
pub(crate) fn report(
    problem: &Problem,
    file: &Path,
    report_after: NonZeroU32,
    desktop: &dyn Desktop,
) {
    let key = problem.key();
    let mut record = load(file)
        .filter(|record| record.key == key)
        .unwrap_or_default();
    record.key = key;
    record.count += 1;
    if !record.notified && record.count >= report_after.get() {
        let body = format!(
            "{} The kbd-rgb service keeps retrying; see journalctl -u kbd-rgb.",
            problem.message()
        );
        record.notified = desktop.notify("Keyboard colors stopped working", &body);
    }
    if let Err(error) = save(file, &record) {
        log::warn!("can't record the problem: {error}");
    }
}

/// Deletes the problem file. If the desktop user was notified about the problem, this starts the
/// `problem` thread, which sends a notification that the daemon is working again. The main thread
/// can't send it, because [`Desktop::notify`] blocks, and typing could stall.
pub(crate) fn recovered(file: &Path, desktop: Arc<dyn Desktop>) {
    let Some(record) = load(file) else { return };
    // Ignore the error. A leftover problem file does no harm.
    let _ = fs::remove_file(file);
    log::info!("recovered from: {}", record.key);
    if !record.notified {
        return;
    }
    let started = thread::Builder::new()
        .name("problem".to_owned())
        .spawn(move || {
            desktop.notify(
                "Keyboard colors are working again",
                "The kbd-rgb service is running.",
            )
        });
    if let Err(error) = started {
        log::warn!("can't start the problem thread: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::testing::{FakeDesktop, wait_for};

    struct Fixture {
        file: PathBuf,
        desktop: Arc<FakeDesktop>,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("run").join("problem.json");
            Fixture {
                file,
                desktop: Arc::default(),
                _directory: directory,
            }
        }

        fn report(&self, problem: &Problem, times: usize) {
            for _ in 0..times {
                report(
                    problem,
                    &self.file,
                    NonZeroU32::new(3).unwrap(),
                    self.desktop.as_ref(),
                );
            }
        }

        fn recovered(&self) {
            recovered(&self.file, self.desktop.clone());
        }

        fn notified(&self) -> usize {
            self.desktop.notifications().len()
        }
    }

    fn not_found(device: &str) -> Problem {
        Problem::KeyboardNotFound(device.to_owned())
    }

    #[test]
    fn the_user_is_notified_on_the_third_failed_start_in_a_row() {
        let fixture = Fixture::new();
        fixture.report(&not_found("x"), 2);
        assert_eq!(fixture.notified(), 0);
        fixture.report(&not_found("x"), 1);
        let notifications = fixture.desktop.notifications();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].0, "Keyboard colors stopped working");
        assert_eq!(
            notifications[0].1,
            "The kbd-rgb daemon can't find the keyboard \"x\". The kbd-rgb service keeps \
             retrying; see journalctl -u kbd-rgb."
        );
    }

    #[test]
    fn a_problem_is_notified_once() {
        let fixture = Fixture::new();
        fixture.report(&not_found("x"), 10);
        assert_eq!(fixture.notified(), 1);
    }

    #[test]
    fn a_different_problem_starts_a_new_count() {
        let fixture = Fixture::new();
        fixture.report(&Problem::Failed("device gone".to_owned()), 2);
        fixture.report(&not_found("y"), 2);
        assert_eq!(fixture.notified(), 0);
        fixture.report(&not_found("y"), 1);
        assert_eq!(fixture.notified(), 1);
    }

    #[test]
    fn recovery_from_a_notified_problem_is_notified_and_clears_the_file() {
        let fixture = Fixture::new();
        fixture.report(&not_found("x"), 3);
        fixture.recovered();
        wait_for(|| fixture.notified() == 2);
        let notifications = fixture.desktop.notifications();
        assert_eq!(notifications[1].0, "Keyboard colors are working again");
        assert!(!fixture.file.exists());
        fixture.recovered();
        assert_eq!(fixture.notified(), 2);
    }

    #[test]
    fn recovery_does_not_wait_for_the_notification() {
        let fixture = Fixture::new();
        fixture.report(&not_found("x"), 3);
        fixture.desktop.block_notifications(true);
        fixture.recovered();
        assert_eq!(fixture.notified(), 1);
        fixture.desktop.block_notifications(false);
        wait_for(|| fixture.notified() == 2);
    }

    #[test]
    fn a_problem_that_was_never_notified_clears_without_a_notification() {
        let fixture = Fixture::new();
        fixture.report(&Problem::Failed("x".to_owned()), 1);
        assert!(fixture.file.exists());
        fixture.recovered();
        assert!(!fixture.file.exists());
        assert_eq!(fixture.notified(), 0);
    }

    #[test]
    fn with_no_problem_recovery_does_nothing() {
        let fixture = Fixture::new();
        fixture.recovered();
        assert_eq!(fixture.notified(), 0);
    }

    #[test]
    fn a_notification_that_could_not_be_shown_is_tried_again_on_the_next_failed_start() {
        let fixture = Fixture::new();
        fixture.desktop.hide_notifications(true);
        fixture.report(&not_found("z"), 4);
        assert_eq!(fixture.notified(), 0);
        fixture.desktop.hide_notifications(false);
        fixture.report(&not_found("z"), 1);
        assert_eq!(fixture.notified(), 1);
    }

    #[test]
    fn each_kind_of_problem_has_its_own_message() {
        let bad = Problem::BadSettings("caps.delay must be more than 0.".to_owned());
        assert_eq!(
            bad.message(),
            "The kbd-rgb daemon's settings file doesn't work. caps.delay must be more than 0."
        );
        let failed = Problem::Failed("can't grab the keyboard: device busy".to_owned());
        assert_eq!(
            failed.message(),
            "The kbd-rgb daemon stopped: can't grab the keyboard: device busy."
        );
    }

    #[test]
    fn a_problem_file_that_cannot_be_read_counts_from_the_start() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.file.parent().unwrap()).unwrap();
        fs::write(&fixture.file, "not json").unwrap();
        fixture.report(&not_found("x"), 2);
        assert_eq!(fixture.notified(), 0);
        fixture.report(&not_found("x"), 1);
        assert_eq!(fixture.notified(), 1);
    }
}
