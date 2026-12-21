//! Stores the setting of each zone, and computes the zone's color at a given time.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use super::fade::{SyncFade, Transition, effect_color, steps};
use super::history::History;
use crate::action::{Action, Change};
use crate::color::Color;
use crate::daemon::config::Effects;
use crate::daemon::locks::{Indicator, Lock, Locks};
use crate::setting::{Effect, Period, Setting, SpeedChange};
use crate::zone::{PerZone, Target, Zone};

/// The setting of each zone. Transitions and timed effects aren't part of a scene, so they are
/// never saved.
pub(crate) type Scene = PerZone<Setting>;

/// The offset of each period, measured in fades. It is added to the position of every effect that
/// has the period, so effects with the same period are always synchronized. A missing offset is 0.
pub(crate) type Offsets = BTreeMap<Period, f64>;

/// A transition or timed effect that temporarily overrides a zone's setting.
#[derive(Debug, Clone, PartialEq)]
enum Overlay {
    Transition(Transition),
    Timed { effect: Effect, until: Instant },
}

impl Overlay {
    fn end(&self) -> Instant {
        match self {
            Overlay::Transition(transition) => transition.end(),
            Overlay::Timed { until, .. } => *until,
        }
    }
}

/// The result of a change to the state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Changed {
    /// The zones that the change was applied to, even if their color is still the same.
    pub(crate) zones: Vec<Zone>,
    /// This is true if the scene changed and the state file needs to be saved.
    pub(crate) scene: bool,
}

/// A zone before a change to the state. `State::keep_positions` compares it with the changed zone.
#[derive(Debug)]
struct Before {
    setting: Setting,
    /// The position of the zone's effect, or `None` if it doesn't have one.
    position: Option<f64>,
    color: Color,
}

/// A lock indicator's setting for each zone, and when its lock was turned on.
#[derive(Debug)]
struct LockState {
    /// The setting of each zone while the lock is on, or `None` if the indicator doesn't change
    /// the zone.
    settings: PerZone<Option<Setting>>,
    /// When the lock was turned on, or `None` if it's off.
    since: Option<Instant>,
}

impl LockState {
    fn new(indicator: &Indicator, effects: &Effects) -> Self {
        LockState {
            settings: indicator.settings(effects),
            since: None,
        }
    }

    /// The indicator's setting of `zone` and the time when the lock turned on, or `None` if the
    /// lock is off or the indicator doesn't change the zone.
    fn setting(&self, zone: Zone) -> Option<(&Setting, Instant)> {
        Some((self.settings[zone].as_ref()?, self.since?))
    }
}

/// The state that determines the keyboard's colors: the scene, the overlays, the locks, and the
/// undo history. The caller passes the current effect time to every method that depends on it.
#[derive(Debug)]
pub(crate) struct State {
    /// One for each lock, in the order of [`Lock::ALL`].
    locks: [LockState; Lock::ALL.len()],
    effects: Effects,
    default_color: Color,
    /// The boot time. The positions of the effects are counted from it.
    epoch: Instant,
    offsets: Offsets,
    scene: Scene,
    overlays: PerZone<Option<Overlay>>,
    sync_fades: PerZone<Option<SyncFade>>,
    history: History,
}

impl State {
    pub(crate) fn new(
        scene: Scene,
        offsets: Offsets,
        epoch: Instant,
        default_color: Color,
        undo_depth: NonZeroUsize,
        locks: &Locks,
        effects: Effects,
    ) -> Self {
        State {
            locks: Lock::ALL.map(|lock| LockState::new(locks.indicator(lock), &effects)),
            effects,
            default_color,
            epoch,
            offsets,
            scene,
            overlays: PerZone::from_fn(|_| None),
            sync_fades: PerZone::from_fn(|_| None),
            history: History::new(undo_depth),
        }
    }

    // Reading the state

    pub(crate) fn scene(&self) -> &Scene {
        &self.scene
    }

    /// The offsets of the periods in the scene.
    pub(crate) fn scene_offsets(&self) -> Offsets {
        let mut offsets = self.offsets.clone();
        offsets.retain(|period, _| {
            self.scene.iter().any(
                |(_, setting)| matches!(setting, Setting::Effect(effect) if effect.period == *period),
            )
        });
        offsets
    }

    pub(crate) fn color_at(&self, zone: Zone, now: Instant) -> Color {
        let Some((setting, since)) = self.lock_setting(zone) else {
            return self.color_below_locks(zone, now);
        };
        match setting {
            Setting::Color(color) => *color,
            // An indicator's effects start from their first color when its lock turns on.
            Setting::Effect(effect) => {
                let position = steps(now.saturating_duration_since(since), effect.period.get());
                effect_color(effect, zone, position, &self.effects)
            }
        }
    }

    /// The indicator setting that replaces the setting of `zone`, and the time when its lock
    /// turned on, or `None` if no indicator replaces it.
    fn lock_setting(&self, zone: Zone) -> Option<(&Setting, Instant)> {
        self.locks.iter().find_map(|lock| lock.setting(zone))
    }

    fn color_below_locks(&self, zone: Zone, now: Instant) -> Color {
        match &self.overlays[zone] {
            Some(Overlay::Transition(transition)) => transition.color_at(now),
            Some(Overlay::Timed { effect, .. }) => self.effect_color(effect, zone, now),
            None => match &self.scene[zone] {
                Setting::Color(color) => *color,
                Setting::Effect(effect) => self.effect_color(effect, zone, now),
            },
        }
    }

    /// The color of `zone`, including its sync fade. `effect` must be the zone's current effect.
    fn effect_color(&self, effect: &Effect, zone: Zone, at: Instant) -> Color {
        let position = self.position(effect.period, at);
        let color = effect_color(effect, zone, position, &self.effects);
        match &self.sync_fades[zone] {
            Some(fade) => fade.color_at(color, at),
            None => color,
        }
    }

    /// The position of every effect that has `period`, measured in fades.
    fn position(&self, period: Period, at: Instant) -> f64 {
        let offset = self.offsets.get(&period).copied().unwrap_or_default();
        self.steps_since_epoch(period, at) + offset
    }

    fn steps_since_epoch(&self, period: Period, at: Instant) -> f64 {
        steps(at.saturating_duration_since(self.epoch), period.get())
    }

    /// The zones that are fading because of a transition, an effect, or a lock indicator.
    pub(crate) fn fading(&self) -> Vec<Zone> {
        let fades = |&zone: &Zone| match self.lock_setting(zone) {
            Some((setting, _)) => matches!(setting, Setting::Effect(_)),
            None => self.overlays[zone].is_some() || matches!(self.scene[zone], Setting::Effect(_)),
        };
        Zone::ALL.into_iter().filter(fades).collect()
    }

    /// The zone that the light bar should match during a fade. This is the most central zone that
    /// is fading, but effects have priority over transitions, because transitions end soon. While
    /// a lock is on, its indicator's setting of a zone replaces the zone's own setting.
    pub(crate) fn bar_zone(&self) -> Option<Zone> {
        let has_effect = |zone: &Zone| match (self.lock_setting(*zone), &self.overlays[*zone]) {
            (Some((setting, _)), _) => matches!(setting, Setting::Effect(_)),
            (None, Some(Overlay::Timed { .. })) => true,
            (None, Some(Overlay::Transition(_))) => false,
            (None, None) => matches!(self.scene[*zone], Setting::Effect(_)),
        };
        let in_transition = |zone: &Zone| {
            self.lock_setting(*zone).is_none()
                && matches!(self.overlays[*zone], Some(Overlay::Transition(_)))
        };
        let mut zones = Zone::MIDDLE_FIRST.into_iter();
        zones
            .clone()
            .find(has_effect)
            .or_else(|| zones.find(in_transition))
    }

    /// The current setting of `zone`. If the zone has a timed effect, this is that effect instead
    /// of the zone's setting in the scene.
    pub(crate) fn setting(&self, zone: Zone) -> Setting {
        match &self.overlays[zone] {
            Some(Overlay::Timed { effect, .. }) => Setting::Effect(effect.clone()),
            _ => self.scene[zone].clone(),
        }
    }

    /// The time left in `zone`'s timed effect, or `None` if it doesn't have one.
    pub(crate) fn time_left(&self, zone: Zone, now: Instant) -> Option<Duration> {
        match &self.overlays[zone] {
            Some(Overlay::Timed { until, .. }) => Some(until.saturating_duration_since(now)),
            _ => None,
        }
    }

    pub(crate) fn history(&self) -> &impl std::fmt::Display {
        &self.history
    }

    // Changing the state

    /// Runs `actions`. If `new_step` is true, the current scene is saved for undo first. Otherwise,
    /// the actions are added to the previous undo step.
    pub(crate) fn run(&mut self, actions: &[Action], new_step: bool, now: Instant) -> Changed {
        if new_step {
            self.history.remember(&self.scene);
        }
        let before = self.before(now);
        let mut changed = Changed::default();
        for action in actions {
            for zone in action.target.zones() {
                changed.scene |= self.apply(zone, &action.change, now);
                if !changed.zones.contains(&zone) {
                    changed.zones.push(zone);
                }
            }
        }
        self.keep_positions(&before, now);
        changed
    }

    fn before(&self, now: Instant) -> PerZone<Before> {
        PerZone::from_fn(|zone| {
            let setting = self.setting(zone);
            let position = match &setting {
                Setting::Effect(effect) => Some(self.position(effect.period, now)),
                Setting::Color(_) => None,
            };
            Before {
                setting,
                position,
                color: self.color_below_locks(zone, now),
            }
        })
    }

    /// Prevents color jumps in the zones whose effect has a new period but the same pattern. This
    /// must be called after every change that can start an effect or change its period.
    ///
    /// If no other effect has the new period, this sets the period's offset so that the effect
    /// continues from its position. Otherwise, the zone has to synchronize with the other effect, so
    /// this starts a sync fade if the zone's color would jump.
    fn keep_positions(&mut self, before: &PerZone<Before>, now: Instant) {
        // Each zone whose period changed, its new period, and its old position.
        let mut moved = Vec::new();
        // The periods whose offset must stay the same.
        let mut fixed = BTreeSet::new();
        for (zone, before) in before.iter() {
            let setting = self.setting(zone);
            if let (Setting::Effect(old), Setting::Effect(new), Some(position)) =
                (&before.setting, &setting, before.position)
                && old.pattern == new.pattern
                && old.period != new.period
            {
                moved.push((zone, new.period, position));
            } else {
                if setting != before.setting {
                    self.sync_fades[zone] = None;
                }
                if let Setting::Effect(effect) = &setting {
                    fixed.insert(effect.period);
                }
            }
            // A timed effect hides the zone's effect in the scene.
            if let (Some(Overlay::Timed { .. }), Setting::Effect(hidden)) =
                (&self.overlays[zone], &self.scene[zone])
            {
                fixed.insert(hidden.period);
            }
        }
        for &(_, period, position) in &moved {
            if fixed.insert(period) {
                let offset = position - self.steps_since_epoch(period, now);
                self.offsets.insert(period, offset);
            }
        }
        for (zone, ..) in moved {
            let from = before[zone].color;
            if self.color_below_locks(zone, now) != from {
                self.sync_fades[zone] = Some(SyncFade { from, start: now });
            }
        }
    }

    /// Applies `change` to `zone`. Returns true if the scene changed.
    fn apply(&mut self, zone: Zone, change: &Change, now: Instant) -> bool {
        match change {
            Change::Color { color, fade, curve } => {
                let from = self.color_below_locks(zone, now);
                self.scene[zone] = Setting::Color(*color);
                self.overlays[zone] = (!fade.get().is_zero()).then(|| {
                    Overlay::Transition(Transition {
                        from,
                        to: *color,
                        start: now,
                        length: fade.get(),
                        curve: *curve,
                    })
                });
                true
            }
            Change::Effect {
                pattern,
                period,
                time_limit,
            } => {
                let period = period.unwrap_or_else(|| self.effects.default_period(pattern));
                let effect = Effect {
                    pattern: pattern.clone(),
                    period,
                };
                if let Some(time_limit) = time_limit {
                    let until = now + time_limit.get();
                    self.overlays[zone] = Some(Overlay::Timed { effect, until });
                    false
                } else {
                    self.scene[zone] = Setting::Effect(effect);
                    self.overlays[zone] = None;
                    true
                }
            }
        }
    }

    /// Changes the speed of the effects in `target`. Zones without an effect stay the same.
    /// `new_step` works like it does in [`State::run`].
    pub(crate) fn change_speed(
        &mut self,
        target: Target,
        speed: SpeedChange,
        new_step: bool,
        now: Instant,
    ) -> Changed {
        // Save the scene even if no zone has an effect, because the next change in the same hold of
        // the mod key doesn't start an undo step.
        if new_step {
            self.history.remember(&self.scene);
        }
        let before = self.before(now);
        let mut changed = Changed::default();
        for zone in target.zones() {
            let effect = match (&mut self.overlays[zone], &mut self.scene[zone]) {
                (Some(Overlay::Timed { effect, .. }), _) => effect,
                (_, Setting::Effect(effect)) => {
                    changed.scene = true;
                    effect
                }
                _ => continue,
            };
            effect.period = effect.period.changed_by(speed);
            changed.zones.push(zone);
        }
        self.keep_positions(&before, now);
        changed
    }

    /// Ends the transitions and timed effects that have expired at `now`. A zone whose timed effect
    /// expired is set to the effect's final color.
    pub(crate) fn expire(&mut self, now: Instant) -> Changed {
        let mut ended = Vec::new();
        for zone in Zone::ALL {
            let Some(overlay) = &self.overlays[zone] else {
                continue;
            };
            if now < overlay.end() {
                continue;
            }
            if let Overlay::Timed { effect, until } = overlay {
                self.scene[zone] = Setting::Color(self.effect_color(effect, zone, *until));
            }
            self.overlays[zone] = None;
            self.sync_fades[zone] = None;
            ended.push(zone);
        }
        Changed {
            scene: !ended.is_empty(),
            zones: ended,
        }
    }

    pub(crate) fn set_lock(&mut self, lock: Lock, on: bool, now: Instant) -> Changed {
        let lock = &mut self.locks[lock.index()];
        if on == lock.since.is_some() {
            return Changed::default();
        }
        lock.since = on.then_some(now);
        Changed {
            zones: Zone::ALL
                .into_iter()
                .filter(|&zone| lock.settings[zone].is_some())
                .collect(),
            scene: false,
        }
    }

    // Undo and redo

    /// Restores the scene from before the last undo step. If there is nothing left to undo, every
    /// zone is set to the default color.
    pub(crate) fn undo(&mut self, now: Instant) -> Changed {
        let oldest = Scene::filled(&Setting::Color(self.default_color));
        let scene = self.history.undo(&self.scene, oldest);
        self.restore(scene, now)
    }

    /// Restores the scene that was last undone. Returns `None` if there is nothing to redo.
    pub(crate) fn redo(&mut self, now: Instant) -> Option<Changed> {
        let scene = self.history.redo(&self.scene)?;
        Some(self.restore(scene, now))
    }

    fn restore(&mut self, scene: Scene, now: Instant) -> Changed {
        let before = self.before(now);
        self.scene = scene;
        self.overlays = PerZone::from_fn(|_| None);
        self.keep_positions(&before, now);
        Changed {
            zones: Zone::ALL.to_vec(),
            scene: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::daemon::config::Config;
    use crate::testing::Rig;
    use crate::zone::Zone::{Center, Extra, Left, Right};

    fn color(text: &str) -> Color {
        text.parse().unwrap()
    }

    fn mix(from: &str, to: &str, fraction: f64) -> String {
        color(from).mix(color(to), fraction).to_string()
    }

    // Colors and transitions

    #[test]
    fn a_new_state_has_the_scene_it_was_given() {
        assert_eq!(Rig::new().colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn a_color_is_set_on_the_target_and_nowhere_else() {
        let mut rig = Rig::new();
        let changed = rig.kbdrgb("color -z left FF0000");
        assert_eq!(rig.colors(), ["FF0000", "FFFFFF", "FFFFFF", "FFFFFF"]);
        assert_eq!(
            changed,
            Changed {
                zones: vec![Left],
                scene: true
            }
        );
    }

    #[test]
    fn zones_sets_all_four_zones_as_one_change() {
        let mut rig = Rig::new();
        let changed = rig.kbdrgb("zones 010101 020202");
        assert_eq!(rig.colors(), ["010101", "020202", "FFFFFF", "FFFFFF"]);
        assert_eq!(changed.zones, Zone::ALL);
    }

    #[test]
    fn a_transition_fades_from_the_current_color_over_its_time() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 000000");
        rig.kbdrgb("color -z left -t 2 FFFFFF");
        assert_eq!(rig.colors(), ["000000"; 4]);
        rig.wait(1.0);
        assert_eq!(rig.color(Left), "808080");
        rig.wait(1.05);
        assert_eq!(rig.color(Left), "FFFFFF");
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn the_new_color_is_the_zones_setting_as_soon_as_the_transition_starts() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 000000");
        let changed = rig.kbdrgb("color -z left -t 2 FFFFFF");
        assert!(changed.scene);
        assert_eq!(rig.setting(Left), "FFFFFF");
        assert_eq!(rig.state.scene()[Left], Setting::Color(Color::WHITE));
    }

    #[test]
    fn zones_fade_with_their_own_times() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 000000");
        rig.kbdrgb("color -z left -t 2 FFFFFF");
        rig.wait(1.0);
        rig.kbdrgb("color -z right -t 0.5 FF0000");
        rig.wait(0.5);
        assert_eq!(rig.color(Left), "BFBFBF");
        assert_eq!(rig.color(Right), "FF0000");
    }

    #[test]
    fn a_transition_out_of_an_effect_starts_from_the_effects_current_color() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -z center 0000FF 00FF00");
        rig.wait(0.3);
        let frame = rig.color(Center);
        rig.kbdrgb("color -z center -t 1 FF0000");
        assert_eq!(rig.color(Center), frame);
        rig.wait(1.05);
        assert_eq!(rig.color(Center), "FF0000");
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn a_color_set_at_once_cuts_a_transition_short() {
        let mut rig = Rig::new();
        rig.kbdrgb("color -z left -t 1 00FF00");
        rig.kbdrgb("color -z left 0000FF");
        assert_eq!(rig.color(Left), "0000FF");
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn a_transition_follows_its_curve() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 000000");
        rig.kbdrgb("color -z left -t 2 -e ease-in FFFFFF");
        rig.wait(1.0);
        assert_eq!(
            rig.color(Left),
            mix("000000", "FFFFFF", crate::ease::Ease::EASE_IN.at(0.5))
        );
        rig.wait(1.05);
        assert_eq!(rig.color(Left), "FFFFFF");
    }

    // Effects

    #[test]
    fn a_speed_change_applies_to_every_effect_in_the_target() {
        let mut rig = Rig::new();
        rig.kbdrgb("zones FF0000,0000FF FF0000 rainbow,0.5 pulse,00FF00,2");
        let changed = rig
            .state
            .change_speed(Target::All, SpeedChange::Slower, true, rig.now);
        assert_eq!(changed.zones, [Left, Right, Extra]);
        assert!(changed.scene);
        assert_eq!(
            rig.settings(),
            [
                "FF0000 0000FF 1.25",
                "FF0000",
                "rainbow 0.625",
                "pulse 00FF00 2.5"
            ]
        );
        rig.state
            .change_speed(Left.into(), SpeedChange::Faster, false, rig.now);
        assert_eq!(rig.setting(Left), "FF0000 0000FF 1");
        assert_eq!(rig.setting(Right), "rainbow 0.625");
        rig.state.undo(rig.now);
        assert_eq!(rig.setting(Left), "FF0000 0000FF 1");
        assert_eq!(rig.setting(Right), "rainbow 0.5");
    }

    #[test]
    fn a_speed_change_of_a_timed_effect_keeps_its_end_and_the_scene() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -z left -t 1");
        rig.kbdrgb("pulse -z left -t 1 -d 10 00FF00");
        let changed = rig
            .state
            .change_speed(Left.into(), SpeedChange::Faster, true, rig.now);
        assert_eq!(changed.zones, [Left]);
        assert!(!changed.scene);
        assert_eq!(rig.setting(Left), "pulse 00FF00 0.8");
        assert_eq!(
            rig.state.time_left(Left, rig.now),
            Some(Duration::from_secs(10))
        );
        rig.state.undo(rig.now);
        assert_eq!(rig.setting(Left), "FFFFFF");
    }

    #[test]
    fn a_speed_change_without_an_effect_still_starts_the_undo_step() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        let changed = rig
            .state
            .change_speed(Target::All, SpeedChange::Faster, true, rig.now);
        assert_eq!(changed, Changed::default());
        let actions = crate::testing::actions("color 0000FF");
        rig.state.run(&actions, false, rig.now);
        rig.state.undo(rig.now);
        assert_eq!(rig.settings(), ["FF0000"; 4]);
    }

    /// Changes the speed of the effects in `target` as one undo step.
    fn change_speed(rig: &mut Rig, target: impl Into<Target>, speed: SpeedChange) {
        rig.state.change_speed(target.into(), speed, true, rig.now);
    }

    #[rstest]
    #[case("cycle -t 3 F00 0F0:ease-in 00F")]
    #[case("rainbow -t 10")]
    #[case("pulse -t 2 0FA")]
    #[case("pulse -t 2 -d 500 0FA")]
    #[case::near_the_minimum("rainbow -t 0.11")]
    #[case::near_the_maximum("rainbow -t 59")]
    fn a_speed_change_continues_from_the_current_colors(#[case] command: &str) {
        let mut rig = Rig::new();
        rig.kbdrgb(command);
        for speed in [SpeedChange::Faster, SpeedChange::Slower] {
            for _ in 0..5 {
                rig.wait(7.77);
                let before = rig.colors();
                change_speed(&mut rig, Target::All, speed);
                assert_eq!(rig.colors(), before);
                assert!(rig.state.sync_fades.iter().all(|(_, fade)| fade.is_none()));
            }
        }
    }

    #[test]
    fn a_zone_that_gets_the_period_of_another_zone_fades_until_they_are_synchronized() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -t 5 F00 00F");
        rig.wait(1.0);
        change_speed(&mut rig, Left, SpeedChange::Faster);
        rig.wait(6.0);
        assert_ne!(rig.color(Left), rig.color(Center));
        let before = rig.colors();
        change_speed(&mut rig, Left, SpeedChange::Slower);
        assert_eq!(rig.colors(), before);
        rig.wait(0.25);
        assert_ne!(rig.color(Left), rig.color(Center));
        rig.wait(0.25);
        assert_eq!(rig.color(Left), rig.color(Center));
    }

    #[test]
    fn a_speed_change_during_a_sync_fade_does_not_jump() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -t 5 F00 00F");
        change_speed(&mut rig, Left, SpeedChange::Faster);
        rig.wait(6.0);
        change_speed(&mut rig, Left, SpeedChange::Slower);
        rig.wait(0.2);
        for speed in [SpeedChange::Slower, SpeedChange::Faster] {
            let before = rig.colors();
            change_speed(&mut rig, Left, speed);
            assert_eq!(rig.colors(), before);
            rig.wait(0.1);
        }
    }

    #[test]
    fn a_new_setting_removes_a_sync_fade() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -t 5 F00 00F");
        change_speed(&mut rig, Left, SpeedChange::Faster);
        rig.wait(6.0);
        change_speed(&mut rig, Left, SpeedChange::Slower);
        assert!(rig.state.sync_fades[Left].is_some());
        rig.kbdrgb("cycle -t 5 0F0 FFF");
        assert_eq!(rig.color(Left), rig.color(Center));
    }

    #[test]
    fn a_command_that_changes_only_the_period_does_not_jump() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -t 10");
        rig.wait(7.7);
        let before = rig.colors();
        rig.kbdrgb("rainbow -t 3");
        assert_eq!(rig.colors(), before);
    }

    #[test]
    fn undo_and_redo_of_a_speed_change_do_not_jump() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -t 5");
        rig.wait(3.0);
        change_speed(&mut rig, Target::All, SpeedChange::Slower);
        rig.wait(4.1);
        change_speed(&mut rig, Right, SpeedChange::Slower);
        rig.wait(4.1);
        for _ in 0..2 {
            let before = rig.colors();
            rig.state.undo(rig.now);
            assert_eq!(rig.colors(), before);
            rig.wait(2.3);
        }
        for _ in 0..2 {
            let before = rig.colors();
            rig.state.redo(rig.now);
            assert_eq!(rig.colors(), before);
            rig.wait(2.3);
        }
    }

    #[test]
    fn zones_that_swap_their_periods_in_an_undo_do_not_jump() {
        let mut rig = Rig::new();
        rig.kbdrgb("zones 'rainbow 5' 'rainbow 4' 000000 000000");
        rig.wait(3.3);
        let now = rig.now;
        let mut swap = crate::testing::actions("rainbow -z left -t 4");
        swap.extend(crate::testing::actions("rainbow -z center -t 5"));
        let before = rig.colors();
        rig.state.run(&swap, true, now);
        assert_eq!(rig.colors(), before);
        rig.wait(3.3);
        let before = rig.colors();
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), before);
    }

    /// Runs pseudorandom changes, and checks that zones with the same cycle are synchronized and that
    /// speed changes don't jump.
    #[test]
    fn zones_with_the_same_cycle_and_period_are_always_synchronized() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -t 5 F00 00F");
        let mut random: u32 = 1;
        let mut next = |count: u32| {
            random = random.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (random >> 16) % count
        };
        for _ in 0..5000 {
            let zone = Zone::ALL[next(4) as usize];
            let target = if next(3) == 0 {
                Target::All
            } else {
                zone.into()
            };
            let speed = if next(2) == 0 {
                SpeedChange::Faster
            } else {
                SpeedChange::Slower
            };
            let before = rig.colors();
            match next(8) {
                0 => drop(rig.kbdrgb(&format!("cycle -t 5 -z {target} F00 00F"))),
                1 => drop(rig.kbdrgb(&format!("cycle -t 4 -d 3 -z {target} F00 00F"))),
                2 => drop(rig.kbdrgb(&format!("color -z {target} 0F0"))),
                3 => drop(rig.state.undo(rig.now)),
                4 => drop(rig.state.redo(rig.now)),
                _ => {
                    change_speed(&mut rig, target, speed);
                    assert_eq!(rig.colors(), before);
                }
            }
            rig.wait(0.5 + f64::from(next(100)) / 37.0);
            for zone in Zone::ALL {
                for other in Zone::ALL {
                    if rig.setting(zone) == rig.setting(other) {
                        assert_eq!(rig.color(zone), rig.color(other));
                    }
                }
            }
        }
    }

    #[test]
    fn only_the_offsets_of_the_scene_are_saved() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -t 5");
        rig.wait(3.0);
        change_speed(&mut rig, Target::All, SpeedChange::Slower);
        change_speed(&mut rig, Target::All, SpeedChange::Slower);
        assert_eq!(rig.state.scene_offsets().len(), 1);
        rig.kbdrgb("color F00");
        assert_eq!(rig.state.scene_offsets(), Offsets::new());
    }

    #[test]
    fn a_cycle_fades_between_its_colors_on_its_zone() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 8800FF");
        rig.kbdrgb("cycle -z center AA00AA 00FF00");
        assert_eq!(rig.color(Center), "AA00AA");
        assert_eq!(rig.state.fading(), [Center]);
        rig.wait(0.5);
        assert_eq!(rig.color(Center), mix("AA00AA", "00FF00", 0.5));
        rig.wait(0.5);
        assert_eq!(rig.color(Center), "00FF00");
        rig.wait(1.0);
        assert_eq!(rig.color(Center), "AA00AA");
        assert_eq!(rig.color(Left), "8800FF");
    }

    #[test]
    fn a_cycle_started_later_is_in_step_with_an_equal_one() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -z center AA00AA 00FF00");
        rig.wait(2.37);
        rig.kbdrgb("cycle -z right AA00AA 00FF00");
        for _ in 0..3 {
            assert_eq!(rig.color(Right), rig.color(Center));
            rig.wait(0.7);
        }
    }

    #[test]
    fn cycles_with_different_times_go_at_their_own_pace() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle -z center AA00AA 00FF00");
        rig.kbdrgb("cycle -z left -t 3 AA00AA 00FF00");
        rig.wait(5.3);
        assert_eq!(rig.color(Center), mix("00FF00", "AA00AA", 0.3));
        assert_eq!(rig.color(Left), mix("00FF00", "AA00AA", 2.3 / 3.0));
    }

    #[test]
    fn a_zones_new_color_ends_only_that_zones_effect() {
        let mut rig = Rig::new();
        rig.kbdrgb("cycle AA00AA 00FF00");
        rig.kbdrgb("color -z center 0000FF");
        assert_eq!(rig.color(Center), "0000FF");
        assert_eq!(rig.state.fading(), [Left, Right, Extra]);
        rig.kbdrgb("color FFFFFF");
        assert_eq!(rig.state.fading(), []);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn a_rainbow_on_one_zone_has_that_zones_place_among_the_colors() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow");
        rig.wait(0.2);
        let all = rig.colors();
        rig.kbdrgb("color FFFFFF");
        rig.kbdrgb("rainbow -z center");
        assert_eq!(rig.color(Center), all[1]);
        assert_eq!(rig.state.fading(), [Center]);
    }

    #[test]
    fn an_effect_without_a_time_uses_the_default_from_the_settings() {
        let mut rig = Rig::new();
        rig.kbdrgb("zones 'AA00AA 00FF00' 'pulse 00FFAA' rainbow 123456");
        assert_eq!(
            rig.settings(),
            [
                "AA00AA 00FF00 1",
                "pulse 00FFAA 0.5",
                "rainbow 0.6",
                "123456"
            ]
        );
    }

    #[test]
    fn a_setting_prints_as_the_dialog_reads_it() {
        let mut rig = Rig::new();
        for (command, text) in [
            ("cycle -z left -t 2 AA00AA 00FF00", "AA00AA 00FF00 2"),
            ("rainbow -z left -t 0.3", "rainbow 0.3"),
            (
                "cycle -z left -t 2 -e ease-in AA00AA 00FF00",
                "AA00AA 00FF00 2 ease-in",
            ),
            (
                "pulse -z left -e 0.4,0,0.2,1 00FFAA",
                "pulse 00FFAA 0.5 0.4,0,0.2,1",
            ),
            (
                "cycle -z left FF0000 FFFF00:ease-in 0000FF:0.9,0,0.1,1",
                "FF0000 FFFF00:ease-in 0000FF:0.9,0,0.1,1 1",
            ),
            (
                "cycle -z left -e ease-out FF0000:ease-out 0000FF",
                "FF0000 0000FF 1 ease-out",
            ),
            ("color -z left -t 3 112233", "112233"),
        ] {
            rig.kbdrgb(command);
            assert_eq!(rig.setting(Left), text, "after {command}");
        }
    }

    // Timed effects

    #[test]
    fn a_timed_effect_runs_on_top_of_the_zones_setting() {
        let mut rig = Rig::new();
        let changed = rig.kbdrgb("pulse -z extra -t 1 -d 3 00ff88");
        assert!(!changed.scene);
        assert_eq!(rig.state.scene()[Extra], Setting::Color(Color::WHITE));
        assert_eq!(rig.setting(Extra), "pulse 00FF88 1");
        assert_eq!(
            rig.state.time_left(Extra, rig.now),
            Some(Duration::from_secs(3))
        );
        assert_eq!(rig.state.time_left(Left, rig.now), None);
        rig.wait(0.5);
        let dim = mix("000000", "00FF88", 0.08);
        assert_eq!(rig.color(Extra), mix("00FF88", &dim, 0.5));
        assert_eq!(rig.color(Left), "FFFFFF");
    }

    #[test]
    fn a_timed_effect_ends_on_the_color_it_had_when_its_time_was_up() {
        let mut rig = Rig::new();
        rig.kbdrgb("pulse -z extra -t 1 -d 3 00ff88");
        rig.wait(2.9);
        assert_eq!(rig.state.fading(), [Extra]);
        let ended = rig.wait(0.3);
        assert_eq!(
            ended,
            Changed {
                zones: vec![Extra],
                scene: true
            }
        );
        assert_eq!(rig.state.fading(), []);
        // After 3 periods, the color of the pulse is its dim copy.
        let dim = mix("000000", "00FF88", 0.08);
        assert_eq!(rig.color(Extra), dim);
        assert_eq!(rig.state.scene()[Extra], Setting::Color(color(&dim)));
    }

    #[test]
    fn an_endless_effect_started_on_top_of_a_timed_one_keeps_going() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -d 2");
        rig.wait(1.0);
        rig.kbdrgb("cycle -z center AA00AA 00FF00");
        rig.wait(1.5);
        assert_eq!(rig.state.fading(), [Center]);
    }

    // Caps lock

    fn caps_rig() -> Rig {
        caps_rig_with("FF0000 FFFFFF 0.7; FFFFFF; FFFFFF; FFFFFF")
    }

    fn caps_rig_with(caps: &str) -> Rig {
        locks_rig(caps, "")
    }

    fn locks_rig(caps: &str, num: &str) -> Rig {
        let config = Config {
            locks: Locks {
                caps: caps.parse().unwrap(),
                num: num.parse().unwrap(),
                scroll: "".parse().unwrap(),
            },
            ..Config::default()
        };
        Rig::with(&config)
    }

    // The bar zone

    #[rstest]
    #[case::rainbow_on_every_zone(&["rainbow"], Some(Center))]
    #[case::left_plain_and_right_cycling(&["cycle -z right F00 00F"], Some(Right))]
    #[case::only_left_cycling(&["cycle -z left F00 00F"], Some(Left))]
    #[case::only_numpad_cycling(&["pulse -z extra F00"], Some(Extra))]
    #[case::both_edges_cycling(&["pulse -z extra F00", "pulse -z left F00"], Some(Left))]
    #[case::center_before_right(&["pulse -z right F00", "pulse -z center F00"], Some(Center))]
    #[case::an_effect_before_a_transition(&["pulse -z extra F00", "color -z center -t 2 F00"], Some(Extra))]
    #[case::a_timed_effect_before_a_transition(&["pulse -z extra -d 9 F00", "color -z center -t 2 F00"], Some(Extra))]
    #[case::transitions_only(&["color -z left -t 2 F00", "color -z right -t 2 F00"], Some(Right))]
    #[case::nothing_fading(&["color F00"], None)]
    fn the_bar_follows_the_most_central_fading_zone_and_effects_come_first(
        #[case] lines: &[&str],
        #[case] expected: Option<Zone>,
    ) {
        let mut rig = Rig::new();
        for line in lines {
            rig.kbdrgb(line);
        }
        assert_eq!(rig.state.bar_zone(), expected);
        let fading = rig.state.fading();
        assert!(expected.is_none_or(|zone| fading.contains(&zone)));
    }

    #[test]
    fn the_bar_zone_is_always_a_fading_zone_and_only_missing_when_nothing_fades() {
        let choices = ["color F00", "color -t 2 F00", "pulse F00", "pulse -d 9 F00"];
        for combination in 0..256 {
            let mut rig = Rig::new();
            for zone in Zone::ALL {
                let choice = choices[combination >> (2 * zone.index()) & 3];
                rig.kbdrgb(&format!("{choice} -z {zone}"));
            }
            let fading = rig.state.fading();
            match rig.state.bar_zone() {
                Some(zone) => assert!(fading.contains(&zone), "{combination}"),
                None => assert!(fading.is_empty(), "{combination}"),
            }
        }
    }

    #[test]
    fn the_bar_zone_does_not_depend_on_the_colors_of_the_moment() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -z left");
        rig.kbdrgb("cycle -z right F00 00F");
        for _ in 0..100 {
            assert_eq!(rig.state.bar_zone(), Some(Right));
            rig.wait(0.13);
        }
    }

    #[test]
    fn the_bar_zone_changes_when_its_effect_ends_or_is_replaced() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -z left");
        rig.kbdrgb("pulse -z right F00");
        rig.kbdrgb("pulse -z center -d 3 F00");
        assert_eq!(rig.state.bar_zone(), Some(Center));
        rig.wait(3.5);
        assert_eq!(rig.state.bar_zone(), Some(Right));
        rig.kbdrgb("color -z right 00FF00");
        assert_eq!(rig.state.bar_zone(), Some(Left));
    }

    #[test]
    fn the_bar_follows_the_left_zone_while_caps_lock_is_on() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(rig.state.bar_zone(), Some(Left));
        rig.state.set_lock(Lock::Caps, false, rig.now);
        assert_eq!(rig.state.bar_zone(), Some(Center));
    }

    // Caps lock

    #[test]
    fn caps_lock_fades_the_left_zone_and_turns_the_others_white() {
        let mut rig = caps_rig();
        rig.kbdrgb("color 8800FF");
        let changed = rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(
            changed,
            Changed {
                zones: Zone::ALL.to_vec(),
                scene: false
            }
        );
        assert_eq!(rig.colors(), ["FF0000", "FFFFFF", "FFFFFF", "FFFFFF"]);
        assert_eq!(rig.state.fading(), [Left]);
        rig.wait(0.35);
        assert_eq!(rig.color(Left), mix("FF0000", "FFFFFF", 0.5));
        rig.wait(0.35);
        assert_eq!(rig.color(Left), "FFFFFF");
        rig.wait(0.7);
        assert_eq!(rig.color(Left), "FF0000");
    }

    #[test]
    fn caps_lock_can_give_every_zone_its_own_color_or_effect() {
        let mut rig = caps_rig_with("00FF00; rainbow; pulse 0000FF 1; FF0000 FFFF00");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(rig.colors(), ["00FF00", "FFAA00", "0000FF", "FF0000"]);
        assert_eq!(rig.state.fading(), [Center, Right, Extra]);
        assert_eq!(rig.state.bar_zone(), Some(Center));
        rig.wait(0.5);
        assert_eq!(rig.color(Right), mix("0000FF", "000014", 0.5));
        assert_eq!(rig.color(Extra), mix("FF0000", "FFFF00", 0.5));
    }

    #[test]
    fn a_caps_lock_rainbow_puts_each_zone_ahead_of_the_zone_to_its_left() {
        let mut rig = caps_rig_with("rainbow; rainbow; rainbow; rainbow");
        rig.kbdrgb("rainbow");
        rig.wait(0.25);
        let below = rig.colors();
        rig.state.set_lock(Lock::Caps, true, rig.now);
        rig.wait(0.25);
        assert_eq!(rig.colors(), below);
    }

    #[test]
    fn with_only_plain_caps_lock_colors_nothing_fades_and_the_bar_has_no_zone() {
        let mut rig = caps_rig_with("0000FF; 00FF00; 0000FF; 00FF00");
        rig.kbdrgb("rainbow");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(rig.colors(), ["0000FF", "00FF00", "0000FF", "00FF00"]);
        assert_eq!(rig.state.fading(), []);
        assert_eq!(rig.state.bar_zone(), None);
    }

    #[test]
    fn a_zone_without_a_caps_lock_setting_keeps_its_own_color_or_effect() {
        let mut rig = caps_rig_with("0000FF;; 00FF00");
        rig.kbdrgb("zones 8800FF FF0000,FFFF00 FF00AA,00FFAA");
        rig.kbdrgb("color -z extra -t 2 123456");
        let changed = rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(changed.zones, [Left, Right]);
        rig.wait(0.5);
        assert_eq!(rig.color(Left), "0000FF");
        assert_eq!(rig.color(Center), mix("FF0000", "FFFF00", 0.5));
        assert_eq!(rig.color(Right), "00FF00");
        assert_eq!(rig.state.fading(), [Center, Extra]);
        assert_eq!(rig.state.bar_zone(), Some(Center));
    }

    #[test]
    fn an_empty_caps_lock_setting_turns_the_indicator_off() {
        let mut rig = caps_rig_with("");
        rig.kbdrgb("zones 8800FF FF0000,FFFF00");
        let before = rig.colors();
        let changed = rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(changed, Changed::default());
        assert_eq!(rig.colors(), before);
        assert_eq!(rig.state.fading(), [Center]);
        assert_eq!(rig.state.bar_zone(), Some(Center));
    }

    #[test]
    fn a_caps_lock_effect_without_a_time_uses_the_default_time() {
        let mut rig = caps_rig_with("pulse FF0000");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        rig.wait(0.5);
        assert_eq!(rig.color(Left), "140000");
    }

    #[test]
    fn the_default_caps_lock_keeps_the_left_zone_red_most_of_the_time() {
        let mut rig = Rig::new();
        rig.state.set_lock(Lock::Caps, true, rig.now);
        let around = Duration::from_millis(200 * 7);
        let samples = 1000;
        let red = (0..samples)
            .filter(|&i| {
                rig.state.color_at(Left, rig.now + around * i / samples) == color("FF0000")
            })
            .count();
        assert!(red > 500, "red in {red} of 1000 samples");
        assert_eq!(rig.colors()[1..], ["FFFFFF"; 3]);
    }

    /// The left zone gets one new color per frame. At least two frames must be in the white part of
    /// the fade for the flash to be visible, regardless of when the frames start.
    #[test]
    fn the_default_caps_lock_flashes_white_for_at_least_2_frames_however_the_frames_line_up() {
        let mut rig = Rig::new();
        rig.state.set_lock(Lock::Caps, true, rig.now);
        let frame = Duration::from_millis(100);
        let frames_around = 14;
        for phase in 0..10 {
            let first = rig.now + Duration::from_millis(phase * 10);
            let white = (0..frames_around)
                .map(|k| rig.state.color_at(Left, first + frame * k))
                .filter(|shown| !shown.differs_visibly_from(Color::WHITE, 4))
                .count();
            assert!(white >= 2, "phase {phase}: {white} white frames");
        }
    }

    #[test]
    fn num_lock_has_its_own_indicator() {
        let mut rig = locks_rig("", "; 0000FF");
        let changed = rig.state.set_lock(Lock::Num, true, rig.now);
        assert_eq!(changed.zones, [Center]);
        assert_eq!(rig.colors(), ["FFFFFF", "0000FF", "FFFFFF", "FFFFFF"]);
        rig.state.set_lock(Lock::Num, false, rig.now);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn caps_lock_has_priority_in_the_zones_that_both_indicators_set() {
        let mut rig = locks_rig("FF0000; FF0000", "; 0000FF; 0000FF FF00FF 1");
        rig.state.set_lock(Lock::Num, true, rig.now);
        rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(rig.colors(), ["FF0000", "FF0000", "0000FF", "FFFFFF"]);
        assert_eq!(rig.state.fading(), [Right]);
        assert_eq!(rig.state.bar_zone(), Some(Right));
        rig.state.set_lock(Lock::Caps, false, rig.now);
        assert_eq!(rig.colors(), ["FFFFFF", "0000FF", "0000FF", "FFFFFF"]);
    }

    #[test]
    fn colors_set_while_caps_lock_is_on_wait_for_it_to_turn_off() {
        let mut rig = caps_rig();
        rig.state.set_lock(Lock::Caps, true, rig.now);
        rig.kbdrgb("color -z center 00FF00");
        rig.kbdrgb("color -z left 0000FF");
        assert_eq!(rig.color(Center), "FFFFFF");
        assert_eq!(rig.setting(Center), "00FF00");
        rig.wait(0.35);
        assert_eq!(rig.color(Left), mix("FF0000", "FFFFFF", 0.5));
        rig.state.set_lock(Lock::Caps, false, rig.now);
        assert_eq!(rig.colors(), ["0000FF", "00FF00", "FFFFFF", "FFFFFF"]);
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn turning_caps_lock_on_again_does_not_restart_its_fade() {
        let mut rig = caps_rig();
        rig.state.set_lock(Lock::Caps, true, rig.now);
        rig.wait(0.35);
        let changed = rig.state.set_lock(Lock::Caps, true, rig.now);
        assert_eq!(changed, Changed::default());
        assert_eq!(rig.color(Left), mix("FF0000", "FFFFFF", 0.5));
    }

    #[test]
    fn effects_carry_on_under_caps_lock_and_show_again_when_it_turns_off() {
        let mut rig = caps_rig();
        rig.kbdrgb("cycle -z left AA00AA 00FF00");
        rig.kbdrgb("cycle -z center AA00AA 00FF00");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        rig.wait(3.25);
        assert_eq!(rig.color(Center), "FFFFFF");
        rig.state.set_lock(Lock::Caps, false, rig.now);
        assert_eq!(rig.color(Left), mix("00FF00", "AA00AA", 0.25));
        assert_eq!(rig.color(Center), rig.color(Left));
    }

    #[test]
    fn a_timed_effect_still_ends_while_caps_lock_is_on() {
        let mut rig = caps_rig();
        rig.kbdrgb("pulse -z right -d 1 00FFAA");
        rig.state.set_lock(Lock::Caps, true, rig.now);
        let ended = rig.wait(3.0);
        assert_eq!(ended.zones, [Right]);
        assert_eq!(rig.color(Right), "FFFFFF");
        rig.state.set_lock(Lock::Caps, false, rig.now);
        assert_eq!(
            rig.state.scene()[Right],
            Setting::Color(color(&rig.color(Right)))
        );
        assert_eq!(rig.state.fading(), []);
    }

    // Undo and redo

    #[test]
    fn with_nothing_to_undo_the_whole_keyboard_turns_white() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        rig.state.undo(rig.now);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn undo_goes_back_one_command_at_a_time() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        rig.kbdrgb("zones 00FF00 0000FF FFFF00 FF00AA");
        rig.kbdrgb("color -z center 0000AA");
        assert_eq!(
            rig.state.undo(rig.now),
            Changed {
                zones: Zone::ALL.to_vec(),
                scene: true
            }
        );
        assert_eq!(rig.colors(), ["00FF00", "0000FF", "FFFF00", "FF00AA"]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FF0000"; 4]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn undo_ends_an_effect_and_brings_back_the_one_before_it_in_step() {
        let mut rig = Rig::new();
        rig.kbdrgb("rainbow -z right");
        rig.kbdrgb("cycle -z right 112233 445566");
        rig.wait(7.3);
        rig.state.undo(rig.now);
        assert_eq!(rig.setting(Right), "rainbow 0.6");
        let mut fresh = Rig::new();
        fresh.kbdrgb("rainbow -z right");
        fresh.wait(7.3);
        assert_eq!(rig.color(Right), fresh.color(Right));
        rig.state.undo(rig.now);
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn undo_during_a_transition_keeps_the_color_the_transition_was_going_to() {
        let mut rig = Rig::new();
        rig.kbdrgb("color -z center -t 2 AA00AA");
        rig.kbdrgb("cycle -z extra 112233 445566");
        rig.wait(0.3);
        rig.state.undo(rig.now);
        assert_eq!(rig.color(Center), "AA00AA");
        assert_eq!(rig.color(Extra), "FFFFFF");
        assert_eq!(rig.state.fading(), []);
    }

    #[test]
    fn undo_never_brings_back_a_timed_effect() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 00FF00");
        rig.kbdrgb("pulse -z left -d 5 00FFAA");
        rig.kbdrgb("color -z center 0000AA");
        rig.kbdrgb("pulse -z left -d 100 FF0000");
        rig.kbdrgb("color -z center 0000BB");
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["00FF00", "0000AA", "00FF00", "00FF00"]);
        assert_eq!(rig.state.fading(), []);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["00FF00"; 4]);
    }

    #[test]
    fn once_a_timed_effect_has_ended_undo_keeps_its_last_color() {
        let mut rig = Rig::new();
        rig.kbdrgb("pulse -z left -d 100 FF0000");
        rig.wait(101.0);
        let last = rig.color(Left);
        rig.kbdrgb("color -z center 0000BB");
        rig.kbdrgb("color -z center 0000CC");
        rig.state.undo(rig.now);
        assert_eq!(rig.color(Left), last);
        assert_eq!(rig.color(Center), "0000BB");
    }

    #[test]
    fn redo_goes_forward_to_what_undo_left() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 111111");
        rig.kbdrgb("cycle -z left 112233 445566");
        rig.kbdrgb("color -z right 222222");
        rig.state.undo(rig.now);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["111111"; 4]);
        rig.wait(7.5);
        assert!(rig.state.redo(rig.now).is_some());
        assert_eq!(rig.setting(Left), "112233 445566 1");
        assert_eq!(rig.color(Left), mix("445566", "112233", 0.5));
        assert_eq!(rig.color(Right), "111111");
        rig.state.redo(rig.now);
        assert_eq!(rig.color(Right), "222222");
        assert_eq!(rig.state.redo(rig.now), None);
        assert_eq!(rig.color(Right), "222222");
    }

    #[test]
    fn a_new_change_ends_redo() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        rig.state.undo(rig.now);
        rig.kbdrgb("color 333333");
        assert_eq!(rig.state.redo(rig.now), None);
        assert_eq!(rig.colors(), ["333333"; 4]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn actions_that_do_not_start_a_new_step_are_undone_with_the_step_before_them() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        let now = rig.now;
        let green = crate::text::read("00FF00", Left.into()).unwrap();
        let blue = crate::text::read("0000FF", Center.into()).unwrap();
        rig.state.run(&[green], true, now);
        rig.state.run(&[blue], false, now);
        assert_eq!(rig.colors(), ["00FF00", "0000FF", "FF0000", "FF0000"]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FF0000"; 4]);
    }

    #[test]
    fn setting_the_same_scene_twice_is_one_undo_step() {
        let mut rig = Rig::new();
        rig.kbdrgb("color 444444");
        rig.kbdrgb("color FF0000");
        rig.kbdrgb("color FF0000");
        rig.kbdrgb("color 00FF00");
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FF0000"; 4]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["444444"; 4]);
    }

    #[test]
    fn undo_goes_back_through_as_many_changes_as_the_undo_depth() {
        let config = Config {
            undo_depth: NonZeroUsize::new(5).unwrap(),
            ..Config::default()
        };
        let mut rig = Rig::with(&config);
        for i in 0..15 {
            rig.kbdrgb(&format!("color {i:06X}"));
        }
        for _ in 0..5 {
            rig.state.undo(rig.now);
        }
        assert_eq!(rig.colors(), ["000009"; 4]);
        rig.state.undo(rig.now);
        assert_eq!(rig.colors(), ["FFFFFF"; 4]);
    }

    #[test]
    fn the_history_says_how_much_there_is_to_undo_and_redo() {
        let mut rig = Rig::new();
        rig.kbdrgb("color FF0000");
        rig.kbdrgb("color 00FF00");
        rig.state.undo(rig.now);
        assert_eq!(rig.state.history().to_string(), "1 to undo, 1 to redo");
    }
}
