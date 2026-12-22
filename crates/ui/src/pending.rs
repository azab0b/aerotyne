//! Commands show their effect at once instead of after a round trip to the headphones.
//!
//! Each sent command stays laid over the incoming state until the state agrees with it, or for
//! `PATIENCE` when it never does (then the control visibly falls back to the truth). This is also
//! what keeps late echoes of earlier positions from fighting a slider.
use model::*;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(3);
/// Echoes of earlier values may still be on their way right after a command.
const SETTLE: Duration = Duration::from_millis(500);

/// The Bluetooth side tries for up to six rounds of its own before it gives up.
const POWER_PATIENCE: Duration = Duration::from_secs(6);

/// Turning Bluetooth on. Nothing in the state tells that it was asked for, or that it failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Power {
    #[default]
    Idle,
    Waiting(Instant),
    Failed,
}

impl Power {
    /// Returns when to call this again.
    pub fn update(&mut self, status: BluetoothStatus, now: Instant) -> Option<Instant> {
        if status != BluetoothStatus::PoweredOff {
            *self = Self::Idle;
        }
        let Self::Waiting(since) = *self else { return None };
        if now.duration_since(since) >= POWER_PATIENCE {
            *self = Self::Failed;
            return None;
        }
        Some(since + POWER_PATIENCE)
    }
}

#[derive(Default)]
pub struct Pending(Vec<(Command, Instant)>);

impl Pending {
    /// A newer command for the same thing replaces the older one.
    pub fn push(&mut self, c: Command, now: Instant) {
        self.0.retain(|(old, _)| !same_target(old, &c));
        self.0.push((c, now));
    }

    /// Lays the outstanding commands over `state`. Returns when to call this again even if no new
    /// state arrives: an unanswered command has to give way by then.
    pub fn overlay(&mut self, state: &mut AppState, now: Instant) -> Option<Instant> {
        self.0.retain(|(c, at)| {
            let age = now.duration_since(*at);
            let agreed = {
                let mut probe = state.clone();
                apply(&mut probe, c);
                probe == *state
            };
            age < match agreed {
                true if is_link(c) => Duration::ZERO,
                true => SETTLE,
                false => PATIENCE,
            }
        });
        for (c, _) in &self.0 {
            apply(state, c);
        }
        self.0.iter().map(|(_, at)| *at + PATIENCE).min()
    }
}

fn target(c: &Command) -> (&str, Option<Control>) {
    match c {
        Command::SetControl(a, k, _) => (a, Some(*k)),
        Command::Connect(a) | Command::ConnectAnyway(a) | Command::Disconnect(a)
        | Command::SetListeningMode(a, _) | Command::CycleListeningMode(a) | Command::Rename(a, _)
        | Command::SetHeartRate(a, _) | Command::SetVolume(a, _) | Command::SetProfile(a, _)
        | Command::MakeDefaultOutput(a) | Command::SetDeviceConfig(a, _) => (a, None),
        Command::SetSettings(_) | Command::PowerOnBluetooth => ("", None),
    }
}

fn is_link(c: &Command) -> bool {
    matches!(c, Command::Connect(_) | Command::ConnectAnyway(_) | Command::Disconnect(_))
}

fn same_target(a: &Command, b: &Command) -> bool {
    target(a) == target(b)
        && (std::mem::discriminant(a) == std::mem::discriminant(b) || (is_link(a) && is_link(b)))
}

/// The state right after `c` took effect, as far as that is predictable.
fn apply(s: &mut AppState, c: &Command) {
    if let Command::SetSettings(new) = c {
        s.settings = new.clone();
        return;
    }
    let addr = target(c).0;
    let Some(d) = s.devices.iter_mut().find(|d| d.addr == addr) else { return };
    match c {
        // Only forwards: once the state has moved past the request, it has been answered.
        Command::Connect(_) if d.link == Link::Disconnected => d.link = Link::Connecting,
        Command::ConnectAnyway(_) if matches!(d.link, Link::OnHold | Link::Disconnected) => {
            d.link = Link::Connecting;
        }
        Command::Disconnect(_) if d.link == Link::Connected => d.link = Link::Disconnecting,
        Command::SetListeningMode(_, m) => d.listening_mode = Some(*m),
        Command::SetControl(_, k, v) => {
            d.controls.insert(*k, *v);
        }
        Command::Rename(_, n) => d.name = n.clone(),
        Command::SetHeartRate(_, true) if d.heart_rate.status == HeartRateStatus::Off => {
            d.heart_rate = HeartRate { status: HeartRateStatus::Starting, ..Default::default() };
        }
        Command::SetHeartRate(_, false) => d.heart_rate = HeartRate::default(),
        Command::SetDeviceConfig(_, new) => d.config = new.clone(),
        Command::SetVolume(_, v) => {
            if let Some(a) = &mut d.audio {
                (a.volume, a.muted) = (Some(*v), false);
            }
        }
        Command::SetProfile(_, id) => {
            if let Some(a) = &mut d.audio {
                a.active_profile = id.clone();
            }
        }
        Command::MakeDefaultOutput(_) => {
            if let Some(a) = &mut d.audio {
                a.is_default_output = true;
            }
        }
        _ => {}
    }
}

/// Limits a slider drag to one command per `EVERY`; the last position always goes out.
pub struct Throttle<T> {
    last: Option<Instant>,
    waiting: Option<T>,
}

impl<T> Default for Throttle<T> {
    fn default() -> Self {
        Self { last: None, waiting: None }
    }
}

impl<T> Throttle<T> {
    pub const EVERY: Duration = Duration::from_millis(50);

    /// Returns `value` when it may go out now, else keeps it for [`Self::flush`].
    pub fn offer(&mut self, value: T, now: Instant) -> Option<T> {
        if self.last.is_some_and(|t| now.duration_since(t) < Self::EVERY) {
            self.waiting = Some(value);
            return None;
        }
        self.last = Some(now);
        self.waiting = None;
        Some(value)
    }

    /// The drag is over and `now` its last command went out: nothing is left to flush.
    pub fn finish(&mut self, now: Instant) {
        (self.last, self.waiting) = (Some(now), None);
    }

    pub fn flush(&mut self, now: Instant) -> Option<T> {
        let v = self.waiting.take()?;
        self.last = Some(now);
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        let d = DeviceState {
            addr: "A".into(),
            link: Link::Connected,
            audio: Some(AudioState { volume: Some(10), ..Default::default() }),
            ..Default::default()
        };
        AppState { devices: vec![d], ..Default::default() }
    }
    fn volume(p: &mut Pending, reported: u8, at: Instant) -> Option<u8> {
        let mut s = state();
        s.devices[0].audio.as_mut().unwrap().volume = Some(reported);
        p.overlay(&mut s, at);
        s.devices[0].audio.as_ref().unwrap().volume
    }

    #[test]
    fn slider_ignores_late_echoes_then_follows_the_state() {
        let (mut p, t) = (Pending::default(), Instant::now());
        let ms = Duration::from_millis;
        p.push(Command::SetVolume("A".into(), 30), t);
        p.push(Command::SetVolume("A".into(), 50), t + ms(50));
        assert_eq!(volume(&mut p, 10, t + ms(60)), Some(50));
        assert_eq!(volume(&mut p, 50, t + ms(70)), Some(50));
        assert_eq!(volume(&mut p, 30, t + ms(80)), Some(50), "late echo of the first command");
        assert_eq!(volume(&mut p, 50, t + ms(900)), Some(50));
        assert_eq!(volume(&mut p, 20, t + ms(901)), Some(20), "changed elsewhere after we agreed");
    }

    #[test]
    fn unanswered_commands_give_way() {
        let (mut p, t) = (Pending::default(), Instant::now());
        p.push(Command::SetVolume("A".into(), 50), t);
        let again = p.overlay(&mut state(), t).unwrap();
        assert_eq!(again, t + PATIENCE);
        assert_eq!(volume(&mut p, 10, again), Some(10));
        assert_eq!(p.overlay(&mut state(), again), None);
    }

    #[test]
    fn link_moves_forward_only() {
        let (mut p, t) = (Pending::default(), Instant::now());
        p.push(Command::Connect("A".into()), t);
        p.push(Command::Disconnect("A".into()), t);
        assert_eq!(p.0.len(), 1);
        let mut s = state();
        p.overlay(&mut s, t);
        assert_eq!(s.devices[0].link, Link::Disconnecting);
        let mut s = state();
        s.devices[0].link = Link::Disconnected;
        p.overlay(&mut s, t);
        assert_eq!(s.devices[0].link, Link::Disconnected);

        // A failure right after "Connecting" is not painted over.
        p.push(Command::Connect("A".into()), t);
        for (reported, shown) in [(Link::Disconnected, Link::Connecting), (Link::Connecting, Link::Connecting),
            (Link::Disconnected, Link::Disconnected)] {
            s.devices[0].link = reported;
            p.overlay(&mut s, t);
            assert_eq!(s.devices[0].link, shown);
        }
    }

    #[test]
    fn power_on_waits_then_fails() {
        let t = Instant::now();
        let (mut p, off) = (Power::Waiting(t), BluetoothStatus::PoweredOff);
        assert_eq!(p.update(off, t), Some(t + POWER_PATIENCE));
        assert_eq!(p, Power::Waiting(t));
        assert_eq!(p.update(off, t + POWER_PATIENCE), None);
        assert_eq!(p, Power::Failed);
        p = Power::Waiting(t);
        assert_eq!(p.update(BluetoothStatus::Ready, t), None);
        assert_eq!(p.update(off, t), None);
        assert_eq!(p, Power::Idle, "switched off again later");
    }

    #[test]
    fn different_controls_do_not_replace_each_other() {
        let (mut p, t) = (Pending::default(), Instant::now());
        p.push(Command::SetControl("A".into(), Control::OneBudAnc, 1), t);
        p.push(Command::SetControl("A".into(), Control::AllowOff, 2), t);
        let mut s = state();
        p.overlay(&mut s, t);
        assert_eq!(s.devices[0].controls.len(), 2);
    }

    #[test]
    fn throttle_sends_first_and_last() {
        let (mut th, t) = (Throttle::default(), Instant::now());
        let ms = Duration::from_millis;
        assert_eq!(th.offer(1, t), Some(1));
        assert_eq!(th.offer(2, t + ms(10)), None);
        assert_eq!(th.offer(3, t + ms(20)), None);
        assert_eq!(th.flush(t + ms(50)), Some(3));
        assert_eq!(th.flush(t + ms(51)), None);
        assert_eq!(th.offer(4, t + ms(101)), Some(4));
    }
}
