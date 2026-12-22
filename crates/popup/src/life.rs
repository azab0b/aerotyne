//! When the card appears, waits and leaves. Takes the time as an argument, so it is testable.
use std::time::{Duration, Instant};

const FADE: Duration = Duration::from_millis(220);
/// Time left after the pointer leaves, at least.
const AFTER_HOVER: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub struct Life {
    /// 0 is gone, 1 is fully there; linear in time.
    shown: f32,
    closing: bool,
    hovered: bool,
    left: Duration,
    last: Instant,
}

impl Life {
    pub fn new(now: Instant, linger: Duration) -> Self {
        // Start one step in: a fully transparent first frame would be a wasted one.
        Self {
            shown: 0.08,
            closing: false,
            hovered: false,
            left: linger,
            last: now,
        }
    }

    pub fn advance(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last);
        self.last = now;
        let step = dt.as_secs_f32() / FADE.as_secs_f32();
        if self.closing {
            self.shown = (self.shown - step).max(0.0);
        } else if self.shown < 1.0 {
            self.shown = (self.shown + step).min(1.0);
        } else if !self.hovered {
            self.left = self.left.saturating_sub(dt);
            self.closing = self.left.is_zero();
        }
    }

    /// Something new to say: come back if leaving, and start waiting again.
    pub fn renew(&mut self, linger: Duration) {
        self.closing = false;
        self.left = linger;
    }

    pub fn close(&mut self) {
        self.closing = true;
    }

    pub fn hover(&mut self, on: bool) {
        self.hovered = on;
        if !on {
            self.left = self.left.max(AFTER_HOVER);
        }
    }

    pub fn closing(&self) -> bool {
        self.closing
    }

    pub fn gone(&self) -> bool {
        self.closing && self.shown == 0.0
    }

    pub fn moving(&self) -> bool {
        self.closing || self.shown < 1.0
    }

    /// Eased 0..=1, for opacity and slide.
    pub fn presence(&self) -> f32 {
        1.0 - (1.0 - self.shown).powi(3)
    }

    /// How long until `advance` has something to do; None while hovered.
    pub fn next(&self) -> Option<Duration> {
        if self.moving() {
            // Frame callbacks normally come first; this keeps things going with the screen off.
            Some(Duration::from_millis(16))
        } else {
            (!self.hovered).then_some(self.left)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    fn open(t: Instant) -> Life {
        let mut l = Life::new(t, ms(5000));
        l.advance(t + ms(300));
        assert!(!l.moving());
        l
    }

    #[test]
    fn closes_after_linger() {
        let t = Instant::now();
        let mut l = open(t);
        l.advance(t + ms(5200));
        assert!(!l.closing());
        l.advance(t + ms(5300));
        assert!(l.closing() && !l.gone());
        l.advance(t + ms(5600));
        assert!(l.gone());
    }

    #[test]
    fn hover_pauses_and_leaves_a_grace_period() {
        let t = Instant::now();
        let mut l = open(t);
        l.advance(t + ms(5000));
        l.hover(true);
        assert_eq!(l.next(), None);
        l.advance(t + ms(60_000));
        assert!(!l.closing());
        l.hover(false);
        assert_eq!(l.next(), Some(AFTER_HOVER));
    }

    #[test]
    fn news_while_leaving_brings_it_back() {
        let t = Instant::now();
        let mut l = open(t);
        l.close();
        l.advance(t + ms(400));
        l.renew(ms(5000));
        l.advance(t + ms(700));
        assert!(!l.closing() && l.presence() == 1.0);
    }
}
