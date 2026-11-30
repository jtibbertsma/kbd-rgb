//! Spacing out the writes that fades need.

use std::time::{Duration, Instant};

/// Decides when to write the fading zones' next colors, so that fades don't send the keyboard
/// controller more writes than it can take. Every fading zone is drawn in the same frame, so that
/// their writes are in one batch.
#[derive(Debug)]
pub(super) struct Frames {
    /// The shortest time between two frames.
    frame: Duration,
    /// When the last frame started.
    last: Option<Instant>,
    /// The earliest time that the next frame can start, because of the writes before it.
    gap_over: Option<Instant>,
    /// When the next frame is due. `None` means that nothing is fading.
    due: Option<Instant>,
}

impl Frames {
    /// The time that each write of a fade takes up. It allows 30 writes a second. At 40 a second,
    /// the keyboard controller misses some writes, and fades look choppy.
    pub(super) const MIN_GAP: Duration = Duration::from_nanos(1_000_000_000 / 30);

    pub(super) fn new(frame: Duration) -> Self {
        Frames {
            frame,
            last: None,
            gap_over: None,
            due: None,
        }
    }

    /// Makes the next frame wait until `writes` writes that started at `now` have had their time.
    pub(super) fn leave_gap(&mut self, writes: u32, now: Instant) {
        self.gap_over = self.gap_over.max(Some(now + Frames::MIN_GAP * writes));
    }

    /// Works out when the next frame is due, given whether anything is `fading`.
    pub(super) fn schedule(&mut self, fading: bool, now: Instant) {
        let ready = self.last.map_or(now, |last| last + self.frame);
        self.due = fading.then(|| ready.max(self.gap_over.unwrap_or(now)));
    }

    pub(super) fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Starts a frame at `now`, unless the last one started less than a frame ago. Returns whether
    /// it did.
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
