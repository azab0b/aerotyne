//! `AppState` -> what the window shows, and user input -> `Command`s. Pure, no Slint, no clock.
use model::*;

/// Identifies a control in both directions: the row that shows it and the input it sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Mode, Strength, Heart,
    MakeOutput, Codec, CodecPreference, GameMode, Volume, Awareness, Personalised,
    AutoConnect, ConnectOnPlay, Guard, GuardLevel, Ear, EarWhen, Release,
    PressSpeed, HoldDuration, Swipe, SwipeInterval, OneBud, Mic, Crown, Tone, CaseSounds, Sleep, AllowOff,
    Name, Model, Firmware, Serial, Address,
    StartAtLogin, PopupConnect, PopupNearby, ShareBattery, HeartInTray,
    Notifications, LowBattery, LowBatteryAt, Full,
    PreferAac, SwitchOutput,
}

impl Key {
    const ALL: &[Key] = {
        use Key::*;
        &[
            Mode, Strength, Heart, MakeOutput, Codec, CodecPreference, GameMode, Volume, Awareness, Personalised,
            AutoConnect, ConnectOnPlay, Guard, GuardLevel, Ear, EarWhen, Release, PressSpeed, HoldDuration,
            Swipe, SwipeInterval, OneBud, Mic, Crown, Tone, CaseSounds, Sleep, AllowOff, Name, Model,
            Firmware, Serial, Address, StartAtLogin, PopupConnect, PopupNearby, ShareBattery, HeartInTray, Notifications,
            LowBattery, LowBatteryAt, Full, PreferAac, SwitchOutput,
        ]
    };
    pub fn from_id(id: i32) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| *k as i32 == id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Toggle(bool),
    Pick(usize),
    Slide(i32),
    Text(String),
    Press,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Toggle(bool),
    /// Selected option, None when the current value is not among them.
    Choice(Vec<String>, Option<usize>),
    /// 0..=100
    Slider(i32),
    Info(String),
    Edit(String),
    Action(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub key: Key,
    pub title: &'static str,
    pub sub: String,
    pub kind: Kind,
    pub enabled: bool,
    /// Label of a button that brings back what the row controls.
    pub undo: &'static str,
    /// The good codec is the one in use.
    pub mint: bool,
}

fn row(key: Key, title: &'static str, sub: impl Into<String>, kind: Kind) -> Row {
    Row { key, title, sub: sub.into(), kind, enabled: true, undo: "", mint: false }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Connect,
    ConnectAnyway,
    Disconnect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub addr: Addr,
    pub name: String,
    pub model: Model,
    pub status: String,
    /// The same in a word or two.
    pub brief: String,
    pub button: &'static str,
    /// None while a request is running or Bluetooth is off.
    pub action: Option<Action>,
    /// A request is running.
    pub busy: bool,
    pub selected: bool,
    pub headset: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Charging,
    Low,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    pub label: String,
    pub percent: u8,
    pub tone: Tone,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heart {
    pub shown: bool,
    pub on: bool,
    /// Readings are coming in, so the end of the line is now.
    pub live: bool,
    pub enabled: bool,
    pub value: String,
    pub caption: String,
    pub history: Vec<u8>,
}

/// Charge guard as its own tile.
#[derive(Debug, Clone, PartialEq)]
pub struct Guard {
    pub on: bool,
    pub holding: bool,
    pub title: String,
    pub sub: String,
    pub level: Row,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub addr: Addr,
    pub name: String,
    pub model: Model,
    pub sub: String,
    pub error: String,
    pub connected: bool,
    pub headset: bool,
    pub levels: Vec<Level>,
    pub mode: Option<Row>,
    pub strength: Option<Row>,
    pub heart: Heart,
    /// For models that need it, and whenever it holds the device. Else it is among `connection`.
    pub guard: Option<Guard>,
    pub sound: Vec<Row>,
    pub connection: Vec<Row>,
    pub controls: Vec<Row>,
    pub about: Vec<Row>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Starting,
    Unavailable,
    PoweredOff,
    Empty,
    Device,
}

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub screen: Screen,
    pub cards: Vec<Card>,
    pub page: Option<Page>,
    pub app: Vec<Row>,
    pub notifications: Vec<Row>,
    pub audio: Vec<Row>,
}

/// `now` in Unix seconds, for "2 min ago".
pub fn view(state: &AppState, selected: Option<&str>, now: u64) -> View {
    let current = find(state, selected);
    let screen = match state.bluetooth {
        BluetoothStatus::Unavailable => Screen::Unavailable,
        BluetoothStatus::PoweredOff => Screen::PoweredOff,
        BluetoothStatus::Starting if current.is_none() => Screen::Starting,
        _ if current.is_none() => Screen::Empty,
        _ => Screen::Device,
    };
    let usable = matches!(state.bluetooth, BluetoothStatus::Ready | BluetoothStatus::Starting);
    View {
        screen,
        cards: state.devices.iter()
            .map(|d| card(d, usable, current.is_some_and(|c| c.addr == d.addr), now))
            .collect(),
        page: current.map(|d| page(d, now)),
        app: app_rows(state),
        notifications: notification_rows(&state.settings),
        audio: audio_rows(state),
    }
}

/// Sorts devices the way they were; new ones go last.
pub fn keep_order(state: &mut AppState, order: &[Addr]) {
    state.devices.sort_by_key(|d| order.iter().position(|a| *a == d.addr).unwrap_or(usize::MAX));
}

/// The selected device, else the first one (connected devices come first).
pub fn find<'a>(state: &'a AppState, selected: Option<&str>) -> Option<&'a DeviceState> {
    state.devices.iter().find(|d| Some(d.addr.as_str()) == selected).or(state.devices.first())
}

fn is_headset(d: &DeviceState) -> bool {
    d.model.is_headset() || d.model == Model::Unknown && d.batteries.headset.is_some()
}

fn display_name(d: &DeviceState) -> String {
    if d.name.trim().is_empty() { d.model.label().into() } else { d.name.clone() }
}

fn ago(now: u64, then: u64) -> String {
    match now.saturating_sub(then) {
        0..60 => "just now".into(),
        s @ 60..3600 => format!("{} min ago", s / 60),
        s @ 3600..86_400 => format!("{} h ago", s / 3600),
        s @ 86_400..172_800 => format!("{} day ago", s / 86_400),
        s => format!("{} days ago", s / 86_400),
    }
}

fn duration(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

fn card(d: &DeviceState, usable: bool, selected: bool, now: u64) -> Card {
    let (button, action) = match d.link {
        Link::Connected => ("Disconnect", Some(Action::Disconnect)),
        Link::Connecting => ("Connecting", None),
        Link::Disconnecting => ("Disconnecting", None),
        Link::Disconnected => ("Connect", Some(Action::Connect)),
        Link::OnHold => ("Connect anyway", Some(Action::ConnectAnyway)),
    };
    let lowest = d.batteries.lowest();
    let status = match d.link {
        Link::Connected => match lowest {
            Some(b) => format!("Connected, {}%", b.level),
            None => "Connected".into(),
        },
        Link::Connecting => "Connecting".into(),
        Link::Disconnecting => "Disconnecting".into(),
        Link::OnHold => match lowest {
            Some(b) => format!("On hold, {}%", b.level),
            None => "On hold".into(),
        },
        Link::Disconnected => match (lowest, d.last_seen) {
            (Some(b), _) if b.charging => format!("Charging, {}%", b.level),
            (_, Some(t)) => format!("Last seen {}", ago(now, t)),
            _ => "Not connected".into(),
        },
    };
    let level = lowest.map(|b| format!("{}%", b.level));
    let brief = match (d.link, level) {
        (Link::Connected, level) => level.unwrap_or_else(|| "Connected".into()),
        (Link::Connecting | Link::Disconnecting, _) => "Please wait".into(),
        (Link::OnHold, Some(level)) => format!("On hold, {level}"),
        (Link::OnHold, None) => "On hold".into(),
        (Link::Disconnected, _) => match (lowest, d.last_seen) {
            (Some(b), _) if b.charging => format!("Charging, {}%", b.level),
            (_, Some(t)) => ago(now, t),
            _ => "Not connected".into(),
        },
    };
    Card {
        addr: d.addr.clone(),
        name: display_name(d),
        model: d.model,
        status,
        brief,
        button,
        action: action.filter(|_| usable),
        busy: matches!(d.link, Link::Connecting | Link::Disconnecting),
        selected,
        headset: is_headset(d),
    }
}

fn subtitle(d: &DeviceState, now: u64) -> String {
    match d.link {
        Link::Connected => {
            let codec = d.audio.as_ref()
                .and_then(|a| a.profiles.iter().find(|p| p.id == a.active_profile))
                .map(|p| match &p.codec {
                    Codec::Call(c) => format!(", on a call in {c}"),
                    c => format!(", using {}", c.label()),
                })
                .unwrap_or_default();
            let left = d.minutes_left.map(|m| format!(". About {} left", duration(m))).unwrap_or_default();
            format!("Connected{codec}{left}")
        }
        Link::Connecting => "Connecting".into(),
        Link::Disconnecting => "Disconnecting".into(),
        Link::OnHold => format!(
            "Kept reconnecting while charging, so on hold until {}%",
            d.config.charge_guard_level
        ),
        Link::Disconnected => match d.last_seen {
            Some(t) => format!("Not connected. Last seen {}", ago(now, t)),
            None => "Not connected".into(),
        },
    }
}

fn levels(d: &DeviceState) -> Vec<Level> {
    let b = &d.batteries;
    [("Headphones", b.headset), ("Left", b.left), ("Right", b.right), ("Case", b.case)]
        .into_iter()
        .filter_map(|(name, battery)| {
            let b = battery?;
            let (tone, label) = match b {
                Battery { charging: true, .. } => (Tone::Charging, format!("{name}, charging")),
                Battery { level: 0..=20, .. } => (Tone::Low, format!("{name}, low")),
                _ => (Tone::Good, name.into()),
            };
            Some(Level { label, percent: b.level.min(100), tone })
        })
        .collect()
}

fn page(d: &DeviceState, now: u64) -> Page {
    let ready = d.link == Link::Connected && d.controls_ready;
    let mode = mode_row(d, ready);
    let strength = (ready && d.listening_mode == Some(ListeningMode::Adaptive)
        && d.model.supports(Control::AdaptiveStrength))
        .then(|| {
            let v = d.controls.get(&Control::AdaptiveStrength).copied().unwrap_or(50);
            row(Key::Strength, "Adaptive noise blocking", "", Kind::Slider(v.min(100).into()))
        });
    Page {
        addr: d.addr.clone(),
        name: display_name(d),
        model: d.model,
        sub: subtitle(d, now),
        error: d.error.clone().unwrap_or_default(),
        connected: d.link == Link::Connected,
        headset: is_headset(d),
        levels: levels(d),
        mode,
        strength,
        heart: heart(d, ready),
        guard: guard(d),
        sound: sound_rows(d, ready),
        connection: connection_rows(d),
        controls: if ready { control_rows(d) } else { Vec::new() },
        about: about_rows(d, ready),
    }
}

/// Modes on offer: "Off" goes away when the device says it is not allowed.
fn modes(d: &DeviceState) -> Vec<ListeningMode> {
    let off_hidden = d.model.supports(Control::AllowOff)
        && d.controls.get(&Control::AllowOff) == Some(&Control::OFF)
        && d.listening_mode != Some(ListeningMode::Off);
    d.model.listening_modes().iter().copied()
        .filter(|m| !(off_hidden && *m == ListeningMode::Off))
        .collect()
}

fn mode_row(d: &DeviceState, ready: bool) -> Option<Row> {
    let modes = modes(d);
    if modes.is_empty() {
        return None;
    }
    let current = modes.iter().position(|m| Some(*m) == d.listening_mode);
    let kind = Kind::Choice(modes.iter().map(|m| m.label().into()).collect(), current);
    Some(Row { enabled: ready, ..row(Key::Mode, "Listening mode", "", kind) })
}

fn heart(d: &DeviceState, ready: bool) -> Heart {
    let hr = &d.heart_rate;
    if !d.model.has_heart_rate() || d.link != Link::Connected {
        return Heart::default();
    }
    let range = hr.history.iter().min().zip(hr.history.iter().max());
    let caption = match hr.status {
        HeartRateStatus::Off => "Off. The sensor uses some battery".into(),
        HeartRateStatus::Starting => "Measuring, keep still".into(),
        HeartRateStatus::NotWorn => "Put a bud in your ear".into(),
        HeartRateStatus::Failed => "No reading. Turn it off and on to retry".into(),
        HeartRateStatus::Live => match range {
            // A full history has started to forget the beginning.
            Some((lo, hi)) if lo != hi => {
                let since = if hr.history.len() < HeartRate::HISTORY { "this session" } else { "in the last 10 minutes" };
                format!("{lo} to {hi} {since}")
            }
            _ => "Live".into(),
        },
    };
    let on = hr.status != HeartRateStatus::Off;
    Heart {
        shown: true,
        on,
        live: hr.status == HeartRateStatus::Live,
        enabled: ready,
        value: match (hr.status, hr.bpm) {
            (HeartRateStatus::Live, Some(bpm)) => bpm.to_string(),
            _ => "--".into(),
        },
        caption,
        history: if on { hr.history.clone() } else { Vec::new() },
    }
}

fn guard(d: &DeviceState) -> Option<Guard> {
    let c = &d.config;
    let holding = d.link == Link::OnHold;
    if !is_headset(d) && !holding {
        return None;
    }
    let sub = match (holding, c.charge_guard) {
        (true, _) => "They kept reconnecting while charging from empty. They can connect again once charged.",
        (false, true) => "On. Stops reconnect loops while charging from empty.",
        (false, false) => "Off. They may reconnect in a loop while charging from empty.",
    };
    Some(Guard {
        on: c.charge_guard,
        holding,
        title: format!("Waiting for {}%", c.charge_guard_level),
        sub: sub.into(),
        level: guard_level(c),
    })
}

fn guard_level(c: &DeviceConfig) -> Row {
    row(Key::GuardLevel, "Hold until", "", choice(&GUARD_LEVELS, &c.charge_guard_level))
}

/// One profile per codec: the active one, else the highest priority. All call codecs count as one.
fn codec_options(a: &AudioState) -> Vec<(String, &AudioProfile)> {
    let mut out: Vec<(String, &AudioProfile)> = Vec::new();
    for p in &a.profiles {
        let label = match &p.codec {
            Codec::Call(_) => "Call".to_string(),
            c => c.label(),
        };
        let rank = |p: &AudioProfile| (p.id == a.active_profile, p.priority);
        match out.iter_mut().find(|(l, _)| *l == label) {
            Some((_, best)) if rank(p) > rank(best) => *best = p,
            Some(_) => {}
            None => out.push((label, p)),
        }
    }
    out.sort_by_key(|(_, p)| match p.codec {
        Codec::Aac => 0,
        Codec::Sbc => 1,
        Codec::SbcXq => 2,
        Codec::Other(_) => 3,
        Codec::Call(_) => 4,
    });
    out
}

const PREFERENCES: [(CodecPreference, &str); 3] = [
    (CodecPreference::Aac, "AAC"),
    (CodecPreference::Sbc, "SBC"),
    (CodecPreference::System, "System"),
];

fn choice<T: PartialEq>(options: &[(T, &str)], current: &T) -> Kind {
    Kind::Choice(
        options.iter().map(|(_, l)| l.to_string()).collect(),
        options.iter().position(|(v, _)| v == current),
    )
}

fn sound_rows(d: &DeviceState, ready: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(a) = d.audio.as_ref().filter(|_| d.link == Link::Connected) {
        // Nothing can play on a card that is switched off, so there is no output to switch to either.
        let off = a.active_profile == "off";
        let taken_off = d.config.release_when_removed && d.config.ear_detection != EarDetection::Off
            && !matches!((d.wear.left, d.wear.right), (PodPlace::InEar, _) | (_, PodPlace::InEar)
                | (PodPlace::Unknown, PodPlace::Unknown));
        if !a.is_default_output && !off {
            rows.push(row(Key::MakeOutput, "Output", "Sound is going to another device", Kind::Action("Switch")));
        }
        let codecs = codec_options(a);
        if !codecs.is_empty() {
            let current = codecs.iter().position(|(_, p)| p.id == a.active_profile);
            let kind = Kind::Choice(codecs.into_iter().map(|(l, _)| l).collect(), current);
            let sub = match (off, taken_off) {
                (true, true) => "Released while you are not wearing them",
                (true, false) => "Sound is off. Pick a codec to turn it on",
                _ => "",
            };
            let mint = a.profiles.iter().any(|p| p.id == a.active_profile && p.codec == Codec::Aac);
            rows.push(Row { enabled: !(off && taken_off), mint, ..row(Key::Codec, "Codec", sub, kind) });
        }
        if let Some(v) = a.volume {
            let (title, undo) = if a.muted { ("Volume, muted", "Unmute") } else { ("Volume", "") };
            rows.push(Row { undo, ..row(Key::Volume, title, "", Kind::Slider(v.min(100).into())) });
        }
    }
    rows.push(row(Key::CodecPreference, "Codec on connect", "", choice(&PREFERENCES, &d.config.codec)));
    if d.model.has_anc() {
        // Seen on AirPods Max: a new target only counts in full from the next start of playback, and the old
        // one only comes back with a new connection.
        let sub = match (d.config.game_mode, d.delay_ms) {
            (true, Some(ms)) if ms >= 100 => format!("Delay is {ms} ms. Pause for a few seconds to lower it"),
            (true, Some(ms)) => format!("Delay is {ms} ms"),
            (true, None) => "Asks for less sound delay".into(),
            (false, Some(ms)) if ms < 100 => format!("Delay is still {ms} ms. Reconnect to go back to normal"),
            (false, _) => "Less sound delay, but may stutter".into(),
        };
        rows.push(row(Key::GameMode, "Game mode", &sub, Kind::Toggle(d.config.game_mode)));
    }
    if ready {
        rows.extend(toggle(d, Control::ConversationAwareness, Key::Awareness,
            "Conversation awareness", "Lowers media when you speak"));
        rows.extend(toggle(d, Control::PersonalizedVolume, Key::Personalised,
            "Personalised volume", "Adjusts to your surroundings"));
    }
    rows
}

const GUARD_LEVELS: [(u8, &str); 4] = [(5, "5%"), (10, "10%"), (20, "20%"), (30, "30%")];
const WARN_LEVELS: [(u8, &str); 3] = [(10, "10%"), (20, "20%"), (30, "30%")];
const EAR: [(EarDetection, &str); 2] =
    [(EarDetection::OneRemoved, "One is out"), (EarDetection::BothRemoved, "Both are out")];

fn connection_rows(d: &DeviceState) -> Vec<Row> {
    let c = &d.config;
    let mut rows = vec![
        row(Key::AutoConnect, "Connect automatically", "Off: only connects when you press Connect",
            Kind::Toggle(c.auto_connect)),
        row(Key::ConnectOnPlay, "Connect when you press play", "If no other AirPods are connected",
            Kind::Toggle(c.connect_on_play)),
    ];
    if guard(d).is_none() {
        rows.push(row(Key::Guard, "Charge guard", "Stops reconnect loops while charging from empty",
            Kind::Toggle(c.charge_guard)));
        if c.charge_guard {
            rows.push(guard_level(c));
        }
    }
    let ear = c.ear_detection != EarDetection::Off;
    rows.push(row(Key::Ear, "Pause when removed", "Resumes when you put them back", Kind::Toggle(ear)));
    if ear && !is_headset(d) {
        rows.push(row(Key::EarWhen, "Pause when", "", choice(&EAR, &c.ear_detection)));
    }
    rows.push(row(Key::Release, "Release sound when removed", "Goes back to your previous output",
        Kind::Toggle(c.release_when_removed)));
    rows
}

const SPEEDS: [(u8, &str); 3] = [(0, "Default"), (1, "Slower"), (2, "Slowest")];
const HOLDS: [(u8, &str); 3] = [(0, "Default"), (1, "Shorter"), (2, "Shortest")];
const SWIPES: [(u8, &str); 3] = [(0, "Default"), (1, "Longer"), (2, "Longest")];
const MICS: [(u8, &str); 3] = [(0, "Automatic"), (2, "Left"), (1, "Right")];
const CROWN: [(u8, &str); 2] = [(2, "Default"), (1, "Reversed")];

fn toggle(d: &DeviceState, c: Control, key: Key, title: &'static str, sub: &str) -> Option<Row> {
    let on = d.controls.get(&c) == Some(&Control::ON);
    d.model.supports(c).then(|| row(key, title, sub, Kind::Toggle(on)))
}

fn control_rows(d: &DeviceState) -> Vec<Row> {
    let pick = |c, key, title, options: &[(u8, &str)]| {
        let v = d.controls.get(&c).copied().unwrap_or(options[0].0);
        d.model.supports(c).then(|| row(key, title, "", choice(options, &v)))
    };
    let swipe = d.controls.get(&Control::VolumeSwipe) == Some(&Control::ON);
    [
        pick(Control::PressSpeed, Key::PressSpeed, "Press speed", &SPEEDS),
        pick(Control::PressAndHoldDuration, Key::HoldDuration, "Press and hold duration", &HOLDS),
        pick(Control::CrownDirection, Key::Crown, "Digital Crown direction", &CROWN),
        toggle(d, Control::VolumeSwipe, Key::Swipe, "Volume swipe", "Swipe up or down on the stem"),
        pick(Control::VolumeSwipeInterval, Key::SwipeInterval, "Wait between swipes", &SWIPES).filter(|_| swipe),
        pick(Control::MicMode, Key::Mic, "Microphone", &MICS),
        d.model.supports(Control::ToneVolume).then(|| {
            let v = d.controls.get(&Control::ToneVolume).copied().unwrap_or(50);
            row(Key::Tone, "Tone volume", "", Kind::Slider(v.min(100).into()))
        }),
        toggle(d, Control::OneBudAnc, Key::OneBud, "Noise cancelling with one bud", "Works with only one bud in"),
        toggle(d, Control::AllowOff, Key::AllowOff, "Allow Off", "Offers Off as a listening mode"),
        toggle(d, Control::CaseSounds, Key::CaseSounds, "Case sounds", "Charging and pairing chimes"),
        toggle(d, Control::PauseOnSleep, Key::Sleep, "Pause when you fall asleep", "Stops media on its own"),
    ].into_iter().flatten().collect()
}

fn about_rows(d: &DeviceState, ready: bool) -> Vec<Row> {
    let mut rows = vec![Row {
        enabled: ready,
        ..row(Key::Name, "Name", if ready { "" } else { "Connect to rename" }, Kind::Edit(display_name(d)))
    }];
    let model = match d.info.model_number.as_str() {
        "" => d.model.label().to_string(),
        n => format!("{} ({n})", d.model.label()),
    };
    for (key, title, value) in [
        (Key::Model, "Model", model),
        (Key::Firmware, "Firmware", d.info.firmware.clone()),
        (Key::Serial, "Serial number", d.info.serial.clone()),
        (Key::Address, "Address", d.addr.clone()),
    ] {
        if !value.is_empty() {
            rows.push(row(key, title, "", Kind::Info(value)));
        }
    }
    rows
}

fn app_rows(state: &AppState) -> Vec<Row> {
    let s = &state.settings;
    let mut rows = vec![
        row(Key::StartAtLogin, "Start at login", "Runs in the tray, opens instantly", Kind::Toggle(s.start_at_login)),
        row(Key::PopupConnect, "Show popup on connect", "Battery card in the corner of the screen",
            Kind::Toggle(s.popup_on_connect)),
        row(Key::PopupNearby, "Offer to connect nearby AirPods", "Popup when you open the case close by",
            Kind::Toggle(s.popup_nearby)),
        row(Key::ShareBattery, "Share battery with the desktop", "Shows up in the Plasma battery widget",
            Kind::Toggle(s.share_battery)),
    ];
    if state.devices.iter().any(|d| d.model.has_heart_rate()) {
        rows.push(row(Key::HeartInTray, "Heart rate in the taskbar", "Next to the clock while it is being measured",
            Kind::Toggle(s.heart_rate_in_tray)));
    }
    rows
}

fn notification_rows(s: &Settings) -> Vec<Row> {
    let low = s.low_battery_at > 0;
    let mut rows = vec![
        row(Key::Notifications, "Desktop notifications", "Warnings about your AirPods", Kind::Toggle(s.notifications)),
    ];
    if s.notifications {
        rows.push(row(Key::LowBattery, "Low battery warning", "When a bud or the headphones run low", Kind::Toggle(low)));
        if low {
            rows.push(row(Key::LowBatteryAt, "Warn at", "", choice(&WARN_LEVELS, &s.low_battery_at)));
        }
        rows.push(row(Key::Full, "Fully charged", "When your AirPods reach 100%", Kind::Toggle(s.notify_full)));
    }
    rows
}

fn audio_rows(state: &AppState) -> Vec<Row> {
    let mut rows = Vec::new();
    if !state.devices.is_empty() {
        let aac = state.devices.iter().all(|d| d.config.codec == CodecPreference::Aac);
        rows.push(row(Key::PreferAac, "Always prefer AAC", "Falls back to SBC only when AAC is missing",
            Kind::Toggle(aac)));
    }
    rows.push(row(Key::SwitchOutput, "Switch output on connect", "Makes your AirPods the default device",
        Kind::Toggle(state.settings.switch_output_on_connect)));
    rows
}

/// What `input` on `key` asks for. `selected` as given to [`view`]. Empty when it makes no sense (any more).
pub fn commands(state: &AppState, selected: Option<&str>, key: Key, input: &Input) -> Vec<Command> {
    settings_command(state, key, input)
        .or_else(|| device_command(find(state, selected)?, key, input).map(|c| vec![c]))
        .unwrap_or_default()
}

fn settings_command(state: &AppState, key: Key, input: &Input) -> Option<Vec<Command>> {
    let mut s = state.settings.clone();
    match (key, input) {
        (Key::StartAtLogin, Input::Toggle(v)) => s.start_at_login = *v,
        (Key::PopupConnect, Input::Toggle(v)) => s.popup_on_connect = *v,
        (Key::PopupNearby, Input::Toggle(v)) => s.popup_nearby = *v,
        (Key::ShareBattery, Input::Toggle(v)) => s.share_battery = *v,
        (Key::HeartInTray, Input::Toggle(v)) => s.heart_rate_in_tray = *v,
        (Key::Notifications, Input::Toggle(v)) => s.notifications = *v,
        (Key::LowBattery, Input::Toggle(v)) => s.low_battery_at = if *v { 20 } else { 0 },
        (Key::LowBatteryAt, Input::Pick(i)) => s.low_battery_at = WARN_LEVELS.get(*i)?.0,
        (Key::Full, Input::Toggle(v)) => s.notify_full = *v,
        (Key::SwitchOutput, Input::Toggle(v)) => s.switch_output_on_connect = *v,
        (Key::PreferAac, Input::Toggle(v)) => {
            let codec = if *v { CodecPreference::Aac } else { CodecPreference::System };
            return Some(state.devices.iter()
                .filter(|d| d.config.codec != codec)
                .map(|d| Command::SetDeviceConfig(d.addr.clone(), DeviceConfig { codec, ..d.config.clone() }))
                .collect());
        }
        _ => return None,
    }
    Some(vec![Command::SetSettings(s)])
}

fn device_command(d: &DeviceState, key: Key, input: &Input) -> Option<Command> {
    let addr = d.addr.clone();
    let control = |c, v| Some(Command::SetControl(addr.clone(), c, v));
    let config = |edit: &dyn Fn(&mut DeviceConfig)| {
        let mut c = d.config.clone();
        edit(&mut c);
        Some(Command::SetDeviceConfig(addr.clone(), c))
    };
    match *input {
        Input::Toggle(on) => {
            let wire = if on { Control::ON } else { Control::OFF };
            match key {
                Key::Heart => Some(Command::SetHeartRate(addr, on)),
                Key::Awareness => control(Control::ConversationAwareness, wire),
                Key::Personalised => control(Control::PersonalizedVolume, wire),
                Key::Swipe => control(Control::VolumeSwipe, wire),
                Key::OneBud => control(Control::OneBudAnc, wire),
                Key::AllowOff => control(Control::AllowOff, wire),
                Key::CaseSounds => control(Control::CaseSounds, wire),
                Key::Sleep => control(Control::PauseOnSleep, wire),
                Key::AutoConnect => config(&|c| c.auto_connect = on),
                Key::ConnectOnPlay => config(&|c| c.connect_on_play = on),
                Key::GameMode => config(&|c| c.game_mode = on),
                Key::Guard => config(&|c| c.charge_guard = on),
                Key::Release => config(&|c| c.release_when_removed = on),
                Key::Ear => config(&|c| {
                    c.ear_detection = if on { EarDetection::OneRemoved } else { EarDetection::Off }
                }),
                _ => None,
            }
        }
        Input::Pick(i) => match key {
            Key::Mode => Some(Command::SetListeningMode(addr, *modes(d).get(i)?)),
            Key::Codec => {
                let id = codec_options(d.audio.as_ref()?).get(i)?.1.id.clone();
                Some(Command::SetProfile(addr, id))
            }
            Key::CodecPreference => { let v = PREFERENCES.get(i)?.0; config(&|c| c.codec = v) }
            Key::GuardLevel => { let v = GUARD_LEVELS.get(i)?.0; config(&|c| c.charge_guard_level = v) }
            Key::EarWhen => { let v = EAR.get(i)?.0; config(&|c| c.ear_detection = v) }
            Key::PressSpeed => control(Control::PressSpeed, SPEEDS.get(i)?.0),
            Key::HoldDuration => control(Control::PressAndHoldDuration, HOLDS.get(i)?.0),
            Key::SwipeInterval => control(Control::VolumeSwipeInterval, SWIPES.get(i)?.0),
            Key::Mic => control(Control::MicMode, MICS.get(i)?.0),
            Key::Crown => control(Control::CrownDirection, CROWN.get(i)?.0),
            _ => None,
        },
        Input::Slide(v) => {
            let v = v.clamp(0, 100) as u8;
            match key {
                Key::Volume => Some(Command::SetVolume(addr, v)),
                Key::Strength => control(Control::AdaptiveStrength, v),
                Key::Tone => control(Control::ToneVolume, v),
                _ => None,
            }
        }
        Input::Text(ref name) => {
            let name = name.trim();
            (key == Key::Name && !name.is_empty() && name != d.name).then(|| Command::Rename(addr, name.into()))
        }
        Input::Press => match key {
            Key::MakeOutput => Some(Command::MakeDefaultOutput(addr)),
            // Setting any level unmutes; nothing to hear at 0.
            Key::Volume => Some(Command::SetVolume(addr, d.audio.as_ref()?.volume?.clamp(5, 100))),
            _ => None,
        },
    }
}

/// Points of the heart rate line in a `w` x `h` box, newest at the right edge, at most one per 2 px.
/// The scale spans at least 20 bpm so a steady pulse looks steady.
pub fn heart_line(history: &[u8], w: f32, h: f32) -> Vec<(f32, f32)> {
    if history.len() < 2 || w < 4.0 || h < 8.0 {
        return Vec::new();
    }
    let max_points = (w / 2.0) as usize;
    let bin = history.len().div_ceil(max_points.max(2));
    let values: Vec<f32> = history.chunks(bin)
        .map(|c| c.iter().map(|v| f32::from(*v)).sum::<f32>() / c.len() as f32)
        .collect();
    let (lo, hi) = values.iter().fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
    let span = (hi - lo).max(20.0);
    let base = (lo + hi - span) / 2.0;
    let pad = 4.0;
    // One minute fills the box; after that the line compresses.
    let slots = (values.len() - 1).max(60 / bin) as f32;
    let first = slots - (values.len() - 1) as f32;
    values.iter().enumerate()
        .map(|(i, v)| (
            pad + (w - 2.0 * pad) * (first + i as f32) / slots,
            pad + (h - 2.0 * pad) * (1.0 - (v - base) / span),
        ))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(model: Model) -> DeviceState {
        DeviceState { addr: "A".into(), name: "Mine".into(), model, link: Link::Connected,
            controls_ready: true, ..Default::default() }
    }
    fn app(d: DeviceState) -> AppState {
        AppState { devices: vec![d], bluetooth: BluetoothStatus::Ready, ..Default::default() }
    }
    fn page_of(d: DeviceState) -> Page {
        view(&app(d), None, 0).page.unwrap()
    }
    fn keys(rows: &[Row]) -> Vec<Key> {
        rows.iter().map(|r| r.key).collect()
    }

    #[test]
    fn key_ids_round_trip() {
        for (i, k) in Key::ALL.iter().enumerate() {
            assert_eq!(*k as usize, i, "ALL is out of order at {k:?}");
            assert_eq!(Key::from_id(i as i32), Some(*k));
        }
        assert_eq!(Key::from_id(Key::ALL.len() as i32), None);
        assert_eq!(Key::from_id(-1), None);
        assert_eq!(*Key::ALL.last().unwrap(), Key::SwitchOutput);
    }

    #[test]
    fn screens() {
        let mut s = AppState::default();
        assert_eq!(view(&s, None, 0).screen, Screen::Starting);
        s.bluetooth = BluetoothStatus::Ready;
        assert_eq!(view(&s, None, 0).screen, Screen::Empty);
        s.devices.push(device(Model::AirPodsPro3));
        assert_eq!(view(&s, None, 0).screen, Screen::Device);
        s.devices[0].link = Link::Disconnected;
        s.bluetooth = BluetoothStatus::PoweredOff;
        let v = view(&s, None, 0);
        assert_eq!((v.screen, v.cards[0].action), (Screen::PoweredOff, None));
    }

    #[test]
    fn button_per_link() {
        let label = |link| {
            let c = view(&app(DeviceState { link, ..device(Model::AirPodsMax) }), None, 0).cards.remove(0);
            (c.button, c.action)
        };
        assert_eq!(label(Link::OnHold), ("Connect anyway", Some(Action::ConnectAnyway)));
        assert_eq!(label(Link::Connecting), ("Connecting", None));
        assert_eq!(label(Link::Connected), ("Disconnect", Some(Action::Disconnect)));
        assert_eq!(label(Link::Disconnected), ("Connect", Some(Action::Connect)));
    }

    #[test]
    fn only_supported_controls() {
        let max = page_of(device(Model::AirPodsMax));
        assert!(!max.heart.shown);
        assert_eq!(max.mode.unwrap().kind,
            Kind::Choice(vec!["Off".into(), "Transparency".into(), "Noise cancelling".into()], None));
        assert_eq!(keys(&max.controls), [Key::PressSpeed, Key::HoldDuration, Key::Crown, Key::Tone]);
        assert!(!keys(&max.connection).contains(&Key::EarWhen));

        let pro = page_of(device(Model::AirPodsPro3));
        assert!(pro.heart.shown);
        assert!(!keys(&pro.controls).contains(&Key::Crown));
        assert!(keys(&pro.controls).contains(&Key::OneBud));
        assert!(page_of(device(Model::AirPods2)).mode.is_none());
    }

    #[test]
    fn nothing_to_control_without_a_session() {
        let mut d = device(Model::AirPodsPro3);
        d.controls_ready = false;
        let p = page_of(d.clone());
        assert!(p.controls.is_empty() && !p.mode.unwrap().enabled && !p.about[0].enabled);
        d.link = Link::Disconnected;
        assert!(!page_of(d).heart.shown);
    }

    #[test]
    fn off_is_hidden_unless_active() {
        let mut d = device(Model::AirPodsPro3);
        d.controls.insert(Control::AllowOff, Control::OFF);
        d.listening_mode = Some(ListeningMode::Adaptive);
        let s = app(d.clone());
        assert_eq!(commands(&s, None, Key::Mode, &Input::Pick(0)),
            [Command::SetListeningMode("A".into(), ListeningMode::Transparency)]);
        d.listening_mode = Some(ListeningMode::Off);
        assert_eq!(modes(&d)[0], ListeningMode::Off);
    }

    #[test]
    fn codecs_are_grouped_and_map_back_to_profiles() {
        let p = |id: &str, codec, priority| AudioProfile { id: id.into(), codec, priority };
        let mut d = device(Model::AirPodsPro3);
        d.audio = Some(AudioState {
            profiles: vec![
                p("headset-head-unit-cvsd", Codec::Call("CVSD".into()), 2),
                p("headset-head-unit", Codec::Call("mSBC".into()), 3),
                p("a2dp-sink-sbc", Codec::Sbc, 18),
                p("a2dp-sink", Codec::Aac, 20),
            ],
            active_profile: "a2dp-sink".into(),
            volume: Some(130),
            ..Default::default()
        });
        let s = app(d);
        let page = view(&s, None, 0).page.unwrap();
        assert_eq!(page.sub, "Connected, using AAC");
        assert_eq!(page.sound[0].key, Key::MakeOutput);
        assert_eq!(page.sound[1].kind, Kind::Choice(vec!["AAC".into(), "SBC".into(), "Call".into()], Some(0)));
        assert_eq!(page.sound[2].kind, Kind::Slider(100));
        assert_eq!(commands(&s, None, Key::Codec, &Input::Pick(2)),
            [Command::SetProfile("A".into(), "headset-head-unit".into())]);
        assert!(commands(&s, None, Key::Codec, &Input::Pick(9)).is_empty());
    }

    #[test]
    fn heart_states() {
        let mut d = device(Model::AirPodsPro3);
        assert!(!page_of(d.clone()).heart.on);
        d.heart_rate = HeartRate { status: HeartRateStatus::Starting, bpm: None, history: vec![] };
        let h = page_of(d.clone()).heart;
        assert_eq!((h.on, h.value.as_str()), (true, "--"));
        d.heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(64), history: vec![58, 71, 64] };
        let h = page_of(d).heart;
        assert_eq!((h.value.as_str(), h.caption.as_str()), ("64", "58 to 71 this session"));
    }

    #[test]
    fn heart_trace_is_live_only_with_readings() {
        let mut d = device(Model::AirPodsPro3);
        d.heart_rate = HeartRate { status: HeartRateStatus::NotWorn, bpm: None, history: vec![58, 71] };
        let h = page_of(d.clone()).heart;
        assert!(!h.live && h.on && !h.history.is_empty());
        d.heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(64), history: [60, 70].repeat(300) };
        let h = page_of(d).heart;
        assert_eq!((h.live, h.caption.as_str()), (true, "60 to 70 in the last 10 minutes"));
    }

    #[test]
    fn guard_is_a_tile_where_it_matters() {
        let max = page_of(device(Model::AirPodsMax));
        assert!(!max.guard.unwrap().holding);
        assert!(!keys(&max.connection).contains(&Key::Guard) && !keys(&max.connection).contains(&Key::GuardLevel));
        let pro = page_of(device(Model::AirPodsPro3));
        assert!(pro.guard.is_none() && keys(&pro.connection).contains(&Key::Guard));
        let held = page_of(DeviceState { link: Link::OnHold, ..device(Model::AirPodsPro3) });
        assert_eq!(held.guard.unwrap().title, "Waiting for 10%");
        assert!(!keys(&held.connection).contains(&Key::Guard));
    }

    #[test]
    fn low_battery_is_said_in_words() {
        let mut d = device(Model::AirPodsPro3);
        d.batteries.left = Some(Battery { level: 12, charging: false });
        d.batteries.right = Some(Battery { level: 12, charging: true });
        d.batteries.case = Some(Battery { level: 60, charging: false });
        let labels: Vec<_> = page_of(d).levels.into_iter().map(|l| l.label).collect();
        assert_eq!(labels, ["Left, low", "Right, charging", "Case"]);
    }

    fn with_audio(edit: impl Fn(&mut AudioState)) -> DeviceState {
        let mut a = AudioState {
            profiles: vec![AudioProfile { id: "a2dp-sink".into(), codec: Codec::Aac, priority: 20 }],
            active_profile: "a2dp-sink".into(),
            volume: Some(42),
            ..Default::default()
        };
        edit(&mut a);
        DeviceState { audio: Some(a), ..device(Model::AirPodsPro3) }
    }

    #[test]
    fn released_sound_is_explained() {
        let mut d = with_audio(|a| (a.active_profile, a.volume) = ("off".into(), None));
        d.wear = Wear { left: PodPlace::InCase, right: PodPlace::InCase };
        let rows = page_of(d.clone()).sound;
        assert_eq!((rows[0].key, rows[0].enabled), (Key::Codec, false), "no output to switch to");
        assert_eq!(rows[0].sub, "Released while you are not wearing them");
        // Switched off by someone else: picking a codec is the way back.
        d.wear.left = PodPlace::InEar;
        let rows = page_of(d).sound;
        assert!(rows[0].enabled && rows[0].sub.starts_with("Sound is off"));
    }

    #[test]
    fn muted_keeps_the_position() {
        let rows = |d| page_of(d).sound.into_iter().find(|r| r.key == Key::Volume).unwrap();
        let r = rows(with_audio(|a| a.muted = true));
        assert_eq!((r.title, r.undo, r.kind), ("Volume, muted", "Unmute", Kind::Slider(42)));
        assert_eq!(rows(with_audio(|_| {})).undo, "");
        assert_eq!(commands(&app(with_audio(|a| a.muted = true)), None, Key::Volume, &Input::Press),
            [Command::SetVolume("A".into(), 42)]);
    }

    #[test]
    fn heart_line_stays_in_the_box() {
        assert!(heart_line(&[60], 300.0, 80.0).is_empty());
        assert!(heart_line(&[60, 61], 0.0, 0.0).is_empty());
        let history: Vec<u8> = (0..600).map(|i| if i % 7 == 0 { 220 } else { 0 }).collect();
        let line = heart_line(&history, 300.0, 80.0);
        assert!(line.len() <= 150);
        assert!(line.iter().all(|(x, y)| (0.0..=300.0).contains(x) && (0.0..=80.0).contains(y)));
        assert_eq!(line.last().unwrap().0, 296.0);
        // Steady pulse: drawn in the middle, not stretched.
        assert!(heart_line(&[60; 30], 300.0, 80.0).iter().all(|p| p.1 == 40.0));
    }

    #[test]
    fn heart_rate_in_the_taskbar_needs_a_pair_that_measures_it() {
        assert!(!keys(&app_rows(&app(device(Model::AirPodsMax)))).contains(&Key::HeartInTray));
        let s = app(device(Model::AirPodsPro3));
        assert!(keys(&app_rows(&s)).contains(&Key::HeartInTray));
        let on = Settings { heart_rate_in_tray: true, ..s.settings.clone() };
        assert_eq!(commands(&s, None, Key::HeartInTray, &Input::Toggle(true)), [Command::SetSettings(on)]);
    }

    #[test]
    fn game_mode_says_what_the_airpods_really_do() {
        let sub = |on, delay_ms| {
            let mut d = device(Model::AirPodsMax);
            d.config.game_mode = on;
            d.delay_ms = delay_ms;
            sound_rows(&d, true).into_iter().find(|r| r.key == Key::GameMode).unwrap().sub
        };
        assert_eq!(sub(true, Some(57)), "Delay is 57 ms");
        assert!(sub(true, Some(149)).contains("Pause"));
        assert!(sub(false, Some(66)).contains("Reconnect"));
        assert_eq!(sub(false, Some(150)), sub(false, None));
        assert!(!keys(&sound_rows(&device(Model::AirPods2), true)).contains(&Key::GameMode));
    }

    #[test]
    fn settings_edits_keep_the_rest() {
        let mut s = app(device(Model::AirPodsMax));
        s.settings.notify_full = true;
        let [Command::SetSettings(new)] = &commands(&s, None, Key::LowBattery, &Input::Toggle(false))[..] else {
            panic!()
        };
        assert_eq!(*new, Settings { low_battery_at: 0, notify_full: true, ..Default::default() });
        // Input that does not fit the control is ignored.
        assert!(commands(&s, None, Key::Full, &Input::Pick(1)).is_empty());
        assert!(commands(&s, None, Key::Name, &Input::Text("  Mine ".into())).is_empty());
    }

    #[test]
    fn prefer_aac_touches_only_devices_that_differ() {
        let mut s = app(device(Model::AirPodsMax));
        s.devices.push(DeviceState { addr: "B".into(), ..device(Model::AirPodsPro3) });
        s.devices[1].config.codec = CodecPreference::Sbc;
        assert_eq!(audio_rows(&s)[0].kind, Kind::Toggle(false));
        let c = commands(&s, None, Key::PreferAac, &Input::Toggle(true));
        assert!(matches!(&c[..], [Command::SetDeviceConfig(a, cfg)] if a == "B" && cfg.codec == CodecPreference::Aac));
    }

    #[test]
    fn cards_stay_put() {
        let with = |addrs: &[&str]| AppState {
            devices: addrs.iter().map(|a| DeviceState { addr: a.to_string(), ..Default::default() }).collect(),
            ..Default::default()
        };
        let mut s = with(&["C", "B", "A"]);
        keep_order(&mut s, &["A".into(), "B".into()]);
        assert_eq!(s, with(&["A", "B", "C"]));
    }

    #[test]
    fn times() {
        assert_eq!(ago(100, 200), "just now");
        assert_eq!(ago(1000, 880), "2 min ago");
        assert_eq!(ago(90_000, 0), "1 day ago");
        assert_eq!(duration(260), "4 h 20 min");
        assert_eq!(duration(120), "2 h");
    }
}
