//! Routes events to devices and decides what concerns more than one of them.
use crate::{
    device::{Cx, Dev, Outbox},
    policy,
    store::{ConfigFile, KnownDevice, StateFile},
};
use model::*;
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime},
};
use tokio::time::Instant;

/// Devices that show up connected this soon after Bluetooth is ready were connected before us.
const START_WINDOW: Duration = Duration::from_secs(5);
/// How long BlueZ gets to list a device we know from disk before we hide it.
const PLACEHOLDER_WAIT: Duration = Duration::from_secs(10);
/// A device also "disappears" when bluetoothd dies. Wait and see which one it is.
const REMOVED_WAIT: Duration = Duration::from_secs(3);
const PLAY_RETRY: Duration = Duration::from_secs(2 * 60);
const PLAY_AFTER_DISCONNECT: Duration = Duration::from_secs(60);
const CACHE: usize = 512;

/// The advert functions of `proto`, replaceable in tests.
pub struct Beacon {
    pub parse: fn(&[u8]) -> Option<BleAdvert>,
    pub matches: fn(&[u8; 16], &str) -> bool,
    pub decrypt: fn(&ProximityKeys, &BleAdvert) -> Option<Batteries>,
}

impl Default for Beacon {
    fn default() -> Self {
        Self { parse: proto::parse_advert, matches: proto::rpa_matches, decrypt: proto::decrypt_batteries }
    }
}

pub struct Engine {
    cx: Cx,
    devs: BTreeMap<Addr, Dev>,
    /// Saved settings, also of devices that are not around.
    configs: BTreeMap<Addr, DeviceConfig>,
    /// Cards that arrived before Bluetooth told us whose they are.
    early_cards: HashMap<Addr, AudioState>,
    /// Private address to owner; None for other people's devices.
    owners: HashMap<Addr, Option<Addr>>,
    beacon: Beacon,
    start_until: Option<Instant>,
    scanning: bool,
    /// Start of the current stretch of playback; the scan duty cycle counts from here.
    playing_since: Option<Instant>,
    user_disconnected: Option<Instant>,
}

impl Engine {
    pub fn new(config: ConfigFile, state: StateFile, beacon: Beacon) -> Self {
        let mut configs = config.devices;
        for c in configs.values_mut() {
            c.charge_guard_level = c.charge_guard_level.clamp(1, 100);
        }
        let StateFile { blocked, mut devices } = state;
        for a in &blocked {
            devices.entry(a.clone()).or_default();
        }
        let devs = devices
            .into_iter()
            .map(|(a, k)| {
                let config = configs.get(&a).cloned().unwrap_or_default();
                let ours = blocked.contains(&a);
                // Nothing but a block on record: not worth showing unless BlueZ still has it.
                let hidden = k == KnownDevice::default();
                let mut d = Dev::new(a.clone(), k, config, ours);
                d.hidden = hidden;
                (a, d)
            })
            .collect();
        Self {
            cx: Cx {
                now: Instant::now(),
                wall: unix_now(),
                settings: config.settings,
                bluetooth: BluetoothStatus::Starting,
                closing: false,
                asleep: false,
                awake_since: None,
                out: Outbox::default(),
                state_due: None,
                config_due: None,
                slots: Vec::new(),
            },
            devs,
            configs,
            early_cards: HashMap::new(),
            owners: HashMap::new(),
            beacon,
            start_until: None,
            scanning: false,
            playing_since: None,
            user_disconnected: None,
        }
    }

    // ───────────── step frame ─────────────

    pub fn begin(&mut self, now: Instant) {
        self.cx.now = now;
        self.cx.wall = unix_now();
        self.cx.slots = self.devs.values().filter_map(Dev::slot).collect();
    }

    /// Runs whatever is due and settles what depends on the whole picture.
    pub fn finish(&mut self) {
        let ready = self.cx.bluetooth == BluetoothStatus::Ready;
        let mut forget = Vec::new();
        for (a, d) in &mut self.devs {
            d.tick(&mut self.cx);
            if d.gone_at.is_some_and(|t| t <= self.cx.now) {
                d.gone_at = None;
                if ready && !d.present {
                    d.hidden = true;
                    if d.removed {
                        forget.push(a.clone());
                    }
                }
            }
        }
        for a in forget {
            // Never drop the record of a block, or nobody will ever lift it.
            match self.devs.get_mut(&a) {
                Some(d) if d.blocked_by_us() => d.forget(),
                _ => drop(self.devs.remove(&a)),
            }
            self.owners.clear();
            self.cx.state_due.get_or_insert(self.cx.now);
        }
        self.share_codecs();
        self.update_scan();
    }

    /// Someone puts on a pair while another, connected but unused, occupies the codec it should have.
    fn share_codecs(&mut self) {
        self.cx.slots = self.devs.values().filter_map(Dev::slot).collect();
        let mut leave = Vec::new();
        for d in self.devs.values_mut() {
            let codec = d.awaited();
            if let (Some(holder), Some(codec)) = (d.wait_for_codec(&mut self.cx), codec) {
                leave.push((holder, d.st.name.clone(), codec));
            }
        }
        for (holder, name, codec) in leave {
            self.with(&holder, |d, cx| d.give_way(&name, &codec, cx));
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let devs = self.devs.values().filter_map(|d| d.deadline(self.cx.now));
        devs.chain(self.cx.state_due).chain(self.cx.config_due).chain(self.scan_plan().1).min()
    }

    pub fn take_outbox(&mut self) -> Outbox {
        std::mem::take(&mut self.cx.out)
    }

    pub fn snapshot(&self) -> AppState {
        let mut devices: Vec<_> = self.devs.values().filter(|d| !d.hidden).map(Dev::snapshot).collect();
        let connected = |d: &DeviceState| matches!(d.link, Link::Connected | Link::Disconnecting);
        devices.sort_by_cached_key(|d| (!connected(d), d.name.to_lowercase(), d.addr.clone()));
        AppState { devices, bluetooth: self.cx.bluetooth, settings: self.cx.settings.clone() }
    }

    pub fn config_due(&mut self) -> bool {
        self.cx.config_due.take_if(|t| *t <= self.cx.now).is_some()
    }
    pub fn config_unsaved(&self) -> bool {
        self.cx.config_due.is_some()
    }
    pub fn state_due(&mut self) -> bool {
        self.cx.state_due.take_if(|t| *t <= self.cx.now).is_some()
    }
    pub fn config_file(&self) -> ConfigFile {
        ConfigFile { settings: self.cx.settings.clone(), devices: self.configs.clone() }
    }
    pub fn state_file(&self) -> StateFile {
        StateFile {
            blocked: self.devs.iter().filter(|(_, d)| d.blocked_by_us()).map(|(a, _)| a.clone()).collect(),
            devices: (self.devs.iter().map(|(a, d)| (a.clone(), d.known())))
                .filter(|(_, k)| *k != KnownDevice::default())
                .collect(),
        }
    }

    pub fn block_abandoned(&mut self, addr: &str) {
        if let Some(d) = self.devs.get_mut(addr) {
            d.block_abandoned();
        }
    }

    pub fn close(&mut self) {
        self.cx.closing = true;
        for d in self.devs.values_mut() {
            d.close(&mut self.cx);
        }
        self.update_scan();
    }

    pub fn waiting_for_unblock(&self) -> bool {
        self.cx.bluetooth != BluetoothStatus::Unavailable && self.devs.values().any(Dev::waiting_for_unblock)
    }

    // ───────────── commands ─────────────

    pub fn command(&mut self, c: Command) {
        use Command::*;
        let addr = match &c {
            Connect(a) | ConnectAnyway(a) | Disconnect(a) | SetListeningMode(a, _) | CycleListeningMode(a)
            | SetControl(a, ..) | Rename(a, _) | SetHeartRate(a, _) | SetVolume(a, _) | SetProfile(a, _)
            | MakeDefaultOutput(a) | SetDeviceConfig(a, _) => a.to_uppercase(),
            SetSettings(s) => return self.set_settings(s.clone()),
            PowerOnBluetooth => return self.cx.out.bt.push(BtCommand::PowerOn),
        };
        let cx = &mut self.cx;
        let Some(d) = self.devs.get_mut(&addr) else {
            log::warn!("command for an unknown device");
            return;
        };
        d.st.error = None;
        match c {
            Connect(_) => d.connect(false, cx),
            ConnectAnyway(_) => d.connect_anyway(cx),
            Disconnect(_) => {
                self.user_disconnected = Some(cx.now);
                d.disconnect(cx);
            }
            SetListeningMode(_, m) => d.set_mode(m, cx),
            CycleListeningMode(_) => d.cycle_mode(cx),
            SetControl(_, c, v) => d.set_control(c, v, cx),
            Rename(_, n) => d.rename(&n, cx),
            SetHeartRate(_, on) => d.set_heart_rate(on, cx),
            SetVolume(_, v) => d.set_volume(v, cx),
            SetProfile(_, id) => d.set_profile(id, cx),
            MakeDefaultOutput(_) => {
                if d.make_default(cx) {
                    self.devs.iter_mut().filter(|(a, _)| **a != addr).for_each(|(_, d)| d.yield_output());
                }
            }
            SetDeviceConfig(_, new) => {
                d.set_config(new, cx);
                self.configs.insert(addr, d.st.config.clone());
            }
            SetSettings(_) | PowerOnBluetooth => {}
        }
    }

    fn set_settings(&mut self, mut s: Settings) {
        s.low_battery_at = s.low_battery_at.min(100);
        if s == self.cx.settings {
            return;
        }
        self.cx.settings = s;
        self.cx.save_config();
        for d in self.devs.values_mut() {
            d.publish_battery(&mut self.cx);
        }
    }

    // ───────────── bluetooth ─────────────

    pub fn bt_event(&mut self, e: BtEvent) {
        match e {
            BtEvent::Status(s) => self.on_status(s),
            BtEvent::Device(b) => self.on_device(b),
            BtEvent::Removed(a) => {
                if let Some(d) = self.devs.get_mut(&a.to_uppercase()) {
                    d.on_bluetooth_lost(true, &mut self.cx);
                    d.removed = true;
                    d.gone_at = Some(self.cx.now + REMOVED_WAIT);
                }
            }
            BtEvent::ConnectFailed(a, why) => self.with(&a, |d, cx| d.connect_failed(why, cx)),
            BtEvent::SessionUp(a) => self.with(&a, |d, cx| d.on_session_up(cx)),
            BtEvent::SessionDown(a) => self.with(&a, |d, cx| d.on_session_down(cx)),
            BtEvent::SessionFailed(a) => self.with(&a, |d, _| d.on_session_failed()),
            BtEvent::PowerOnFailed => {
                let text = "Bluetooth could not be turned on.".into();
                self.cx.out.notices.push(Notice::Error(String::new(), text));
            }
            BtEvent::Aap(a, e) => {
                if matches!(e, AapEvent::Keys(_)) {
                    self.owners.clear();
                }
                self.with(&a, |d, cx| d.on_aap(e, cx));
            }
            BtEvent::Advert { address, data, rssi } => self.on_advert(address, &data, rssi),
            BtEvent::Sleep(asleep) => {
                self.cx.asleep = asleep;
                if !asleep {
                    self.cx.awake_since = Some(self.cx.now);
                    self.devs.values_mut().for_each(|d| d.on_wake(&mut self.cx));
                }
            }
        }
    }

    fn with(&mut self, addr: &str, f: impl FnOnce(&mut Dev, &mut Cx)) {
        if let Some(d) = self.devs.get_mut(&addr.to_uppercase()) {
            f(d, &mut self.cx);
        }
    }

    fn on_status(&mut self, s: BluetoothStatus) {
        let old = std::mem::replace(&mut self.cx.bluetooth, s);
        if old == s {
            return;
        }
        let cx = &mut self.cx;
        match s {
            BluetoothStatus::Ready => {
                self.start_until = Some(cx.now + START_WINDOW);
                self.scanning = false;
                for d in self.devs.values_mut() {
                    if !d.present {
                        d.gone_at = Some(cx.now + PLACEHOLDER_WAIT);
                    }
                    d.sync_block(cx);
                }
            }
            BluetoothStatus::Starting => {}
            BluetoothStatus::PoweredOff | BluetoothStatus::Unavailable => {
                let gone = s == BluetoothStatus::Unavailable;
                self.devs.values_mut().for_each(|d| d.on_bluetooth_lost(gone, cx));
            }
        }
    }

    fn on_device(&mut self, mut b: BtDevice) {
        b.addr = b.addr.to_uppercase();
        if self.cx.bluetooth == BluetoothStatus::Unavailable {
            // The last word on a link that went with it. BlueZ will list what it has when it is back.
            return self.with(&b.addr, |d, cx| d.on_bluetooth_lost(true, cx));
        }
        let starting =
            self.cx.bluetooth != BluetoothStatus::Ready || self.start_until.is_some_and(|t| self.cx.now < t);
        let addr = b.addr.clone();
        let d = self.devs.entry(addr.clone()).or_insert_with(|| {
            let config = self.configs.get(&addr).cloned().unwrap_or_default();
            Dev::new(addr.clone(), Default::default(), config, false)
        });
        if let Some(card) = self.early_cards.remove(&addr) {
            d.on_card(card, &mut self.cx);
        }
        d.on_device(b, starting, &mut self.cx);
    }

    fn on_advert(&mut self, address: Addr, data: &[u8], rssi: Option<i16>) {
        let Some(advert) = (self.beacon.parse)(data) else { return };
        let address = address.to_uppercase();
        // Strangers' AirPods advertise all day, so misses are worth remembering too.
        if self.owners.len() >= CACHE {
            self.owners.clear();
        }
        let owner = self.owners.entry(address).or_insert_with_key(|address| {
            let ours = |(a, d): (&Addr, &Dev)| {
                let hit = a == address || d.keys.as_ref().is_some_and(|k| (self.beacon.matches)(&k.irk, address));
                hit.then(|| a.clone())
            };
            self.devs.iter().find_map(ours)
        });
        let Some(d) = owner.as_ref().and_then(|a| self.devs.get_mut(a)) else { return };
        let precise = d.keys.as_ref().and_then(|k| (self.beacon.decrypt)(k, &advert));
        d.on_advert(&advert, precise, rssi, &mut self.cx);
    }

    // ───────────── scanning ─────────────

    /// Should LE discovery run now, and when does the answer change by itself?
    fn scan_plan(&self) -> (bool, Option<Instant>) {
        let d = || self.devs.values().filter(|d| d.present);
        // Adverts are matched by key, so without one there is nothing to hear.
        let can_hear = d().any(|d| !d.connected && d.keys.is_some());
        let useful = d().any(Dev::held) || !d().any(|d| d.connected);
        // Discovery slows down paging.
        let connecting = d().any(|d| d.st.link == Link::Connecting);
        if self.cx.bluetooth != BluetoothStatus::Ready
            || self.cx.asleep
            || self.cx.closing
            || connecting
            || !(can_hear && useful)
        {
            return (false, None);
        }
        match self.playing_since {
            None => (true, None),
            Some(t) => {
                let (on, left) = policy::duty(self.cx.now - t);
                (on, Some(self.cx.now + left))
            }
        }
    }

    fn update_scan(&mut self) {
        let (on, _) = self.scan_plan();
        if on != self.scanning {
            self.scanning = on;
            self.cx.out.bt.push(BtCommand::SetScanning(on));
        }
    }

    // ───────────── audio ─────────────

    pub fn audio_event(&mut self, e: AudioEvent) {
        match e {
            AudioEvent::Card(a, card) => {
                let a = a.to_uppercase();
                match self.devs.get_mut(&a) {
                    Some(d) => d.on_card(card, &mut self.cx),
                    None if self.early_cards.len() < 32 || self.early_cards.contains_key(&a) => {
                        self.early_cards.insert(a, card);
                    }
                    None => {}
                }
            }
            AudioEvent::CardRemoved(a) => {
                let a = a.to_uppercase();
                self.early_cards.remove(&a);
                if let Some(d) = self.devs.get_mut(&a) {
                    d.on_card_removed();
                }
            }
            AudioEvent::PlaybackStarted => {
                self.playing_since.get_or_insert(self.cx.now);
                self.devs.values_mut().for_each(|d| d.on_playback_started(&mut self.cx));
                self.connect_on_play();
            }
            AudioEvent::PlaybackStopped => self.playing_since = None,
        }
    }

    fn connect_on_play(&mut self) {
        let now = self.cx.now;
        let recent = |t: Option<Instant>, d| t.is_some_and(|t| now - t < d);
        let busy = self.devs.values().any(|d| d.connected || d.st.link == Link::Connecting);
        if busy
            || self.cx.asleep
            || self.cx.bluetooth != BluetoothStatus::Ready
            || recent(self.user_disconnected, PLAY_AFTER_DISCONNECT)
        {
            return;
        }
        let candidate = self
            .devs
            .values_mut()
            .filter(|d| d.present && d.st.config.connect_on_play && !d.held() && !d.blocked_elsewhere())
            .filter(|d| !recent(d.play_attempt, PLAY_RETRY))
            .max_by_key(|d| d.st.last_seen);
        if let Some(d) = candidate {
            d.play_attempt = Some(now);
            d.connect(true, &mut self.cx);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
