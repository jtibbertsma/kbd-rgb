use std::time::{Duration, Instant};

/// Schedules the frames of the fading zones, so that the keyboard controller doesn't receive more
/// writes than it can handle. Every fading zone is written in the same frame, so that the writes
/// are in one batch.
#[derive(Debug)]
pub(super) struct Frames {
    /// The minimum time between two frames.
    frame: Duration,
    /// When the last frame started.
    last: Option<Instant>,
    /// The earliest time that the next frame can start.
    earliest: Option<Instant>,
    /// When the next frame is due, or `None` if nothing is fading.
    due: Option<Instant>,
}

impl Frames {
    /// Limits fades to 30 writes per second. At 40 per second, the keyboard controller misses some
    /// writes.
    pub(super) const MIN_GAP: Duration = Duration::from_nanos(1_000_000_000 / 30);

    pub(super) fn new(frame: Duration) -> Self {
        Frames {
            frame,
            last: None,
            earliest: None,
            due: None,
        }
    }

    /// Delays the next frame by `MIN_GAP` for each write.
    pub(super) fn leave_gap(&mut self, writes: u32, now: Instant) {
        self.earliest = self.earliest.max(Some(now + Frames::MIN_GAP * writes));
    }

    pub(super) fn schedule(&mut self, fading: bool, now: Instant) {
        let ready = self.last.map_or(now, |last| last + self.frame);
        self.due = fading.then(|| ready.max(self.earliest.unwrap_or(now)));
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Starts a frame at `now` if at least `frame` has passed since the last frame started. Returns
    /// true if it started a frame.
    pub(super) fn start(&mut self, now: Instant) -> bool {
        let ready = self.last.is_none_or(|last| now >= last + self.frame);
        if ready {
            self.last = Some(now);
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(100);

    #[test]
    fn nothing_fading_means_nothing_is_due() {
        let mut frames = Frames::new(FRAME);
        frames.schedule(false, Instant::now());
        assert_eq!(frames.due(), None);
    }

    #[test]
    fn the_first_frame_is_due_at_once() {
        let now = Instant::now();
        let mut frames = Frames::new(FRAME);
        frames.schedule(true, now);
        assert_eq!(frames.due(), Some(now));
        assert!(frames.start(now));
    }

    #[test]
    fn the_next_frame_is_due_a_frame_after_the_last_one_started() {
        let now = Instant::now();
        let mut frames = Frames::new(FRAME);
        assert!(frames.start(now));
        frames.schedule(true, now);
        assert_eq!(frames.due(), Some(now + FRAME));
        assert!(!frames.start(now + FRAME / 2));
        assert!(frames.start(now + FRAME));
    }

    #[test]
    fn a_frame_waits_for_the_minimum_gap_after_a_write() {
        let now = Instant::now();
        let mut frames = Frames::new(FRAME);
        frames.leave_gap(1, now);
        frames.schedule(true, now);
        assert_eq!(frames.due(), Some(now + Frames::MIN_GAP));
    }

    #[test]
    fn a_batch_leaves_a_gap_for_each_of_its_writes() {
        let now = Instant::now();
        let mut frames = Frames::new(FRAME);
        frames.start(now);
        frames.leave_gap(4, now);
        frames.leave_gap(1, now);
        frames.schedule(true, now);
        assert_eq!(frames.due(), Some(now + Frames::MIN_GAP * 4));
    }

    #[test]
    fn writes_outside_a_batch_do_not_add_up_to_a_longer_gap() {
        let now = Instant::now();
        let mut frames = Frames::new(FRAME);
        for _ in 0..100 {
            frames.leave_gap(1, now);
        }
        frames.schedule(true, now);
        assert_eq!(frames.due(), Some(now + Frames::MIN_GAP));
    }
}
