use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::action::{Action, Change};
use crate::cli;
use crate::color::Color;
use crate::daemon::config::Config;
use crate::daemon::desktop::{Answer, Desktop, Window};
use crate::daemon::lights::Lights;
use crate::daemon::lights::clock::Clock;
use crate::daemon::lights::history::History;
use crate::daemon::lights::output::Output;
use crate::daemon::lights::state::{Changed, Offsets, Scene, State};
use crate::daemon::lights::store::Store;
use crate::leds::LedWriter;
use crate::request::Request;
use crate::setting::{Effect, Period, Setting};
use crate::text;
use crate::zone::Zone;

/// A state with a simulated clock. Tests use it to run `kbdrgb` command lines and check the colors
/// at different times.
pub(crate) struct Rig {
    pub(crate) state: State,
    pub(crate) now: Instant,
}

impl Rig {
    /// A rig with the default settings.
    pub(crate) fn new() -> Self {
        Rig::with(&Config::default())
    }

    pub(crate) fn with(config: &Config) -> Self {
        let now = Instant::now();
        let default_color = config.palette.colors[0];
        let state = State::new(
            Scene::filled(&Setting::Color(default_color)),
            Offsets::new(),
            now,
            default_color,
            History::new(config.undo_depth),
            &config.locks,
            config.effects(),
        );
        Rig { state, now }
    }

    /// Runs the arguments of a `kbdrgb` command line as one undo step. For example,
    /// `rig.kbdrgb("color -z left FF0000")`.
    pub(crate) fn kbdrgb(&mut self, line: &str) -> Changed {
        self.state.run(&actions(line), true, self.now)
    }

    /// Moves the clock forward, and ends the transitions and timed effects that have expired.
    pub(crate) fn wait(&mut self, seconds: f64) -> Changed {
        self.now += Duration::from_secs_f64(seconds);
        self.state.expire(self.now)
    }

    pub(crate) fn color(&self, zone: Zone) -> String {
        self.state.color_at(zone, self.now).to_string()
    }

    pub(crate) fn colors(&self) -> [String; 4] {
        Zone::ALL.map(|zone| self.color(zone))
    }

    /// The setting of `zone` in the color dialog's syntax.
    pub(crate) fn setting(&self, zone: Zone) -> String {
        text::describe(&self.state.setting(zone))
    }

    pub(crate) fn settings(&self) -> [String; 4] {
        Zone::ALL.map(|zone| self.setting(zone))
    }
}

/// Creates a [`Lights`] from `config`, like the daemon does when it starts. The machine booted at
/// `now`.
pub(crate) fn lights<W: LedWriter>(
    config: &Config,
    leds: W,
    state_file: &Path,
    now: Instant,
) -> Lights<W> {
    restarted_lights(config, leds, state_file, now, now)
}

/// Creates a [`Lights`] like [`lights`] does, but the machine booted at `boot`. `real` is the
/// current real time.
pub(crate) fn restarted_lights<W: LedWriter>(
    config: &Config,
    leds: W,
    state_file: &Path,
    boot: Instant,
    real: Instant,
) -> Lights<W> {
    let store = Store::new(state_file);
    let default_color = config.palette.colors[0];
    let saved = store.load(default_color, config.undo_depth);
    let clock = Clock::new(saved.paused, real.saturating_duration_since(boot));
    let state = State::new(
        saved.scene,
        saved.offsets,
        boot,
        default_color,
        saved.history,
        &config.locks,
        config.effects(),
    );
    let output = Output::new(leds, config.frame, config.visible_step);
    Lights::new(state, output, store, clock, real)
}

/// Parses the arguments of a `kbdrgb` command line into actions.
pub(crate) fn actions(line: &str) -> Vec<Action> {
    let arguments = shlex::split(line).expect("the quotes in the line match");
    match cli::parse(arguments) {
        Ok(cli::Invocation::Ask(Request::Run(actions))) => actions,
        other => panic!("{line:?} doesn't run actions: {other:?}"),
    }
}

/// The setting that `action` applies to a zone. The default period of an effect is one second.
pub(crate) fn setting_of(action: &Action) -> Setting {
    match &action.change {
        Change::Color { color, .. } => Setting::Color(*color),
        Change::Effect {
            pattern, period, ..
        } => Setting::Effect(Effect {
            pattern: pattern.clone(),
            period: period.unwrap_or(Period::clamped(Duration::from_secs(1))),
        }),
    }
}

/// An LED writer that records each write.
#[derive(Debug, Clone, Default)]
pub(crate) struct FakeLeds {
    record: Arc<Mutex<Record>>,
    failing: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct Record {
    writes: Vec<(Zone, Color)>,
    last: [Option<Color>; 4],
}

impl FakeLeds {
    /// The writes since the last call, oldest first.
    pub(crate) fn take(&self) -> Vec<(Zone, Color)> {
        std::mem::take(&mut self.record.lock().unwrap().writes)
    }

    /// The last color written to each zone as text. The text is empty if the zone was never
    /// written.
    pub(crate) fn colors(&self) -> [String; 4] {
        let last = self.record.lock().unwrap().last;
        last.map(|color| color.map(|color| color.to_string()).unwrap_or_default())
    }

    pub(crate) fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }
}

impl LedWriter for FakeLeds {
    fn write(&mut self, zone: Zone, color: Color) -> io::Result<()> {
        if self.failing.load(Ordering::Relaxed) {
            return Err(io::Error::other("the fake LEDs are set to fail"));
        }
        let mut record = self.record.lock().unwrap();
        record.writes.push((zone, color));
        record.last[zone.index()] = Some(color);
        Ok(())
    }
}

/// A fake desktop with scripted answers. It records every window and notification.
#[derive(Debug, Default)]
pub(crate) struct FakeDesktop {
    state: Mutex<FakeDesktopState>,
}

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate switch that a test sets"
)]
struct FakeDesktopState {
    answers: VecDeque<Answer>,
    answer_when_closed: bool,
    errors_fail: bool,
    notifications_hidden: bool,
    notifications_blocked: bool,
    prompts: Vec<String>,
    entries: Vec<String>,
    errors: Vec<String>,
    notifications: Vec<(String, String)>,
    saw_window_close: bool,
}

impl FakeDesktop {
    /// Adds the answer to the next input window. If there are no answers left, the window is
    /// cancelled.
    pub(crate) fn answer(&self, answer: Answer) {
        self.state.lock().unwrap().answers.push_back(answer);
    }

    /// Makes input windows stay open until [`Window::close`] is called.
    pub(crate) fn answer_when_closed(&self) {
        self.state.lock().unwrap().answer_when_closed = true;
    }

    /// Makes error windows act as if something other than the user closed them.
    pub(crate) fn fail_errors(&self) {
        self.state.lock().unwrap().errors_fail = true;
    }

    /// If `hidden` is true, notifications fail, like they do when nobody is logged in.
    pub(crate) fn hide_notifications(&self, hidden: bool) {
        self.state.lock().unwrap().notifications_hidden = hidden;
    }

    /// If `blocked` is true, [`Desktop::notify`] blocks until this is called with false.
    pub(crate) fn block_notifications(&self, blocked: bool) {
        self.state.lock().unwrap().notifications_blocked = blocked;
    }

    pub(crate) fn prompts(&self) -> Vec<String> {
        self.state.lock().unwrap().prompts.clone()
    }

    /// The initial text of each input window.
    pub(crate) fn entries(&self) -> Vec<String> {
        self.state.lock().unwrap().entries.clone()
    }

    pub(crate) fn errors(&self) -> Vec<String> {
        self.state.lock().unwrap().errors.clone()
    }

    /// The summary and body of each notification that appeared.
    pub(crate) fn notifications(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().notifications.clone()
    }

    pub(crate) fn wait_for_entries(&self, count: usize) {
        wait_for(|| self.state.lock().unwrap().entries.len() >= count);
    }

    /// Waits until an input window kept open by [`FakeDesktop::answer_when_closed`] has closed.
    pub(crate) fn wait_until_closed(&self) {
        wait_for(|| self.state.lock().unwrap().saw_window_close);
    }
}

impl Desktop for FakeDesktop {
    fn notify(&self, summary: &str, body: &str) -> bool {
        wait_for(|| !self.state.lock().unwrap().notifications_blocked);
        let mut state = self.state.lock().unwrap();
        if state.notifications_hidden {
            return false;
        }
        state
            .notifications
            .push((summary.to_owned(), body.to_owned()));
        true
    }

    fn ask(&self, prompt: &str, initial: &str, window: &Window) -> Answer {
        let stay_open = {
            let mut state = self.state.lock().unwrap();
            state.prompts.push(prompt.to_owned());
            state.entries.push(initial.to_owned());
            state.answer_when_closed
        };
        if stay_open {
            wait_for(|| window.is_closed());
            self.state.lock().unwrap().saw_window_close = true;
            return Answer::Failed;
        }
        self.state
            .lock()
            .unwrap()
            .answers
            .pop_front()
            .unwrap_or(Answer::Cancelled)
    }

    fn show_error(&self, message: &str, _window: &Window) -> bool {
        let mut state = self.state.lock().unwrap();
        state.errors.push(message.to_owned());
        !state.errors_fail
    }
}

/// Waits until `done` returns true. Panics after 5 seconds.
pub(crate) fn wait_for(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "waited 5 seconds for something that didn't happen"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
