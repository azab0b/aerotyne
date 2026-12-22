//! Shared vocabulary of Aerotyne. Pure data: no I/O, no async.
//!
//! Data flow (every arrow is a channel, nothing blocks anything else):
//!
//! ```text
//!   bt  ──BtEvent──▶ ┌────────┐ ──watch<Arc<AppState>>──▶ ui / tray / ipc
//!   audio ─AudioEvent▶│ engine │ ──broadcast<Notice>─────▶ popup / notifications
//!   ui/tray/ipc ─Command▶└────────┘ ──BtCommand / AudioCommand──▶ bt / audio
//! ```
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod device;
pub use device::*;

/// Upper-case colon separated Bluetooth address, `AA:BB:CC:DD:EE:FF`.
pub type Addr = String;

// ───────────────────────────── state ─────────────────────────────

/// Complete snapshot of the application. The UI renders this and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppState {
    /// Paired AirPods, connected first, then by name.
    pub devices: Vec<DeviceState>,
    pub bluetooth: BluetoothStatus,
    pub settings: Settings,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BluetoothStatus {
    #[default]
    Starting,
    Ready,
    PoweredOff,
    /// bluetoothd is not running or there is no adapter.
    Unavailable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Link {
    #[default]
    Disconnected,
    Connecting,
    /// Bluetooth is up. `DeviceState::controls_ready` says whether AAP is too.
    Connected,
    Disconnecting,
    /// Charge guard is holding this device off until it has charged.
    OnHold,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceState {
    pub addr: Addr,
    pub name: String,
    pub model: Model,
    pub link: Link,
    /// AAP session is up, so listening mode, toggles etc. can be changed.
    pub controls_ready: bool,
    pub batteries: Batteries,
    /// Unix seconds of the latest battery reading, live or from BLE.
    pub battery_updated: Option<u64>,
    /// Estimated minutes of listening left; None until there is enough history.
    pub minutes_left: Option<u32>,
    pub wear: Wear,
    pub listening_mode: Option<ListeningMode>,
    /// Last known raw value of every AAP control the device has reported.
    pub controls: BTreeMap<Control, u8>,
    pub audio: Option<AudioState>,
    pub heart_rate: HeartRate,
    /// Playback delay the device reports, while connected.
    pub delay_ms: Option<u16>,
    pub info: DeviceInfo,
    pub config: DeviceConfig,
    /// Unix seconds.
    pub last_seen: Option<u64>,
    /// Short human sentence for the last failed action, cleared by the next one.
    pub error: Option<String>,
}

/// Live heart rate (AirPods Pro 3). Health data: memory only, never written to disk or logged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartRate {
    pub status: HeartRateStatus,
    /// Latest settled reading; None unless `status` is `Live`.
    pub bpm: Option<u8>,
    /// Settled readings of this session, oldest first, at most `HeartRate::HISTORY`.
    pub history: Vec<u8>,
}

impl HeartRate {
    /// Ten minutes at one reading per second.
    pub const HISTORY: usize = 600;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeartRateStatus {
    #[default]
    Off,
    /// Asked for, no settled reading yet (sensor warm-up takes several seconds).
    Starting,
    Live,
    /// Wanted, but no pod is worn. Resumes by itself.
    NotWorn,
    /// No reading arrived in time; turning it off and on retries.
    Failed,
}

/// Percentages. `None` means unknown or not present.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batteries {
    pub left: Option<Battery>,
    pub right: Option<Battery>,
    pub case: Option<Battery>,
    pub headset: Option<Battery>,
}

impl Batteries {
    /// Lowest level among the parts that play sound (ignores the case).
    pub fn lowest(&self) -> Option<Battery> {
        [self.left, self.right, self.headset].into_iter().flatten().min_by_key(|b| b.level)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Battery {
    pub level: u8,
    pub charging: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PodPlace {
    InEar,
    OutOfEar,
    InCase,
    #[default]
    Unknown,
}

/// For headsets both sides carry the same value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wear {
    pub left: PodPlace,
    pub right: PodPlace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub model_number: String,
    pub serial: String,
    pub firmware: String,
}

/// Audio side of a connected device, as seen by PipeWire/PulseAudio.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioState {
    pub profiles: Vec<AudioProfile>,
    /// `AudioProfile::id` of the active profile, "off" when released.
    pub active_profile: String,
    /// 0..=100, may exceed 100 when the user boosts the sink.
    pub volume: Option<u8>,
    pub muted: bool,
    pub is_default_output: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioProfile {
    /// Profile name such as `a2dp-sink` or `a2dp-sink-sbc`.
    pub id: String,
    pub codec: Codec,
    pub priority: u32,
}

/// NB: the *profile name does not tell you the codec*. PipeWire calls its best codec plain
/// `a2dp-sink`; the codec is only in the description ("..., codec AAC)").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    Aac,
    Sbc,
    SbcXq,
    /// Headset profile with microphone; string is the codec, e.g. "mSBC".
    Call(String),
    Other(String),
}

impl Codec {
    pub fn label(&self) -> String {
        match self {
            Codec::Aac => "AAC".into(),
            Codec::Sbc => "SBC".into(),
            Codec::SbcXq => "SBC-XQ".into(),
            Codec::Call(c) => format!("Call ({c})"),
            Codec::Other(c) => c.clone(),
        }
    }
}

// ─────────────────────────── settings ────────────────────────────

/// Persisted as TOML in `$XDG_CONFIG_HOME/aerotyne/config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub start_at_login: bool,
    pub popup_on_connect: bool,
    /// Offer a "Connect" popup when a known, disconnected device is opened nearby.
    pub popup_nearby: bool,
    pub notifications: bool,
    /// Percent; 0 turns low-battery warnings off.
    pub low_battery_at: u8,
    pub notify_full: bool,
    /// Publish battery through BlueZ so Plasma/GNOME/UPower show it.
    pub share_battery: bool,
    pub switch_output_on_connect: bool,
    /// Show the pulse as a tray item of its own while it is being measured.
    pub heart_rate_in_tray: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            start_at_login: false,
            popup_on_connect: true,
            popup_nearby: true,
            notifications: true,
            low_battery_at: 20,
            notify_full: false,
            share_battery: true,
            switch_output_on_connect: true,
            // Panels end up in screenshots and screen shares, so this has to be asked for.
            heart_rate_in_tray: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceConfig {
    /// false: only connects when the user asks for it.
    pub auto_connect: bool,
    /// Hold the device off when it reconnects in a loop while charging from empty.
    pub charge_guard: bool,
    /// The guard lets go once the battery reaches this level.
    pub charge_guard_level: u8,
    pub codec: CodecPreference,
    pub ear_detection: EarDetection,
    /// Hand audio back to the previous output while nothing is worn.
    pub release_when_removed: bool,
    /// Connect to this device when playback starts and no AirPods are connected.
    pub connect_on_play: bool,
    /// Ask for a small playback buffer, like Game Mode on an iPhone.
    pub game_mode: bool,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            auto_connect: true,
            charge_guard: true,
            charge_guard_level: 10,
            codec: CodecPreference::Aac,
            ear_detection: EarDetection::OneRemoved,
            release_when_removed: true,
            connect_on_play: false,
            game_mode: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecPreference {
    /// AAC, else the highest-priority A2DP profile.
    #[default]
    Aac,
    Sbc,
    /// Never touch the profile.
    System,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EarDetection {
    #[default]
    OneRemoved,
    BothRemoved,
    Off,
}

// ─────────────────────────── commands ────────────────────────────

/// Everything a user can ask for, from any front end. Also the IPC wire format (JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    Connect(Addr),
    /// Connect even though charge guard is holding the device; pauses the guard for a while.
    ConnectAnyway(Addr),
    Disconnect(Addr),
    SetListeningMode(Addr, ListeningMode),
    /// Next mode the device supports.
    CycleListeningMode(Addr),
    SetControl(Addr, Control, u8),
    Rename(Addr, String),
    SetHeartRate(Addr, bool),
    SetVolume(Addr, u8),
    SetProfile(Addr, String),
    MakeDefaultOutput(Addr),
    SetDeviceConfig(Addr, DeviceConfig),
    SetSettings(Settings),
    PowerOnBluetooth,
}

/// Something worth showing for a moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Notice {
    Connected(Addr),
    Disconnected(Addr),
    /// Known device is close and not connected.
    Nearby(Addr),
    /// Charge guard started holding the device.
    OnHold(Addr),
    /// Charge guard released the device.
    Charged(Addr),
    LowBattery(Addr, u8),
    FullyCharged(Addr),
    /// An empty address means it concerns the whole app.
    Error(Addr, String),
}

impl Notice {
    pub fn addr(&self) -> &str {
        match self {
            Notice::Connected(a) | Notice::Disconnected(a) | Notice::Nearby(a) | Notice::OnHold(a)
            | Notice::Charged(a) | Notice::LowBattery(a, _) | Notice::FullyCharged(a)
            | Notice::Error(a, _) => a,
        }
    }
}

// ───────────────────── bluetooth port (crate `bt`) ─────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum BtCommand {
    /// Unblocks first if needed. Result arrives as `Link`/`ConnectFailed` events.
    Connect(Addr),
    Disconnect(Addr),
    /// BlueZ `Device1.Blocked`. Refuses all incoming connections; also drops a live one.
    SetBlocked(Addr, bool),
    /// Send over the AAP session; dropped with a warning when there is none.
    Send(Addr, AapCommand),
    /// Start/stop LE discovery (adverts). Idempotent.
    SetScanning(bool),
    /// Publish/withdraw battery through BlueZ BatteryProviderManager1.
    PublishBattery(Addr, Option<u8>),
    PowerOn,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BtEvent {
    Status(BluetoothStatus),
    /// Paired AirPods found or its properties changed. Always the full record.
    Device(BtDevice),
    Removed(Addr),
    ConnectFailed(Addr, String),
    /// AAP session finished its handshake.
    SessionUp(Addr),
    SessionDown(Addr),
    /// No session after repeated tries; there will be no more until the device reconnects.
    SessionFailed(Addr),
    PowerOnFailed,
    Aap(Addr, AapEvent),
    /// Apple manufacturer data (company 0x004C, without the company id).
    Advert { address: Addr, data: Vec<u8>, rssi: Option<i16> },
    /// logind: true just before sleep, false after wake-up.
    Sleep(bool),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtDevice {
    pub addr: Addr,
    pub name: String,
    pub connected: bool,
    pub blocked: bool,
    /// Product id from Modalias (`bluetooth:v004Cp2027d...` → 0x2027).
    pub product_id: Option<u16>,
    pub stream: Stream,
}

/// The media connection, as BlueZ sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stream {
    pub playing: bool,
    /// Playback delay the device itself reports.
    pub delay_ms: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AapCommand {
    SetControl(Control, u8),
    Rename(String),
    RequestKeys,
    /// Start/stop one reading per second. Must be sent again after pods are re-inserted.
    HeartRate(bool),
    /// How many milliseconds of sound to buffer. A wish: every model has a floor of its own. Goes back to
    /// the default when the stream is set up anew.
    Buffer(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AapEvent {
    /// Parts that are absent or disconnected are None.
    /// `primary` means nothing when no pod or headset is listed.
    Battery { batteries: Batteries, primary: Side },
    /// Primary/secondary, *not* left/right; combine with the latest `primary`.
    Wear { primary: PodPlace, secondary: PodPlace },
    Control(Control, u8),
    Info { name: String, info: DeviceInfo },
    Keys(ProximityKeys),
    /// Conversation awareness: wearer started/stopped speaking.
    Speaking(bool),
    /// `settled` is false for warm-up readings, whose bpm is wrong.
    HeartRate { bpm: u8, settled: bool },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    #[default]
    Left,
    Right,
    Headset,
}

/// Secrets: never log these.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProximityKeys {
    pub irk: [u8; 16],
    pub enc_key: [u8; 16],
}

impl std::fmt::Debug for ProximityKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProximityKeys(redacted)")
    }
}

/// Decoded proximity-pairing advert (cleartext part, 10% battery steps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleAdvert {
    pub model: Model,
    pub batteries: Batteries,
    pub wear: Wear,
    /// Which pod is broadcasting; needed to decrypt precise levels.
    pub primary: Side,
    pub lid_open: Option<bool>,
    /// Trailing 16 bytes, AES-128 encrypted with `ProximityKeys::enc_key`.
    pub encrypted: Option<[u8; 16]>,
}

// ───────────────────────── audio port (crate `audio`) ─────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    SetProfile(Addr, String),
    SetVolume(Addr, u8),
    MakeDefault(Addr),
    /// Set profile "off", letting the system fall back to another output.
    Release(Addr),
    /// Pause every playing MPRIS player and remember which ones.
    PausePlayers,
    /// Resume only the players `PausePlayers` paused. No-op when there are none.
    ResumePlayers,
    /// Forget paused players (user took over).
    ForgetPaused,
    /// Lower / restore sink volume for conversation awareness.
    Duck(Addr, bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// Full record whenever a bluez card appears or changes.
    Card(Addr, AudioState),
    CardRemoved(Addr),
    /// Some MPRIS player went from not playing to playing.
    PlaybackStarted,
    PlaybackStopped,
}
