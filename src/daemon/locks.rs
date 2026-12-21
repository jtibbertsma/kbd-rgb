//! The lock keys, and the indicators that change the colors of zones while a lock is on.

use std::fmt;
use std::str::FromStr;

use evdev::LedCode;
use serde::Deserialize;

use super::config::Effects;
use crate::action::{Change, Kind};
use crate::color::Color;
use crate::setting::{Effect, Pattern, Period, Setting};
use crate::text::{self, TextError};
use crate::zone::{PerZone, Target, Zone};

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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;

    use super::*;
    use crate::daemon::config::CycleSettings;

    /// The setting of each zone in `indicator`, in the color dialog's syntax. A zone that the
    /// indicator doesn't change gets an empty string.
    fn indicator_text(indicator: &Indicator, effects: &Effects) -> Vec<String> {
        let settings = indicator.settings(effects);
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
        #[case] text: &str,
        #[case] expected: [&str; 4],
    ) {
        let indicator: Indicator = text.parse().unwrap();
        assert_eq!(indicator_text(&indicator, &Effects::default()), expected);
    }

    #[test]
    fn an_indicator_effect_without_a_time_uses_the_default_time_of_its_effect() {
        let indicator: Indicator = "FF0000 0000FF".parse().unwrap();
        let effects = Effects {
            cycle: CycleSettings {
                delay: Period::new(Duration::from_secs(3)).unwrap(),
            },
            ..Effects::default()
        };
        assert_eq!(indicator_text(&indicator, &effects)[0], "FF0000 0000FF 3");
    }

    #[test]
    fn by_default_caps_lock_fades_the_left_zone_and_num_lock_has_no_indicator() {
        let (locks, effects) = (Locks::default(), Effects::default());
        assert_eq!(indicator_text(&locks.num, &effects), ["", "", "", ""]);
        assert_eq!(
            indicator_text(&locks.caps, &effects),
            [
                "FF0000 FF0000 FF0000 FF0000 FF0000 FFFFFF FFFFFF 0.2 0,0,0.2,1",
                "FFFFFF",
                "FFFFFF",
                "FFFFFF"
            ]
        );
    }
}
