//! The setting of a zone, which is a color or an effect.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::color::Color;
use crate::ease::Ease;

/// The color or effect of a zone. During a transition, this is the transition's final color. The
/// colors of an effect are computed when a frame is drawn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Setting {
    Color(Color),
    Effect(Effect),
}

/// A repeating color change that runs until the zone is assigned a new setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Effect {
    pub(crate) pattern: Pattern,
    pub(crate) period: Period,
}

/// The colors of an effect, and the curves of the fades between them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Pattern {
    /// Fades from each step's color to the next, then back to the first.
    Cycle(Cycle),
    /// Fades through the rainbow's colors. Each zone is ahead of the zone to its left.
    Rainbow { ease: Ease },
    /// Fades between `color` and a dim copy of it.
    Pulse { color: Color, ease: Ease },
}

impl Pattern {
    /// The pattern's name in `kbdrgb`'s commands and in the color dialog.
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Pattern::Cycle(_) => "cycle",
            Pattern::Rainbow { .. } => "rainbow",
            Pattern::Pulse { .. } => "pulse",
        }
    }

    /// The curve of every fade in the pattern, or `None` if the steps of a cycle have different
    /// curves.
    pub(crate) fn common_curve(&self) -> Option<Ease> {
        match self {
            Pattern::Cycle(cycle) => cycle.common_curve(),
            Pattern::Rainbow { ease } | Pattern::Pulse { ease, .. } => Some(*ease),
        }
    }

    /// The pattern's colors in the syntax of `kbdrgb` and the color dialog.
    pub(crate) fn color_words(&self) -> Vec<String> {
        match self {
            Pattern::Cycle(cycle) => cycle.step_words(),
            Pattern::Rainbow { .. } => vec![],
            Pattern::Pulse { color, .. } => vec![color.to_string()],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Step {
    pub(crate) color: Color,
    /// The curve of the fade into `color`.
    pub(crate) curve: Ease,
}

/// A list of 2 to 16 steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Step>", into = "Vec<Step>")]
pub(crate) struct Cycle(Vec<Step>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cycle requires 2 to 16 colors.")]
pub(crate) struct WrongStepCount;

impl Cycle {
    pub(crate) const MAX_STEPS: usize = 16;

    pub(crate) fn new(steps: Vec<Step>) -> Result<Self, WrongStepCount> {
        if (2..=Cycle::MAX_STEPS).contains(&steps.len()) {
            Ok(Cycle(steps))
        } else {
            Err(WrongStepCount)
        }
    }

    pub(crate) fn steps(&self) -> &[Step] {
        &self.0
    }

    /// The curve of every step, or `None` if the steps have different curves.
    pub(crate) fn common_curve(&self) -> Option<Ease> {
        let first = self.0[0].curve;
        self.0
            .iter()
            .all(|step| step.curve == first)
            .then_some(first)
    }

    /// The steps as `COLOR` or `COLOR:CURVE`. If the steps have different curves, every curve that
    /// isn't linear is included.
    fn step_words(&self) -> Vec<String> {
        let own_curves = self.common_curve().is_none();
        self.0
            .iter()
            .map(|step| {
                if own_curves && step.curve != Ease::LINEAR {
                    format!("{}:{}", step.color, step.curve)
                } else {
                    step.color.to_string()
                }
            })
            .collect()
    }
}

impl TryFrom<Vec<Step>> for Cycle {
    type Error = WrongStepCount;

    fn try_from(steps: Vec<Step>) -> Result<Self, Self::Error> {
        Cycle::new(steps)
    }
}

impl From<Cycle> for Vec<Step> {
    fn from(cycle: Cycle) -> Self {
        cycle.0
    }
}

/// The time that an effect takes to fade from one color to the next, from 0.1 to 60 seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub(crate) struct Period(Duration);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The time must be from 0.1 to 60 seconds.")]
pub(crate) struct PeriodOutOfRange;

impl Period {
    pub(crate) const MIN: Period = Period(Duration::from_millis(100));
    pub(crate) const MAX: Period = Period(Duration::from_secs(60));

    pub(crate) fn new(time: Duration) -> Result<Self, PeriodOutOfRange> {
        let period = Period(time);
        if (Period::MIN..=Period::MAX).contains(&period) {
            Ok(period)
        } else {
            Err(PeriodOutOfRange)
        }
    }

    /// The allowed period closest to `time`.
    pub(crate) fn clamped(time: Duration) -> Self {
        Period(time).clamp(Period::MIN, Period::MAX)
    }

    pub(crate) const fn get(self) -> Duration {
        self.0
    }

    /// The period after one speed change. It stays within the allowed range.
    pub(crate) fn changed_by(self, speed: SpeedChange) -> Self {
        Period::clamped(match speed {
            SpeedChange::Faster => self.0 * 4 / 5,
            SpeedChange::Slower => self.0 * 5 / 4,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpeedChange {
    Faster,
    Slower,
}

impl TryFrom<f64> for Period {
    type Error = PeriodOutOfRange;

    fn try_from(seconds: f64) -> Result<Self, Self::Error> {
        let time = Duration::try_from_secs_f64(seconds).map_err(|_| PeriodOutOfRange)?;
        Period::new(time)
    }
}

impl From<Period> for f64 {
    fn from(period: Period) -> Self {
        period.0.as_secs_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(color: &str, curve: Ease) -> Step {
        Step {
            color: color.parse().unwrap(),
            curve,
        }
    }

    #[test]
    fn a_cycle_has_2_to_16_steps() {
        let steps = |count| vec![step("FF0000", Ease::LINEAR); count];
        assert_eq!(Cycle::new(steps(1)), Err(WrongStepCount));
        assert!(Cycle::new(steps(2)).is_ok());
        assert!(Cycle::new(steps(16)).is_ok());
        assert_eq!(Cycle::new(steps(17)), Err(WrongStepCount));
    }

    #[test]
    fn steps_with_one_curve_print_as_colors() {
        let cycle = Cycle::new(vec![
            step("FF0000", Ease::EASE_IN),
            step("0000FF", Ease::EASE_IN),
        ]);
        let cycle = cycle.unwrap();
        assert_eq!(cycle.common_curve(), Some(Ease::EASE_IN));
        assert_eq!(cycle.step_words(), ["FF0000", "0000FF"]);
    }

    #[test]
    fn steps_with_different_curves_print_the_curves_that_are_not_linear() {
        let cycle = Cycle::new(vec![
            step("FF0000", Ease::LINEAR),
            step("0000FF", Ease::EASE_IN),
        ]);
        let cycle = cycle.unwrap();
        assert_eq!(cycle.common_curve(), None);
        assert_eq!(cycle.step_words(), ["FF0000", "0000FF:ease-in"]);
    }

    #[test]
    fn a_period_is_from_a_tenth_of_a_second_to_a_minute() {
        assert_eq!(
            Period::new(Duration::from_millis(99)),
            Err(PeriodOutOfRange)
        );
        assert!(Period::new(Duration::from_millis(100)).is_ok());
        assert!(Period::new(Duration::from_secs(60)).is_ok());
        assert_eq!(
            Period::new(Duration::from_millis(60_001)),
            Err(PeriodOutOfRange)
        );
    }

    #[test]
    fn clamped_gives_the_nearest_period() {
        assert_eq!(Period::clamped(Duration::from_millis(10)), Period::MIN);
        assert_eq!(Period::clamped(Duration::from_secs(100)), Period::MAX);
        assert_eq!(
            Period::clamped(Duration::from_secs(2)).get(),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn faster_and_slower_undo_each_other_and_stop_at_the_limits() {
        let second = Period::clamped(Duration::from_secs(1));
        let faster = second.changed_by(SpeedChange::Faster);
        assert_eq!(faster.get(), Duration::from_millis(800));
        assert_eq!(faster.changed_by(SpeedChange::Slower), second);
        assert_eq!(Period::MIN.changed_by(SpeedChange::Faster), Period::MIN);
        assert_eq!(Period::MAX.changed_by(SpeedChange::Slower), Period::MAX);
    }
}
