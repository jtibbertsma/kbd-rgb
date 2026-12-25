//! The daemon runs as root in the background, and controls the keyboard's colors through the color
//! files of System76's `system76` driver.
//!
//! The daemon grabs a keyboard to detect the mod key combos. The default is the built-in keyboard.
//! The `device` setting can name another device, such as a key remapper's virtual keyboard. Keys
//! that aren't part of a combo are forwarded to the desktop through the daemon's own virtual
//! keyboard.
//!
//! Everything typed on the grabbed keyboard goes through the main thread, so typing would stall if
//! the main thread blocked. `Interpreter` decides what each key does, and slow work is sent to
//! other threads. Each thread is in the module with the same name:
//!
//! - The `lights` thread changes the colors and writes them to the keyboard.
//! - The `socket` thread handles requests from the `kbdrgb` command.
//! - The `dialog` thread opens the color dialog and waits for the user's input.
//! - The `sleep` thread receives a signal from logind before the system sleeps and after it wakes
//!   up. The main thread keeps the keyboard released while the system sleeps.
//! - The `problem` thread sends the notification that the daemon is working again.
//!
//! Mod key combos, the `kbdrgb` command, and the color dialog all change the colors by sending a
//! `Command` to the `lights` thread. `Command::Run` contains the `Action`s that set a color or
//! start an effect.

pub(crate) mod config;
pub(crate) mod desktop;
pub(crate) mod device;
pub(crate) mod dialog;
pub(crate) mod interpreter;
mod journal;
pub(crate) mod lights;
pub(crate) mod locks;
pub(crate) mod problem;
pub(crate) mod sleep;
pub(crate) mod socket;

use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use evdev::{EventSummary, EventType, InputEvent, KeyCode};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use self::config::{Config, Palette, System};
use self::desktop::{Desktop, Session};
use self::device::{EvdevKeyboard, Features, Keyboard, Uinput, VirtualKeyboard};
use self::dialog::DialogHandle;
use self::interpreter::{Instruction, Interpreter, Press};
use self::lights::clock::Clock;
use self::lights::output::Output;
use self::lights::state::State;
use self::lights::store::Store;
use self::lights::{Command, Lights, LightsHandle};
use self::locks::Lock;
use self::problem::Problem;
use self::sleep::{News, Watcher};
use self::socket::{Limits, Socket};
use crate::leds::{self, LedFiles};
use crate::request;
use crate::zone::{Target, Zone};

/// Control the keyboard's colors on a System76 laptop. The kbd-rgb service runs this as root
#[derive(Debug, Parser)]
#[command(name = "kbd-rgb-daemon")]
struct Arguments {
    /// The settings file
    #[arg(long, value_name = "PATH", default_value = config::DEFAULT_PATH)]
    config: PathBuf,
    /// Check the settings file and exit
    #[arg(long)]
    check: bool,
}

/// Runs the daemon until it receives a stop signal or fails.
#[must_use]
pub fn main() -> ExitCode {
    let arguments = Arguments::parse();
    journal::start();
    let desktop: Arc<dyn Desktop> = Arc::new(Session);

    let config = match Config::load(&arguments.config) {
        Ok(config) => config,
        Err(error) => {
            log::error!("{error}");
            if !arguments.check {
                report(
                    &Problem::BadSettings(error.summary()),
                    &System::default(),
                    desktop.as_ref(),
                );
            }
            return ExitCode::from(2);
        }
    };
    if arguments.check {
        let path = arguments.config.display();
        let found = if arguments.config.exists() {
            format!("The settings in {path} work.")
        } else {
            format!("There is no {path}, so the defaults apply.")
        };
        // Ignore write errors, because there is nowhere else to print the message.
        let _ = writeln!(std::io::stdout(), "{found}");
        return ExitCode::SUCCESS;
    }

    let Some(keyboard) = device::find_keyboard(&config.device) else {
        log::error!(
            "keyboard not found: {:?} (systemd will retry)",
            config.device
        );
        let problem = Problem::KeyboardNotFound(config.device.clone());
        report(&problem, &config.system, desktop.as_ref());
        return ExitCode::FAILURE;
    };
    match run(&config, &keyboard, &desktop) {
        Ok(()) => {
            log::info!("stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            log::error!("stopped: {error:#}");
            report(
                &Problem::Failed(format!("{error:#}")),
                &config.system,
                desktop.as_ref(),
            );
            ExitCode::FAILURE
        }
    }
}

fn report(problem: &Problem, system: &System, desktop: &dyn Desktop) {
    problem::report(problem, &system.problem_file, system.report_after, desktop);
}

/// Sets up the daemon, then forwards keys until a stop signal arrives.
fn run(config: &Config, keyboard_path: &Path, desktop: &Arc<dyn Desktop>) -> anyhow::Result<()> {
    let system = &config.system;
    let now = Instant::now();
    let leds = LedFiles::new(leds::DIRECTORY);
    // From here on, a signal stops the main loop instead of killing the process, so that the color
    // dialog is closed and the socket file is removed.
    let stop = stop_signals(&[signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT])
        .context("can't watch for signals")?;

    let store = Store::new(&system.state_file);
    let default_color = config.palette.colors[0];
    let saved = store.load(default_color, config.undo_depth);
    let boot = clock_zero();
    let clock = Clock::new(saved.paused, now.saturating_duration_since(boot));
    let mut state = State::new(
        saved.scene,
        saved.offsets,
        boot,
        default_color,
        saved.history,
        &config.locks,
        config.effects(),
    );
    let effect_time = clock.effect_time(now);
    for lock in Lock::ALL {
        state.set_lock(lock, device::led_on(system.led_glob(lock)), effect_time);
    }
    let output = Output::new(leds.clone(), config.frame, config.visible_step);
    let lights = lights::spawn(Lights::new(state, output, store, clock, now))
        .context("can't start the lights thread")?;

    let socket = Socket::bind(Path::new(request::SOCKET), &leds.color_file(Zone::Left))
        .with_context(|| format!("can't create the socket {}", request::SOCKET))?;
    let limits = Limits {
        max_request: system.max_request,
        timeout: system.request_timeout,
    };
    socket
        .serve(lights.clone(), limits)
        .context("can't start the socket thread")?;

    let device = evdev::Device::open(keyboard_path)
        .with_context(|| format!("can't open the keyboard {}", keyboard_path.display()))?;
    let name = device.name().unwrap_or("unnamed").to_owned();
    let virtual_keyboard = Uinput::create(&system.virtual_name, &Features::of(&device))
        .context("can't create the virtual keyboard")?;
    // The desktop takes a moment to detect the virtual keyboard, and it would miss any keys
    // forwarded before then. Wait before the main loop starts and grabs the keyboard.
    thread::sleep(Duration::from_millis(500));
    let forwarding = virtual_keyboard
        .path()
        .map_or_else(|_| "?".into(), |path| path.display().to_string());
    log::info!(
        "forwarding keys from {} ({name}) through {forwarding}",
        keyboard_path.display()
    );

    let sleep = sleep::spawn(zbus::connection::Builder::system, sleep::RETRY)
        .context("can't start the sleep thread")?;

    let mut forwarder = Forwarder {
        keyboard: EvdevKeyboard::new(device),
        grab: Grab::Waiting,
        virtual_keyboard,
        pressed: BTreeSet::new(),
        sleep,
        interpreter: Interpreter::new(config.mod_key.0, config.palette.colors),
        lights,
        desktop: Arc::clone(desktop),
        palette: config.palette.clone(),
        dialog: None,
    };
    let recovered = || problem::recovered(&system.problem_file, Arc::clone(desktop));
    forwarder.run(stop.as_fd(), system.stable_after, recovered)
}

/// The zero point of the monotonic clock, which is when the machine booted. The positions of the
/// scene's effects are counted from this point, because it stays the same when the daemon restarts.
/// Together with the paused time and the offsets in the state file, this lets a saved effect
/// continue as if the daemon had kept running.
fn clock_zero() -> Instant {
    // `Instant` can't be created from a clock reading, so subtract the reading from the current
    // time. `Instant` uses `CLOCK_MONOTONIC` too, so time spent in suspend doesn't affect the result.
    let now = Instant::now();
    let reading = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
        .expect("Linux always has CLOCK_MONOTONIC");
    now.checked_sub(Duration::from(reading))
        .expect("an `Instant` can represent the boot time")
}

/// A stream that becomes readable when the daemon receives one of `signals`. This lets the main
/// loop poll for signals and keys together.
fn stop_signals(signals: &[i32]) -> std::io::Result<UnixStream> {
    let (stop, signalled) = UnixStream::pair()?;
    for &signal in signals {
        signal_hook::low_level::pipe::register(signal, signalled.try_clone()?)?;
    }
    Ok(stop)
}

/// The state of the keyboard grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grab {
    Held,
    /// The system is about to sleep, and the desktop receives keys directly from the keyboard.
    Released,
    /// The daemon has started or the system has woken up. The daemon will grab the keyboard once no
    /// keys are pressed.
    Waiting,
}

struct Forwarder<K, V> {
    keyboard: K,
    grab: Grab,
    virtual_keyboard: V,
    /// The keys that are pressed on the virtual keyboard.
    pressed: BTreeSet<KeyCode>,
    sleep: Watcher,
    interpreter: Interpreter,
    lights: LightsHandle,
    desktop: Arc<dyn Desktop>,
    palette: Palette,
    /// The open color dialog. Replacing it closes the dialog.
    dialog: Option<DialogHandle>,
}

impl<K: Keyboard, V: VirtualKeyboard> Forwarder<K, V> {
    /// Forwards keys until `stop` becomes readable. After it has run for `stable_after`, it calls
    /// `on_stable`, which clears any problem from an earlier start.
    fn run(
        &mut self,
        stop: BorrowedFd<'_>,
        stable_after: Duration,
        on_stable: impl FnOnce(),
    ) -> anyhow::Result<()> {
        let mut stable = Some((Instant::now() + stable_after, on_stable));
        loop {
            if self.grab == Grab::Waiting {
                self.try_grab()?;
            }
            let timeout = match &stable {
                // Add a millisecond, because the timeout is rounded down.
                Some((at, _)) => {
                    let wait =
                        at.saturating_duration_since(Instant::now()) + Duration::from_millis(1);
                    PollTimeout::try_from(wait).unwrap_or(PollTimeout::MAX)
                }
                None => PollTimeout::NONE,
            };
            let mut waiting = [
                self.keyboard.as_fd(),
                self.virtual_keyboard.as_fd(),
                self.sleep.as_fd(),
                stop,
            ]
            .map(|fd| PollFd::new(fd, PollFlags::POLLIN));
            match poll(&mut waiting, timeout) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error).context("can't wait for key events"),
            }
            // `any()` is also true if a file descriptor has an error, and then reading from it
            // returns the error.
            let [keys, leds, sleep, stopping] = waiting.map(|fd| fd.any().unwrap_or(true));
            if stopping {
                return Ok(());
            }
            if let Some((_, on_stable)) = stable.take_if(|(at, _)| Instant::now() >= *at) {
                on_stable();
            }
            if keys && self.grab == Grab::Held {
                self.forward_keys()?;
            } else if keys {
                // The desktop received these events directly, so they aren't forwarded.
                self.keyboard.read().context("can't read the keyboard")?;
            }
            if leds {
                self.read_leds()?;
            }
            if sleep {
                for news in self.sleep.take() {
                    self.follow_sleep(news)?;
                }
            }
        }
    }

    fn forward_keys(&mut self) -> anyhow::Result<()> {
        let events = self.keyboard.read().context("can't read the keyboard")?;
        let mut forwarded = Vec::with_capacity(events.len());
        for event in events {
            match event.destructure() {
                // Don't forward scancodes. The desktop doesn't use them, and the daemon may swallow
                // the key that a scancode belongs to.
                EventSummary::Misc(..) => {}
                EventSummary::Key(_, key, value) => {
                    let press = Press::from_value(value);
                    for instruction in self.interpreter.interpret(key, press) {
                        match instruction {
                            Instruction::Forward => forwarded.push(event),
                            Instruction::Tap(key) => forwarded.extend(tap(key)),
                            Instruction::Lights(command) => self.lights.send(command),
                            Instruction::OpenDialog(target) => self.open_dialog(target),
                        }
                    }
                }
                _ => forwarded.push(event),
            }
        }
        self.write(&forwarded)
    }

    /// Writes `events` to the virtual keyboard, and keeps track of which keys are pressed on it.
    fn write(&mut self, events: &[InputEvent]) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        self.virtual_keyboard
            .write(events)
            .context("can't write to the virtual keyboard")?;
        for event in events {
            match event.destructure() {
                EventSummary::Key(_, key, 0) => {
                    self.pressed.remove(&key);
                }
                EventSummary::Key(_, key, _) => {
                    self.pressed.insert(key);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn follow_sleep(&mut self, news: News) -> anyhow::Result<()> {
        match (news, self.grab) {
            (News::Sleep(lock), grab) => {
                if grab == Grab::Held {
                    self.release()?;
                }
                self.grab = Grab::Released;
                // The keyboard is released, so let the system sleep.
                drop(lock);
            }
            (News::Wake, Grab::Released) => self.grab = Grab::Waiting,
            (News::Wake, Grab::Held | Grab::Waiting) => {}
        }
        Ok(())
    }

    /// Releases the keyboard. Any pressed keys are released on the virtual keyboard first, because
    /// the daemon won't receive their release events.
    fn release(&mut self) -> anyhow::Result<()> {
        let mut events: Vec<InputEvent> =
            self.pressed.iter().map(|&key| key_event(key, 0)).collect();
        if !events.is_empty() {
            events.push(sync_report());
        }
        self.write(&events)?;
        self.interpreter.reset();
        self.keyboard
            .release()
            .context("can't release the keyboard")?;
        log::info!("released the keyboard, because the system is about to sleep");
        Ok(())
    }

    /// Grabs the keyboard if no keys are pressed. Otherwise, the main loop tries again when a key
    /// is released.
    fn try_grab(&mut self) -> anyhow::Result<()> {
        let grabbed = self
            .keyboard
            .grab_if_idle()
            .context("can't grab the keyboard")?;
        if grabbed {
            self.grab = Grab::Held;
            log::info!("grabbed the keyboard");
        }
        Ok(())
    }

    /// Reads the events that the desktop sent to the virtual keyboard, to detect when a lock is
    /// turned on or off.
    fn read_leds(&mut self) -> anyhow::Result<()> {
        let events = self
            .virtual_keyboard
            .read()
            .context("can't read the virtual keyboard")?;
        for event in events {
            let EventSummary::Led(_, led, value) = event.destructure() else {
                continue;
            };
            if let Some(lock) = Lock::ALL.into_iter().find(|lock| lock.led() == led) {
                self.lights.send(Command::Lock(lock, value != 0));
            }
        }
        Ok(())
    }

    fn open_dialog(&mut self, target: Target) {
        log::info!("color dialog for {target}");
        let (lights, desktop) = (self.lights.clone(), Arc::clone(&self.desktop));
        // Close the old dialog before the new one opens.
        self.dialog = None;
        self.dialog = match dialog::open(target, lights, desktop, self.palette.clone()) {
            Ok(dialog) => Some(dialog),
            Err(error) => {
                log::warn!("can't start the dialog thread: {error}");
                None
            }
        };
    }
}

fn tap(key: KeyCode) -> [InputEvent; 4] {
    [
        key_event(key, 1),
        sync_report(),
        key_event(key, 0),
        sync_report(),
    ]
}

fn key_event(key: KeyCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::KEY.0, key.code(), value)
}

/// The event that marks the end of a group of events.
fn sync_report() -> InputEvent {
    InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;

    use super::*;
    use evdev::LedCode;

    use crate::testing::{FakeDesktop, FakeLeds, wait_for};

    /// A fake input device. Tests push events for the daemon to read, and check the events that the
    /// daemon wrote. It uses a real socket, so that it can be polled.
    #[derive(Clone)]
    struct FakeDevice {
        shared: Arc<Shared>,
    }

    struct Shared {
        wake: UnixStream,
        woken: UnixStream,
        to_read: Mutex<VecDeque<InputEvent>>,
        written: Mutex<Vec<InputEvent>>,
        gone: AtomicBool,
        released: AtomicBool,
        down: Mutex<BTreeSet<KeyCode>>,
    }

    impl FakeDevice {
        fn new() -> Self {
            let (wake, woken) = UnixStream::pair().unwrap();
            woken.set_nonblocking(true).unwrap();
            let shared = Shared {
                wake,
                woken,
                to_read: Mutex::default(),
                written: Mutex::default(),
                gone: AtomicBool::new(false),
                released: AtomicBool::new(true),
                down: Mutex::default(),
            };
            FakeDevice {
                shared: Arc::new(shared),
            }
        }

        fn push(&self, events: impl IntoIterator<Item = InputEvent>) {
            for event in events {
                if let EventSummary::Key(_, key, value) = event.destructure() {
                    let mut down = self.shared.down.lock().unwrap();
                    if value == 0 {
                        down.remove(&key);
                    } else {
                        down.insert(key);
                    }
                }
                self.shared.to_read.lock().unwrap().push_back(event);
            }
            (&self.shared.wake).write_all(b"x").unwrap();
        }

        /// Makes the next read return an error, as if the device had been disconnected.
        fn unplug(&self) {
            self.shared.gone.store(true, Ordering::Relaxed);
            (&self.shared.wake).write_all(b"x").unwrap();
        }

        fn is_released(&self) -> bool {
            self.shared.released.load(Ordering::Relaxed)
        }

        fn wait_until_read(&self) {
            wait_for(|| self.shared.to_read.lock().unwrap().is_empty());
        }

        /// The key events that were written. Each one is a key name and an event value.
        fn written_keys(&self) -> Vec<(String, i32)> {
            let written = self.shared.written.lock().unwrap();
            written
                .iter()
                .filter_map(|event| match event.destructure() {
                    EventSummary::Key(_, key, value) => Some((format!("{key:?}"), value)),
                    _ => None,
                })
                .collect()
        }

        fn written_scancodes(&self) -> usize {
            let written = self.shared.written.lock().unwrap();
            written
                .iter()
                .filter(|event| event.event_type() == EventType::MISC)
                .count()
        }

        fn take_events(&self) -> std::io::Result<Vec<InputEvent>> {
            let mut woken = [0; 64];
            let _ = (&self.shared.woken).read(&mut woken);
            if self.shared.gone.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("device gone"));
            }
            Ok(self.shared.to_read.lock().unwrap().drain(..).collect())
        }
    }

    impl AsFd for FakeDevice {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.shared.woken.as_fd()
        }
    }

    impl Keyboard for FakeDevice {
        fn read(&mut self) -> std::io::Result<Vec<InputEvent>> {
            self.take_events()
        }

        fn release(&mut self) -> std::io::Result<()> {
            self.shared.released.store(true, Ordering::Relaxed);
            Ok(())
        }

        fn grab_if_idle(&mut self) -> std::io::Result<bool> {
            let idle = self.shared.down.lock().unwrap().is_empty();
            if idle {
                self.shared.released.store(false, Ordering::Relaxed);
            }
            Ok(idle)
        }
    }

    impl VirtualKeyboard for FakeDevice {
        fn write(&mut self, events: &[InputEvent]) -> std::io::Result<()> {
            self.shared
                .written
                .lock()
                .unwrap()
                .extend_from_slice(events);
            Ok(())
        }

        fn read(&mut self) -> std::io::Result<Vec<InputEvent>> {
            self.take_events()
        }
    }

    /// The events that the kernel sends when a key changes: a scancode, the key event, and a sync
    /// report.
    fn key(key: KeyCode, value: i32) -> [InputEvent; 3] {
        [
            InputEvent::new(EventType::MISC.0, 4, 99),
            InputEvent::new(EventType::KEY.0, key.code(), value),
            InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0),
        ]
    }

    fn typed(keys: &[KeyCode]) -> Vec<InputEvent> {
        keys.iter()
            .flat_map(|&k| key(k, 1).into_iter().chain(key(k, 0)))
            .collect()
    }

    fn led(led: LedCode, on: bool) -> InputEvent {
        InputEvent::new(EventType::LED.0, led.0, i32::from(on))
    }

    /// The main loop, running on its own thread with fake devices, fake LEDs, and a fake desktop.
    struct Fixture {
        keyboard: FakeDevice,
        virtual_keyboard: FakeDevice,
        leds: FakeLeds,
        desktop: Arc<FakeDesktop>,
        stable: Arc<AtomicBool>,
        sleep: sleep::Reporter,
        stop: UnixStream,
        main_loop: Option<JoinHandle<anyhow::Result<()>>>,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture::with(&Config::default(), Duration::from_secs(3600))
        }

        fn with(config: &Config, stable_after: Duration) -> Self {
            let fixture = Fixture::start(FakeDevice::new(), config, stable_after);
            wait_for(|| !fixture.keyboard.is_released());
            fixture
        }

        fn start(keyboard: FakeDevice, config: &Config, stable_after: Duration) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let leds = FakeLeds::default();
            let state_file = directory.path().join("state.json");
            let lights = crate::testing::lights(config, leds.clone(), &state_file, Instant::now());
            let lights = lights::spawn(lights).unwrap();
            let virtual_keyboard = FakeDevice::new();
            let desktop = Arc::new(FakeDesktop::default());
            let stable = Arc::new(AtomicBool::new(false));
            let (stop, stopped) = UnixStream::pair().unwrap();
            let (sleep, watcher) = sleep::channel().unwrap();
            let mut forwarder = Forwarder {
                keyboard: keyboard.clone(),
                grab: Grab::Waiting,
                virtual_keyboard: virtual_keyboard.clone(),
                pressed: BTreeSet::new(),
                sleep: watcher,
                interpreter: Interpreter::new(config.mod_key.0, config.palette.colors),
                lights,
                desktop: desktop.clone(),
                palette: config.palette.clone(),
                dialog: None,
            };
            let on_stable = {
                let stable = Arc::clone(&stable);
                move || stable.store(true, Ordering::Relaxed)
            };
            let main_loop = thread::spawn(move || {
                let stopped: OwnedFd = stopped.into();
                forwarder.run(stopped.as_fd(), stable_after, on_stable)
            });
            Fixture {
                keyboard,
                virtual_keyboard,
                leds,
                desktop,
                stable,
                sleep,
                stop,
                main_loop: Some(main_loop),
                _directory: directory,
            }
        }

        fn wait_for_keys(&self, expected: &[(&str, i32)]) {
            let expected: Vec<(String, i32)> = expected
                .iter()
                .map(|&(name, value)| (name.to_owned(), value))
                .collect();
            wait_for(|| self.virtual_keyboard.written_keys().len() >= expected.len());
            assert_eq!(self.virtual_keyboard.written_keys(), expected);
        }

        fn wait_for_colors(&self, expected: [&str; 4]) {
            wait_for(|| self.leds.colors() == expected);
        }

        /// Signals that the system is about to sleep, and waits until the main loop allows it.
        fn fall_asleep(&self) {
            let (lock, mut unlocked) = UnixStream::pair().unwrap();
            unlocked
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let lock = OwnedFd::from(lock).into();
            self.sleep.send(News::Sleep(Some(lock)));
            assert_eq!(unlocked.read(&mut [0]).unwrap(), 0, "the lock is dropped");
            assert!(self.keyboard.is_released(), "released before the lock is");
        }

        fn wake_up(&self) {
            self.sleep.send(News::Wake);
        }

        fn finish(&mut self) -> anyhow::Result<()> {
            self.main_loop.take().unwrap().join().unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.stop.write_all(b"x");
        }
    }

    use KeyCode as K;

    #[test]
    fn keys_are_passed_on_and_combos_and_scancodes_are_not() {
        let fixture = Fixture::new();
        fixture.keyboard.push(typed(&[K::KEY_A]));
        fixture.keyboard.push(key(K::KEY_COMPOSE, 1));
        fixture.keyboard.push(typed(&[K::KEY_Q, K::KEY_3]));
        fixture.keyboard.push(key(K::KEY_COMPOSE, 0));
        fixture.keyboard.push(typed(&[K::KEY_B]));
        fixture.wait_for_keys(&[("KEY_A", 1), ("KEY_A", 0), ("KEY_B", 1), ("KEY_B", 0)]);
        assert_eq!(fixture.virtual_keyboard.written_scancodes(), 0);
        fixture.wait_for_colors(["FFFF00", "FFFFFF", "FFFFFF", "FFFFFF"]);
    }

    #[test]
    fn a_tap_of_menu_reaches_the_desktop_as_a_press_and_a_release() {
        let fixture = Fixture::new();
        fixture.keyboard.push(
            key(K::KEY_COMPOSE, 1)
                .into_iter()
                .chain(key(K::KEY_COMPOSE, 0)),
        );
        fixture.wait_for_keys(&[("KEY_COMPOSE", 1), ("KEY_COMPOSE", 0)]);
    }

    #[test]
    fn the_caps_lock_led_of_the_virtual_keyboard_turns_the_indicator_on_and_off() {
        let fixture = Fixture::new();
        fixture.keyboard.push(key(K::KEY_COMPOSE, 1));
        fixture.keyboard.push(typed(&[K::KEY_Q, K::KEY_3]));
        fixture.wait_for_colors(["FFFF00", "FFFFFF", "FFFFFF", "FFFFFF"]);
        fixture
            .virtual_keyboard
            .push([led(LedCode::LED_CAPSL, true)]);
        wait_for(|| fixture.leds.colors()[0] == "FF0000");
        // A num lock change doesn't turn the caps lock indicator off.
        fixture
            .virtual_keyboard
            .push([led(LedCode::LED_NUML, false)]);
        fixture
            .virtual_keyboard
            .push([led(LedCode::LED_CAPSL, false)]);
        fixture.wait_for_colors(["FFFF00", "FFFFFF", "FFFFFF", "FFFFFF"]);
    }

    #[test]
    fn the_num_lock_led_of_the_virtual_keyboard_turns_its_indicator_on_and_off() {
        let mut config = Config::default();
        config.locks.num = "; ; ; 00FF00".parse().unwrap();
        let fixture = Fixture::with(&config, Duration::from_secs(3600));
        fixture.wait_for_colors(["FFFFFF"; 4]);
        fixture
            .virtual_keyboard
            .push([led(LedCode::LED_NUML, true)]);
        fixture.wait_for_colors(["FFFFFF", "FFFFFF", "FFFFFF", "00FF00"]);
        fixture
            .virtual_keyboard
            .push([led(LedCode::LED_NUML, false)]);
        fixture.wait_for_colors(["FFFFFF"; 4]);
    }

    #[test]
    fn the_same_zone_key_twice_opens_the_dialog_and_another_dialog_closes_it() {
        let fixture = Fixture::new();
        fixture.desktop.answer_when_closed();
        fixture.keyboard.push(key(K::KEY_COMPOSE, 1));
        fixture.keyboard.push(typed(&[K::KEY_Q, K::KEY_Q]));
        fixture.desktop.wait_for_entries(1);
        assert!(fixture.desktop.prompts()[0].contains("the left zone"));
        fixture.keyboard.push(typed(&[K::KEY_ENTER, K::KEY_ENTER]));
        fixture.desktop.wait_until_closed();
        fixture.desktop.wait_for_entries(2);
        assert!(fixture.desktop.prompts()[1].contains("the right zone"));
    }

    #[test]
    fn a_signal_stops_the_loop_without_an_error() {
        let mut fixture = Fixture::new();
        fixture.stop.write_all(b"x").unwrap();
        assert!(fixture.finish().is_ok());
    }

    #[test]
    fn the_keyboard_going_away_stops_the_loop_with_an_error() {
        let mut fixture = Fixture::new();
        fixture.keyboard.unplug();
        let error = fixture.finish().unwrap_err();
        assert_eq!(format!("{error:#}"), "can't read the keyboard: device gone");
    }

    #[test]
    fn the_loop_says_when_it_has_run_long_enough_to_be_stable() {
        let fixture = Fixture::with(&Config::default(), Duration::from_millis(50));
        assert!(!fixture.stable.load(Ordering::Relaxed));
        wait_for(|| fixture.stable.load(Ordering::Relaxed));
        // Keys still work afterwards.
        fixture.keyboard.push(typed(&[K::KEY_A]));
        fixture.wait_for_keys(&[("KEY_A", 1), ("KEY_A", 0)]);
    }

    #[test]
    fn a_key_that_is_down_when_the_daemon_starts_puts_off_the_grab() {
        let keyboard = FakeDevice::new();
        keyboard.push(key(K::KEY_ENTER, 1));
        let fixture = Fixture::start(keyboard, &Config::default(), Duration::from_secs(3600));
        fixture.keyboard.wait_until_read();
        thread::sleep(Duration::from_millis(50));
        assert!(fixture.keyboard.is_released());
        fixture.keyboard.push(key(K::KEY_ENTER, 0));
        wait_for(|| !fixture.keyboard.is_released());
        fixture.keyboard.push(typed(&[K::KEY_B]));
        fixture.wait_for_keys(&[("KEY_B", 1), ("KEY_B", 0)]);
    }

    #[test]
    fn the_keyboard_is_released_while_the_system_sleeps() {
        let fixture = Fixture::new();
        fixture.fall_asleep();
        // The desktop receives this key directly from the keyboard.
        fixture.keyboard.push(typed(&[K::KEY_A]));
        fixture.keyboard.wait_until_read();
        fixture.wake_up();
        wait_for(|| !fixture.keyboard.is_released());
        fixture.keyboard.push(typed(&[K::KEY_B]));
        fixture.wait_for_keys(&[("KEY_B", 1), ("KEY_B", 0)]);
    }

    #[test]
    fn keys_that_are_down_when_the_keyboard_is_released_come_up_on_the_virtual_keyboard() {
        let fixture = Fixture::new();
        fixture.keyboard.push(key(K::KEY_LEFTCTRL, 1));
        fixture.keyboard.push(key(K::KEY_A, 1));
        fixture.keyboard.push(key(K::KEY_A, 2));
        fixture.keyboard.push(typed(&[K::KEY_B]));
        let before = [
            ("KEY_LEFTCTRL", 1),
            ("KEY_A", 1),
            ("KEY_A", 2),
            ("KEY_B", 1),
            ("KEY_B", 0),
        ];
        fixture.wait_for_keys(&before);
        fixture.fall_asleep();
        let after = [&before[..], &[("KEY_LEFTCTRL", 0), ("KEY_A", 0)]].concat();
        fixture.wait_for_keys(&after);
        let last = *fixture
            .virtual_keyboard
            .shared
            .written
            .lock()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(last.event_type(), EventType::SYNCHRONIZATION);
        // Releasing the keys later doesn't release them again on the virtual keyboard.
        fixture.keyboard.push(key(K::KEY_A, 0));
        fixture.keyboard.push(key(K::KEY_LEFTCTRL, 0));
        fixture.keyboard.wait_until_read();
        fixture.wait_for_keys(&after);
    }

    #[test]
    fn a_key_that_is_down_when_the_system_wakes_up_puts_off_the_grab() {
        let fixture = Fixture::new();
        fixture.fall_asleep();
        fixture.keyboard.push(key(K::KEY_A, 1));
        fixture.wake_up();
        fixture.keyboard.push(key(K::KEY_A, 2));
        fixture.keyboard.wait_until_read();
        thread::sleep(Duration::from_millis(50));
        assert!(fixture.keyboard.is_released());
        fixture.keyboard.push(key(K::KEY_A, 0));
        wait_for(|| !fixture.keyboard.is_released());
        fixture.keyboard.push(typed(&[K::KEY_B]));
        fixture.wait_for_keys(&[("KEY_B", 1), ("KEY_B", 0)]);
    }

    #[test]
    fn the_system_can_sleep_again_before_the_keyboard_is_grabbed() {
        let fixture = Fixture::new();
        fixture.fall_asleep();
        fixture.keyboard.push(key(K::KEY_A, 1));
        fixture.wake_up();
        fixture.fall_asleep();
        fixture.keyboard.push(key(K::KEY_A, 0));
        fixture.keyboard.wait_until_read();
        thread::sleep(Duration::from_millis(50));
        assert!(fixture.keyboard.is_released());
        fixture.wake_up();
        wait_for(|| !fixture.keyboard.is_released());
    }

    #[test]
    fn menu_being_down_is_forgotten_when_the_keyboard_is_released() {
        let fixture = Fixture::new();
        fixture.keyboard.push(key(K::KEY_COMPOSE, 1));
        fixture.keyboard.push(key(K::KEY_Q, 1));
        fixture.keyboard.wait_until_read();
        fixture.fall_asleep();
        fixture.keyboard.push(key(K::KEY_Q, 0));
        fixture.keyboard.push(key(K::KEY_COMPOSE, 0));
        fixture.keyboard.wait_until_read();
        fixture.wake_up();
        wait_for(|| !fixture.keyboard.is_released());
        fixture.keyboard.push(typed(&[K::KEY_Q]));
        fixture.wait_for_keys(&[("KEY_Q", 1), ("KEY_Q", 0)]);
    }

    #[test]
    fn waking_up_changes_nothing_while_the_keyboard_is_grabbed() {
        let fixture = Fixture::new();
        fixture.keyboard.push(key(K::KEY_A, 1));
        fixture.wait_for_keys(&[("KEY_A", 1)]);
        fixture.wake_up();
        fixture.keyboard.push(key(K::KEY_A, 0));
        fixture.wait_for_keys(&[("KEY_A", 1), ("KEY_A", 0)]);
        assert!(!fixture.keyboard.is_released());
    }

    #[test]
    fn a_signal_makes_the_stop_stream_readable() {
        // Use SIGUSR1 instead of SIGTERM, because the test program needs SIGTERM for itself.
        let mut stop = stop_signals(&[signal_hook::consts::SIGUSR1]).unwrap();
        stop.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        signal_hook::low_level::raise(signal_hook::consts::SIGUSR1).unwrap();
        let mut byte = [0];
        assert_eq!(stop.read(&mut byte).unwrap(), 1);
    }

    #[test]
    fn the_clocks_zero_is_the_same_moment_whenever_it_is_worked_out() {
        let first = clock_zero();
        thread::sleep(Duration::from_millis(20));
        let second = clock_zero();
        let apart = if first > second {
            first - second
        } else {
            second - first
        };
        assert!(apart < Duration::from_millis(5), "{apart:?} apart");
        assert!(first < Instant::now());
    }

    #[test]
    fn the_daemon_has_two_options() {
        let arguments = Arguments::parse_from(["kbd-rgb-daemon"]);
        assert_eq!(arguments.config, Path::new(config::DEFAULT_PATH));
        assert!(!arguments.check);
        let arguments = Arguments::parse_from(["kbd-rgb-daemon", "--check", "--config", "x.toml"]);
        assert_eq!(arguments.config, Path::new("x.toml"));
        assert!(arguments.check);
    }
}
