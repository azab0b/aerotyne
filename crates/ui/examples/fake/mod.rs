//! Made-up application states.
use model::*;
use slint::{LogicalPosition, SharedString, platform::{Key, PointerEventButton, WindowEvent}};
use std::time::SystemTime;

pub const PRO: &str = "AA:BB:CC:00:00:01";
pub const MAX: &str = "AA:BB:CC:00:00:02";

pub struct Shot {
    pub name: &'static str,
    pub state: AppState,
    pub width: f32,
    pub height: f32,
    pub select: Option<&'static str>,
    pub settings: bool,
    pub events: Vec<WindowEvent>,
}

fn battery(level: u8, charging: bool) -> Option<Battery> {
    Some(Battery { level, charging })
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
}

fn pulse(n: usize) -> Vec<u8> {
    (0..n).map(|i| {
        let t = i as f32;
        (64.0 + 5.0 * (t / 41.0).sin() + 2.5 * (t / 9.0).sin() + 1.2 * (t / 3.1).cos()) as u8
    }).collect()
}

pub fn pro() -> DeviceState {
    let profile = |id: &str, codec, priority| AudioProfile { id: id.into(), codec, priority };
    DeviceState {
        addr: PRO.into(),
        name: "AirPods Pro 3".into(),
        model: Model::AirPodsPro3,
        link: Link::Connected,
        controls_ready: true,
        batteries: Batteries { left: battery(84, false), right: battery(81, false), case: battery(60, false), headset: None },
        minutes_left: Some(385),
        wear: Wear { left: PodPlace::InEar, right: PodPlace::InEar },
        listening_mode: Some(ListeningMode::Transparency),
        controls: [
            (Control::ConversationAwareness, 1), (Control::VolumeSwipe, 1), (Control::AllowOff, 1),
            (Control::OneBudAnc, 2), (Control::ToneVolume, 77), (Control::AdaptiveStrength, 50),
            (Control::CaseSounds, 1),
        ].into(),
        audio: Some(AudioState {
            profiles: vec![
                profile("a2dp-sink", Codec::Aac, 20),
                profile("a2dp-sink-sbc", Codec::Sbc, 18),
                profile("a2dp-sink-sbc_xq", Codec::SbcXq, 17),
                profile("headset-head-unit", Codec::Call("mSBC".into()), 3),
            ],
            active_profile: "a2dp-sink".into(),
            volume: Some(42),
            muted: false,
            is_default_output: true,
        }),
        heart_rate: HeartRate { status: HeartRateStatus::Live, bpm: Some(64), history: pulse(420) },
        info: DeviceInfo { model_number: "A3063".into(), serial: "FAKE0SERIAL".into(), firmware: "8A358".into() },
        last_seen: Some(now()),
        ..Default::default()
    }
}

pub fn max() -> DeviceState {
    DeviceState {
        addr: MAX.into(),
        name: "AirPods Max".into(),
        model: Model::AirPodsMax,
        link: Link::OnHold,
        batteries: Batteries { headset: battery(4, true), ..Default::default() },
        info: DeviceInfo { model_number: "A2096".into(), serial: "FAKE1SERIAL".into(), firmware: "6F25".into() },
        last_seen: Some(now() - 130),
        ..Default::default()
    }
}

pub fn app(devices: Vec<DeviceState>) -> AppState {
    AppState { devices, bluetooth: BluetoothStatus::Ready, settings: Settings::default() }
}

fn press(text: impl Into<SharedString>) -> [WindowEvent; 2] {
    let text = text.into();
    [WindowEvent::KeyPressed { text: text.clone() }, WindowEvent::KeyReleased { text }]
}

fn click(x: f32, y: f32) -> [WindowEvent; 3] {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    [WindowEvent::PointerMoved { position }, WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button }]
}

fn drag(path: &[(f32, f32)]) -> Vec<WindowEvent> {
    let button = PointerEventButton::Left;
    let at = |&(x, y): &(f32, f32)| LogicalPosition::new(x, y);
    let mut events: Vec<_> = path.iter().map(|p| WindowEvent::PointerMoved { position: at(p) }).collect();
    events.insert(1, WindowEvent::PointerPressed { position: at(&path[0]), button });
    events.push(WindowEvent::PointerReleased { position: at(&path[path.len() - 1]), button });
    events
}

pub fn shots() -> Vec<Shot> {
    let shot = |name, state| Shot {
        name, state, width: 1000.0, height: 860.0, select: None, settings: false, events: Vec::new(),
    };
    let both = || app(vec![pro(), max()]);
    let edited = |edit: &dyn Fn(&mut DeviceState)| {
        let mut s = both();
        edit(&mut s.devices[0]);
        s
    };
    let max_as = |edit: &dyn Fn(&mut DeviceState)| {
        let mut d = max();
        edit(&mut d);
        app(vec![pro(), d])
    };
    let off = DeviceState {
        link: Link::Disconnected, controls_ready: false, audio: None, heart_rate: HeartRate::default(),
        minutes_left: None, last_seen: Some(now() - 130), ..pro()
    };
    let tabs = |n: usize| (0..n).flat_map(|_| press(Key::Tab)).collect::<Vec<_>>();
    vec![
        Shot { height: 1500.0, ..shot("pro3", both()) },
        shot("pro3-window", both()),
        Shot { height: 1500.0, ..shot("pro3-adaptive", edited(&|d| {
            d.listening_mode = Some(ListeningMode::Adaptive);
            d.heart_rate = HeartRate { status: HeartRateStatus::Starting, ..Default::default() };
            d.batteries.left = battery(12, false);
            d.batteries.right = battery(100, true);
            d.audio.as_mut().unwrap().is_default_output = false;
        })) },
        shot("pro3-heart-off", edited(&|d| {
            d.heart_rate = HeartRate::default();
            d.error = Some("Could not switch to SBC. The headphones refused the codec.".into());
        })),
        shot("pro3-heart-young", edited(&|d| d.heart_rate.history = pulse(25))),
        Shot { select: Some(MAX), ..shot("max-hold", max_as(&|_| {})) },
        Shot { select: Some(MAX), ..shot("max-connecting", max_as(&|d| d.link = Link::Connecting)) },
        Shot { select: Some(MAX), height: 1200.0, ..shot("max-connected", max_as(&|d| {
            d.link = Link::Connected;
            d.controls_ready = true;
            d.batteries.headset = battery(72, false);
            d.listening_mode = Some(ListeningMode::NoiseCancelling);
            d.audio = pro().audio;
            (d.config.game_mode, d.delay_ms) = (true, Some(149));
        })) },
        Shot { select: Some(MAX), width: 720.0, height: 760.0, ..shot("small-max", max_as(&|_| {})) },
        // Headphones off the head: sound released, volume gone. And a muted sink.
        shot("released", edited(&|d| {
            d.wear = Wear { left: PodPlace::InCase, right: PodPlace::InCase };
            d.heart_rate.status = HeartRateStatus::NotWorn;
            let a = d.audio.as_mut().unwrap();
            (a.active_profile, a.volume, a.is_default_output) = ("off".into(), None, false);
        })),
        Shot { height: 1200.0, ..shot("codecs-muted-long-name", edited(&|d| {
            d.name = "Somebody's rather long AirPods Pro name with Ünïcödé 日本".into();
            let a = d.audio.as_mut().unwrap();
            a.muted = true;
            for (id, name) in [("ldac", "LDAC"), ("aptx_ad", "aptX Adaptive"), ("opus_05", "Opus 05 Duplex")] {
                a.profiles.push(AudioProfile { id: id.into(), codec: Codec::Other(name.into()), priority: 5 });
            }
        })) },
        shot("disconnected", app(vec![off.clone(), max()])),
        Shot { settings: true, height: 1100.0, ..shot("settings", both()) },
        shot("empty", app(vec![])),
        shot("starting", AppState::default()),
        shot("bluetooth-off", AppState { bluetooth: BluetoothStatus::PoweredOff, ..app(vec![off.clone(), max()]) }),
        Shot { events: click(618.0, 523.0).to_vec(), ..shot("bluetooth-turning-on",
            AppState { bluetooth: BluetoothStatus::PoweredOff, ..app(vec![off, max()]) }) },
        shot("unavailable", AppState { bluetooth: BluetoothStatus::Unavailable, ..app(vec![]) }),
        Shot { width: 720.0, height: 560.0, ..shot("small", both()) },
        Shot { width: 720.0, height: 560.0, settings: true, ..shot("small-settings", both()) },
        Shot { width: 1600.0, height: 1100.0, ..shot("large", both()) },
        // Keyboard: walk to a control below the fold, which must scroll into view with a ring.
        Shot { width: 860.0, height: 600.0, events: tabs(12), ..shot("keyboard", both()) },
        Shot { events: [tabs(7), press(Key::RightArrow).into()].concat(), ..shot("keyboard-mode", both()) },
        // Clicks: connect the Max, choose noise cancelling.
        Shot { events: [click(118.0, 309.0).to_vec(), click(841.0, 346.0).to_vec()].concat(),
            ..shot("clicks", both()) },
        // Drag the volume slider: throttled commands, then the final position.
        Shot { height: 1500.0, events: drag(&[(431.0, 845.0), (460.0, 845.0), (490.0, 853.0)]), ..shot("drag", both()) },
        // Rename, and drop an unfinished name when another device is picked.
        Shot { height: 1500.0, events: [click(550.0, 1184.0).to_vec(), press("Z").into()].concat(),
            ..shot("rename", both()) },
        Shot { height: 1500.0, events: [click(550.0, 1184.0).to_vec(), press("Z").into(), press(Key::Return).into()]
            .concat(), ..shot("renamed", both()) },
        Shot { height: 1500.0, events: [click(550.0, 1184.0).to_vec(), press("Z").into(),
            click(118.0, 250.0).to_vec(), press(Key::Return).into()].concat(), ..shot("rename-dropped", both()) },
    ]
}
