//! Interprets the keys pressed while the mod key is held. The default mod key is Menu.
//!
//! - Most keys select the zone closest to them, and Space selects the whole keyboard. Pressing the
//!   same key again opens the color dialog.
//! - A digit sets the selected zone to a color from the palette. If no zone is selected, it sets
//!   the whole keyboard.
//! - Pressing two or more digits while the zone key is held starts a cycle of those colors.
//! - Equals makes the effect in the selected zone faster, and Minus makes it slower. If no zone is
//!   selected, they change every effect.
//! - Backspace undoes the last change, and Shift+Backspace redoes it.

use std::collections::HashSet;

use evdev::KeyCode;

use super::lights::Command;
use crate::action::{Action, Change, FadeTime};
use crate::color::Color;
use crate::ease::Ease;
use crate::setting::{Cycle, Pattern, SpeedChange, Step};
use crate::zone::{Target, Zone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Press {
    Down,
    Up,
    /// The kernel sends this repeatedly while a key is held.
    Repeat,
}

impl Press {
    pub(crate) fn from_value(value: i32) -> Self {
        match value {
            0 => Press::Up,
            1 => Press::Down,
            _ => Press::Repeat,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Instruction {
    Forward,
    Tap(KeyCode),
    Lights(Command),
    OpenDialog(Target),
}

/// The zone selected while the mod key is held.
#[derive(Debug)]
struct Selection {
    target: Target,
    /// The key that selected the zone. Space selects the whole keyboard.
    key: KeyCode,
    /// This is true while `key` is held. Digits pressed during this time add colors to a cycle.
    held: bool,
    /// The colors picked while `key` was held.
    picks: Vec<Color>,
    /// If this is true, pressing `key` again opens the dialog. Picking a cycle sets it to false.
    reopen: bool,
}

/// Handles key presses while the mod key is held.
#[derive(Debug, Default)]
struct Hold {
    /// This is true if another key was pressed during the hold. If it's false when the mod key is
    /// released, the daemon sends a normal press of the mod key.
    used: bool,
    /// This is true once a change has started an undo step. All changes during one hold of the mod
    /// key are in the same undo step.
    stepped: bool,
    selection: Option<Selection>,
}

/// Converts key events into instructions. [`Interpreter::interpret`] returns the instructions, and
/// the main loop runs them.
#[derive(Debug)]
pub(crate) struct Interpreter {
    /// The configured modifier key.
    mod_key: KeyCode,
    palette: [Color; 10],
    /// This is `None` while the mod key isn't held.
    hold: Option<Hold>,
    /// Keys whose press wasn't forwarded. Their repeat and release events aren't forwarded either.
    swallowed: HashSet<KeyCode>,
    /// The Shift keys that are pressed. Shift changes Backspace from undo to redo.
    shifts: HashSet<KeyCode>,
}

impl Interpreter {
    pub(crate) fn new(mod_key: KeyCode, palette: [Color; 10]) -> Self {
        Interpreter {
            mod_key,
            palette,
            hold: None,
            swallowed: HashSet::new(),
            shifts: HashSet::new(),
        }
    }

    /// Clears the state of every key. This is needed when the keyboard is released, because later
    /// key events don't reach the interpreter.
    pub(crate) fn reset(&mut self) {
        self.hold = None;
        self.swallowed.clear();
        self.shifts.clear();
    }

    pub(crate) fn interpret(&mut self, key: KeyCode, press: Press) -> Vec<Instruction> {
        // Track the Shift keys even if they aren't forwarded.
        if matches!(key, KeyCode::KEY_LEFTSHIFT | KeyCode::KEY_RIGHTSHIFT) {
            if press == Press::Up {
                self.shifts.remove(&key);
            } else {
                self.shifts.insert(key);
            }
        }

        if key == self.mod_key {
            return self.mod_key(press);
        }
        if self.swallowed.contains(&key) {
            return self.swallowed_key(key, press);
        }
        match &mut self.hold {
            Some(hold) if press == Press::Down => {
                self.swallowed.insert(key);
                hold.key_down(key, !self.shifts.is_empty(), &self.palette)
            }
            _ => vec![Instruction::Forward],
        }
    }

    fn mod_key(&mut self, press: Press) -> Vec<Instruction> {
        match press {
            Press::Down => {
                self.hold = Some(Hold::default());
                vec![]
            }
            Press::Up => match self.hold.take() {
                // No other key was pressed, so send a normal press of the mod key.
                Some(hold) if !hold.used => vec![Instruction::Tap(self.mod_key)],
                // If the mod key is released before the zone key, the picked colors still become a
                // cycle.
                Some(mut hold) => hold.finish_cycle(),
                None => vec![],
            },
            Press::Repeat => vec![],
        }
    }

    fn swallowed_key(&mut self, key: KeyCode, press: Press) -> Vec<Instruction> {
        if press != Press::Up {
            return vec![];
        }
        self.swallowed.remove(&key);
        // Releasing the zone key turns the picked colors into a cycle.
        match &mut self.hold {
            Some(Hold {
                selection: Some(selection),
                ..
            }) if selection.held && selection.key == key => {
                selection.held = false;
                selection.finish_cycle().into_iter().collect()
            }
            _ => vec![],
        }
    }
}

impl Hold {
    fn key_down(&mut self, key: KeyCode, shifted: bool, palette: &[Color; 10]) -> Vec<Instruction> {
        self.used = true;
        if key == KeyCode::KEY_BACKSPACE {
            self.selection = None;
            self.stepped = false;
            let command = if shifted {
                Command::Redo
            } else {
                Command::Undo
            };
            return vec![Instruction::Lights(command)];
        }
        if let Some(digit) = digit(key) {
            return vec![self.pick(palette[digit])];
        }
        if let Some(speed) = speed_change(key) {
            // If the zone key is still held, start its cycle first so that the speed change applies
            // to it.
            let mut instructions = self.finish_cycle();
            instructions.push(self.change_speed(speed));
            return instructions;
        }
        if let Some(selection) = self
            .selection
            .take_if(|selection| selection.reopen && selection.key == key)
        {
            return vec![Instruction::OpenDialog(selection.target)];
        }
        if let Some(target) = zone_of(key) {
            // If the previous zone key is still held, finish its cycle before the selection is
            // replaced.
            let finished = self.finish_cycle();
            log::debug!("selected {target}");
            self.selection = Some(Selection {
                target,
                key,
                held: true,
                picks: vec![],
                reopen: true,
            });
            return finished;
        }
        log::debug!("unmapped key: {key:?}");
        vec![]
    }

    /// The instruction that sets `color` after a digit is pressed.
    fn pick(&mut self, color: Color) -> Instruction {
        let target = self.target();
        if let Some(selection) = self.selection.as_mut().filter(|selection| selection.held) {
            selection.picks.push(color);
        }
        let change = Change::Color {
            color,
            fade: FadeTime::default(),
            curve: Ease::LINEAR,
        };
        Instruction::Lights(Command::Run {
            actions: vec![Action { target, change }],
            new_step: self.start_step(),
        })
    }

    fn change_speed(&mut self, speed: SpeedChange) -> Instruction {
        Instruction::Lights(Command::ChangeSpeed {
            target: self.target(),
            speed,
            new_step: self.start_step(),
        })
    }

    /// The selected zone, or the whole keyboard if no zone is selected.
    fn target(&self) -> Target {
        self.selection
            .as_ref()
            .map_or(Target::All, |selection| selection.target)
    }

    /// Sets `stepped`. Returns true if the next change has to start an undo step.
    fn start_step(&mut self) -> bool {
        !std::mem::replace(&mut self.stepped, true)
    }

    fn finish_cycle(&mut self) -> Vec<Instruction> {
        self.selection
            .as_mut()
            .and_then(Selection::finish_cycle)
            .into_iter()
            .collect()
    }
}

impl Selection {
    /// Turns the colors picked while the zone key was held into a cycle with the default period.
    /// Returns `None` if fewer than two colors were picked.
    fn finish_cycle(&mut self) -> Option<Instruction> {
        let picks = std::mem::take(&mut self.picks);
        let steps = picks
            .into_iter()
            .take(Cycle::MAX_STEPS)
            .map(|color| Step {
                color,
                curve: Ease::LINEAR,
            })
            .collect();
        let pattern = Pattern::Cycle(Cycle::new(steps).ok()?);
        // Pressing the zone key again starts a new selection instead of opening the dialog.
        self.reopen = false;
        let change = Change::Effect {
            pattern,
            period: None,
            time_limit: None,
        };
        let actions = vec![Action {
            target: self.target,
            change,
        }];
        Some(Instruction::Lights(Command::Run {
            actions,
            new_step: false, // The first digit already started the undo step.
        }))
    }
}

fn digit(key: KeyCode) -> Option<usize> {
    let digit = match key {
        KeyCode::KEY_0 => 0,
        KeyCode::KEY_1 => 1,
        KeyCode::KEY_2 => 2,
        KeyCode::KEY_3 => 3,
        KeyCode::KEY_4 => 4,
        KeyCode::KEY_5 => 5,
        KeyCode::KEY_6 => 6,
        KeyCode::KEY_7 => 7,
        KeyCode::KEY_8 => 8,
        KeyCode::KEY_9 => 9,
        _ => return None,
    };
    Some(digit)
}

fn speed_change(key: KeyCode) -> Option<SpeedChange> {
    match key {
        KeyCode::KEY_EQUAL => Some(SpeedChange::Faster),
        KeyCode::KEY_MINUS => Some(SpeedChange::Slower),
        _ => None,
    }
}

/// The zone that `key` selects, or the whole keyboard for Space. The zones can be approximate,
/// because neighboring zones blend together.
fn zone_of(key: KeyCode) -> Option<Target> {
    use KeyCode as K;
    let zone = match key {
        K::KEY_SPACE => return Some(Target::All),
        K::KEY_ESC
        | K::KEY_F1
        | K::KEY_F2
        | K::KEY_F3
        | K::KEY_F4
        | K::KEY_GRAVE
        | K::KEY_TAB
        | K::KEY_Q
        | K::KEY_W
        | K::KEY_E
        | K::KEY_R
        | K::KEY_CAPSLOCK
        | K::KEY_A
        | K::KEY_S
        | K::KEY_D
        | K::KEY_F
        | K::KEY_LEFTSHIFT
        | K::KEY_Z
        | K::KEY_X
        | K::KEY_C
        | K::KEY_V
        | K::KEY_B
        | K::KEY_LEFTCTRL
        | K::KEY_LEFTMETA
        | K::KEY_LEFTALT
        | K::KEY_102ND => Zone::Left,
        K::KEY_F5
        | K::KEY_F6
        | K::KEY_F7
        | K::KEY_F8
        | K::KEY_F9
        | K::KEY_T
        | K::KEY_Y
        | K::KEY_U
        | K::KEY_I
        | K::KEY_G
        | K::KEY_H
        | K::KEY_J
        | K::KEY_K
        | K::KEY_N
        | K::KEY_M
        | K::KEY_COMMA => Zone::Center,
        K::KEY_F10
        | K::KEY_F11
        | K::KEY_F12
        | K::KEY_SYSRQ
        | K::KEY_PRINT
        | K::KEY_SCROLLLOCK
        | K::KEY_INSERT
        | K::KEY_DELETE
        | K::KEY_O
        | K::KEY_P
        | K::KEY_LEFTBRACE
        | K::KEY_RIGHTBRACE
        | K::KEY_BACKSLASH
        | K::KEY_L
        | K::KEY_SEMICOLON
        | K::KEY_APOSTROPHE
        | K::KEY_ENTER
        | K::KEY_DOT
        | K::KEY_SLASH
        | K::KEY_RIGHTSHIFT
        | K::KEY_RIGHTALT
        | K::KEY_COMPOSE
        | K::KEY_RIGHTCTRL
        | K::KEY_UP
        | K::KEY_DOWN
        | K::KEY_LEFT
        | K::KEY_RIGHT => Zone::Right,
        K::KEY_HOME
        | K::KEY_END
        | K::KEY_PAGEUP
        | K::KEY_PAGEDOWN
        | K::KEY_NUMLOCK
        | K::KEY_KPSLASH
        | K::KEY_KPASTERISK
        | K::KEY_KPMINUS
        | K::KEY_KPPLUS
        | K::KEY_KPENTER
        | K::KEY_KPDOT
        | K::KEY_KP0
        | K::KEY_KP1
        | K::KEY_KP2
        | K::KEY_KP3
        | K::KEY_KP4
        | K::KEY_KP5
        | K::KEY_KP6
        | K::KEY_KP7
        | K::KEY_KP8
        | K::KEY_KP9 => Zone::Extra,
        _ => return None,
    };
    Some(Target::Zone(zone))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::config::Config;

    struct Keys {
        interpreter: Interpreter,
    }

    impl Keys {
        fn new() -> Self {
            let config = Config::default();
            Keys {
                interpreter: Interpreter::new(config.mod_key.0, config.palette.colors),
            }
        }

        /// Sends key events to the interpreter, and returns every instruction as text. `events` has
        /// this syntax:
        ///
        /// - `Q+` presses Q.
        /// - `Q-` releases Q.
        /// - `Q` presses and releases Q.
        /// - `Q*` repeats Q.
        /// - `M` is the Menu key.
        fn press(&mut self, events: &str) -> Vec<String> {
            let mut instructions = Vec::new();
            for event in events.split_whitespace() {
                let (name, presses): (&str, &[Press]) = match event.split_at(event.len() - 1) {
                    (name, "+") => (name, &[Press::Down]),
                    (name, "-") => (name, &[Press::Up]),
                    (name, "*") => (name, &[Press::Repeat]),
                    _ => (event, &[Press::Down, Press::Up]),
                };
                let name = if name == "M" { "COMPOSE" } else { name };
                let key: KeyCode = format!("KEY_{name}").parse().unwrap();
                for &press in presses {
                    instructions
                        .extend(self.interpreter.interpret(key, press).iter().map(describe));
                }
            }
            instructions
        }
    }

    fn describe(instruction: &Instruction) -> String {
        match instruction {
            Instruction::Forward => "forward".to_owned(),
            Instruction::Tap(key) => format!("tap {key:?}"),
            Instruction::OpenDialog(target) => format!("dialog {target}"),
            Instruction::Lights(Command::ChangeSpeed {
                target,
                speed,
                new_step,
            }) => {
                let step = if *new_step { "new step: " } else { "" };
                format!("{step}{speed:?} {target}")
            }
            Instruction::Lights(Command::Undo) => "undo".to_owned(),
            Instruction::Lights(Command::Redo) => "redo".to_owned(),
            Instruction::Lights(Command::Lock(lock, on)) => format!("{lock} {on}"),
            Instruction::Lights(Command::Run { actions, new_step }) => {
                let actions: Vec<String> = actions.iter().map(Action::to_string).collect();
                format!(
                    "{}{}",
                    if *new_step { "new step: " } else { "" },
                    actions.join("; ")
                )
            }
        }
    }

    // Keys that aren't part of a combo

    #[test]
    fn typing_is_passed_on() {
        assert_eq!(Keys::new().press("A+ A* A- 2 BACKSPACE"), ["forward"; 7]);
    }

    #[test]
    fn a_tap_of_menu_on_its_own_is_the_real_menu_key() {
        assert_eq!(Keys::new().press("M+ M* M-"), ["tap KEY_COMPOSE"]);
    }

    #[test]
    fn nothing_is_passed_on_while_menu_is_held() {
        assert_eq!(Keys::new().press("M+ F13+ F13* F13- M-"), [] as [&str; 0]);
    }

    #[test]
    fn a_key_that_is_released_after_menu_is_still_not_passed_on() {
        let mut keys = Keys::new();
        assert_eq!(keys.press("M+ W+ M- W* W-"), [] as [&str; 0]);
        assert_eq!(keys.press("W"), ["forward", "forward"]);
    }

    #[test]
    fn a_key_that_was_down_before_menu_is_released_as_usual() {
        let instructions = Keys::new().press("X+ M+ X- M-");
        assert_eq!(instructions, ["forward", "forward", "tap KEY_COMPOSE"]);
    }

    #[test]
    fn a_reset_forgets_every_key_that_is_down() {
        let mut keys = Keys::new();
        keys.press("LEFTSHIFT+ M+ Q+ 1 3");
        keys.interpreter.reset();
        assert_eq!(keys.press("Q"), ["forward", "forward"]);
        assert_eq!(keys.press("M+ BACKSPACE"), ["undo"], "Shift is up");
    }

    // Colors

    #[test]
    fn a_digit_with_no_zone_selected_colors_the_whole_keyboard() {
        assert_eq!(Keys::new().press("M+ 3"), ["new step: color -z all FFFF00"]);
    }

    #[test]
    fn a_zone_key_selects_its_zone_for_the_digits_that_follow() {
        let mut keys = Keys::new();
        assert_eq!(keys.press("M+ Q 3"), ["new step: color -z left FFFF00"]);
        assert_eq!(
            keys.press("7 9"),
            ["color -z left 0000FF", "color -z left FF00AA"]
        );
        assert_eq!(keys.press("K 1"), ["color -z center FF0000"]);
        assert_eq!(keys.press("ENTER 0"), ["color -z right FFFFFF"]);
        assert_eq!(keys.press("SPACE 8"), ["color -z all 8800FF"]);
    }

    #[test]
    fn a_numpad_digit_selects_the_numpad_and_a_top_row_digit_colors_it() {
        assert_eq!(
            Keys::new().press("M+ KP6 6"),
            ["new step: color -z extra 0088FF"]
        );
    }

    #[test]
    fn letting_go_of_menu_clears_the_selection() {
        let instructions = Keys::new().press("M+ Q 3 M- M+ 5");
        assert_eq!(
            instructions,
            [
                "new step: color -z left FFFF00",
                "new step: color -z all 00FFAA"
            ]
        );
    }

    #[test]
    fn everything_in_one_hold_of_menu_is_one_undo_step() {
        let instructions = Keys::new().press("M+ 2 Q 4 K 7 M-");
        assert_eq!(
            instructions,
            [
                "new step: color -z all FF6600",
                "color -z left 00FF00",
                "color -z center 0000FF"
            ]
        );
    }

    #[test]
    fn a_key_with_no_zone_does_nothing() {
        assert_eq!(
            Keys::new().press("M+ Q F13 3"),
            ["new step: color -z left FFFF00"]
        );
    }

    // The dialog

    #[test]
    fn the_same_zone_key_twice_opens_the_dialog_for_that_zone() {
        let mut keys = Keys::new();
        assert_eq!(keys.press("M+ KP6 KP6"), ["dialog extra"]);
        assert_eq!(keys.press("ENTER ENTER"), ["dialog right"]);
        assert_eq!(
            keys.press("Q 4 Q"),
            ["new step: color -z left 00FF00", "dialog left"]
        );
    }

    #[test]
    fn space_twice_opens_the_dialog_for_the_whole_keyboard() {
        assert_eq!(Keys::new().press("M+ SPACE SPACE"), ["dialog all"]);
    }

    #[test]
    fn opening_the_dialog_clears_the_selection() {
        let instructions = Keys::new().press("M+ Q Q 1");
        assert_eq!(
            instructions,
            ["dialog left", "new step: color -z all FF0000"]
        );
    }

    // Undo and redo

    #[test]
    fn backspace_undoes_and_shift_backspace_redoes() {
        let mut keys = Keys::new();
        assert_eq!(keys.press("M+ BACKSPACE"), ["undo"]);
        assert_eq!(keys.press("LEFTSHIFT+ BACKSPACE LEFTSHIFT-"), ["redo"]);
        assert_eq!(keys.press("BACKSPACE"), ["undo"]);
    }

    #[test]
    fn shift_held_before_menu_works_too_and_still_reaches_the_desktop() {
        let instructions = Keys::new().press("RIGHTSHIFT+ M+ BACKSPACE M- RIGHTSHIFT-");
        assert_eq!(instructions, ["forward", "redo", "forward"]);
    }

    #[test]
    fn undo_clears_the_selection_and_ends_the_undo_step() {
        let instructions = Keys::new().press("M+ Q 9 BACKSPACE 3");
        assert_eq!(
            instructions,
            [
                "new step: color -z left FF00AA",
                "undo",
                "new step: color -z all FFFF00"
            ]
        );
    }

    // Cycles

    #[test]
    fn digits_pressed_while_the_zone_key_is_held_become_a_cycle_when_it_is_let_go() {
        let mut keys = Keys::new();
        let instructions = keys.press("M+ Q+ 1 3");
        assert_eq!(
            instructions,
            ["new step: color -z left FF0000", "color -z left FFFF00"]
        );
        let instructions = keys.press("7 Q-");
        assert_eq!(
            instructions,
            ["color -z left 0000FF", "cycle -z left FF0000 FFFF00 0000FF"]
        );
    }

    #[test]
    fn after_a_cycle_the_zone_key_starts_over_and_does_not_open_the_dialog() {
        let mut keys = Keys::new();
        keys.press("M+ Q+ 1 3 Q-");
        let instructions = keys.press("Q+ 4 5 Q-");
        assert_eq!(
            instructions,
            [
                "color -z left 00FF00",
                "color -z left 00FFAA",
                "cycle -z left 00FF00 00FFAA"
            ]
        );
    }

    #[test]
    fn digits_pressed_after_the_zone_key_is_let_go_only_set_colors() {
        let instructions = Keys::new().press("M+ Q 1 3 Q");
        assert_eq!(
            instructions,
            [
                "new step: color -z left FF0000",
                "color -z left FFFF00",
                "dialog left"
            ]
        );
    }

    #[test]
    fn one_digit_while_the_zone_key_is_held_only_sets_the_color() {
        let instructions = Keys::new().press("M+ Q+ 6 Q- Q");
        assert_eq!(
            instructions,
            ["new step: color -z left 0088FF", "dialog left"]
        );
    }

    #[test]
    fn holding_space_cycles_the_whole_keyboard() {
        let instructions = Keys::new().press("M+ SPACE+ 2 8 SPACE-");
        assert_eq!(instructions.last().unwrap(), "cycle -z all FF6600 8800FF");
    }

    #[test]
    fn another_zone_key_finishes_the_cycle_of_the_one_that_is_held() {
        let instructions = Keys::new().press("M+ K+ 1 2 L+ K-");
        assert_eq!(
            instructions.last().unwrap(),
            "cycle -z center FF0000 FF6600"
        );
        assert_eq!(instructions.len(), 3);
    }

    #[test]
    fn equals_and_minus_change_the_speed_of_the_selected_zone() {
        let instructions = Keys::new().press("M+ Q+ 1 3 Q- EQUAL EQUAL MINUS");
        assert_eq!(
            instructions[2..],
            [
                "cycle -z left FF0000 FFFF00",
                "Faster left",
                "Faster left",
                "Slower left"
            ]
        );
    }

    #[test]
    fn a_speed_change_with_no_zone_selected_applies_to_the_whole_keyboard() {
        let instructions = Keys::new().press("M+ MINUS 3 M- M+ EQUAL");
        assert_eq!(
            instructions,
            [
                "new step: Slower all",
                "color -z all FFFF00",
                "new step: Faster all"
            ]
        );
    }

    #[test]
    fn a_speed_change_while_the_zone_key_is_held_starts_the_cycle_first() {
        let instructions = Keys::new().press("M+ Q+ 1 3 EQUAL Q-");
        assert_eq!(
            instructions[2..],
            ["cycle -z left FF0000 FFFF00", "Faster left"]
        );
    }

    #[test]
    fn holding_equals_changes_the_speed_once() {
        let instructions = Keys::new().press("M+ EQUAL+ EQUAL* EQUAL* EQUAL-");
        assert_eq!(instructions, ["new step: Faster all"]);
    }

    #[test]
    fn backspace_while_the_zone_key_is_held_drops_the_picked_colors() {
        let instructions = Keys::new().press("M+ E+ 1 2 BACKSPACE E-");
        assert_eq!(
            instructions,
            [
                "new step: color -z left FF0000",
                "color -z left FF6600",
                "undo"
            ]
        );
    }

    #[test]
    fn a_cycle_has_at_most_16_colors() {
        let mut keys = Keys::new();
        keys.press("M+ E+");
        for digit in (0..10).chain(0..8) {
            keys.press(&format!("{digit}"));
        }
        let instructions = keys.press("E-");
        let cycle = instructions.last().unwrap();
        assert_eq!(
            cycle.split(' ').filter(|word| word.len() == 6).count(),
            16,
            "{cycle}"
        );
        assert!(cycle.starts_with("cycle -z left FFFFFF FF0000"), "{cycle}");
    }

    #[test]
    fn letting_go_of_menu_before_the_zone_key_still_starts_the_cycle() {
        let instructions = Keys::new().press("M+ Z+ 1 3 M- Z-");
        assert_eq!(instructions.last().unwrap(), "cycle -z left FF0000 FFFF00");
        assert_eq!(instructions.len(), 3);
    }

    // The key table

    #[test]
    fn keys_are_in_the_zone_they_sit_in_on_the_keyboard() {
        for (key, zone) in [
            (KeyCode::KEY_ESC, Zone::Left),
            (KeyCode::KEY_B, Zone::Left),
            (KeyCode::KEY_T, Zone::Center),
            (KeyCode::KEY_COMMA, Zone::Center),
            (KeyCode::KEY_O, Zone::Right),
            (KeyCode::KEY_RIGHT, Zone::Right),
            (KeyCode::KEY_SCROLLLOCK, Zone::Right),
            (KeyCode::KEY_HOME, Zone::Extra),
            (KeyCode::KEY_KP0, Zone::Extra),
        ] {
            assert_eq!(zone_of(key), Some(Target::Zone(zone)), "{key:?}");
        }
        assert_eq!(zone_of(KeyCode::KEY_SPACE), Some(Target::All));
        assert_eq!(zone_of(KeyCode::KEY_1), None);
        assert_eq!(zone_of(KeyCode::KEY_BACKSPACE), None);
    }

    #[test]
    fn another_key_can_be_the_one_to_hold() {
        let config = Config::default();
        let mut interpreter = Interpreter::new(KeyCode::KEY_RIGHTMETA, config.palette.colors);
        assert_eq!(
            interpreter.interpret(KeyCode::KEY_RIGHTMETA, Press::Down),
            []
        );
        let instructions = interpreter.interpret(KeyCode::KEY_3, Press::Down);
        assert_eq!(
            instructions.iter().map(describe).collect::<Vec<_>>(),
            ["new step: color -z all FFFF00"]
        );
        // Menu isn't the mod key in this test, so pressing it while the mod key is held selects a
        // zone.
        assert_eq!(interpreter.interpret(KeyCode::KEY_COMPOSE, Press::Down), []);
        let instructions = interpreter.interpret(KeyCode::KEY_1, Press::Down);
        assert_eq!(
            instructions.iter().map(describe).collect::<Vec<_>>(),
            ["color -z right FF0000"]
        );
    }
}
