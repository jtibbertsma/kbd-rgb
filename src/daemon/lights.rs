//! The keyboard's lights, and the `lights` thread that owns them.
//!
//! Other threads send messages to the `lights` thread through a [`LightsHandle`], so no locks are
//! needed. The thread waits for the next message or the next fade frame, whichever comes first.

pub(crate) mod clock;
mod fade;
mod frames;
pub(crate) mod history;
pub(crate) mod output;
pub(crate) mod state;
pub(crate) mod store;

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Instant;
use std::{fmt, io};

use self::clock::Clock;
use self::output::{Output, bar_last};
use self::state::State;
use self::store::{Saved, Store};
use crate::action::Action;
use crate::daemon::locks::Lock;
use crate::leds::LedWriter;
use crate::request::ZoneStatus;
use crate::setting::{Setting, SpeedChange};
use crate::text;
use crate::zone::{PerZone, Target, Zone};

/// A change to the lights that another thread requests.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Command {
    /// Runs `actions`. If `new_step` is true, they start a new undo step. Otherwise, they are added
    /// to the previous undo step, so that all changes during one hold of the mod key are undone
    /// together.
    Run {
        actions: Vec<Action>,
        new_step: bool,
    },
    /// Changes the speed of the effects in `target`. `new_step` works like it does in `Run`.
    ChangeSpeed {
        target: Target,
        speed: SpeedChange,
        new_step: bool,
    },
    Undo,
    Redo,
    /// A lock was turned on (`true`) or off (`false`).
    Lock(Lock, bool),
}

enum Message {
    Command(Command),
    Setting { zone: Zone, reply: Sender<Setting> },
    Status { reply: Sender<PerZone<ZoneStatus>> },
    Sync { reply: Sender<()> },
}

/// A handle for sending messages to the `lights` thread. Each thread has its own clone.
#[derive(Debug, Clone)]
pub(crate) struct LightsHandle {
    sender: Sender<Message>,
}

impl LightsHandle {
    pub(crate) fn send(&self, command: Command) {
        if self.sender.send(Message::Command(command)).is_err() {
            log::error!("the lights thread has stopped");
        }
    }

    /// The setting of `zone`, or `None` if the `lights` thread has stopped.
    pub(crate) fn setting(&self, zone: Zone) -> Option<Setting> {
        self.ask(|reply| Message::Setting { zone, reply })
    }

    pub(crate) fn status(&self) -> Option<PerZone<ZoneStatus>> {
        self.ask(|reply| Message::Status { reply })
    }

    /// Waits until every command sent before this call has run.
    pub(crate) fn sync(&self) {
        self.ask(|reply| Message::Sync { reply });
    }

    fn ask<T>(&self, message: impl FnOnce(Sender<T>) -> Message) -> Option<T> {
        let (reply, answer) = mpsc::channel();
        self.sender.send(message(reply)).ok()?;
        answer.recv().ok()
    }
}

/// The lights. `state` computes the color of each zone, `output` writes the colors to the keyboard,
/// and `store` saves the scene and the history to the state file. Every time is in effect time,
/// except the parameters named `real`, which are in real time.
#[derive(Debug)]
pub(crate) struct Lights<W> {
    state: State,
    output: Output<W>,
    store: Store,
    clock: Clock,
}

impl<W: LedWriter> Lights<W> {
    /// Creates the lights, and writes the initial colors.
    pub(crate) fn new(
        state: State,
        output: Output<W>,
        store: Store,
        clock: Clock,
        real: Instant,
    ) -> Self {
        let now = clock.effect_time(real);
        let mut lights = Lights {
            state,
            output,
            store,
            clock,
        };
        lights.draw(&Zone::ALL, now);
        lights
    }

    fn carry_out(&mut self, command: Command, now: Instant) {
        // A new undo step changes the history even if the scene stays the same.
        let new_step = matches!(
            command,
            Command::Run { new_step: true, .. } | Command::ChangeSpeed { new_step: true, .. }
        );
        let changed = match command {
            Command::Run { actions, new_step } => {
                for action in &actions {
                    log::info!("{action}");
                }
                self.state.run(&actions, new_step, now)
            }
            Command::ChangeSpeed {
                target,
                speed,
                new_step,
            } => {
                let changed = self.state.change_speed(target, speed, new_step, now);
                for &zone in &changed.zones {
                    let setting = text::describe(&self.state.setting(zone));
                    log::info!("speed: {zone}={setting}");
                }
                changed
            }
            Command::Undo => {
                let changed = self.state.undo(now);
                log::info!("undo: {}", self.scene_text());
                changed
            }
            Command::Redo => {
                let Some(changed) = self.state.redo(now) else {
                    log::info!("redo: nothing to redo");
                    return;
                };
                log::info!("redo: {}", self.scene_text());
                changed
            }
            Command::Lock(lock, on) => self.state.set_lock(lock, on, now),
        };
        self.draw(&changed.zones, now);
        if new_step || changed.scene {
            self.save();
        }
    }

    /// The zone that the light bar should match. If no zone is fading, this is the most central
    /// zone in `changed`.
    fn bar_zone(&self, changed: &[Zone]) -> Option<Zone> {
        self.state.bar_zone().or_else(|| {
            Zone::MIDDLE_FIRST
                .into_iter()
                .find(|zone| changed.contains(zone))
        })
    }

    /// Draws a fade frame. Transitions and timed effects that have expired are ended first, and
    /// their final colors are written immediately.
    fn tick(&mut self, now: Instant) {
        let ended = self.state.expire(now);
        let bar = self.bar_zone(&ended.zones);
        for zone in bar_last(&ended.zones, bar) {
            self.output.show(zone, self.state.color_at(zone, now), now);
        }
        let fading = self.state.fading();
        let state = &self.state;
        self.output
            .frame(&fading, bar, |zone| state.color_at(zone, now), now);
        self.output.schedule(&fading, now);
        if !ended.zones.is_empty() {
            let colors: Vec<String> = ended
                .zones
                .iter()
                .map(|&zone| format!("{zone}={}", self.zone_text(zone)))
                .collect();
            log::info!("ended: {}", colors.join(" "));
        }
        if ended.scene {
            self.save();
        }
    }

    fn draw(&mut self, zones: &[Zone], now: Instant) {
        let bar = self.bar_zone(zones);
        for zone in bar_last(zones, bar) {
            self.output.draw(zone, self.state.color_at(zone, now), now);
        }
        if let Some(bar) = bar {
            self.output
                .update_light_bar(bar, self.state.color_at(bar, now), now);
        }
        self.output.schedule(&self.state.fading(), now);
    }

    fn save(&self) {
        let saved = Saved {
            scene: self.state.scene().clone(),
            paused: self.clock.paused(),
            offsets: self.state.scene_offsets(),
            history: self.state.history().clone(),
        };
        if let Err(error) = self.store.save(&saved) {
            log::warn!("save failed: {error}");
        }
    }

    /// Converts `real` to effect time. If the thread was frozen because the system was asleep, this
    /// pauses the effects first, so that their colors don't jump.
    fn effect_time(&mut self, real: Instant) -> Instant {
        if let Some(due) = self.next_due()
            && let Some(paused) = self.clock.pause_if_late(due, real)
        {
            log::info!("paused the effects for {:.1} seconds", paused.as_secs_f64());
            // When the system wakes up, the driver writes the extra zone last, so the light bar may
            // have the wrong color.
            self.draw(&Zone::ALL, due);
            self.save();
        }
        self.clock.effect_time(real)
    }

    fn next_due(&self) -> Option<Instant> {
        self.output.next_due()
    }

    fn status(&self, now: Instant) -> PerZone<ZoneStatus> {
        PerZone::from_fn(|zone| ZoneStatus {
            setting: self.state.setting(zone),
            time_left: self.state.time_left(zone, now),
        })
    }

    fn zone_text(&self, zone: Zone) -> String {
        text::describe(&self.state.scene()[zone])
    }

    fn scene_text(&self) -> impl fmt::Display {
        let zones: Vec<String> = Zone::ALL
            .iter()
            .map(|&zone| format!("{zone}={}", self.zone_text(zone)))
            .collect();
        format!("{} ({})", zones.join(" "), self.state.history())
    }

    /// Handles messages from `inbox` and draws fade frames until every [`LightsHandle`] is dropped.
    fn serve(mut self, inbox: &Receiver<Message>) {
        loop {
            let message = match self.next_due() {
                Some(due) => {
                    let due = self.clock.real_time(due);
                    match inbox.recv_timeout(due.saturating_duration_since(Instant::now())) {
                        Ok(message) => Some(message),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                None => match inbox.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                },
            };
            let now = self.effect_time(Instant::now());
            match message {
                None => self.tick(now),
                Some(Message::Command(command)) => self.carry_out(command, now),
                Some(Message::Setting { zone, reply }) => answer(&reply, self.state.setting(zone)),
                Some(Message::Status { reply }) => answer(&reply, self.status(now)),
                Some(Message::Sync { reply }) => answer(&reply, ()),
            }
        }
    }
}

/// Sends a reply to the thread that asked. Sending only fails if that thread has stopped waiting,
/// so the error is ignored.
fn answer<T>(reply: &Sender<T>, answer: T) {
    let _ = reply.send(answer);
}

/// Starts the `lights` thread, which owns `lights`. The thread ends when the handle and all of its
/// clones have been dropped.
pub(crate) fn spawn<W>(lights: Lights<W>) -> io::Result<LightsHandle>
where
    W: LedWriter + Send + 'static,
{
    let (sender, inbox) = mpsc::channel();
    thread::Builder::new()
        .name("lights".to_owned())
        .spawn(move || lights.serve(&inbox))?;
    Ok(LightsHandle { sender })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::*;
    use crate::daemon::config::Config;
    use crate::testing::{FakeLeds, actions, lights, restarted_lights};
    use crate::zone::Zone::{Center, Extra, Left, Right};

    /// Lights that write to fake LEDs and save to a temporary directory.
    struct Fixture {
        lights: Lights<FakeLeds>,
        leds: FakeLeds,
        now: Instant,
        state_file: PathBuf,
        _directory: tempfile::TempDir,
    }

    fn run(line: &str) -> Command {
        Command::Run {
            actions: actions(line),
            new_step: true,
        }
    }

    impl Fixture {
        fn new() -> Self {
            Fixture::with(&Config::default())
        }

        fn with(config: &Config) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let state_file = directory.path().join("state.json");
            let leds = FakeLeds::default();
            let now = Instant::now();
            let lights = lights(config, leds.clone(), &state_file, now);
            Fixture {
                lights,
                leds,
                now,
                state_file,
                _directory: directory,
            }
        }

        fn kbdrgb(&mut self, line: &str) {
            self.lights.carry_out(run(line), self.now);
        }

        /// Draws frames for `seconds`, like the `lights` thread does. Returns each write, and its
        /// time since the start of the call.
        fn run_for(&mut self, seconds: f64) -> Vec<(Duration, Zone)> {
            let start = self.now;
            let end = start + Duration::from_secs_f64(seconds);
            let mut writes = Vec::new();
            self.leds.take();
            while let Some(due) = self.lights.next_due().filter(|&due| due < end) {
                self.now = self.now.max(due);
                self.lights.tick(self.now);
                let at = self.now - start;
                writes.extend(self.leds.take().into_iter().map(|(zone, _)| (at, zone)));
            }
            self.now = end;
            writes
        }

        fn saved(&self) -> Value {
            serde_json::from_str(&fs::read_to_string(&self.state_file).unwrap()).unwrap()
        }
    }

    fn writes_to(writes: &[(Duration, Zone)], zone: Zone) -> usize {
        writes
            .iter()
            .filter(|(_, written)| *written == zone)
            .count()
    }

    // Changes

    #[test]
    fn new_lights_put_the_saved_scene_on_the_keyboard_without_saving_it_again() {
        let fixture = Fixture::new();
        assert_eq!(fixture.leds.colors(), ["FFFFFF"; 4]);
        assert!(!fixture.state_file.exists());
    }

    #[test]
    fn a_command_writes_the_zones_it_changed_and_saves_the_scene() {
        let mut fixture = Fixture::new();
        fixture.leds.take();
        fixture.kbdrgb("color -z right 778899");
        assert_eq!(fixture.leds.take(), [(Right, "778899".parse().unwrap())]);
        assert_eq!(fixture.saved()["right"], json!({"Color": "778899"}));
    }

    #[test]
    fn the_scene_comes_back_after_a_restart_with_its_effects_in_step() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("zones 112233 'AA00AA 00FF00'");
        fixture.now += Duration::from_millis(250);
        let leds = FakeLeds::default();
        let restarted = lights(
            &Config::default(),
            leds.clone(),
            &fixture.state_file,
            fixture.now,
        );
        assert_eq!(leds.colors()[0], "112233");
        assert_eq!(
            restarted.state.setting(Center),
            fixture.lights.state.setting(Center)
        );
    }

    #[test]
    fn undo_and_redo_still_work_after_a_restart() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color 111111");
        fixture.kbdrgb("color 444444");
        fixture.kbdrgb("color 777777");
        fixture.lights.carry_out(Command::Undo, fixture.now);
        let leds = FakeLeds::default();
        let mut restarted = lights(
            &Config::default(),
            leds.clone(),
            &fixture.state_file,
            fixture.now,
        );
        assert_eq!(leds.colors(), ["444444"; 4]);
        restarted.carry_out(Command::Undo, fixture.now);
        assert_eq!(leds.colors(), ["111111"; 4]);
        restarted.carry_out(Command::Redo, fixture.now);
        assert_eq!(leds.colors(), ["444444"; 4]);
        restarted.carry_out(Command::Redo, fixture.now);
        assert_eq!(leds.colors(), ["777777"; 4]);
    }

    #[test]
    fn a_new_undo_step_is_saved_even_if_the_scene_stays_the_same() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color 111111");
        fixture.lights.carry_out(Command::Undo, fixture.now);
        assert_eq!(
            fixture.saved()["history"]["future"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let command = Command::ChangeSpeed {
            target: Target::All,
            speed: SpeedChange::Faster,
            new_step: true,
        };
        fixture.lights.carry_out(command, fixture.now);
        assert_eq!(fixture.saved()["history"]["future"], json!([]));
    }

    #[test]
    fn undo_and_redo_write_every_zone_and_save() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color FF0000");
        fixture.lights.carry_out(Command::Undo, fixture.now);
        assert_eq!(fixture.leds.colors(), ["FFFFFF"; 4]);
        assert_eq!(fixture.saved()["left"], json!({"Color": "FFFFFF"}));
        fixture.lights.carry_out(Command::Redo, fixture.now);
        assert_eq!(fixture.leds.colors(), ["FF0000"; 4]);
        assert_eq!(fixture.saved()["left"], json!({"Color": "FF0000"}));
    }

    #[test]
    fn redo_with_nothing_to_redo_writes_nothing() {
        let mut fixture = Fixture::new();
        fixture.leds.take();
        fixture.lights.carry_out(Command::Redo, fixture.now);
        assert_eq!(fixture.leds.take(), []);
    }

    #[test]
    fn caps_lock_writes_every_zone_and_does_not_save() {
        let mut fixture = Fixture::new();
        fixture
            .lights
            .carry_out(Command::Lock(Lock::Caps, true), fixture.now);
        assert_eq!(
            fixture.leds.colors(),
            ["FF0000", "FFFFFF", "FFFFFF", "FFFFFF"]
        );
        assert!(fixture.lights.next_due().is_some());
        assert!(!fixture.state_file.exists());
        fixture.kbdrgb("color 8800FF");
        fixture
            .lights
            .carry_out(Command::Lock(Lock::Caps, false), fixture.now);
        assert_eq!(fixture.leds.colors(), ["8800FF"; 4]);
        assert_eq!(fixture.lights.next_due(), None);
    }

    #[test]
    fn a_timed_effect_ends_on_its_last_color_and_that_color_is_saved() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("pulse -z extra -t 1 -d 3 00ff88");
        assert_eq!(fixture.saved()["extra"], json!({"Color": "FFFFFF"}));
        fixture.run_for(3.5);
        let dim = "00140B";
        assert_eq!(fixture.leds.colors()[3], dim);
        assert_eq!(fixture.saved()["extra"], json!({"Color": dim}));
        assert_eq!(fixture.lights.next_due(), None);
    }

    #[test]
    fn status_gives_each_zones_setting_and_the_time_a_timed_effect_has_left() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle -z left -e ease-in 00FF00 0000FF");
        fixture.kbdrgb("pulse -z center -t 2 -d 30 8800FF");
        fixture.kbdrgb("rainbow -z right");
        fixture.kbdrgb("color -z extra -t 5 FF00AA");
        fixture
            .lights
            .carry_out(Command::Lock(Lock::Caps, true), fixture.now);
        let status = fixture.lights.status(fixture.now);
        let texts = Zone::ALL.map(|zone| text::describe(&status[zone].setting));
        assert_eq!(
            texts,
            [
                "00FF00 0000FF 1 ease-in",
                "pulse 8800FF 2",
                "rainbow 0.6",
                "FF00AA"
            ]
        );
        assert_eq!(status[Center].time_left, Some(Duration::from_secs(30)));
        assert_eq!(status[Left].time_left, None);
    }

    // Frames

    #[test]
    fn nothing_is_due_while_nothing_is_fading() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.lights.next_due(), None);
        fixture.kbdrgb("cycle AA00AA 00FF00");
        assert!(fixture.lights.next_due().is_some());
        fixture.kbdrgb("color 445566");
        assert_eq!(fixture.lights.next_due(), None);
        assert_eq!(fixture.run_for(3.0), []);
    }

    #[test]
    fn a_tick_with_nothing_fading_writes_nothing() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color 0000FF");
        fixture.leds.take();
        fixture.lights.tick(fixture.now + Duration::from_secs(1000));
        assert_eq!(fixture.leds.take(), []);
        assert_eq!(fixture.lights.next_due(), None);
    }

    #[test]
    fn four_fading_zones_share_30_writes_a_second_in_batches() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("rainbow");
        let writes = fixture.run_for(10.0);
        assert!(
            (295..=305).contains(&writes.len()),
            "{} writes in 10 seconds",
            writes.len()
        );
        let (batches, rest) = writes.as_chunks::<4>();
        assert_eq!(rest, []);
        for batch in batches {
            assert!(batch.iter().all(|(at, _)| *at == batch[0].0), "{batch:?}");
            assert_eq!(batch[3].1, Center);
        }
        let closest = batches
            .windows(2)
            .map(|pair| pair[1][0].0.saturating_sub(pair[0][0].0))
            .min()
            .unwrap();
        assert!(
            closest >= Duration::from_nanos(1_000_000_000 / 30) * 4,
            "two batches {closest:?} apart"
        );
        let counts = Zone::ALL.map(|zone| writes_to(&writes, zone));
        assert!(
            counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
            "{counts:?}"
        );
        for turn in writes.windows(4) {
            let mut zones: Vec<usize> = turn.iter().map(|(_, zone)| zone.index()).collect();
            zones.sort_unstable();
            assert_eq!(zones, [0, 1, 2, 3], "the zones take turns");
        }
    }

    /// The last zone that was written at each time that has a write.
    fn ends(writes: &[(Duration, Zone)]) -> Vec<Zone> {
        writes
            .chunk_by(|a, b| a.0 == b.0)
            .filter_map(|group| group.last().map(|&(_, zone)| zone))
            .collect()
    }

    #[rstest]
    #[case::slow(&["rainbow -t 10"], Center)]
    #[case::fast(&["rainbow -t 0.1"], Center)]
    #[case::unrelated(&["cycle -z left -t 0.3 F00 0F0", "pulse -z right 00F", "rainbow -z extra -t 4"], Right)]
    #[case::the_bar_zone_is_the_slowest(&["rainbow -t 0.2", "cycle -z center -t 60 F00 F10"], Center)]
    #[case::a_transition_while_another_zone_cycles(&["rainbow -z left", "color -z center -t 5 F00"], Left)]
    fn every_group_of_writes_ends_on_the_bar_zone(#[case] lines: &[&str], #[case] bar: Zone) {
        let mut fixture = Fixture::new();
        for line in lines {
            fixture.kbdrgb(line);
        }
        let writes = fixture.run_for(20.0);
        assert!(ends(&writes).iter().all(|&zone| zone == bar), "{writes:?}");
        for zone in fixture.lights.state.fading() {
            assert!(writes_to(&writes, zone) > 0, "{zone} was never written");
        }
        assert!(writes.len() <= 20 * 30 + 4, "{} writes", writes.len());
    }

    /// If each zone had its own frames, the bar zone would be written again after each of them.
    #[test]
    fn effects_started_at_different_times_are_written_in_the_same_batches() {
        let mut fixture = Fixture::new();
        for (zone, color) in [("left", "F00"), ("center", "0F0"), ("right", "00F")] {
            fixture.kbdrgb(&format!("cycle -z {zone} {color} FFF"));
            fixture.run_for(0.037);
        }
        let writes = fixture.run_for(10.0);
        let counts = Zone::ALL.map(|zone| writes_to(&writes, zone));
        assert!(
            counts[..3].iter().all(|count| (90..=110).contains(count)),
            "{counts:?}"
        );
    }

    #[test]
    fn one_fading_zone_causes_no_writes_to_other_zones() {
        for zone in Zone::ALL {
            let mut fixture = Fixture::new();
            fixture.kbdrgb(&format!("cycle -z {zone} F00 00F"));
            let writes = fixture.run_for(5.0);
            assert_eq!(writes_to(&writes, zone), writes.len());
        }
    }

    #[rstest]
    #[case::the_whole_keyboard("color F00", Center)]
    #[case::one_zone("color -z extra F00", Extra)]
    #[case::the_start_of_an_effect("rainbow -z right", Right)]
    fn a_command_ends_on_the_bar_zone(#[case] line: &str, #[case] bar: Zone) {
        let mut fixture = Fixture::new();
        fixture.leds.take();
        fixture.kbdrgb(line);
        assert_eq!(fixture.leds.take().last().unwrap().0, bar);
    }

    #[test]
    fn a_color_set_while_another_zone_cycles_is_followed_by_the_bar_zone() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle -z left F00 00F");
        fixture.leds.take();
        fixture.kbdrgb("color -z center 00FF00");
        let zones: Vec<Zone> = fixture.leds.take().into_iter().map(|w| w.0).collect();
        assert_eq!(zones, [Center, Left]);
    }

    #[test]
    fn startup_undo_redo_and_caps_lock_end_on_the_bar_zone() {
        let mut fixture = Fixture::new();
        let end = |fixture: &Fixture| {
            let writes = fixture.leds.take();
            assert_eq!(writes.len(), 4);
            writes[3].0
        };
        assert_eq!(end(&fixture), Center);
        fixture.kbdrgb("pulse -z extra F00");
        fixture.leds.take();
        let now = fixture.now;
        for (command, bar) in [
            (Command::Lock(Lock::Caps, true), Left),
            (Command::Lock(Lock::Caps, false), Extra),
            (Command::Undo, Center),
            (Command::Redo, Extra),
        ] {
            fixture.lights.carry_out(command, now);
            assert_eq!(end(&fixture), bar);
        }
    }

    #[test]
    fn when_the_bar_zones_effect_ends_the_bar_moves_to_the_next_zone() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle -z left F00 00F");
        fixture.kbdrgb("pulse -z center -d 2 0F0");
        assert_eq!(ends(&fixture.run_for(1.5)).last(), Some(&Center));
        let after = ends(&fixture.run_for(3.0));
        let moved = after.iter().position(|&zone| zone == Left).unwrap();
        assert!(after[..moved].iter().all(|&zone| zone == Center));
        assert!(after[moved..].iter().all(|&zone| zone == Left));
    }

    #[test]
    fn fades_that_end_together_end_on_the_most_central_zone() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color -t 1 F00");
        let writes = fixture.run_for(2.0);
        assert_eq!(ends(&writes).last(), Some(&Center));
        let (end, _) = *writes.last().unwrap();
        assert_eq!(writes.iter().filter(|(at, _)| *at == end).count(), 4);
        assert_eq!(fixture.leds.colors(), ["FF0000"; 4]);
        assert_eq!(fixture.lights.next_due(), None);
    }

    #[test]
    fn up_to_three_fading_zones_are_each_drawn_once_per_frame() {
        for count in 1..=3 {
            let mut fixture = Fixture::new();
            for zone in &Zone::ALL[..count] {
                fixture.kbdrgb(&format!("cycle -z {zone} AA00AA 00FF00"));
            }
            let writes = fixture.run_for(10.0);
            for zone in Zone::ALL {
                let expected = if zone.index() < count {
                    90..=110
                } else {
                    0..=0
                };
                let writes = writes_to(&writes, zone);
                assert!(
                    expected.contains(&writes),
                    "{count} fading: {writes} writes to {zone}"
                );
            }
        }
    }

    #[test]
    fn after_a_stall_frames_carry_on_from_now() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle AA00AA 00FF00");
        fixture.run_for(1.0);
        fixture.now += Duration::from_secs(1000);
        fixture.lights.tick(fixture.now);
        let due = fixture.lights.next_due().unwrap();
        assert!(due + Duration::from_millis(1) > fixture.now);
        assert!(due <= fixture.now + Duration::from_nanos(1_000_000_000 / 30) * 4);
    }

    /// Simulates a suspend in which the processes are frozen for 7 seconds of real time.
    fn suspend(fixture: &mut Fixture) {
        let due = fixture.lights.next_due().unwrap();
        let woken = fixture.lights.clock.real_time(due) + Duration::from_secs(7);
        fixture.now = fixture.lights.effect_time(woken);
        assert_eq!(fixture.now, due);
    }

    #[test]
    fn after_a_suspend_every_fade_continues_from_the_colors_it_had() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("zones 'F00 00F 5' 'rainbow 10' 'pulse 0F0 3' 000000");
        fixture.kbdrgb("pulse -z right -t 3 -d 20 0F0");
        fixture.kbdrgb("color -z extra -t 10 FFF");
        fixture.run_for(4.0);
        let colors = |fixture: &Fixture| {
            Zone::ALL.map(|zone| {
                let due = fixture.lights.next_due().unwrap();
                fixture.lights.state.color_at(zone, due)
            })
        };
        let before = colors(&fixture);
        let left = fixture.lights.status(fixture.lights.next_due().unwrap())[Right].time_left;
        fixture.leds.take();
        suspend(&mut fixture);
        let writes = fixture.leds.take();
        assert_eq!(writes.len(), 4);
        assert_eq!(writes[3].0, Center);
        for (zone, color) in writes {
            assert_eq!(color, before[zone.index()]);
        }
        assert_eq!(fixture.lights.status(fixture.now)[Right].time_left, left);
        assert_eq!(fixture.saved()["paused"], json!(7.0));
    }

    #[test]
    fn a_frame_that_is_a_little_late_does_not_pause_the_effects() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("rainbow");
        fixture.leds.take();
        let late = fixture.lights.next_due().unwrap() + Duration::from_millis(500);
        assert_eq!(fixture.lights.effect_time(late), late);
        assert_eq!(fixture.leds.take(), []);
    }

    #[test]
    fn a_restart_after_a_suspend_and_speed_changes_keeps_the_colors() {
        let mut fixture = Fixture::new();
        let boot = fixture.now;
        fixture.kbdrgb("zones 'rainbow 5' 'rainbow 5' 'F00 00F 3' 'pulse 0F0 2'");
        for (zone, speed) in [
            (Target::All, SpeedChange::Slower),
            (Left.into(), SpeedChange::Faster),
        ] {
            fixture.run_for(3.21);
            suspend(&mut fixture);
            let command = Command::ChangeSpeed {
                target: zone,
                speed,
                new_step: true,
            };
            fixture.lights.carry_out(command, fixture.now);
        }
        fixture.run_for(8.0);
        let real = fixture.lights.clock.real_time(fixture.now);
        let restarted = restarted_lights(
            &Config::default(),
            FakeLeds::default(),
            &fixture.state_file,
            boot,
            real,
        );
        let now = restarted.clock.effect_time(real);
        assert_eq!(now, fixture.now);
        for zone in Zone::ALL {
            assert_eq!(
                restarted.state.color_at(zone, now),
                fixture.lights.state.color_at(zone, now)
            );
        }
    }

    #[test]
    fn a_slow_fade_skips_frames_that_barely_change() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle -z left -t 20 -e ease-in-out 00FF00 0000FF");
        let writes = fixture.run_for(40.0);
        assert!(writes.len() < 200, "{} writes in 40 seconds", writes.len());
        assert!(writes.len() > 20, "{} writes in 40 seconds", writes.len());
    }

    #[test]
    fn a_fade_that_skipped_frames_still_ends_exactly_on_its_color() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("color -z left -t 20 000000");
        fixture.run_for(25.0);
        assert_eq!(fixture.leds.colors()[0], "000000");
        assert_eq!(fixture.lights.next_due(), None);
    }

    #[test]
    fn a_new_color_stops_the_frames_of_the_effect_it_replaced() {
        let mut fixture = Fixture::new();
        fixture.kbdrgb("cycle -z center AA00AA 00FF00");
        fixture.run_for(0.55);
        fixture.kbdrgb("color 445566");
        assert_eq!(fixture.run_for(3.0), []);
    }

    // The thread

    fn spawned(config: &Config) -> (LightsHandle, FakeLeds, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let leds = FakeLeds::default();
        let lights = lights(
            config,
            leds.clone(),
            &directory.path().join("state.json"),
            Instant::now(),
        );
        (spawn(lights).unwrap(), leds, directory)
    }

    #[test]
    fn the_thread_carries_out_commands_in_the_order_they_were_sent() {
        let (handle, leds, _directory) = spawned(&Config::default());
        handle.send(run("color FF0000"));
        handle.send(run("color -z left 00FF00"));
        handle.send(Command::Undo);
        handle.sync();
        assert_eq!(leds.colors(), ["FF0000"; 4]);
    }

    #[test]
    fn the_thread_answers_questions_about_the_lights() {
        let (handle, _leds, _directory) = spawned(&Config::default());
        handle.send(run("pulse -z right -d 30 00FFAA"));
        let setting = handle.setting(Right).unwrap();
        assert_eq!(text::describe(&setting), "pulse 00FFAA 0.5");
        let status = handle.status().unwrap();
        assert_eq!(status[Right].setting, setting);
        assert!(status[Right].time_left.unwrap() > Duration::from_secs(29));
        assert_eq!(status[Left].time_left, None);
    }

    #[test]
    fn the_thread_draws_fade_frames_as_time_passes() {
        let config = Config {
            frame: Duration::from_millis(5),
            ..Config::default()
        };
        let (handle, leds, _directory) = spawned(&config);
        handle.send(run("cycle -z left -t 0.1 FF0000 0000FF"));
        handle.sync();
        leds.take();
        thread::sleep(Duration::from_millis(200));
        let frames = leds.take();
        assert!(frames.len() >= 5, "{} frames in 200 ms", frames.len());
        assert!(frames.iter().all(|(zone, _)| *zone == Left));
    }

    #[test]
    fn the_thread_ends_when_every_handle_is_gone() {
        let lights = Fixture::new().lights;
        let (sender, inbox) = mpsc::channel();
        let handle = LightsHandle { sender };
        let thread = thread::spawn(move || lights.serve(&inbox));
        let clone = handle.clone();
        drop(handle);
        assert!(!thread.is_finished());
        drop(clone);
        thread.join().unwrap();
    }

    #[test]
    fn a_handle_whose_thread_has_stopped_gives_no_answers() {
        let (sender, inbox) = mpsc::channel();
        drop(inbox);
        let handle = LightsHandle { sender };
        handle.send(Command::Undo);
        assert_eq!(handle.setting(Left), None);
        assert_eq!(handle.status(), None);
    }
}
