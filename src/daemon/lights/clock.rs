use std::time::{Duration, Instant};

/// Converts real time to effect time, which pauses while the system sleeps.
#[derive(Debug)]
pub(crate) struct Clock {
    /// The total time that the effects were paused since the machine booted.
    paused: Duration,
}

impl Clock {
    /// The longest delay of the `lights` thread that doesn't pause the effects. A suspend causes a
    /// longer delay, because System76's driver waits for 2 seconds before it restores the colors.
    const MAX_LATENESS: Duration = Duration::from_secs(1);

    /// Creates a clock with the `paused` time from the state file. If `paused` is longer than
    /// `uptime`, it is ignored, because the machine has rebooted since it was saved.
    pub(crate) fn new(paused: Duration, uptime: Duration) -> Self {
        let paused = if paused <= uptime {
            paused
        } else {
            Duration::ZERO
        };
        Clock { paused }
    }

    pub(super) fn paused(&self) -> Duration {
        self.paused
    }

    pub(crate) fn effect_time(&self, real: Instant) -> Instant {
        // The subtraction only fails if `paused` is longer than the uptime, which `new` prevents.
        real.checked_sub(self.paused).unwrap_or(real)
    }

    pub(super) fn real_time(&self, effect: Instant) -> Instant {
        effect + self.paused
    }

    /// Pauses the effects at `due` if `real` is more than `MAX_LATENESS` after it. Returns the
    /// length of the pause. `due` is in effect time.
    pub(super) fn pause_if_late(&mut self, due: Instant, real: Instant) -> Option<Duration> {
        let late = self.effect_time(real).saturating_duration_since(due);
        if late <= Clock::MAX_LATENESS {
            return None;
        }
        self.paused += late;
        Some(late)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn a_long_delay_pauses_effect_time_at_the_due_time() {
        let due = Instant::now();
        let mut clock = Clock::new(Duration::ZERO, HOUR);
        let woken = due + Duration::from_secs(7);
        assert_eq!(
            clock.pause_if_late(due, woken),
            Some(Duration::from_secs(7))
        );
        assert_eq!(clock.effect_time(woken), due);
        assert_eq!(clock.real_time(due), woken);
        assert_eq!(clock.pause_if_late(due, woken), None);
    }

    #[test]
    fn a_short_delay_does_not_pause_effect_time() {
        let due = Instant::now();
        let mut clock = Clock::new(Duration::ZERO, HOUR);
        let late = due + Clock::MAX_LATENESS;
        assert_eq!(clock.pause_if_late(due, late), None);
        assert_eq!(clock.effect_time(late), late);
    }

    #[test]
    fn a_wakeup_before_the_due_time_does_not_pause_effect_time() {
        let now = Instant::now();
        let mut clock = Clock::new(Duration::ZERO, HOUR);
        assert_eq!(clock.pause_if_late(now + HOUR, now), None);
    }

    #[test]
    fn a_pause_longer_than_the_uptime_is_ignored() {
        assert_eq!(Clock::new(HOUR, HOUR).paused(), HOUR);
        assert_eq!(Clock::new(HOUR, HOUR / 2).paused(), Duration::ZERO);
    }
}
