//! Receives signals from logind before the system sleeps and after it wakes up.
//!
//! The main loop releases the keyboard before the system sleeps, and grabs it again afterwards. The
//! kernel freezes the daemon while the system sleeps. If the keyboard were still grabbed, Alt+SysRq
//! wouldn't work when a suspend hangs.
//!
//! The `sleep` thread communicates with logind over D-Bus, and sends news to the main loop through
//! a [`Watcher`]. The main loop never waits for this thread, so a slow or failed D-Bus call can't
//! block typing.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use futures_lite::StreamExt;
use zbus::connection::Builder;

/// The time that the thread waits before it reconnects to D-Bus after a problem.
pub(crate) const RETRY: Duration = Duration::from_secs(5);

/// The time that logind has to answer a call.
const CALL_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug)]
pub(crate) enum News {
    /// The system is about to sleep. Sleep is delayed until the lock is dropped.
    Sleep(Option<DelayLock>),
    /// The system has woken up, or the thread can no longer detect whether it's about to sleep.
    Wake,
}

/// A delay inhibitor lock from logind. logind delays sleep until this lock is dropped, for up to
/// `InhibitDelayMaxSec` (5 seconds by default).
#[derive(Debug)]
pub(crate) struct DelayLock {
    _file: OwnedFd,
}

impl From<OwnedFd> for DelayLock {
    fn from(file: OwnedFd) -> Self {
        DelayLock { _file: file }
    }
}

/// Receives news from the `sleep` thread for the main loop. Its file descriptor becomes readable
/// when news arrives.
#[derive(Debug)]
pub(crate) struct Watcher {
    inbox: Receiver<News>,
    woken: UnixStream,
    /// Keeps `woken` open even if the `sleep` thread ends. A closed stream is always readable, so
    /// the main loop would never wait.
    _wake: UnixStream,
}

impl Watcher {
    /// Receives all pending news, oldest first, without waiting.
    pub(crate) fn take(&self) -> Vec<News> {
        // Read the bytes before the news. `Reporter::send` sends the news first and then writes a
        // byte, so the news for every byte that's read here is already in the channel.
        let _ = (&self.woken).read(&mut [0; 64]);
        self.inbox.try_iter().collect()
    }
}

impl AsFd for Watcher {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.woken.as_fd()
    }
}

/// Sends news from the `sleep` thread to the main loop.
#[derive(Debug)]
pub(crate) struct Reporter {
    sender: Sender<News>,
    wake: UnixStream,
}

impl Reporter {
    pub(crate) fn send(&self, news: News) {
        // Sending only fails if the main loop has ended.
        let _ = self.sender.send(news);
        // Ignore the error. Writing fails if the main loop has ended.
        let _ = (&self.wake).write(b"x");
    }
}

pub(crate) fn channel() -> io::Result<(Reporter, Watcher)> {
    let (sender, receiver) = mpsc::channel();
    let (wake, woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    let watcher = Watcher {
        inbox: receiver,
        woken,
        _wake: wake.try_clone()?,
    };
    let reporter = Reporter { sender, wake };
    Ok((reporter, watcher))
}

/// Starts the `sleep` thread. `bus` returns a builder for each D-Bus connection, which lets the
/// tests use a private D-Bus daemon. After a problem, the thread waits for `retry` before it
/// reconnects.
pub(crate) fn spawn(
    bus: impl Fn() -> Builder<'static> + Send + 'static,
    retry: Duration,
) -> io::Result<Watcher> {
    let (reporter, watcher) = channel()?;
    thread::Builder::new()
        .name("sleep".to_owned())
        .spawn(move || {
            let mut logged = None;
            loop {
                let Err(error) = zbus::block_on(follow(bus(), &reporter, &mut logged));
                // Send `Wake` to make the main loop grab the keyboard again. Without a connection,
                // the signal that the system woke up might never arrive.
                reporter.send(News::Wake);
                let problem = error.to_string();
                if logged.as_ref() != Some(&problem) {
                    log::warn!(
                        "can't tell when the system sleeps, so the keyboard stays grabbed: {problem}"
                    );
                    logged = Some(problem);
                }
                thread::sleep(retry);
            }
        })?;
    Ok(watcher)
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Logind {
    async fn inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> zbus::Result<zbus::wire::OwnedFd>;

    #[zbus(property(emits_changed_signal = "false"))]
    fn preparing_for_sleep(&self) -> zbus::Result<bool>;

    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// Sends logind's signals to `reporter` until there is a problem.
async fn follow(
    bus: Builder<'_>,
    reporter: &Reporter,
    logged: &mut Option<String>,
) -> zbus::Result<std::convert::Infallible> {
    let connection = bus.method_timeout(CALL_TIMEOUT).build().await?;
    let logind = LogindProxy::new(&connection).await?;
    // Start listening before checking whether the system is about to sleep, so that a signal in
    // between isn't missed.
    let mut signals = logind.receive_prepare_for_sleep().await?;
    let mut lock = None;
    if logind.preparing_for_sleep().await? {
        reporter.send(News::Sleep(None));
    } else {
        lock = delay_lock(&logind).await;
    }
    *logged = None;
    while let Some(signal) = signals.next().await {
        if signal.args()?.start {
            reporter.send(News::Sleep(lock.take()));
        } else {
            reporter.send(News::Wake);
            lock = delay_lock(&logind).await;
        }
    }
    Err(zbus::Error::Failure("the D-Bus connection closed".into()))
}

/// Requests a delay lock for the next sleep. If this fails, the main loop still releases the
/// keyboard, but the system may sleep first.
async fn delay_lock(logind: &LogindProxy<'_>) -> Option<DelayLock> {
    let why = "Release the keyboard, so that Alt+SysRq works";
    match logind.inhibit("sleep", "kbd-rgb", why, "delay").await {
        Ok(file) => Some(DelayLock::from(OwnedFd::from(file))),
        Err(error) => {
            log::warn!("can't delay the next sleep: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;
    use crate::testing::wait_for;

    /// A private D-Bus daemon for the test. Its socket is in `directory`.
    struct Bus {
        daemon: Child,
        address: String,
    }

    impl Bus {
        fn start(directory: &tempfile::TempDir) -> Self {
            let socket = directory.path().join("bus");
            // A D-Bus daemon leaves its socket file behind when it is killed.
            let _ = std::fs::remove_file(&socket);
            let address = format!("unix:path={}", socket.display());
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .arg(format!("--address={address}"))
                .stdout(Stdio::piped())
                .spawn()
                .expect("the tests need dbus-daemon");
            // The D-Bus daemon prints its address once it accepts connections.
            let mut line = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            Bus { daemon, address }
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    #[derive(Default)]
    struct Record {
        preparing: bool,
        refuse: bool,
        /// The arguments of each call to `Inhibit`.
        calls: Vec<[String; 4]>,
        /// The other end of each lock that `Inhibit` returned.
        locks: Vec<UnixStream>,
    }

    #[derive(Clone, Default)]
    struct FakeLogind {
        record: Arc<Mutex<Record>>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogind {
        fn inhibit(
            &self,
            what: String,
            who: String,
            why: String,
            mode: String,
        ) -> zbus::fdo::Result<zbus::wire::OwnedFd> {
            let mut record = self.record.lock().unwrap();
            record.calls.push([what, who, why, mode]);
            if record.refuse {
                return Err(zbus::fdo::Error::AccessDenied("refused".to_owned()));
            }
            let (ours, theirs) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            record.locks.push(ours);
            Ok(OwnedFd::from(theirs).into())
        }

        #[zbus(property(emits_changed_signal = "false"))]
        fn preparing_for_sleep(&self) -> bool {
            self.record.lock().unwrap().preparing
        }
    }

    impl FakeLogind {
        fn serve(&self, bus: &Bus) -> zbus::Connection {
            let builder = Builder::address(bus.address.as_str())
                .name("org.freedesktop.login1")
                .serve_at("/org/freedesktop/login1", self.clone());
            zbus::block_on(builder.build()).unwrap()
        }

        fn calls(&self) -> usize {
            self.record.lock().unwrap().calls.len()
        }

        fn wait_for_calls(&self, count: usize) {
            wait_for(|| self.calls() >= count);
        }

        /// True if the daemon still holds the lock at `index`.
        fn is_held(&self, index: usize) -> bool {
            let record = self.record.lock().unwrap();
            // If the lock was dropped, the read returns the end of the stream instead of an error.
            (&record.locks[index]).read(&mut [0]).is_err()
        }
    }

    fn signal(logind: &zbus::Connection, start: bool) {
        zbus::block_on(logind.emit_signal(
            None::<&str>,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            &start,
        ))
        .unwrap();
    }

    fn watcher(address: &str) -> Watcher {
        let address: zbus::Address = address.parse().unwrap();
        let bus = move || Builder::address(address.clone());
        spawn(bus, Duration::from_millis(20)).unwrap()
    }

    /// Waits up to 5 seconds for the next news.
    fn next(watcher: &Watcher) -> News {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut news = watcher.take();
            assert!(news.len() <= 1, "{news:?}");
            if let Some(news) = news.pop() {
                return news;
            }
            assert!(Instant::now() < deadline, "no news for 5 seconds");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn each_sleep_comes_with_a_lock_that_was_taken_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let bus = Bus::start(&directory);
        let logind = FakeLogind::default();
        let connection = logind.serve(&bus);
        let watcher = watcher(&bus.address);
        for round in 0..2 {
            logind.wait_for_calls(round + 1);
            assert!(logind.is_held(round));
            signal(&connection, true);
            let News::Sleep(Some(lock)) = next(&watcher) else {
                panic!("expected a sleep with a lock");
            };
            assert!(logind.is_held(round), "the main loop has the lock now");
            // A process that another test is starting can briefly hold a copy of the lock.
            drop(lock);
            wait_for(|| !logind.is_held(round));
            signal(&connection, false);
            assert!(matches!(next(&watcher), News::Wake));
        }
        let record = logind.record.lock().unwrap();
        let [what, who, _, mode] = &record.calls[0];
        assert_eq!([what, who, mode], ["sleep", "kbd-rgb", "delay"]);
    }

    #[test]
    fn a_sleep_that_started_before_the_daemon_did_is_news() {
        let directory = tempfile::tempdir().unwrap();
        let bus = Bus::start(&directory);
        let logind = FakeLogind::default();
        logind.record.lock().unwrap().preparing = true;
        let _connection = logind.serve(&bus);
        assert!(matches!(next(&watcher(&bus.address)), News::Sleep(None)));
        assert_eq!(logind.calls(), 0, "logind refuses a lock this late");
    }

    #[test]
    fn a_sleep_is_news_even_if_logind_refuses_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let bus = Bus::start(&directory);
        let logind = FakeLogind::default();
        logind.record.lock().unwrap().refuse = true;
        let connection = logind.serve(&bus);
        let watcher = watcher(&bus.address);
        logind.wait_for_calls(1);
        signal(&connection, true);
        assert!(matches!(next(&watcher), News::Sleep(None)));
    }

    #[test]
    fn losing_the_bus_is_a_wake_and_the_thread_connects_again() {
        let directory = tempfile::tempdir().unwrap();
        let bus = Bus::start(&directory);
        let logind = FakeLogind::default();
        let connection = logind.serve(&bus);
        let watcher = watcher(&bus.address);
        logind.wait_for_calls(1);
        signal(&connection, true);
        assert!(matches!(next(&watcher), News::Sleep(Some(_))));
        // The signal that the system woke up never arrives.
        drop(bus);
        wait_for(|| matches!(watcher.take().first(), Some(News::Wake)));

        let bus = Bus::start(&directory);
        let connection = logind.serve(&bus);
        logind.wait_for_calls(2);
        watcher.take();
        signal(&connection, true);
        assert!(matches!(next(&watcher), News::Sleep(Some(_))));
    }
}
