//! What the sound server told us, and what to ask of it. No I/O, so all of it can be tested.
use model::*;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// 100 % on PulseAudio's scale (`PA_VOLUME_NORM`).
pub const NORM: u32 = 0x10000;
const DUCK_PERCENT: u32 = 25;
const MAX_PERCENT: u32 = 150;
/// Headsets round to 1/127 steps, so what we set is not exactly what we read back.
const VOLUME_SLACK: u32 = NORM / 50;
/// How long a `MakeDefault` waits for the sink, which appears a moment after a profile change.
const DEFAULT_WAIT: Duration = Duration::from_secs(10);
/// The session manager restores the stored (ducked) volume some time after the sink appears.
const RESTORE_WAIT: Duration = Duration::from_secs(5);

const OFF: &str = "off";

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub index: u32,
    pub addr: Addr,
    pub profiles: Vec<AudioProfile>,
    pub active: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sink {
    pub index: u32,
    pub addr: Addr,
    pub name: String,
    /// One raw volume per channel.
    pub volume: Vec<u32>,
    pub muted: bool,
    /// `api.bluez5.codec`, for servers that leave the codec out of the profile description.
    pub codec: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Profile { card: u32, profile: String },
    Volume { sink: u32, channels: Vec<u32> },
    Unmute { sink: u32 },
    DefaultSink(String),
}

#[derive(Debug)]
struct Duck {
    original: Vec<u32>,
    ducked: Vec<u32>,
    /// Restore as soon as the sink is there.
    over: bool,
    /// Set when the sink came back: from then on the volume counts as the user's own.
    give_up: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct Cards {
    cards: BTreeMap<u32, Card>,
    sinks: BTreeMap<u32, Sink>,
    /// Volumes we asked for, until the server reports something newer. Commands in quick
    /// succession build on these; the user interface only sees what the server confirmed.
    sent: BTreeMap<Addr, Vec<u32>>,
    /// Profile asked for, until the card has it. Going back to the old one meanwhile is a change too.
    switching: BTreeMap<Addr, String>,
    default_sink: Option<String>,
    /// Initial listing is complete; before that we would report half-filled states.
    loaded: bool,
    reported: BTreeMap<Addr, AudioState>,
    ducks: BTreeMap<Addr, Duck>,
    /// Last audible volume, because at zero the channel balance is lost.
    audible: BTreeMap<Addr, Vec<u32>>,
    want_default: Option<(Addr, Instant)>,
}

impl Cards {
    pub fn set_card(&mut self, card: Card) {
        if self.switching.get(&card.addr) == Some(&card.active) {
            self.switching.remove(&card.addr);
        }
        self.cards.insert(card.index, card);
    }

    pub fn remove_card(&mut self, index: u32) {
        if let Some(card) = self.cards.remove(&index) {
            self.switching.remove(&card.addr);
        }
    }

    pub fn set_default_sink(&mut self, name: Option<String>) {
        self.default_sink = name;
    }

    pub fn set_loaded(&mut self, loaded: bool) {
        self.loaded = loaded;
    }

    #[must_use]
    pub fn set_sink(&mut self, sink: Sink, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        if loudest(&sink.volume) > 0 {
            self.audible.insert(sink.addr.clone(), sink.volume.clone());
        }
        if self.want_default.as_ref().is_some_and(|(addr, _)| *addr == sink.addr)
            && let Some((_, until)) = self.want_default.take()
            && now < until
        {
            actions.push(Action::DefaultSink(sink.name.clone()));
        }
        let addr = sink.addr.clone();
        self.sent.remove(&addr);
        self.sinks.insert(sink.index, sink);

        if let Some(duck) = self.ducks.get_mut(&addr).filter(|d| d.over) {
            let give_up = *duck.give_up.get_or_insert(now + RESTORE_WAIT);
            let (original, ducked) = (duck.original.clone(), duck.ducked.clone());
            if now >= give_up {
                self.ducks.remove(&addr);
            } else if self.sink(&addr).is_some_and(|s| near(&s.volume, &ducked)) {
                // Stays on watch, as the session manager may still undo this.
                actions.extend(self.send_volume(&addr, original));
            }
        }
        actions
    }

    pub fn remove_sink(&mut self, index: u32) {
        let Some(sink) = self.sinks.remove(&index) else { return };
        self.sent.remove(&sink.addr);
        if self.sink(&sink.addr).is_none()
            && let Some(duck) = self.ducks.get_mut(&sink.addr)
        {
            duck.over = true;
            duck.give_up = None;
        }
    }

    /// The server went away.
    pub fn reset(&mut self) {
        self.cards.clear();
        self.sinks.clear();
        self.sent.clear();
        self.switching.clear();
        self.default_sink = None;
        for duck in self.ducks.values_mut() {
            duck.over = true;
            duck.give_up = None;
        }
    }

    /// Changes since the last call.
    pub fn changes(&mut self) -> Vec<AudioEvent> {
        if !self.loaded {
            return Vec::new();
        }
        let current: BTreeMap<Addr, AudioState> =
            self.cards.values().map(|c| (c.addr.clone(), self.state(c))).collect();
        let removed = self.reported.keys().filter(|a| !current.contains_key(*a))
            .map(|a| AudioEvent::CardRemoved(a.clone()));
        let changed = current.iter().filter(|(a, s)| self.reported.get(*a) != Some(s))
            .map(|(a, s)| AudioEvent::Card(a.clone(), s.clone()));
        let events = removed.chain(changed).collect();
        self.reported = current;
        events
    }

    #[must_use]
    pub fn command(&mut self, command: AudioCommand, now: Instant) -> Vec<Action> {
        match command {
            AudioCommand::SetProfile(addr, profile) => self.set_profile(&addr, profile),
            AudioCommand::Release(addr) => {
                if self.want_default.as_ref().is_some_and(|(a, _)| *a == addr) {
                    self.want_default = None;
                }
                self.set_profile(&addr, OFF.into())
            }
            AudioCommand::SetVolume(addr, percent) => self.set_volume(&addr, percent),
            AudioCommand::MakeDefault(addr) => match self.sink(&addr) {
                Some(sink) => {
                    let name = sink.name.clone();
                    self.want_default = None;
                    vec![Action::DefaultSink(name)]
                }
                None => {
                    self.want_default = Some((addr, now + DEFAULT_WAIT));
                    Vec::new()
                }
            },
            AudioCommand::Duck(addr, true) => self.start_duck(addr),
            AudioCommand::Duck(addr, false) => self.end_duck(&addr),
            AudioCommand::PausePlayers | AudioCommand::ResumePlayers | AudioCommand::ForgetPaused => Vec::new(),
        }
    }

    /// Undo everything temporary before quitting.
    #[must_use]
    pub fn finish(&mut self) -> Vec<Action> {
        let ducked: Vec<Addr> = self.ducks.keys().cloned().collect();
        ducked.iter().flat_map(|addr| self.end_duck(addr)).collect()
    }

    fn sink(&self, addr: &str) -> Option<&Sink> {
        self.sinks.values().find(|s| s.addr == addr)
    }

    fn volume(&self, sink: &Sink) -> Vec<u32> {
        self.sent.get(&sink.addr).unwrap_or(&sink.volume).clone()
    }

    fn state(&self, card: &Card) -> AudioState {
        let sink = self.sink(&card.addr);
        let mut profiles = card.profiles.clone();
        if let Some(codec) = sink.and_then(|s| s.codec.as_deref())
            && let Some(p) = profiles.iter_mut().find(|p| p.id == card.active)
            && p.codec == unknown_codec()
        {
            p.codec = codec_from_label(&codec.replace('_', "-"));
        }
        AudioState {
            profiles,
            active_profile: card.active.clone(),
            volume: sink.map(|s| to_percent(&s.volume)),
            muted: sink.is_some_and(|s| s.muted),
            is_default_output: sink.is_some_and(|s| self.default_sink.as_ref() == Some(&s.name)),
        }
    }

    fn set_profile(&mut self, addr: &str, profile: String) -> Vec<Action> {
        let Some(card) = self.cards.values().find(|c| c.addr == addr) else {
            log::debug!("no sound card for the device, profile {profile} not set");
            return Vec::new();
        };
        if card.active == profile && !self.switching.contains_key(addr) {
            return Vec::new();
        }
        if profile != OFF && !card.profiles.iter().any(|p| p.id == profile) {
            log::warn!("the sound card has no profile {profile}");
            return Vec::new();
        }
        let card = card.index;
        self.switching.insert(addr.into(), profile.clone());
        // The sink is about to go, and the server would remember the ducked volume.
        let mut actions = self.end_duck(addr);
        actions.push(Action::Profile { card, profile });
        actions
    }

    fn set_volume(&mut self, addr: &str, percent: u8) -> Vec<Action> {
        // The user has taken over.
        self.ducks.remove(addr);
        let Some(sink) = self.sink(addr) else { return Vec::new() };
        let (index, muted) = (sink.index, sink.muted);
        let mut basis = self.volume(sink);
        if loudest(&basis) == 0
            && let Some(audible) = self.audible.get(addr).filter(|v| v.len() == basis.len())
        {
            basis.clone_from(audible);
        }
        let channels = scale(&basis, from_percent(u32::from(percent).min(MAX_PERCENT)));
        let mut actions = self.send_volume(addr, channels);
        if muted && percent > 0 {
            actions.push(Action::Unmute { sink: index });
        }
        actions
    }

    fn start_duck(&mut self, addr: Addr) -> Vec<Action> {
        let Some(mut original) = self.sink(&addr).map(|s| self.volume(s)) else { return Vec::new() };
        match self.ducks.remove(&addr) {
            Some(duck) if !duck.over => {
                self.ducks.insert(addr, duck);
                return Vec::new();
            }
            Some(duck) if near(&original, &duck.ducked) => original = duck.original,
            _ => {}
        }
        // An absolute level, as a quarter of an already low volume would be silence.
        let target = from_percent(DUCK_PERCENT);
        if loudest(&original) <= target {
            return Vec::new();
        }
        let ducked = scale(&original, target);
        self.ducks.insert(addr.clone(), Duck { original, ducked: ducked.clone(), over: false, give_up: None });
        self.send_volume(&addr, ducked)
    }

    fn end_duck(&mut self, addr: &str) -> Vec<Action> {
        let Some(current) = self.sink(addr).map(|s| self.volume(s)) else {
            if let Some(duck) = self.ducks.get_mut(addr) {
                duck.over = true;
            }
            return Vec::new();
        };
        let Some(duck) = self.ducks.remove(addr) else { return Vec::new() };
        // Near the original also counts as untouched: our own change may not have been echoed yet.
        if !near(&current, &duck.ducked) && !near(&current, &duck.original) {
            return Vec::new();
        }
        let channels = if current.len() == duck.original.len() {
            duck.original
        } else {
            scale(&current, loudest(&duck.original))
        };
        self.send_volume(addr, channels)
    }

    fn send_volume(&mut self, addr: &str, channels: Vec<u32>) -> Vec<Action> {
        let Some(sink) = self.sink(addr).map(|s| s.index) else { return Vec::new() };
        self.sent.insert(addr.into(), channels.clone());
        vec![Action::Volume { sink, channels }]
    }
}

fn loudest(channels: &[u32]) -> u32 {
    channels.iter().copied().max().unwrap_or(0)
}

fn from_percent(percent: u32) -> u32 {
    (percent * NORM + 50) / 100
}

fn to_percent(channels: &[u32]) -> u8 {
    let percent = (u64::from(loudest(channels)) * 100 + u64::from(NORM) / 2) / u64::from(NORM);
    u8::try_from(percent).unwrap_or(u8::MAX)
}

/// Makes `target` the loudest channel and keeps the others in proportion.
fn scale(channels: &[u32], target: u32) -> Vec<u32> {
    let max = u64::from(loudest(channels));
    channels.iter()
        .map(|&c| match max {
            0 => target,
            _ => u32::try_from((u64::from(c) * u64::from(target) + max / 2) / max).unwrap_or(target),
        })
        .collect()
}

fn near(a: &[u32], b: &[u32]) -> bool {
    if a.len() == b.len() {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= VOLUME_SLACK)
    } else {
        loudest(a).abs_diff(loudest(b)) <= VOLUME_SLACK
    }
}

/// Address from a property (`AA:BB:..`) or an object name (`bluez_card.AA_BB_..`,
/// `bluez_output.AA_BB_...1`).
pub fn address(properties: impl IntoIterator<Item = Option<String>>, name: &str) -> Option<Addr> {
    let in_name = name.split_once('.').and_then(|(_, rest)| rest.get(..17)).map(str::to_owned);
    properties.into_iter().chain([in_name]).flatten().find_map(|s| {
        let s = s.replace('_', ":").to_ascii_uppercase();
        let ok = s.len() == 17
            && s.bytes().enumerate().all(|(i, b)| if i % 3 == 2 { b == b':' } else { b.is_ascii_hexdigit() });
        ok.then_some(s)
    })
}

/// `None` for profiles that play nothing on the device, such as "off".
pub fn profile(id: &str, description: &str, sinks: u32, priority: u32) -> Option<AudioProfile> {
    (sinks > 0 && id != OFF).then(|| AudioProfile { id: id.into(), codec: codec(id, description), priority })
}

fn unknown_codec() -> Codec {
    Codec::Other("Unknown".into())
}

fn codec(id: &str, description: &str) -> Codec {
    let label = codec_label(description);
    if id.starts_with("headset") || id.starts_with("handsfree") {
        return Codec::Call(label.unwrap_or("Unknown").into());
    }
    label.map_or_else(unknown_codec, codec_from_label)
}

fn codec_from_label(label: &str) -> Codec {
    match label.to_ascii_uppercase().as_str() {
        "AAC" => Codec::Aac,
        "SBC" => Codec::Sbc,
        "SBC-XQ" => Codec::SbcXq,
        _ => Codec::Other(label.into()),
    }
}

/// "High Fidelity Playback (A2DP Sink, codec AAC)" gives "AAC".
fn codec_label(description: &str) -> Option<&str> {
    if let Some((_, rest)) = description.rsplit_once("codec ") {
        return Some(rest.trim_end().trim_end_matches(')')).filter(|l| !l.is_empty());
    }
    // The sentence is translated, the codec names are not. Longer names first.
    const KNOWN: [&str; 14] = [
        "aptX LL-Duplex", "aptX LL", "aptX HD", "aptX", "SBC-XQ", "LC3-SWB", "LC3", "LDAC", "mSBC",
        "CVSD", "AAC-ELD", "AAC", "SBC", "Opus",
    ];
    KNOWN.into_iter().find(|codec| description.contains(codec))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "AA:BB:CC:DD:EE:FF";

    fn card(active: &str) -> Card {
        let profiles = [
            profile(OFF, "Off", 0, 0),
            profile("a2dp-sink-sbc", "High Fidelity Playback (A2DP Sink, codec SBC)", 1, 129),
            profile("a2dp-sink", "High Fidelity Playback (A2DP Sink, codec AAC)", 1, 130),
        ];
        Card { index: 7, addr: A.into(), profiles: profiles.into_iter().flatten().collect(), active: active.into() }
    }

    fn sink(volume: &[u32]) -> Sink {
        Sink {
            index: 9,
            addr: A.into(),
            name: "bluez_output.AA_BB_CC_DD_EE_FF.1".into(),
            volume: volume.into(),
            muted: false,
            codec: None,
        }
    }

    fn cards(volume: &[u32]) -> Cards {
        let mut cards = Cards::default();
        cards.set_card(card("a2dp-sink"));
        assert!(cards.set_sink(sink(volume), Instant::now()).is_empty());
        cards.set_loaded(true);
        cards.changes();
        cards
    }

    fn run(cards: &mut Cards, command: AudioCommand) -> Vec<Action> {
        cards.command(command, Instant::now())
    }

    fn set(channels: &[u32]) -> Vec<Action> {
        vec![Action::Volume { sink: 9, channels: channels.into() }]
    }

    #[test]
    fn codec_comes_from_the_description() {
        let codec_of = |id: &str, d: &str| profile(id, d, 1, 0).unwrap().codec;
        assert_eq!(codec_of("a2dp-sink", "High Fidelity Playback (A2DP Sink, codec AAC)"), Codec::Aac);
        assert_eq!(codec_of("a2dp-sink", "High Fidelity Playback (A2DP Sink, codec SBC)"), Codec::Sbc);
        assert_eq!(codec_of("a2dp-sink-sbc_xq", "High Fidelity Playback (A2DP Sink, codec SBC-XQ)"), Codec::SbcXq);
        assert_eq!(codec_of("a2dp-sink", "Hifi-toisto (A2DP-kohde, AAC-koodekki)"), Codec::Aac);
        assert_eq!(codec_of("a2dp-sink", "x (A2DP Sink, codec aptX HD)"), Codec::Other("aptX HD".into()));
        assert_eq!(codec_of("headset-head-unit", "Headset Head Unit (HSP/HFP, codec mSBC)"), Codec::Call("mSBC".into()));
        assert_eq!(codec_of("headset-head-unit", "Kuulokkeet (HSP/HFP, mSBC)"), Codec::Call("mSBC".into()));
        assert_eq!(codec_of("a2dp-sink", "High Fidelity Playback (A2DP Sink)"), unknown_codec());
        assert_eq!(profile("off", "Off", 0, 0), None);
    }

    #[test]
    fn sink_property_fills_in_a_missing_codec() {
        let mut cards = Cards::default();
        let profiles = profile("a2dp-sink", "High Fidelity Playback (A2DP Sink)", 1, 1).into_iter().collect();
        cards.set_card(Card { profiles, ..card("a2dp-sink") });
        let _ = cards.set_sink(Sink { codec: Some("sbc_xq".into()), ..sink(&[NORM]) }, Instant::now());
        cards.set_loaded(true);
        let [AudioEvent::Card(_, state)] = &cards.changes()[..] else { panic!() };
        assert_eq!(state.profiles[0].codec, Codec::SbcXq);
    }

    #[test]
    fn finds_the_address() {
        assert_eq!(address([None], "bluez_card.aa_bb_cc_dd_ee_ff").as_deref(), Some(A));
        assert_eq!(address([None], "bluez_output.AA_BB_CC_DD_EE_FF.1").as_deref(), Some(A));
        assert_eq!(address([Some("0".into()), Some(A.into())], "whatever").as_deref(), Some(A));
        assert_eq!(address([Some("1".into())], "alsa_output.usb-Generic_USB_Audio-00.HiFi"), None);
        assert_eq!(address([None], "bluez_card.ääääääääääää"), None);
    }

    #[test]
    fn reports_only_complete_and_changed_states() {
        let mut cards = Cards::default();
        cards.set_card(card("a2dp-sink"));
        assert!(cards.changes().is_empty());
        let _ = cards.set_sink(sink(&[NORM / 2, NORM / 4]), Instant::now());
        cards.set_default_sink(Some("bluez_output.AA_BB_CC_DD_EE_FF.1".into()));
        cards.set_loaded(true);
        let [AudioEvent::Card(addr, state)] = &cards.changes()[..] else { panic!() };
        assert_eq!((addr.as_str(), state.volume, state.is_default_output), (A, Some(50), true));
        assert!(cards.changes().is_empty());

        cards.remove_sink(9);
        cards.set_card(card(OFF));
        let [AudioEvent::Card(_, state)] = &cards.changes()[..] else { panic!() };
        assert_eq!((state.volume, state.active_profile.as_str()), (None, OFF));

        cards.reset();
        assert_eq!(cards.changes(), [AudioEvent::CardRemoved(A.into())]);
    }

    #[test]
    fn volume_keeps_balance_and_channel_count_even_through_zero() {
        let mut cards = cards(&[NORM / 2, NORM / 4]);
        let volume = |v| AudioCommand::SetVolume(A.into(), v);
        assert_eq!(run(&mut cards, volume(100)), set(&[NORM, NORM / 2]));
        assert_eq!(run(&mut cards, volume(0)), set(&[0, 0]));
        assert!(cards.set_sink(sink(&[0, 0]), Instant::now()).is_empty());
        assert_eq!(run(&mut cards, volume(50)), set(&[NORM / 2, NORM / 4]));
        assert_eq!(run(&mut cards, volume(255)), set(&[NORM / 2 * 3, NORM / 4 * 3]));
        assert_eq!(scale(&[NORM], NORM / 2), [NORM / 2]);
    }

    #[test]
    fn raising_the_volume_unmutes() {
        let mut cards = cards(&[NORM]);
        let _ = cards.set_sink(Sink { muted: true, ..sink(&[NORM]) }, Instant::now());
        assert_eq!(run(&mut cards, AudioCommand::SetVolume(A.into(), 0)).len(), 1);
        assert!(run(&mut cards, AudioCommand::SetVolume(A.into(), 5)).contains(&Action::Unmute { sink: 9 }));
    }

    #[test]
    fn profile_changes() {
        let mut cards = cards(&[NORM]);
        let profile = |p: &str| AudioCommand::SetProfile(A.into(), p.into());
        assert!(run(&mut cards, profile("a2dp-sink")).is_empty());
        assert!(run(&mut cards, profile("nonsense\0")).is_empty());
        assert_eq!(run(&mut cards, profile("a2dp-sink-sbc")), [Action::Profile { card: 7, profile: "a2dp-sink-sbc".into() }]);
        assert_eq!(run(&mut cards, AudioCommand::Release(A.into())), [Action::Profile { card: 7, profile: OFF.into() }]);
    }

    #[test]
    fn changing_back_before_the_first_change_is_done() {
        let mut cards = cards(&[NORM]);
        let set = |p: &str| AudioCommand::SetProfile(A.into(), p.into());
        let ask = |p: &str| [Action::Profile { card: 7, profile: p.into() }];
        assert_eq!(run(&mut cards, set("a2dp-sink-sbc")), ask("a2dp-sink-sbc"));
        cards.set_card(card("a2dp-sink")); // about something else
        assert_eq!(run(&mut cards, set("a2dp-sink")), ask("a2dp-sink"));
        cards.set_card(card("a2dp-sink-sbc"));
        cards.set_card(card("a2dp-sink"));
        assert!(run(&mut cards, set("a2dp-sink")).is_empty());

        // Still reported as off when it has to go off again.
        cards.set_card(card(OFF));
        assert_eq!(run(&mut cards, set("a2dp-sink")), ask("a2dp-sink"));
        assert_eq!(run(&mut cards, AudioCommand::Release(A.into())), ask(OFF));
    }

    #[test]
    fn make_default_waits_for_the_sink() {
        let name = || Action::DefaultSink("bluez_output.AA_BB_CC_DD_EE_FF.1".into());
        let mut cards = cards(&[NORM]);
        assert_eq!(run(&mut cards, AudioCommand::MakeDefault(A.into())), [name()]);

        cards.remove_sink(9);
        assert!(run(&mut cards, AudioCommand::MakeDefault(A.into())).is_empty());
        assert_eq!(cards.set_sink(sink(&[NORM]), Instant::now()), [name()]);
        assert!(cards.set_sink(sink(&[NORM]), Instant::now()).is_empty());

        cards.remove_sink(9);
        assert!(run(&mut cards, AudioCommand::MakeDefault(A.into())).is_empty());
        assert!(cards.set_sink(sink(&[NORM]), Instant::now() + DEFAULT_WAIT).is_empty());
    }

    #[test]
    fn duck_and_restore() {
        let (on, off) = (AudioCommand::Duck(A.into(), true), AudioCommand::Duck(A.into(), false));
        let mut cards = cards(&[NORM, NORM / 2]);
        assert_eq!(run(&mut cards, on.clone()), set(&[NORM / 4, NORM / 8]));
        assert!(run(&mut cards, on.clone()).is_empty());
        // Rounded by the headset.
        let _ = cards.set_sink(sink(&[NORM / 4 + 300, NORM / 8 - 300]), Instant::now());
        assert_eq!(run(&mut cards, off.clone()), set(&[NORM, NORM / 2]));
        assert!(run(&mut cards, off.clone()).is_empty());

        // Echo of the old volume arrives after ducking: still ours to restore.
        let _ = run(&mut cards, on.clone());
        let _ = cards.set_sink(sink(&[NORM, NORM / 2]), Instant::now());
        assert_eq!(run(&mut cards, off.clone()), set(&[NORM, NORM / 2]));

        // Changed elsewhere.
        let _ = run(&mut cards, on.clone());
        let _ = cards.set_sink(sink(&[NORM / 2, NORM / 4]), Instant::now());
        assert!(run(&mut cards, off.clone()).is_empty());

        // Changed by us.
        let _ = run(&mut cards, on.clone());
        let _ = run(&mut cards, AudioCommand::SetVolume(A.into(), 25));
        assert!(run(&mut cards, off).is_empty());

        // Already quiet.
        assert!(run(&mut cards, on).is_empty());
    }

    #[test]
    fn never_leaves_a_ducked_volume_behind() {
        let on = AudioCommand::Duck(A.into(), true);
        let mut cards = cards(&[NORM]);
        let _ = run(&mut cards, on.clone());
        assert_eq!(cards.finish(), set(&[NORM]));

        let _ = run(&mut cards, on.clone());
        let release = run(&mut cards, AudioCommand::Release(A.into()));
        assert_eq!(release[0], set(&[NORM])[0]);
        assert_eq!(release.len(), 2);

        // Sink vanishes while ducked, comes back, and only then gets its stored volume.
        let _ = run(&mut cards, on.clone());
        cards.remove_sink(9);
        let now = Instant::now();
        assert!(cards.set_sink(sink(&[NORM / 2]), now).is_empty());
        assert_eq!(cards.set_sink(sink(&[NORM / 4]), now + Duration::from_secs(1)), set(&[NORM]));

        // The session manager is late and overrides ours.
        assert_eq!(cards.set_sink(sink(&[NORM / 4]), now + Duration::from_secs(2)), set(&[NORM]));
        // Speaking again: the original is not forgotten.
        let _ = cards.set_sink(sink(&[NORM]), now + Duration::from_secs(2));
        assert_eq!(run(&mut cards, on.clone()), set(&[NORM / 4]));
        assert_eq!(run(&mut cards, AudioCommand::Duck(A.into(), false)), set(&[NORM]));

        // Same through a server restart, but too late.
        let _ = run(&mut cards, on);
        cards.reset();
        assert!(cards.set_sink(sink(&[NORM / 2]), now).is_empty());
        assert!(cards.set_sink(sink(&[NORM / 3]), now + RESTORE_WAIT).is_empty());
        assert!(cards.set_sink(sink(&[NORM / 4]), now + RESTORE_WAIT).is_empty());
    }
}
