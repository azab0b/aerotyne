//! Charge guard. AirPods Max charged from dead connect, brown out and drop, over and over, until there is
//! enough charge. This notices the pattern; the caller then blocks the device.
use model::Battery;
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

/// A connection that lasted this long is a real one.
pub const SHORT: Duration = Duration::from_secs(45);
pub const WINDOW: Duration = Duration::from_secs(3 * 60);
pub const RETRY: Duration = Duration::from_secs(20 * 60);
pub const BYPASS: Duration = Duration::from_secs(10 * 60);
const FLAPS: usize = 3;
/// When an adapter goes down, its links drop a moment before it says so.
const HINDSIGHT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct Guard {
    up_since: Option<Instant>,
    /// Start times of recent short connections.
    short: VecDeque<Instant>,
    held_since: Option<Instant>,
    /// Let go without knowing the battery level; one more short connection means hold again.
    probing_since: Option<Instant>,
    bypass_until: Option<Instant>,
    /// The user has been told about this episode.
    told: bool,
    /// Time of the last judged drop, and everything as it was before that.
    undo: Option<(Instant, Box<Guard>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// `tell`: first hold of this episode.
    Hold { tell: bool },
}

/// What the guard needs to know about the device. `reading` must be recent.
#[derive(Debug, Clone, Copy)]
pub struct Facts {
    pub enabled: bool,
    pub level: u8,
    pub reading: Option<Battery>,
    /// Drops the link while charging from empty. In-ear models do not: low and charging is just how they
    /// look in the case after use.
    pub browns_out: bool,
}

impl Facts {
    /// Known to have enough charge. Holding would end with the next reading, so never start.
    fn charged(&self) -> bool {
        self.reading.is_some_and(|b| b.level >= self.level)
    }
    fn charging_from_empty(&self) -> bool {
        self.browns_out && self.reading.is_some_and(|b| b.level < self.level && b.charging)
    }
}

impl Guard {
    pub fn held(&self) -> bool {
        self.held_since.is_some()
    }

    pub fn up_since(&self) -> Option<Instant> {
        self.up_since
    }

    fn bypassed(&self, now: Instant) -> bool {
        self.bypass_until.is_some_and(|t| now < t)
    }

    pub fn connected(&mut self, now: Instant) {
        self.up_since = Some(now);
        self.undo = None;
    }

    /// `expected`: the user, sleep or a powered-off adapter ended the connection.
    pub fn dropped(&mut self, now: Instant, expected: bool, f: Facts) -> Verdict {
        let start = self.up_since.take();
        if self.held() || expected || !f.enabled || self.bypassed(now) {
            return Verdict::Fine;
        }
        let Some(start) = start.filter(|s| now - *s < SHORT) else { return Verdict::Fine };
        self.undo = Some((now, Box::new(Self { undo: None, ..self.clone() })));
        self.short.push_back(start);
        self.short.retain(|s| now - *s <= WINDOW);
        let flapping = self.short.len() >= FLAPS || self.probing_since.is_some() || f.charging_from_empty();
        if f.charged() || !flapping {
            return Verdict::Fine;
        }
        self.short.clear();
        self.probing_since = None;
        self.held_since = Some(now);
        Verdict::Hold { tell: !std::mem::replace(&mut self.told, true) }
    }

    /// Bluetooth as a whole has gone: if that is what just ended the connection, it does not count.
    /// True if there was something to take back.
    pub fn forgive(&mut self, now: Instant) -> bool {
        match self.undo.take() {
            Some((at, before)) if now - at < HINDSIGHT => {
                *self = *before;
                true
            }
            _ => false,
        }
    }

    /// Should a connection made now be kept quiet until it has proved itself?
    pub fn suspicious(&self, now: Instant, f: Facts) -> bool {
        f.enabled
            && !self.bypassed(now)
            && !f.charged()
            && (self.probing_since.is_some()
                || self.short.iter().any(|s| now - *s <= WINDOW)
                || f.charging_from_empty())
    }

    /// Episode over: enough charge, guard turned off, or a connection that lasted.
    pub fn reset(&mut self) {
        *self = Self { up_since: self.up_since, bypass_until: self.bypass_until, ..Self::default() };
    }

    pub fn bypass(&mut self, now: Instant) {
        self.reset();
        self.bypass_until = Some(now + BYPASS);
    }

    pub fn deadline(&self) -> Option<Instant> {
        let settled = self.up_since.filter(|_| !self.short.is_empty() || self.probing_since.is_some());
        [
            self.held_since.map(|t| t + RETRY),
            settled.map(|t| t + SHORT),
            self.probing_since.filter(|_| self.up_since.is_none()).map(|t| t + RETRY),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// True when a hold has just run out and the device may try once.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.held_since.is_some_and(|t| now >= t + RETRY) {
            self.held_since = None;
            self.probing_since = Some(now);
            return true;
        }
        let lasted = self.up_since.is_some_and(|t| now >= t + SHORT);
        let quiet = self.up_since.is_none() && self.probing_since.is_some_and(|t| now >= t + RETRY);
        if !self.held() && (lasted || quiet) {
            self.reset();
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn facts(level: Option<(u8, bool)>) -> Facts {
        let reading = level.map(|(level, charging)| Battery { level, charging });
        Facts { enabled: true, level: 10, reading, browns_out: true }
    }

    fn flap(g: &mut Guard, start: Instant, secs: u32, f: Facts) -> Verdict {
        g.connected(start);
        g.dropped(start + S * secs, false, f)
    }

    #[test]
    fn three_short_connections_hold() {
        let (mut g, t) = (Guard::default(), Instant::now());
        assert_eq!(flap(&mut g, t, 10, facts(None)), Verdict::Fine);
        assert_eq!(flap(&mut g, t + S * 30, 44, facts(None)), Verdict::Fine);
        assert_eq!(flap(&mut g, t + S * 100, 10, facts(None)), Verdict::Hold { tell: true });
    }

    #[test]
    fn long_or_spread_out_connections_do_not() {
        let (mut g, t) = (Guard::default(), Instant::now());
        for i in 0..6 {
            assert_eq!(flap(&mut g, t + S * 100 * i, 10, facts(None)), Verdict::Fine, "too far apart");
        }
        let (mut g, t) = (Guard::default(), Instant::now());
        for i in 0..3 {
            assert_eq!(flap(&mut g, t + S * 50 * i, 45, facts(None)), Verdict::Fine, "45 s is not short");
        }
    }

    #[test]
    fn one_drop_is_enough_when_charging_from_empty() {
        let t = Instant::now();
        assert_eq!(flap(&mut Guard::default(), t, 5, facts(Some((3, true)))), Verdict::Hold { tell: true });
        assert_eq!(flap(&mut Guard::default(), t, 5, facts(Some((3, false)))), Verdict::Fine);
        assert_eq!(flap(&mut Guard::default(), t, 5, facts(Some((10, true)))), Verdict::Fine);
        assert_eq!(flap(&mut Guard::default(), t, 60, facts(Some((3, true)))), Verdict::Fine);
        let pods = Facts { browns_out: false, ..facts(Some((3, true))) };
        assert_eq!(flap(&mut Guard::default(), t, 5, pods), Verdict::Fine);
        assert!(!Guard::default().suspicious(t, pods));
    }

    #[test]
    fn enough_charge_expected_drops_and_disabled_never_hold() {
        let t = Instant::now();
        for (f, expected) in [
            (facts(Some((60, false))), false),
            (facts(None), true),
            (Facts { enabled: false, ..facts(None) }, false),
        ] {
            let mut g = Guard::default();
            for i in 0..5 {
                g.connected(t + S * 10 * i);
                assert_eq!(g.dropped(t + S * (10 * i + 5), expected, f), Verdict::Fine);
            }
        }
    }

    #[test]
    fn tries_once_after_a_while_and_holds_again_silently() {
        let (mut g, t) = (Guard::default(), Instant::now());
        flap(&mut g, t, 5, facts(Some((1, true))));
        assert!(!g.tick(t + RETRY));
        let t = t + RETRY + S * 5;
        assert!(g.tick(t));
        assert!(!g.held());
        assert_eq!(flap(&mut g, t + S, 5, facts(None)), Verdict::Hold { tell: false });
        // Second try sticks: the episode is over.
        let t = t + RETRY + S * 60;
        assert!(g.tick(t));
        g.connected(t);
        assert!(!g.tick(t + SHORT));
        assert_eq!(g.dropped(t + SHORT * 2, false, facts(None)), Verdict::Fine);
        assert!(!g.suspicious(t + SHORT * 2, facts(None)));
    }

    #[test]
    fn bypass_lasts_ten_minutes() {
        let (mut g, t) = (Guard::default(), Instant::now());
        g.bypass(t);
        let low = facts(Some((1, true)));
        assert_eq!(flap(&mut g, t + S, 5, low), Verdict::Fine);
        assert!(!g.suspicious(t + S, low));
        assert_eq!(flap(&mut g, t + BYPASS, 5, low), Verdict::Hold { tell: true });
    }
}
