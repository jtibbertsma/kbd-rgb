//! The daemon's settings, which are read from a TOML file.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use std::{fmt, fs, io};

use evdev::{KeyCode, LedCode};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

use crate::action::{Change, Kind};
use crate::color::Color;
use crate::seconds::format_decimal;
use crate::setting::{Effect, Pattern, Period, Setting};
use crate::text::{self, TextError};
use crate::zone::{PerZone, Target, Zone};
use crate::{leds, request};

pub(crate) const DEFAULT_PATH: &str = "/etc/kbd-rgb/config.toml";

/// All of the daemon's settings. Each group of settings is a table in the settings file.
/// `config.toml` in the repository documents every setting.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Config {
    pub(crate) mod_key: ModKey,
    pub(crate) device: String,
    pub(crate) undo_depth: NonZeroUsize,
    #[serde(deserialize_with = "positive_seconds")]
    pub(crate) frame: Duration,
    pub(crate) visible_step: NonZeroU32,
    pub(crate) palette: Palette,
    pub(crate) locks: Locks,
    /// Always `None`. Earlier versions had a `[caps]` table. If a settings file still has one, this
    /// field fails to deserialize with an error that says where its settings went.
    #[serde(rename = "caps")]
    pub(crate) _caps: Option<MovedToLocks>,
    pub(crate) cycle: CycleSettings,
    pub(crate) rainbow: RainbowSettings,
    pub(crate) pulse: PulseSettings,
    pub(crate) system: System,
}

/// The colors for Menu+0 to Menu+9.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Palette {
    #[serde(deserialize_with = "ten_colors")]
    pub(crate) colors: [Color; 10],
    #[serde(deserialize_with = "ten_names")]
    pub(crate) names: [String; 10],
}

/// The indicators of the lock keys. The order of [`Lock::ALL`] is their priority.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Locks {
    pub(crate) caps: Indicator,
    pub(crate) num: Indicator,
    pub(crate) scroll: Indicator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lock {
    Caps,
    Num,
    Scroll,
}

impl Lock {
    /// Every lock, from the highest priority to the lowest. In a zone that several indicators set,
    /// the indicator of the first lock that is on is shown.
    pub(crate) const ALL: [Lock; 3] = [Lock::Caps, Lock::Num, Lock::Scroll];

    /// The LED that the desktop sets on the virtual keyboard when the lock turns on or off.
    pub(crate) const fn led(self) -> LedCode {
        match self {
            Lock::Caps => LedCode::LED_CAPSL,
            Lock::Num => LedCode::LED_NUML,
            Lock::Scroll => LedCode::LED_SCROLLL,
        }
    }

    /// The lock's position in [`Lock::ALL`].
    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

impl Locks {
    pub(crate) fn indicator(&self, lock: Lock) -> &Indicator {
        match lock {
            Lock::Caps => &self.caps,
            Lock::Num => &self.num,
            Lock::Scroll => &self.scroll,
        }
    }
}

impl fmt::Display for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Lock::Caps => "caps lock",
            Lock::Num => "num lock",
            Lock::Scroll => "scroll lock",
        })
    }
}

/// The color or effect of each zone while a lock is on. In the settings file, it's one string that
/// has a part for each zone, separated by semicolons. Each part is in the color dialog's syntax. A
/// zone whose part is empty or left out keeps its own color or effect, so an empty string turns the
/// indicator off.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Indicator(PerZone<Option<IndicatorSetting>>);

/// A zone's color or effect while a lock is on. If `period` is `None`, the effect uses the default
/// time from the settings file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IndicatorSetting {
    Color(Color),
    Effect {
        pattern: Pattern,
        period: Option<Period>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum IndicatorError {
    #[error(
        "A lock indicator has at most 4 parts, separated by semicolons, for left, center, right \
         and the numpad."
    )]
    TooManyZones,
    #[error("{zone} zone: {problem}")]
    Zone { zone: Zone, problem: TextError },
    /// A fade needs a previous color, and an indicator replaces the zone's color instead of fading
    /// from it.
    #[error(
        "{0} zone: A lock indicator's color is set at once, so it can't have a time or a curve."
    )]
    ColorFades(Zone),
}

/// A `caps` key at the top level of the settings file, which is always rejected.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MovedToLocks;

impl<'de> Deserialize<'de> for MovedToLocks {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom(
            "The caps lock indicator is set in the [locks] table now, with one string such as \
             caps = \"FF0000 FFFFFF 0.5; FFFFFF\".",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct CycleSettings {
    pub(crate) delay: Period,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct RainbowSettings {
    #[serde(deserialize_with = "at_least_two_colors")]
    pub(crate) colors: Vec<Color>,
    pub(crate) delay: Period,
    #[serde(deserialize_with = "not_negative")]
    pub(crate) lag: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct PulseSettings {
    pub(crate) delay: Period,
    #[serde(deserialize_with = "from_zero_to_one")]
    pub(crate) dim: f64,
}

/// Devices, files, and limits, which rarely need changing.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct System {
    pub(crate) virtual_name: String,
    pub(crate) led: PathBuf,
    pub(crate) caps_glob: String,
    pub(crate) num_glob: String,
    pub(crate) scroll_glob: String,
    pub(crate) state_file: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) max_request: NonZeroUsize,
    #[serde(deserialize_with = "positive_seconds")]
    pub(crate) request_timeout: Duration,
    pub(crate) problem_file: PathBuf,
    pub(crate) report_after: NonZeroU32,
    #[serde(deserialize_with = "positive_seconds")]
    pub(crate) stable_after: Duration,
}

/// The default times of the three effects, and the appearance of the rainbow and the pulse.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Effects {
    pub(crate) cycle: CycleSettings,
    pub(crate) rainbow: RainbowSettings,
    pub(crate) pulse: PulseSettings,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("can't read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("{}: {source}", path.display())]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("{}: device can't be the daemon's own virtual keyboard.", path.display())]
    OwnVirtualKeyboard { path: PathBuf },
}

impl ConfigError {
    /// The error on one line, for a desktop notification.
    pub(crate) fn summary(&self) -> String {
        match self {
            ConfigError::Parse { path, source } => {
                format!("{}: {}", path.display(), source.message())
            }
            other => other.to_string(),
        }
    }
}

impl Config {
    /// Reads the settings file at `path`. If the file doesn't exist, it returns the defaults.
    pub(crate) fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        let config: Config = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        if config.device == config.system.virtual_name {
            return Err(ConfigError::OwnVirtualKeyboard {
                path: path.to_owned(),
            });
        }
        Ok(config)
    }

    pub(crate) fn effects(&self) -> Effects {
        Effects {
            cycle: self.cycle.clone(),
            rainbow: self.rainbow.clone(),
            pulse: self.pulse.clone(),
        }
    }
}

impl Effects {
    pub(crate) fn default_period(&self, pattern: &Pattern) -> Period {
        match pattern {
            Pattern::Cycle(_) => self.cycle.delay,
            Pattern::Rainbow { .. } => self.rainbow.delay,
            Pattern::Pulse { .. } => self.pulse.delay,
        }
    }
}

impl Indicator {
    /// The setting of each zone while the lock is on, or `None` if the indicator doesn't change the
    /// zone. Effects without their own time get the default time from `effects`.
    pub(crate) fn settings(&self, effects: &Effects) -> PerZone<Option<Setting>> {
        PerZone::from_fn(|zone| {
            Some(match self.0[zone].as_ref()? {
                IndicatorSetting::Color(color) => Setting::Color(*color),
                IndicatorSetting::Effect { pattern, period } => Setting::Effect(Effect {
                    pattern: pattern.clone(),
                    period: period.unwrap_or_else(|| effects.default_period(pattern)),
                }),
            })
        })
    }
}

impl FromStr for Indicator {
    type Err = IndicatorError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = text.split(';').collect();
        if parts.len() > Zone::ALL.len() {
            return Err(IndicatorError::TooManyZones);
        }
        let mut settings = PerZone::filled(&None);
        for (zone, part) in Zone::ALL.into_iter().zip(parts) {
            if !part.trim().is_empty() {
                settings[zone] = Some(indicator_setting(zone, part)?);
            }
        }
        Ok(Indicator(settings))
    }
}

impl TryFrom<String> for Indicator {
    type Error = IndicatorError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

fn indicator_setting(zone: Zone, text: &str) -> Result<IndicatorSetting, IndicatorError> {
    let zone_error = |problem| IndicatorError::Zone { zone, problem };
    let draft = text::parse(text).map_err(zone_error)?;
    let fades = draft.time.is_some_and(|time| !time.is_zero())
        || draft.ease.is_some()
        || draft.steps.iter().any(|(_, curve)| curve.is_some());
    if draft.kind == Kind::Color && fades {
        return Err(IndicatorError::ColorFades(zone));
    }
    let action = draft
        .build(Target::Zone(zone))
        .map_err(|error| zone_error(error.into()))?;
    Ok(match action.change {
        Change::Color { color, .. } => IndicatorSetting::Color(color),
        // The color dialog's syntax has no duration, so `time_limit` is always `None`.
        Change::Effect {
            pattern, period, ..
        } => IndicatorSetting::Effect { pattern, period },
    })
}

fn colors<const N: usize>(colors: [&str; N]) -> [Color; N] {
    colors.map(|color| color.parse().expect("the default colors are valid"))
}

fn period(milliseconds: u64) -> Period {
    Period::new(Duration::from_millis(milliseconds)).expect("the default delays are valid")
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mod_key: ModKey(KeyCode::KEY_COMPOSE),
            device: "/dev/input/by-path/platform-i8042-serio-0-event-kbd".to_owned(),
            undo_depth: NonZeroUsize::new(100).expect("100 isn't 0"),
            frame: Duration::from_millis(100),
            visible_step: NonZeroU32::new(32).expect("32 isn't 0"),
            palette: Palette::default(),
            locks: Locks::default(),
            _caps: None,
            cycle: CycleSettings::default(),
            rainbow: RainbowSettings::default(),
            pulse: PulseSettings::default(),
            system: System::default(),
        }
    }
}

impl Default for Palette {
    fn default() -> Self {
        let names = [
            "white", "red", "orange", "yellow", "green", "teal", "sky blue", "blue", "purple",
            "pink",
        ];
        Palette {
            colors: colors([
                "FFFFFF", "FF0000", "FF6600", "FFFF00", "00FF00", "00FFAA", "0088FF", "0000FF",
                "8800FF", "FF00AA",
            ]),
            names: names.map(str::to_owned),
        }
    }
}

impl Default for Locks {
    fn default() -> Self {
        let indicator = |text: &str| text.parse().expect("the default indicators are valid");
        Locks {
            caps: indicator(
                "FF0000 FF0000 FF0000 FF0000 FF0000 FFFFFF FFFFFF 0.2 0,0,0.2,1; FFFFFF; FFFFFF; \
                 FFFFFF",
            ),
            num: indicator(""),
            scroll: indicator(""),
        }
    }
}

impl Default for CycleSettings {
    fn default() -> Self {
        CycleSettings {
            delay: period(1000),
        }
    }
}

impl Default for RainbowSettings {
    fn default() -> Self {
        RainbowSettings {
            colors: colors(["FF0000", "FFFF00", "00FF00", "00FFFF", "0000FF", "FF00FF"]).to_vec(),
            delay: period(600),
            lag: 2.0 / 3.0,
        }
    }
}

impl Default for PulseSettings {
    fn default() -> Self {
        PulseSettings {
            delay: period(500),
            dim: 0.08,
        }
    }
}

impl System {
    /// The pattern of the LED files of `lock`.
    pub(crate) fn led_glob(&self, lock: Lock) -> &str {
        match lock {
            Lock::Caps => &self.caps_glob,
            Lock::Num => &self.num_glob,
            Lock::Scroll => &self.scroll_glob,
        }
    }
}

impl Default for System {
    fn default() -> Self {
        System {
            virtual_name: "kbd-rgb virtual keyboard".to_owned(),
            led: leds::DEFAULT_DIRECTORY.into(),
            caps_glob: "/sys/class/leds/input*::capslock/brightness".to_owned(),
            num_glob: "/sys/class/leds/input*::numlock/brightness".to_owned(),
            scroll_glob: "/sys/class/leds/input*::scrolllock/brightness".to_owned(),
            state_file: "/var/lib/kbd-rgb/state.json".into(),
            socket: request::DEFAULT_SOCKET.into(),
            max_request: NonZeroUsize::new(65536).expect("65536 isn't 0"),
            request_timeout: Duration::from_secs(1),
            problem_file: "/run/kbd-rgb/problem.json".into(),
            report_after: NonZeroU32::new(3).expect("3 isn't 0"),
            stable_after: Duration::from_secs(30),
        }
    }
}

/// The key to hold for the color combos. In the settings file, it's the kernel's name for the key,
/// in any case and with or without `KEY_`. For example, `COMPOSE` is `KEY_COMPOSE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct ModKey(pub(crate) KeyCode);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("\"{0}\" isn't a key name like COMPOSE.")]
pub(crate) struct NotAKey(String);

impl TryFrom<String> for ModKey {
    type Error = NotAKey;

    fn try_from(word: String) -> Result<Self, Self::Error> {
        let name = word.to_uppercase();
        let name = name.strip_prefix("KEY_").unwrap_or(&name);
        format!("KEY_{name}")
            .parse()
            .map(ModKey)
            .map_err(|_| NotAKey(word))
    }
}

impl fmt::Display for ModKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = format!("{:?}", self.0);
        f.write_str(name.strip_prefix("KEY_").unwrap_or(&name))
    }
}

fn positive_seconds<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    let seconds = f64::deserialize(deserializer)?;
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|time| !time.is_zero())
        .ok_or_else(|| {
            D::Error::custom(format!("{} must be more than 0.", format_decimal(seconds)))
        })
}

fn not_negative<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let number = f64::deserialize(deserializer)?;
    if number >= 0.0 && number.is_finite() {
        Ok(number)
    } else {
        Err(D::Error::custom(format!(
            "{} must be 0 or more.",
            format_decimal(number)
        )))
    }
}

fn from_zero_to_one<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let number = f64::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&number) {
        Ok(number)
    } else {
        Err(D::Error::custom(format!(
            "{} must be from 0 to 1.",
            format_decimal(number)
        )))
    }
}

fn ten_colors<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[Color; 10], D::Error> {
    Vec::deserialize(deserializer)?
        .try_into()
        .map_err(|_| D::Error::custom("The palette requires 10 colors, for Menu+0 to Menu+9."))
}

fn ten_names<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[String; 10], D::Error> {
    let names: [String; 10] = Vec::deserialize(deserializer)?.try_into().map_err(|_| {
        D::Error::custom("The palette requires 10 names, one for each palette color.")
    })?;
    if names.iter().any(|name| name.trim().is_empty()) {
        return Err(D::Error::custom("A palette name can't be empty."));
    }
    Ok(names)
}

fn at_least_two_colors<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Color>, D::Error> {
    let colors = Vec::deserialize(deserializer)?;
    if colors.len() < 2 {
        return Err(D::Error::custom("The rainbow requires at least 2 colors."));
    }
    Ok(colors)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn read(text: &str) -> Result<Config, String> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs::write(&path, text).unwrap();
        Config::load(&path).map_err(|error| error.to_string())
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::load(&directory.path().join("no-such-file.toml")).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        assert_eq!(read(""), Ok(Config::default()));
    }

    #[test]
    fn the_repositorys_config_toml_has_every_setting_commented_out() {
        let example = include_str!("../../config.toml");
        assert_eq!(read(example), Ok(Config::default()));
    }

    /// In `config.toml`, a commented-out setting has no space after the `#`, and an explanation has
    /// a space after the `#`.
    #[test]
    fn the_repositorys_config_toml_has_the_defaults_from_the_code() {
        let example = include_str!("../../config.toml");
        let uncommented: Vec<&str> = example
            .lines()
            .map(|line| match line.strip_prefix('#') {
                Some(setting) if setting.starts_with(|c: char| c.is_ascii_lowercase()) => setting,
                _ => line,
            })
            .collect();
        let settings = uncommented
            .iter()
            .filter(|line| line.contains(" = "))
            .count();
        assert_eq!(settings, 28, "every setting is in the file");
        assert_eq!(read(&uncommented.join("\n")), Ok(Config::default()));
    }

    #[test]
    fn a_setting_changes_only_that_setting() {
        let config = read("device = \"keyd virtual keyboard\"\n[cycle]\ndelay = 0.25").unwrap();
        let expected = Config {
            device: "keyd virtual keyboard".to_owned(),
            cycle: CycleSettings { delay: period(250) },
            ..Config::default()
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn key_names_are_read_as_kbdrgb_reads_them() {
        let config = read("mod-key = \"rightalt\"").unwrap();
        assert_eq!(config.mod_key, ModKey(KeyCode::KEY_RIGHTALT));
    }

    /// The setting of each zone in `indicator`, in the color dialog's syntax. A zone that the
    /// indicator doesn't change gets an empty string.
    fn indicator_text(config: &Config, indicator: &Indicator) -> Vec<String> {
        let settings = indicator.settings(&config.effects());
        settings
            .iter()
            .map(|(_, setting)| setting.as_ref().map(text::describe).unwrap_or_default())
            .collect()
    }

    #[rstest]
    #[case("ff0000", ["FF0000", "", "", ""])]
    #[case("", ["", "", "", ""])]
    #[case(" ; 00FF00;", ["", "00FF00", "", ""])]
    #[case(
        "#ff0000, 00ff00 2 0.4,0,0.2,1 ; rainbow;pulse 0000FF ; 123456",
        ["FF0000 00FF00 2 0.4,0,0.2,1", "rainbow 0.6", "pulse 0000FF 0.5", "123456"]
    )]
    #[case("FF0000 0", ["FF0000", "", "", ""])]
    fn an_indicator_is_one_string_with_a_color_dialog_setting_for_each_zone(
        #[case] num: &str,
        #[case] expected: [&str; 4],
    ) {
        let config = read(&format!("[locks]\nnum = \"{num}\"")).unwrap();
        assert_eq!(indicator_text(&config, &config.locks.num), expected);
    }

    #[test]
    fn an_indicator_effect_without_a_time_uses_the_default_time_of_its_effect() {
        let config = read("[locks]\ncaps = \"FF0000 0000FF\"\n[cycle]\ndelay = 3").unwrap();
        assert_eq!(
            indicator_text(&config, &config.locks.caps)[0],
            "FF0000 0000FF 3"
        );
    }

    #[test]
    fn by_default_caps_lock_fades_the_left_zone_and_num_lock_has_no_indicator() {
        let config = Config::default();
        assert_eq!(indicator_text(&config, &config.locks.num), ["", "", "", ""]);
        assert_eq!(
            indicator_text(&config, &config.locks.caps),
            [
                "FF0000 FF0000 FF0000 FF0000 FF0000 FFFFFF FFFFFF 0.2 0,0,0.2,1",
                "FFFFFF",
                "FFFFFF",
                "FFFFFF"
            ]
        );
    }

    #[test]
    fn a_whole_number_works_as_a_time() {
        assert_eq!(
            read("[cycle]\ndelay = 2").unwrap().cycle.delay,
            period(2000)
        );
    }

    #[rstest]
    #[case("COMPOSE", KeyCode::KEY_COMPOSE)]
    #[case("key_rightmeta", KeyCode::KEY_RIGHTMETA)]
    fn a_mod_key_prints_the_name_it_reads(#[case] name: &str, #[case] key: KeyCode) {
        let mod_key = ModKey::try_from(name.to_owned()).unwrap();
        assert_eq!(mod_key, ModKey(key));
        assert_eq!(ModKey::try_from(mod_key.to_string()), Ok(mod_key));
    }

    #[rstest]
    #[case("[palette]\ncolors = [\"FF0000\"]", "The palette requires 10 colors")]
    #[case("[palette]\nnames = [\"a\", \"b\"]", "The palette requires 10 names")]
    #[case(
        "[palette]\nnames = [\"a\", \"\", \"c\", \"d\", \"e\", \"f\", \"g\", \"h\", \"i\", \"j\"]",
        "A palette name can't be empty."
    )]
    #[case("frame = 0", "0 must be more than 0.")]
    #[case("frame = -1", "-1 must be more than 0.")]
    #[case(
        "[locks]\ncaps = \"FF0000; zzz\"",
        "center zone: \"zzz\" isn't a color"
    )]
    #[case(
        "[locks]\ncaps = \"FF0000 0000FF bouncy\"",
        "left zone: \"bouncy\" isn't a color"
    )]
    #[case(
        "[locks]\ncaps = \"FF0000 0000FF 0\"",
        "left zone: The time must be from 0.1 to 60"
    )]
    #[case(
        "[locks]\ncaps = \"a;b;c;d;e\"",
        "A lock indicator has at most 4 parts"
    )]
    #[case("[locks]\ncaps = \";;;;\"", "A lock indicator has at most 4 parts")]
    #[case(
        "[locks]\ncaps = \"FF0000; 00FF00 2\"",
        "center zone: A lock indicator's color is set at once"
    )]
    #[case(
        "[locks]\ncaps = \"00FF00 ease-in\"",
        "left zone: A lock indicator's color is set at once"
    )]
    #[case(
        "[locks]\ncaps = \"00FF00:ease-in\"",
        "left zone: A lock indicator's color is set at once"
    )]
    #[case("[locks]\ncaps = 5", "invalid type: integer")]
    #[case("[locks]\nkana = \"\"", "unknown field `kana`")]
    #[case("[caps]", "in the [locks] table now")]
    #[case("[caps]\ndelay = 0.2", "in the [locks] table now")]
    #[case("caps = \"FF0000\"", "in the [locks] table now")]
    #[case("[cycle]\ndelay = 0.05", "The time must be from 0.1 to 60 seconds.")]
    #[case(
        "[rainbow]\ncolors = [\"FF0000\"]",
        "The rainbow requires at least 2 colors."
    )]
    #[case("[rainbow]\nlag = -0.5", "-0.5 must be 0 or more.")]
    #[case("[pulse]\ndim = 2", "2 must be from 0 to 1.")]
    #[case("undo-depth = 0", "expected a nonzero usize")]
    #[case("undo-depth = -1", "expected a nonzero usize")]
    #[case("mod-key = \"nope\"", "\"nope\" isn't a key name like COMPOSE.")]
    #[case(
        "device = \"kbd-rgb virtual keyboard\"",
        "device can't be the daemon's own virtual keyboard"
    )]
    #[case("bogus = 1", "unknown field `bogus`")]
    #[case("process-name = \"kbd\"", "unknown field `process-name`")]
    #[case("[cycle]\ndelays = 1", "unknown field `delays`")]
    #[case("frame = ", "TOML parse error")]
    fn a_bad_setting_is_rejected_with_the_reason(#[case] text: &str, #[case] reason: &str) {
        let error = read(text).unwrap_err();
        assert!(error.contains(reason), "{text:?} gave {error}");
    }

    #[test]
    fn the_error_names_the_file_and_the_line() {
        let error = read("device = \"x\"\n\n[cycle]\ndelay = 0").unwrap_err();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("line 4"), "{error}");
    }
}
