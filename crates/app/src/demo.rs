//! `--demo`: stand-ins for BlueZ and PipeWire with a scripted story, so everything above the two
//! ports runs for real without hardware. Nothing here touches the system bus or real audio.
//!
//! The story: AirPods Pro 3 connect shortly after start, drain, and get taken out now and then.
//! AirPods Max charge from empty and reconnect in a loop, which is what charge guard is for.
use anyhow::{Context, Result};
use model::*;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

const PRO: usize = 0;
const MAX: usize = 1;

type Change = Box<dyn FnOnce(&mut AudioState)>;
type Port<C, E> = (UnboundedSender<C>, UnboundedReceiver<E>);

pub fn spawn() -> (Port<BtCommand, BtEvent>, Port<AudioCommand, AudioEvent>) {
    let (bt_tx, bt_commands) = mpsc::unbounded_channel();
    let (bt, bt_rx) = mpsc::unbounded_channel();
    let (audio_tx, audio_commands) = mpsc::unbounded_channel();
    let (audio, audio_rx) = mpsc::unbounded_channel();
    let world = World { bt, audio, pods: [Pod::pro(), Pod::max()], scanning: false, clock: 0, seed: 7 };
    tokio::spawn(world.run(bt_commands, audio_commands));
    ((bt_tx, bt_rx), (audio_tx, audio_rx))
}

/// Throw-away home for config and state.
pub struct Dir(PathBuf);

impl Dir {
    pub fn create() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = crate::instance::runtime_dir()?.join("aerotyne-demo");
        // Only one demo runs at a time, so what is there was left by a crash.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).context("cannot create the demo directory")?;
        Ok(Self(dir))
    }
    pub fn paths(&self) -> engine::Paths {
        engine::Paths { config: self.0.join("config.toml"), state: self.0.join("state.json") }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Pod {
    device: BtDevice,
    info: DeviceInfo,
    headset: bool,
    /// Left, right, case; a headset uses the first only.
    level: [u8; 3],
    charging: bool,
    worn: [bool; 2],
    /// Seconds until a connection attempt succeeds.
    connecting: Option<u32>,
    /// Seconds since it connected.
    up: u32,
    controls: Vec<(Control, u8)>,
    /// Seconds the sensor has been running.
    heart: Option<u32>,
    bpm: u8,
    audio: AudioState,
}

impl Pod {
    fn pro() -> Self {
        use Control::*;
        Self {
            device: BtDevice {
                stream: Stream { playing: true, delay_ms: Some(150) },
                addr: "02:00:00:00:00:27".into(),
                name: "Demo AirPods Pro".into(),
                product_id: Some(0x2027),
                ..Default::default()
            },
            info: DeviceInfo { model_number: "A3064".into(), serial: "DEMO00000027".into(), firmware: "8B25".into() },
            headset: false,
            level: [26, 23, 64],
            charging: false,
            worn: [true, true],
            connecting: Some(2),
            up: 0,
            controls: vec![
                (ListeningMode, 2), (AllowOff, 1), (ConversationAwareness, 1), (AdaptiveStrength, 50),
                (PersonalizedVolume, 2), (VolumeSwipe, 1), (VolumeSwipeInterval, 0), (OneBudAnc, 2), (MicMode, 0),
                (PressSpeed, 0), (PressAndHoldDuration, 0), (ToneVolume, 80), (CaseSounds, 1), (PauseOnSleep, 2),
            ],
            heart: None,
            bpm: 72,
            audio: audio_state(55),
        }
    }

    fn max() -> Self {
        use Control::*;
        Self {
            device: BtDevice {
                stream: Stream { playing: true, delay_ms: Some(150) },
                addr: "02:00:00:00:00:0A".into(),
                name: "Demo AirPods Max".into(),
                product_id: Some(0x200A),
                ..Default::default()
            },
            info: DeviceInfo { model_number: "A2096".into(), serial: "DEMO0000000A".into(), firmware: "6F25".into() },
            headset: true,
            level: [1, 0, 0],
            charging: true,
            worn: [false, false],
            connecting: Some(6),
            up: 0,
            controls: vec![
                (ListeningMode, 3), (CrownDirection, 2), (PressSpeed, 0), (PressAndHoldDuration, 0), (ToneVolume, 70),
            ],
            heart: None,
            bpm: 0,
            audio: audio_state(40),
        }
    }

    fn batteries(&self) -> Batteries {
        let part = |level, charging| Some(Battery { level, charging });
        if self.headset {
            return Batteries { headset: part(self.level[0], self.charging), ..Default::default() };
        }
        Batteries {
            left: part(self.level[0], self.charging),
            right: part(self.level[1], self.charging),
            // The case is only heard from while a pod sits in it.
            case: self.charging.then(|| part(self.level[2], false)).flatten(),
            headset: None,
        }
    }

    fn wear(&self) -> AapEvent {
        let place = |worn| match (worn, self.charging && !self.headset) {
            (true, _) => PodPlace::InEar,
            (false, true) => PodPlace::InCase,
            (false, false) => PodPlace::OutOfEar,
        };
        AapEvent::Wear { primary: place(self.worn[0]), secondary: place(self.worn[1]) }
    }

    fn battery(&self) -> AapEvent {
        AapEvent::Battery {
            batteries: self.batteries(),
            primary: if self.headset { Side::Headset } else { Side::Left },
        }
    }
}

/// Starts out on SBC, so picking AAC is something the engine has to do.
fn audio_state(volume: u8) -> AudioState {
    let profile = |id: &str, codec, priority| AudioProfile { id: id.into(), codec, priority };
    AudioState {
        profiles: vec![
            profile("a2dp-sink", Codec::Aac, 130),
            profile("a2dp-sink-sbc", Codec::Sbc, 129),
            profile("a2dp-sink-sbc_xq", Codec::SbcXq, 18),
            profile("headset-head-unit", Codec::Call("mSBC".into()), 3),
        ],
        active_profile: "a2dp-sink-sbc".into(),
        volume: Some(volume),
        muted: false,
        is_default_output: false,
    }
}

struct World {
    bt: UnboundedSender<BtEvent>,
    audio: UnboundedSender<AudioEvent>,
    pods: [Pod; 2],
    scanning: bool,
    /// Seconds since start.
    clock: u32,
    seed: u32,
}

impl World {
    async fn run(mut self, mut bt: UnboundedReceiver<BtCommand>, mut audio: UnboundedReceiver<AudioCommand>) {
        let mut second = tokio::time::interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        second.tick().await;
        loop {
            tokio::select! {
                command = bt.recv() => match command {
                    Some(command) => self.bt_command(command),
                    None => return,
                },
                Some(command) = audio.recv() => self.audio_command(command),
                _ = second.tick() => self.tick(),
            }
        }
    }

    fn emit(&self, event: BtEvent) {
        let _ = self.bt.send(event);
    }
    fn aap(&self, i: usize, event: AapEvent) {
        if self.pods[i].device.connected {
            self.emit(BtEvent::Aap(self.pods[i].device.addr.clone(), event));
        }
    }
    fn device(&self, i: usize) {
        self.emit(BtEvent::Device(self.pods[i].device.clone()));
    }
    fn card(&self, i: usize) {
        if self.pods[i].device.connected {
            let _ = self.audio.send(AudioEvent::Card(self.pods[i].device.addr.clone(), self.pods[i].audio.clone()));
        }
    }
    fn find(&self, addr: &str) -> Option<usize> {
        self.pods.iter().position(|p| p.device.addr == addr)
    }

    fn connect(&mut self, i: usize) {
        let pod = &mut self.pods[i];
        pod.connecting = None;
        if pod.device.connected || pod.device.blocked {
            return;
        }
        pod.device.connected = true;
        (pod.up, pod.heart) = (0, None);
        pod.audio.active_profile = "a2dp-sink-sbc".into();
        self.device(i);
        self.card(i);
    }

    fn session(&self, i: usize) {
        let pod = &self.pods[i];
        self.emit(BtEvent::SessionUp(pod.device.addr.clone()));
        self.aap(i, AapEvent::Info { name: pod.device.name.clone(), info: pod.info.clone() });
        for (control, value) in &pod.controls {
            self.aap(i, AapEvent::Control(*control, *value));
        }
        self.aap(i, pod.battery());
        self.aap(i, pod.wear());
        if i == MAX {
            self.aap(i, AapEvent::Keys(ProximityKeys { irk: DEMO_IRK, enc_key: [0; 16] }));
        }
    }

    fn drop_link(&mut self, i: usize) {
        let pod = &mut self.pods[i];
        pod.connecting = None;
        if !pod.device.connected {
            return;
        }
        pod.device.connected = false;
        pod.heart = None;
        pod.audio.is_default_output = false;
        let addr = pod.device.addr.clone();
        self.emit(BtEvent::SessionDown(addr.clone()));
        self.device(i);
        let _ = self.audio.send(AudioEvent::CardRemoved(addr));
        self.fall_back();
    }

    /// Like the sound server: when the default output goes away, another one takes over.
    fn fall_back(&mut self) {
        let usable = |p: &Pod| p.device.connected && p.audio.active_profile != "off";
        if self.pods.iter().any(|p| usable(p) && p.audio.is_default_output) {
            return;
        }
        if let Some(i) = self.pods.iter().position(usable) {
            self.pods.iter_mut().for_each(|p| p.audio.is_default_output = false);
            self.pods[i].audio.is_default_output = true;
            (0..self.pods.len()).for_each(|i| self.card(i));
        }
    }

    fn bt_command(&mut self, command: BtCommand) {
        log::debug!("demo bluetooth: {command:?}");
        match command {
            BtCommand::Connect(addr) => {
                if let Some(i) = self.find(&addr) {
                    if std::mem::take(&mut self.pods[i].device.blocked) {
                        self.device(i);
                    }
                    self.pods[i].connecting = Some(1);
                }
            }
            BtCommand::Disconnect(addr) => {
                if let Some(i) = self.find(&addr) {
                    self.drop_link(i);
                }
            }
            BtCommand::SetBlocked(addr, blocked) => {
                if let Some(i) = self.find(&addr) {
                    self.pods[i].device.blocked = blocked;
                    if blocked && self.pods[i].device.connected {
                        self.drop_link(i);
                    } else {
                        self.device(i);
                    }
                }
            }
            BtCommand::Send(addr, command) => {
                if let Some(i) = self.find(&addr).filter(|i| self.pods[*i].device.connected) {
                    self.aap_command(i, command);
                }
            }
            BtCommand::SetScanning(on) => self.scanning = on,
            BtCommand::PowerOn => self.emit(BtEvent::Status(BluetoothStatus::Ready)),
            BtCommand::PublishBattery(..) => {}
        }
    }

    fn aap_command(&mut self, i: usize, command: AapCommand) {
        let pod = &mut self.pods[i];
        match command {
            AapCommand::SetControl(control, value) => {
                if let Some(slot) = pod.controls.iter_mut().find(|(c, _)| *c == control) {
                    slot.1 = value;
                    self.aap(i, AapEvent::Control(control, value));
                }
            }
            AapCommand::Rename(name) => {
                pod.device.name = name;
                self.device(i);
            }
            AapCommand::HeartRate(on) => pod.heart = (on && i == PRO).then_some(0),
            AapCommand::RequestKeys => {}
            AapCommand::Buffer(ms) => {
                pod.device.stream.delay_ms = Some(if ms < 100 { 135 } else { 150 });
                self.device(i);
            }
        }
    }

    fn audio_command(&mut self, command: AudioCommand) {
        log::debug!("demo audio: {command:?}");
        let (addr, change): (Addr, Change) = match command {
            AudioCommand::SetProfile(a, profile) => (a, Box::new(move |s| s.active_profile = profile)),
            AudioCommand::SetVolume(a, volume) => (a, Box::new(move |s| s.volume = Some(volume))),
            AudioCommand::Release(a) => (a, Box::new(|s| s.active_profile = "off".into())),
            AudioCommand::MakeDefault(a) => {
                for pod in &mut self.pods {
                    pod.audio.is_default_output = false;
                }
                (a, Box::new(|s| s.is_default_output = true))
            }
            AudioCommand::PausePlayers => {
                let _ = self.audio.send(AudioEvent::PlaybackStopped);
                return;
            }
            AudioCommand::ResumePlayers => {
                let _ = self.audio.send(AudioEvent::PlaybackStarted);
                return;
            }
            AudioCommand::ForgetPaused | AudioCommand::Duck(..) => return,
        };
        if let Some(i) = self.find(&addr) {
            change(&mut self.pods[i].audio);
            (0..self.pods.len()).for_each(|i| self.card(i));
            self.fall_back();
        }
    }

    fn tick(&mut self) {
        self.clock += 1;
        // Bluetooth is late on purpose: the window has to cope with nothing being there yet.
        if self.clock == 1 {
            self.emit(BtEvent::Status(BluetoothStatus::Ready));
            (0..self.pods.len()).for_each(|i| self.device(i));
            let _ = self.audio.send(AudioEvent::PlaybackStarted);
        }
        for i in 0..self.pods.len() {
            if let Some(left) = self.pods[i].connecting {
                self.pods[i].connecting = Some(left.saturating_sub(1));
                if left <= 1 {
                    self.connect(i);
                }
            } else if self.pods[i].device.connected {
                self.pods[i].up += 1;
                if self.pods[i].up == 1 {
                    self.session(i);
                }
            }
        }
        self.pro_story();
        self.max_story();
    }

    fn pro_story(&mut self) {
        let clock = self.clock;
        let pod = &mut self.pods[PRO];
        if clock.is_multiple_of(10) {
            if pod.level[0].min(pod.level[1]) <= 5 {
                pod.level = [100, 100, 40];
            } else {
                pod.level[0] -= 1;
                pod.level[1] -= 1;
            }
            let battery = pod.battery();
            self.aap(PRO, battery);
        }
        // Every 40 s a pod comes out for a moment, every third time both do.
        let both = (clock / 40).is_multiple_of(3);
        let worn = match clock % 40 {
            30..=35 => Some([false, !both]),
            36 => Some([true, true]),
            _ => None,
        };
        let pod = &mut self.pods[PRO];
        if let Some(worn) = worn.filter(|w| *w != pod.worn) {
            pod.worn = worn;
            if worn == [false, false] {
                pod.heart = None; // the sensor has to be asked again, as with the real ones
            }
            let wear = pod.wear();
            self.aap(PRO, wear);
        }
        self.seed = self.seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let step = (self.seed >> 16) % 5;
        let pod = &mut self.pods[PRO];
        if let Some(seconds) = &mut pod.heart {
            *seconds += 1;
            let settled = *seconds > 5;
            if settled {
                pod.bpm = (pod.bpm + step as u8 - 2).clamp(58, 110);
            }
            let bpm = if settled { pod.bpm } else { 40 };
            if *seconds > 2 {
                self.aap(PRO, AapEvent::HeartRate { bpm, settled });
            }
        }
    }

    fn max_story(&mut self) {
        let clock = self.clock;
        let scanning = self.scanning;
        let pod = &mut self.pods[MAX];
        if pod.charging && clock.is_multiple_of(8) {
            pod.level[0] = (pod.level[0] + 1).min(100);
            pod.charging = pod.level[0] < 60;
            let battery = pod.battery();
            self.aap(MAX, battery);
        }
        let pod = &mut self.pods[MAX];
        // Too empty to stay on: comes back every few seconds unless it is refused.
        if pod.charging && pod.level[0] < 10 {
            if pod.device.connected && pod.up >= 3 {
                self.drop_link(MAX);
                self.pods[MAX].connecting = Some(3);
            } else if !pod.device.connected && pod.connecting.is_none() && !pod.device.blocked {
                pod.connecting = Some(3);
            }
        }
        let pod = &self.pods[MAX];
        if scanning && !pod.device.connected && clock.is_multiple_of(2) {
            self.emit(BtEvent::Advert {
                address: DEMO_RPA.into(),
                data: headset_advert(pod.level[0], pod.charging),
                rssi: Some(-48),
            });
        }
    }
}

/// Sample data of the Bluetooth Core specification (Vol 3, Part H, D.7), least significant byte
/// first like the AirPods send it: this address resolves with this key.
const DEMO_IRK: [u8; 16] = [
    0x9b, 0x7d, 0x39, 0x0a, 0xa6, 0x10, 0x10, 0x34, 0x05, 0xad, 0xc8, 0x57, 0xa3, 0x34, 0x02, 0xec,
];
const DEMO_RPA: &str = "70:81:94:0D:FB:AA";

/// Proximity pairing message of an AirPods Max; the encrypted tail is noise.
fn headset_advert(level: u8, charging: bool) -> Vec<u8> {
    let tens = (level / 10).min(10);
    let mut data = vec![0x07, 0x19, 0x01, 0x0A, 0x20, 0x20, tens << 4 | tens, 0x0F, 0x00, 0x00, 0x00];
    if charging {
        data[7] |= 0x30;
    }
    data.extend([0xA5; 16]);
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the story, answering nothing, for this many seconds of paused time.
    async fn events(seconds: u64, commands: &[BtCommand]) -> Vec<BtEvent> {
        let ((bt, mut events), _audio) = spawn();
        for c in commands {
            bt.send(c.clone()).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(seconds * 1000 + 100)).await;
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    fn arrivals(events: &[BtEvent], pid: u16) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, BtEvent::Device(d) if d.connected && d.product_id == Some(pid)))
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn max_flaps_until_blocked() {
        assert!(arrivals(&events(40, &[]).await, 0x200A) >= 4);
        let block = BtCommand::SetBlocked("02:00:00:00:00:0A".into(), true);
        let quiet = events(40, &[block, BtCommand::SetScanning(true)]).await;
        assert_eq!(arrivals(&quiet, 0x200A), 0);
        assert!(quiet.iter().any(|e| matches!(e, BtEvent::Advert { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn pro_connects_and_measures() {
        let ((bt, mut events), _audio) = spawn();
        tokio::time::sleep(Duration::from_secs(5)).await;
        bt.send(BtCommand::Send("02:00:00:00:00:27".into(), AapCommand::HeartRate(true))).unwrap();
        tokio::time::sleep(Duration::from_secs(12)).await;
        let all: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let first = all.iter().position(|e| matches!(e, BtEvent::Aap(_, AapEvent::HeartRate { settled: false, .. })));
        let live = all.iter().position(|e| matches!(e, BtEvent::Aap(_, AapEvent::HeartRate { settled: true, .. })));
        assert!(first.unwrap() < live.unwrap());
        assert!(all.iter().any(|e| matches!(e, BtEvent::SessionUp(_))));
    }
}
