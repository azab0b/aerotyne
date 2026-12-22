//! Which media players exist and what they do. No I/O.
//!
//! Keyed by unique bus name: one program may own several MPRIS names.
use model::AudioEvent;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub const PREFIX: &str = "org.mpris.MediaPlayer2";
/// Browsers flip between states while they seek or load the next video.
const SETTLE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl Status {
    pub fn parse(s: &str) -> Self {
        match s {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }
}

#[derive(Debug)]
struct Player {
    names: BTreeSet<String>,
    status: Status,
    can_pause: bool,
    /// Counts reports, to tell when a query was overtaken by a signal.
    reports: u64,
    /// Whether we consider it playing, after flapping is filtered out.
    playing: bool,
    /// When a differing `status` becomes `playing`.
    settles: Option<Instant>,
}

/// Ask this player for its state and pass the answer to `Players::answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub owner: String,
    /// It was there before us, so playing already is not news.
    pub existing: bool,
    reports: u64,
}

#[derive(Debug, Default)]
pub struct Players {
    players: BTreeMap<String, Player>,
    /// Owners `pause` has paused.
    paused: BTreeSet<String>,
}

impl Players {
    /// playerctld repeats the state of whichever player is active, and KDE Connect the players of
    /// a phone. The Plasma browser integration doubles the browser's own player, but may be the
    /// only one, and pausing the same tab twice does no harm.
    fn ignored(name: &str) -> bool {
        let Some(player) = name.strip_prefix(PREFIX).and_then(|n| n.strip_prefix('.')) else { return true };
        player.split('.').next().is_some_and(|p| p == "playerctld" || p == "kdeconnect")
    }

    pub fn appeared(&mut self, name: &str, owner: &str, existing: bool) -> Option<Query> {
        if Self::ignored(name) {
            return None;
        }
        let known = self.players.contains_key(owner);
        let player = self.players.entry(owner.into()).or_insert_with(|| Player {
            names: BTreeSet::new(),
            status: Status::default(),
            can_pause: true,
            reports: 0,
            playing: false,
            settles: None,
        });
        player.names.insert(name.into());
        (!known).then(|| Query { owner: owner.into(), existing, reports: player.reports })
    }

    pub fn vanished(&mut self, name: &str, owner: &str) -> Option<AudioEvent> {
        let player = self.players.get_mut(owner)?;
        player.names.remove(name);
        if !player.names.is_empty() {
            return None;
        }
        let was_playing = player.playing;
        self.players.remove(owner);
        self.paused.remove(owner);
        (was_playing && !self.any_playing()).then_some(AudioEvent::PlaybackStopped)
    }

    pub fn query(&self, owner: &str) -> Option<Query> {
        let reports = self.players.get(owner)?.reports;
        Some(Query { owner: owner.into(), existing: false, reports })
    }

    pub fn answer(&mut self, query: &Query, status: Status, can_pause: Option<bool>, now: Instant) {
        let Some(player) = self.players.get_mut(&query.owner) else { return };
        if let Some(can_pause) = can_pause {
            player.can_pause = can_pause;
        }
        if player.reports != query.reports {
            return;
        }
        if query.existing {
            player.status = status;
            player.playing = status == Status::Playing;
        } else {
            self.report(&query.owner, Some(status), None, now);
        }
    }

    pub fn report(&mut self, owner: &str, status: Option<Status>, can_pause: Option<bool>, now: Instant) {
        let Some(player) = self.players.get_mut(owner) else { return };
        if let Some(can_pause) = can_pause {
            player.can_pause = can_pause;
        }
        let Some(status) = status else { return };
        player.reports += 1;
        let before = std::mem::replace(&mut player.status, status);
        if before == status {
            return;
        }
        // The user resumed or stopped it, so it is no longer ours to resume.
        if status == Status::Playing || (before, status) == (Status::Paused, Status::Stopped) {
            self.paused.remove(owner);
        }
        let changed = player.playing != (status == Status::Playing);
        player.settles = changed.then(|| player.settles.unwrap_or(now + SETTLE));
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.players.values().filter_map(|p| p.settles).min()
    }

    pub fn settle(&mut self, now: Instant) -> Option<AudioEvent> {
        if self.next_deadline().is_none_or(|at| at > now) {
            return None;
        }
        let was_playing = self.any_playing();
        let mut started = false;
        // Take along those that are nearly due: a browser and its Plasma twin start together.
        for player in self.players.values_mut().filter(|p| p.settles.is_some_and(|at| at <= now + SETTLE / 2)) {
            player.settles = None;
            player.playing = player.status == Status::Playing;
            started |= player.playing;
        }
        if started {
            Some(AudioEvent::PlaybackStarted)
        } else {
            (was_playing && !self.any_playing()).then_some(AudioEvent::PlaybackStopped)
        }
    }

    /// Owners to pause now. Adds to those paused earlier.
    pub fn pause(&mut self) -> Vec<String> {
        let playing: Vec<String> = self.players.iter()
            .filter(|(_, p)| p.status == Status::Playing && p.can_pause)
            .map(|(owner, _)| owner.clone())
            .collect();
        self.paused.extend(playing.iter().cloned());
        playing
    }

    /// Owners to resume now.
    pub fn resume(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.paused)
    }

    /// The bus went away, and all players with it.
    pub fn reset(&mut self) -> Option<AudioEvent> {
        let was_playing = self.any_playing();
        *self = Self::default();
        was_playing.then_some(AudioEvent::PlaybackStopped)
    }

    fn any_playing(&self) -> bool {
        self.players.values().any(|p| p.playing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioEvent::{PlaybackStarted, PlaybackStopped};
    use Status::*;

    const VLC: &str = "org.mpris.MediaPlayer2.vlc";

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn one(status: Status, now: Instant) -> Players {
        let mut p = Players::default();
        let query = p.appeared(VLC, ":1.5", true).unwrap();
        p.answer(&query, status, None, now);
        p
    }

    #[test]
    fn ignores_proxies() {
        let mut p = Players::default();
        assert_eq!(p.appeared("org.mpris.MediaPlayer2.playerctld", ":1.1", false), None);
        assert_eq!(p.appeared("org.mpris.MediaPlayer2.kdeconnect.mpris_000001", ":1.2", false), None);
        assert_eq!(p.appeared("org.mpris.MediaPlayer2x.vlc", ":1.3", false), None);
        assert!(p.appeared("org.mpris.MediaPlayer2.plasma-browser-integration", ":1.4", false).is_some());
    }

    #[test]
    fn already_playing_is_not_a_start() {
        let now = Instant::now();
        let mut p = one(Playing, now);
        assert_eq!(p.next_deadline(), None);
        p.report(":1.5", Some(Paused), None, now);
        assert_eq!(p.settle(now + ms(299)), None);
        assert_eq!(p.settle(now + ms(300)), Some(PlaybackStopped));
    }

    #[test]
    fn a_new_player_that_plays_is_a_start() {
        let now = Instant::now();
        let mut p = Players::default();
        let query = p.appeared(VLC, ":1.5", false).unwrap();
        p.answer(&query, Playing, None, now);
        assert_eq!(p.settle(now + ms(300)), Some(PlaybackStarted));
    }

    #[test]
    fn flapping_is_silent() {
        let now = Instant::now();
        let mut p = one(Playing, now);
        for i in 0..5 {
            p.report(":1.5", Some(Paused), None, now + ms(i * 200));
            p.report(":1.5", Some(Playing), None, now + ms(i * 200 + 100));
        }
        assert_eq!(p.next_deadline(), None);
        // Repeating the state with new metadata is no edge either.
        p.report(":1.5", Some(Playing), None, now + ms(2000));
        assert_eq!(p.next_deadline(), None);
    }

    #[test]
    fn twins_start_once() {
        let now = Instant::now();
        let mut p = one(Paused, now);
        p.appeared("org.mpris.MediaPlayer2.plasma-browser-integration", ":1.6", true);
        p.report(":1.5", Some(Playing), None, now);
        p.report(":1.6", Some(Playing), None, now + ms(20));
        assert_eq!(p.settle(now + ms(300)), Some(PlaybackStarted));
        assert_eq!(p.next_deadline(), None);
        p.report(":1.5", Some(Paused), None, now + ms(400));
        assert_eq!(p.settle(now + ms(700)), None);
        assert_eq!(p.vanished("org.mpris.MediaPlayer2.plasma-browser-integration", ":1.6"), Some(PlaybackStopped));
    }

    #[test]
    fn a_signal_beats_an_older_answer() {
        let now = Instant::now();
        let mut p = Players::default();
        let query = p.appeared(VLC, ":1.5", true).unwrap();
        p.report(":1.5", Some(Paused), None, now);
        p.answer(&query, Playing, None, now);
        assert!(p.pause().is_empty());
    }

    #[test]
    fn several_names_are_one_player() {
        let now = Instant::now();
        let mut p = one(Playing, now);
        assert_eq!(p.appeared("org.mpris.MediaPlayer2.vlc.instance7", ":1.5", false), None);
        assert_eq!(p.pause(), [":1.5"]);
        assert_eq!(p.vanished(VLC, ":1.5"), None);
        assert_eq!(p.vanished("org.mpris.MediaPlayer2.vlc.instance7", ":1.5"), Some(PlaybackStopped));
        assert!(p.resume().is_empty());
    }

    #[test]
    fn resumes_only_what_it_paused() {
        let now = Instant::now();
        let mut p = one(Playing, now);
        p.appeared("org.mpris.MediaPlayer2.mpv", ":1.6", true);
        assert_eq!(p.pause(), [":1.5"]);
        p.report(":1.5", Some(Paused), None, now);
        // Second pod out: nothing plays, but the first is not forgotten.
        assert!(p.pause().is_empty());
        assert_eq!(p.resume(), [":1.5".to_owned()].into());
        assert!(p.resume().is_empty());
    }

    #[test]
    fn leaves_players_alone_that_the_user_took_over() {
        let now = Instant::now();
        for last in [Playing, Stopped] {
            let mut p = one(Playing, now);
            p.pause();
            p.report(":1.5", Some(Paused), None, now);
            p.report(":1.5", Some(last), None, now);
            assert!(p.resume().is_empty(), "{last:?}");
        }
        // Players that answer Pause with Stopped are still ours.
        let mut p = one(Playing, now);
        p.pause();
        p.report(":1.5", Some(Stopped), None, now);
        assert_eq!(p.resume().len(), 1);
    }

    #[test]
    fn skips_players_that_cannot_pause() {
        let now = Instant::now();
        let mut p = one(Playing, now);
        p.report(":1.5", None, Some(false), now);
        assert!(p.pause().is_empty());
    }
}
