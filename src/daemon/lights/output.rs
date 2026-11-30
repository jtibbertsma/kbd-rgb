//! Getting colors onto the keyboard.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use super::frames::Frames;
use crate::color::Color;
use crate::leds::LedWriter;
use crate::zone::{PerZone, Zone};

/// Writes zone colors through a [`LedWriter`]. A color that a change asked for is written at once.
/// The colors of a fade are written in batches, spaced out by [`Frames`]. It knows nothing about
/// scenes or effects. It is told which zones are fading, and it asks for their colors.
///
/// The driver writes each zone's color to the light bar too, so the bar has the color of the zone
/// that was written last. To keep the bar from jumping between the zones' colors, every group of
/// writes ends with the zone that the bar follows, which the caller chooses.
#[derive(Debug)]
pub(crate) struct Output<W> {
    leds: W,
    /// The last color written to each zone.
    written: PerZone<Option<Color>>,
    /// The zone that was written last, which is the one whose color the light bar has.
    last: Option<Zone>,
    frames: Frames,
    /// A fading color is written again only once a channel has moved 1/`visible_step` of the
    /// brightest channel. Each write costs the kernel a few dozen ACPI interrupts.
    visible_step: u32,
}

impl<W: LedWriter> Output<W> {
    pub(crate) fn new(leds: W, frame: Duration, visible_step: NonZeroU32) -> Self {
        Output {
            leds,
            written: PerZone::from_fn(|_| None),
            last: None,
            frames: Frames::new(frame),
            visible_step: visible_step.get(),
        }
    }

    /// Writes `color` to `zone`, even if it is the color that was written there last. Another
    /// program may have written a different one since.
    pub(crate) fn draw(&mut self, zone: Zone, color: Color, now: Instant) {
        match self.leds.write(zone, color) {
            Ok(()) => {
                self.written[zone] = Some(color);
                self.last = Some(zone);
                self.frames.leave_gap(1, now);
            }
            Err(error) => log::warn!("write failed: {zone}: {error}"),
        }
    }

    /// Writes `color` to `zone`, unless it is the color that was written there last.
    pub(crate) fn show(&mut self, zone: Zone, color: Color, now: Instant) {
        if self.written[zone] != Some(color) {
            self.draw(zone, color, now);
        }
    }

    /// Draws the next frame of the fades at `now`, if it has been long enough since the last one.
    /// It asks `color_of` for the color of each zone in `fading`, and writes the colors that look
    /// different from the last ones written there. Then, whether or not it drew a frame, it writes
    /// `bar` if another zone was written last.
    pub(crate) fn frame(
        &mut self,
        fading: &[Zone],
        bar: Option<Zone>,
        color_of: impl Fn(Zone) -> Color,
        now: Instant,
    ) {
        let mut writes = 0;
        if self.frames.start(now) {
            for zone in bar_last(fading, bar) {
                let color = color_of(zone);
                let visible = self.written[zone]
                    .is_none_or(|written| color.differs_visibly_from(written, self.visible_step));
                if visible {
                    self.draw(zone, color, now);
                    writes += 1;
                }
            }
        }
        if let Some(bar) = bar
            && self.end_on(bar, color_of(bar), now)
        {
            writes += 1;
        }
        self.frames.leave_gap(writes, now);
    }

    /// Writes `color` to `bar`, unless `bar` is the zone that was written last. Returns whether it
    /// wrote anything or tried to.
    pub(crate) fn end_on(&mut self, bar: Zone, color: Color, now: Instant) -> bool {
        let needed = self.last != Some(bar);
        if needed {
            self.draw(bar, color, now);
        }
        needed
    }

    /// Works out when the next frame is due, given the zones in `fading`. Call it after a change
    /// and after a frame.
    pub(crate) fn schedule(&mut self, fading: &[Zone], now: Instant) {
        self.frames.schedule(!fading.is_empty(), now);
    }

    /// When the next frame is due, or `None` if nothing is fading.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.frames.due()
    }
}

/// `zones` with `bar` moved to the end, if it's one of them.
pub(crate) fn bar_last(zones: &[Zone], bar: Option<Zone>) -> Vec<Zone> {
    let mut zones = zones.to_vec();
    zones.sort_by_key(|&zone| Some(zone) == bar);
    zones
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeLeds;
    use crate::zone::Zone::{Center, Extra, Left, Right};

    fn color(text: &str) -> Color {
        text.parse().unwrap()
    }

    fn output(leds: &FakeLeds) -> Output<FakeLeds> {
        Output::new(
            leds.clone(),
            Duration::from_millis(100),
            NonZeroU32::new(32).unwrap(),
        )
    }

    #[test]
    fn draw_writes_a_color_even_if_it_was_written_last() {
        let leds = FakeLeds::default();
        let mut output = output(&leds);
        let now = Instant::now();
        output.draw(Left, color("FF0000"), now);
        output.draw(Left, color("FF0000"), now);
        assert_eq!(
            leds.take(),
            [(Left, color("FF0000")), (Left, color("FF0000"))]
        );
    }

    #[test]
    fn show_skips_a_color_that_was_written_last() {
        let leds = FakeLeds::default();
        let mut output = output(&leds);
        let now = Instant::now();
        output.show(Left, color("FF0000"), now);
        output.show(Left, color("FF0000"), now);
        output.show(Left, color("00FF00"), now);
        assert_eq!(
            leds.take(),
            [(Left, color("FF0000")), (Left, color("00FF00"))]
        );
    }

    #[test]
    fn a_frame_skips_a_color_that_barely_differs_from_the_last_one_written() {
        let leds = FakeLeds::default();
        let mut output = output(&leds);
        let start = Instant::now();
        let frame = Duration::from_millis(100);
        output.draw(Left, color("00FF00"), start);
        output.frame(&[Left], Some(Left), |_| color("00F807"), start + frame);
        assert_eq!(leds.take(), [(Left, color("00FF00"))]);
        output.frame(&[Left], Some(Left), |_| color("00F708"), start + frame * 2);
        assert_eq!(leds.take(), [(Left, color("00F708"))]);
    }

    const FRAME: Duration = Duration::from_millis(100);

    /// An output that has written white to every zone at `start`, with `last` written last.
    fn white_output(leds: &FakeLeds, last: Zone, start: Instant) -> Output<FakeLeds> {
        let mut output = output(leds);
        for zone in bar_last(&Zone::ALL, Some(last)) {
            output.draw(zone, Color::WHITE, start);
        }
        leds.take();
        output
    }

    fn zones(writes: &[(Zone, Color)]) -> Vec<Zone> {
        writes.iter().map(|&(zone, _)| zone).collect()
    }

    #[test]
    fn a_frame_draws_every_fading_zone_and_ends_on_the_bar_zone() {
        for bar in Zone::ALL {
            let leds = FakeLeds::default();
            let start = Instant::now();
            let mut output = white_output(&leds, Extra, start);
            output.frame(&Zone::ALL, Some(bar), |_| color("123456"), start + FRAME);
            let written = zones(&leds.take());
            assert_eq!(written.len(), 4);
            assert_eq!(written.last(), Some(&bar));
        }
    }

    #[test]
    fn the_bar_zone_is_written_after_another_zone_even_if_its_color_barely_changed() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Center, start);
        let color_of = |zone| color(if zone == Center { "FFFFFE" } else { "FF0000" });
        output.frame(&[Center, Right], Some(Center), color_of, start + FRAME);
        assert_eq!(
            leds.take(),
            [(Right, color("FF0000")), (Center, color("FFFFFE"))]
        );
    }

    #[test]
    fn a_frame_too_soon_after_the_last_one_only_writes_the_bar_zone() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Center, start);
        output.frame(&Zone::ALL, Some(Center), |_| Color::BLACK, start + FRAME);
        output.draw(Left, Color::WHITE, start + FRAME);
        leds.take();
        let soon = start + FRAME * 3 / 2;
        output.frame(&Zone::ALL, Some(Center), |_| color("FF0000"), soon);
        assert_eq!(leds.take(), [(Center, color("FF0000"))]);
    }

    #[test]
    fn a_frame_in_which_nothing_changed_visibly_writes_nothing() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Center, start);
        let color_of = |_| color("FFFFFE");
        output.frame(&Zone::ALL, Some(Center), color_of, start + FRAME);
        assert_eq!(leds.take(), []);
    }

    #[test]
    fn a_frame_writes_the_bar_zone_if_another_zone_was_written_last() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Extra, start);
        let color_of = |_| color("FFFFFE");
        output.frame(&Zone::ALL, Some(Center), color_of, start + FRAME);
        assert_eq!(leds.take(), [(Center, color("FFFFFE"))]);
    }

    #[test]
    fn a_batch_leaves_a_gap_for_each_of_its_writes_and_the_bar_zones() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Center, start);
        let now = start + FRAME;
        output.frame(&[Left, Right, Extra], Some(Center), |_| Color::BLACK, now);
        assert_eq!(leds.take().len(), 4);
        output.schedule(&Zone::ALL, now);
        assert_eq!(output.next_due(), Some(now + Frames::MIN_GAP * 4));
    }

    #[test]
    fn frames_whose_writes_fail_are_spaced_out_too() {
        let leds = FakeLeds::default();
        let start = Instant::now();
        let mut output = white_output(&leds, Center, start);
        let now = start + FRAME;
        leds.fail(true);
        output.frame(&Zone::ALL, Some(Center), |_| Color::BLACK, now);
        output.schedule(&Zone::ALL, now);
        assert!(output.next_due().unwrap() >= now + Frames::MIN_GAP * 4);
    }

    #[test]
    fn end_on_writes_the_bar_zone_only_if_another_zone_was_written_last() {
        let leds = FakeLeds::default();
        let now = Instant::now();
        let mut output = white_output(&leds, Extra, now);
        assert!(output.end_on(Left, Color::WHITE, now));
        assert!(!output.end_on(Left, Color::WHITE, now));
        assert_eq!(leds.take(), [(Left, Color::WHITE)]);
    }

    #[test]
    fn a_write_that_failed_does_not_move_the_bar() {
        let leds = FakeLeds::default();
        let now = Instant::now();
        let mut output = white_output(&leds, Extra, now);
        leds.fail(true);
        output.draw(Left, Color::BLACK, now);
        leds.fail(false);
        assert!(!output.end_on(Extra, Color::WHITE, now));
    }

    #[test]
    fn bar_last_moves_only_the_bar_zone() {
        assert_eq!(
            bar_last(&Zone::ALL, Some(Center)),
            [Left, Right, Extra, Center]
        );
        assert_eq!(bar_last(&[Left, Right], Some(Center)), [Left, Right]);
        assert_eq!(bar_last(&Zone::ALL, None), Zone::ALL);
    }

    #[test]
    fn a_write_that_failed_is_not_taken_as_written() {
        let leds = FakeLeds::default();
        let mut output = output(&leds);
        let now = Instant::now();
        leds.fail(true);
        output.show(Left, color("FF0000"), now);
        leds.fail(false);
        output.show(Left, color("FF0000"), now);
        assert_eq!(leds.take(), [(Left, color("FF0000"))]);
    }

    #[test]
    fn the_next_frame_is_due_a_frame_after_the_last_one() {
        let leds = FakeLeds::default();
        let now = Instant::now();
        let mut output = white_output(&leds, Left, now);
        output.schedule(&[], now);
        assert_eq!(output.next_due(), None);
        output.frame(&[Left], Some(Left), |_| color("FF0000"), now);
        output.schedule(&[Left], now);
        assert_eq!(output.next_due(), Some(now + FRAME));
    }
}
