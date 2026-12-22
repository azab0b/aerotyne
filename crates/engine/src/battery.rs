//! Time left, and when a battery level is worth a notice.
use model::{Batteries, Battery};
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

const MIN_SPAN: Duration = Duration::from_secs(5 * 60);
const MAX_SPAN: Duration = Duration::from_secs(90 * 60);
const MIN_DROP: u8 = 2;
const MAX_MINUTES: u64 = 40 * 60;
const CRITICAL: u8 = 10;

/// Discharge history of the part that will run out first.
#[derive(Debug, Default)]
pub struct Discharge {
    current: Option<u8>,
    /// Moments at which the level changed. The first level seen is not one: it was already partly used.
    steps: VecDeque<(Instant, u8)>,
}

impl Discharge {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Returns the estimated minutes left.
    pub fn sample(&mut self, now: Instant, b: &Batteries) -> Option<u32> {
        let level = [b.left, b.right, b.headset].into_iter().flatten().filter(|b| !b.charging).map(|b| b.level).min();
        let Some(level) = level else {
            self.clear();
            return None;
        };
        match self.current {
            Some(c) if c == level => {}
            // A step this small and downwards is discharge; anything else is another pod or a charge.
            Some(c) if level < c && c - level <= 5 => self.steps.push_back((now, level)),
            Some(_) => self.steps.clear(),
            None => {}
        }
        self.current = Some(level);
        while self.steps.len() > 2 && now - self.steps[0].0 > MAX_SPAN {
            self.steps.pop_front();
        }
        let ((t0, l0), (t1, l1)) = (*self.steps.front()?, *self.steps.back()?);
        let (span, drop) = (t1 - t0, l0 - l1);
        if span < MIN_SPAN || drop < MIN_DROP {
            return None;
        }
        let left = (span.as_secs() * l1 as u64 / drop as u64).saturating_sub((now - t1).as_secs());
        Some((left / 60).min(MAX_MINUTES) as u32)
    }
}

/// Remembers which warnings this discharge cycle has already had.
#[derive(Debug, Default)]
pub struct Alerts {
    warned_low: bool,
    warned_critical: bool,
    /// Has been below full since the last "fully charged".
    was_used: bool,
}

impl Alerts {
    /// Level to warn about. `threshold` 0 turns warnings off.
    pub fn low(&mut self, b: &Batteries, threshold: u8) -> Option<u8> {
        let Battery { level, charging } = b.lowest()?;
        // Clearly recharged: a new cycle. The gap keeps a pod hopping in and out of its case from nagging.
        let recharged = |t: u8| level > t.saturating_add(10).min(99);
        self.warned_low &= !recharged(threshold);
        self.warned_critical &= !recharged(CRITICAL);
        if threshold == 0 || charging {
            return None;
        }
        let low = level <= threshold && !self.warned_low;
        let critical = level <= CRITICAL.min(threshold) && !self.warned_critical;
        self.warned_low |= low;
        self.warned_critical |= critical;
        (low || critical).then_some(level)
    }

    pub fn full(&mut self, b: &Batteries) -> bool {
        let Some(lowest) = b.lowest() else { return false };
        self.was_used |= lowest.level <= 95;
        lowest.level >= 100 && std::mem::take(&mut self.was_used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(level: u8, charging: bool) -> Batteries {
        Batteries { headset: Some(Battery { level, charging }), ..Default::default() }
    }

    #[test]
    fn estimates_from_steady_discharge() {
        let (mut d, t) = (Discharge::default(), Instant::now());
        let min = Duration::from_secs(60);
        assert_eq!(d.sample(t, &at(50, false)), None);
        assert_eq!(d.sample(t + min * 3, &at(49, false)), None);
        assert_eq!(d.sample(t + min * 9, &at(48, false)), None);
        assert_eq!(d.sample(t + min * 15, &at(47, false)), Some(47 * 6));
        assert_eq!(d.sample(t + min * 17, &at(47, false)), Some(47 * 6 - 2));
        assert_eq!(d.sample(t + min * 18, &at(48, true)), None);
        assert_eq!(d.sample(t + min * 19, &at(48, false)), None, "charging starts over");
    }

    #[test]
    fn warns_once_per_threshold_and_cycle() {
        let mut a = Alerts::default();
        let mut run = |levels: &[(u8, bool)]| -> Vec<u8> {
            levels.iter().filter_map(|&(l, c)| a.low(&at(l, c), 20)).collect()
        };
        assert_eq!(run(&[(25, false), (20, false), (19, false), (11, false), (10, false), (9, false)]), [20, 10]);
        assert_eq!(run(&[(9, true), (15, true), (15, false), (12, false)]), [0u8; 0], "short top-up");
        assert_eq!(run(&[(80, true), (80, false), (5, false), (4, false)]), [5], "both at once is one notice");
        assert_eq!(Alerts::default().low(&at(1, false), 0), None);
        assert_eq!(Alerts::default().low(&at(8, false), 5), None);
    }

    #[test]
    fn full_only_after_use() {
        let mut a = Alerts::default();
        assert!(!a.full(&at(100, true)), "was full when we first looked");
        assert!(!a.full(&at(60, true)));
        assert!(a.full(&at(100, true)));
        assert!(!a.full(&at(100, true)));
    }
}
