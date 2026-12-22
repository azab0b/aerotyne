//! The whole engine against fake ports, on tokio's paused clock.
use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

const MAX: &str = "AA:AA:AA:AA:AA:01";
const PRO: &str = "AA:AA:AA:AA:AA:02";

fn beacon() -> Beacon {
    // Fake advert: [battery level, charging, lid (0 closed, 1 open, 2 unknown), 1 when "encrypted" levels work].
    // Fake private address: "R1:..." belongs to the key made of ones.
    Beacon {
        parse: |d| {
            let [level, charging, lid, _] = *d else { return None };
            let b = Some(Battery { level: level / 10 * 10, charging: charging == 1 });
            Some(BleAdvert {
                model: Model::AirPodsMax,
                batteries: Batteries { headset: b, ..Default::default() },
                wear: Wear::default(),
                primary: Side::Headset,
                lid_open: [Some(false), Some(true), None][lid as usize],
                encrypted: Some([level; 16]),
            })
        },
        matches: |irk, a| a == format!("R{}", irk[0]),
        decrypt: |_, a| {
            let level = a.encrypted?[0];
            Some(Batteries { headset: Some(Battery { level, ..a.batteries.headset? }), ..Default::default() })
        },
    }
}

struct Rig {
    dir: PathBuf,
    bt: mpsc::UnboundedReceiver<BtCommand>,
    bt_ev: mpsc::UnboundedSender<BtEvent>,
    audio: mpsc::UnboundedReceiver<AudioCommand>,
    audio_ev: mpsc::UnboundedSender<AudioEvent>,
    handle: Handle,
    notices: broadcast::Receiver<Notice>,
    stop: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
    keep: bool,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn temp_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("engine-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn dev(addr: &str, connected: bool) -> BtDevice {
    let (name, id) = if addr == MAX { ("Max", 0x200A) } else { ("Pro", 0x2027) };
    BtDevice { addr: addr.into(), name: name.into(), connected, blocked: false, product_id: Some(id), stream: Stream::default() }
}

fn headset(level: u8, charging: bool) -> AapEvent {
    let headset = Some(Battery { level, charging });
    AapEvent::Battery { batteries: Batteries { headset, ..Default::default() }, primary: Side::Headset }
}

fn wear(primary: PodPlace, secondary: PodPlace) -> AapEvent {
    AapEvent::Wear { primary, secondary }
}

fn card(active: &str, default: bool) -> AudioState {
    let p = |id: &str, codec, priority| AudioProfile { id: id.into(), codec, priority };
    AudioState {
        profiles: vec![
            p("off", Codec::Other("off".into()), 0),
            p("a2dp-sink", Codec::Aac, 16),
            p("a2dp-sink-sbc", Codec::Sbc, 18),
            p("headset-head-unit", Codec::Call("mSBC".into()), 1),
        ],
        active_profile: active.into(),
        volume: Some(50),
        muted: false,
        is_default_output: default,
    }
}

impl Rig {
    /// `config` is config.toml, `state` is state.json; None leaves the file out.
    fn start_in(dir: PathBuf, config: Option<&str>, state: Option<String>) -> Self {
        if let Some(c) = config {
            std::fs::write(dir.join("config.toml"), c).unwrap();
        }
        if let Some(s) = state {
            std::fs::write(dir.join("state.json"), s).unwrap();
        }
        let (bt_tx, bt) = mpsc::unbounded_channel();
        let (bt_ev, bt_rx) = mpsc::unbounded_channel();
        let (audio_tx, audio) = mpsc::unbounded_channel();
        let (audio_ev, audio_rx) = mpsc::unbounded_channel();
        let (stop, shutdown) = oneshot::channel();
        let paths = Paths { config: dir.join("config.toml"), state: dir.join("state.json") };
        let (handle, join) = spawn_with(Ports { bt_tx, bt_rx, audio_tx, audio_rx }, paths, shutdown, beacon());
        let notices = handle.notices.subscribe();
        Self { dir, bt, bt_ev, audio, audio_ev, handle, notices, stop: Some(stop), join, keep: false }
    }

    /// Bluetooth ready, start-up window over, both devices paired and disconnected.
    async fn ready(config: &str) -> Self {
        let mut r = Self::start_in(temp_dir(), Some(config), None);
        r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
        r.ev(BtEvent::Device(dev(MAX, false))).await;
        r.ev(BtEvent::Device(dev(PRO, false))).await;
        r.wait(20).await;
        r.bt();
        r
    }

    async fn ms(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    async fn wait(&self, secs: u64) {
        self.ms(secs * 1000).await;
    }
    async fn ev(&mut self, e: BtEvent) {
        self.bt_ev.send(e).unwrap();
        self.ms(5).await;
    }
    async fn aap(&mut self, a: &str, e: AapEvent) {
        self.ev(BtEvent::Aap(a.into(), e)).await;
    }
    async fn au(&mut self, e: AudioEvent) {
        self.audio_ev.send(e).unwrap();
        self.ms(5).await;
    }
    async fn cmd(&mut self, c: Command) {
        self.handle.commands.send(c).unwrap();
        self.ms(5).await;
    }
    async fn link(&mut self, a: &str, up: bool) {
        self.ev(BtEvent::Device(dev(a, up))).await;
    }
    async fn blocked(&mut self, a: &str, blocked: bool) {
        self.ev(BtEvent::Device(BtDevice { blocked, ..dev(a, false) })).await;
    }
    async fn advert(&mut self, level: u8, charging: bool, lid: u8, rssi: i16) {
        let data = vec![level, charging as u8, lid, 1];
        self.ev(BtEvent::Advert { address: "R1".into(), data, rssi: Some(rssi) }).await;
    }
    /// Connected through the engine's eyes, with a session and a card.
    async fn up(&mut self, a: &str) {
        self.link(a, true).await;
        self.ev(BtEvent::SessionUp(a.into())).await;
        self.au(AudioEvent::Card(a.into(), card("a2dp-sink", false))).await;
        self.bt();
        self.audio();
        self.notes();
    }
    async fn flap(&mut self, a: &str) {
        self.link(a, true).await;
        self.wait(10).await;
        self.link(a, false).await;
        self.wait(5).await;
    }

    fn bt(&mut self) -> Vec<BtCommand> {
        std::iter::from_fn(|| self.bt.try_recv().ok()).collect()
    }
    fn blocks(&mut self) -> Vec<bool> {
        let v = self.bt();
        v.into_iter().filter_map(|c| if let BtCommand::SetBlocked(_, b) = c { Some(b) } else { None }).collect()
    }
    fn scans(&mut self) -> Vec<bool> {
        let v = self.bt();
        v.into_iter().filter_map(|c| if let BtCommand::SetScanning(b) = c { Some(b) } else { None }).collect()
    }
    fn audio(&mut self) -> Vec<AudioCommand> {
        std::iter::from_fn(|| self.audio.try_recv().ok()).collect()
    }
    fn notes(&mut self) -> Vec<Notice> {
        std::iter::from_fn(|| self.notices.try_recv().ok()).collect()
    }
    fn dev(&self, a: &str) -> DeviceState {
        self.handle.state.borrow().devices.iter().find(|d| d.addr == a).cloned().expect("device listed")
    }
    fn saved(&self) -> store::StateFile {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state.json")).unwrap()).unwrap()
    }
    async fn configure(&mut self, a: &str, f: impl FnOnce(&mut DeviceConfig)) {
        let mut c = self.dev(a).config;
        f(&mut c);
        self.cmd(Command::SetDeviceConfig(a.into(), c)).await;
    }
    async fn give_keys(&mut self, a: &str) {
        self.aap(a, AapEvent::Keys(ProximityKeys { irk: [1; 16], enc_key: [7; 16] })).await;
    }
    /// Hold the Max by three quick drops, with BlueZ confirming the block.
    async fn hold(&mut self) {
        self.give_keys(MAX).await;
        for _ in 0..3 {
            self.flap(MAX).await;
        }
        assert_eq!(self.dev(MAX).link, Link::OnHold);
        self.blocked(MAX, true).await;
    }
}

fn set_profile(id: &str) -> AudioCommand {
    AudioCommand::SetProfile(MAX.into(), id.into())
}

// ───────────── charge guard and blocking ─────────────

#[tokio::test(start_paused = true)]
async fn guard_holds_after_three_flaps_and_tells_once() {
    let mut r = Rig::ready("").await;
    for _ in 0..3 {
        r.flap(MAX).await;
    }
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    let blocks = r.blocks();
    assert!(!blocks.is_empty() && blocks.iter().all(|b| *b), "sent, and again while BlueZ says nothing");
    assert_eq!(
        r.notes(),
        [Notice::Connected(MAX.into()), Notice::Disconnected(MAX.into()), Notice::OnHold(MAX.into())],
        "only the first flap is announced"
    );
    // One more connection squeezed in before the block took hold.
    r.flap(MAX).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    assert_eq!(r.notes(), []);
    assert_eq!(r.dev(PRO).link, Link::Disconnected);
}

#[tokio::test(start_paused = true)]
async fn guard_holds_on_first_drop_when_charging_from_empty() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.aap(MAX, headset(2, true)).await;
    r.wait(10).await;
    r.link(MAX, false).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    assert_eq!(r.blocks(), [true]);
}

#[tokio::test(start_paused = true)]
async fn empty_pods_charging_in_the_case_are_not_a_brown_out() {
    let pods = |left, right| {
        let b = |(level, charging)| Some(Battery { level, charging });
        AapEvent::Battery { batteries: Batteries { left: b(left), right: b(right), ..Default::default() }, primary: Side::Right }
    };
    let mut r = Rig::ready("").await;
    // A look into the case.
    r.link(PRO, true).await;
    r.aap(PRO, pods((6, true), (7, true))).await;
    r.wait(10).await;
    r.link(PRO, false).await;
    assert_eq!(r.dev(PRO).link, Link::Disconnected);
    r.notes();
    // One flat pod in the case says nothing about the good one in the ear, however often it drops.
    r.wait(300).await;
    for _ in 0..4 {
        r.link(PRO, true).await;
        r.aap(PRO, pods((6, true), (80, false))).await;
        assert!(r.notes().contains(&Notice::Connected(PRO.into())));
        r.wait(5).await;
        r.link(PRO, false).await;
    }
    assert_eq!(r.dev(PRO).link, Link::Disconnected);
    assert_eq!(r.blocks(), [] as [bool; 0]);
}

#[tokio::test(start_paused = true)]
async fn links_that_drop_just_before_the_adapter_are_not_flaps() {
    for lost in [BluetoothStatus::PoweredOff, BluetoothStatus::Unavailable] {
        let mut r = Rig::ready("").await;
        for _ in 0..4 {
            r.link(MAX, true).await;
            r.wait(6).await;
            r.link(MAX, false).await;
            r.ev(BtEvent::Status(lost)).await;
            r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
            r.link(MAX, false).await;
        }
        assert_eq!(r.dev(MAX).link, Link::Disconnected);
        assert_eq!(r.blocks(), [] as [bool; 0]);
        // A hold that began with such a drop is taken back, block and all.
        r.link(MAX, true).await;
        r.aap(MAX, headset(2, true)).await;
        r.link(MAX, false).await;
        assert_eq!(r.dev(MAX).link, Link::OnHold);
        r.ev(BtEvent::Status(lost)).await;
        assert_eq!(r.dev(MAX).link, Link::Disconnected);
        r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
        r.blocked(MAX, true).await;
        assert_eq!(r.blocks().last(), Some(&false));
        r.blocked(MAX, false).await;
        r.wait(60).await;
        assert!(r.saved().blocked.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn last_word_from_a_dying_bluetoothd_does_not_bring_the_device_back() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.ev(BtEvent::Status(BluetoothStatus::Unavailable)).await;
    r.link(MAX, false).await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    assert_eq!(r.blocks(), [] as [bool; 0], "nobody there to ask");
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.link(MAX, false).await;
    assert_eq!(r.blocks(), [true]);
}

#[tokio::test(start_paused = true)]
async fn pairing_again_ends_a_hold() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.wait(30).await;
    r.bt();
    r.ev(BtEvent::Removed(MAX.into())).await;
    r.wait(10).await;
    r.link(MAX, true).await;
    assert_eq!(r.dev(MAX).link, Link::Connected);
    assert_eq!(r.blocks(), [] as [bool; 0]);
    r.wait(2).await;
    assert!(r.saved().blocked.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_removed_device_leaves_only_its_block_behind() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.ev(BtEvent::Removed(MAX.into())).await;
    r.wait(60).await;
    let saved = r.saved();
    assert!(saved.blocked.contains(MAX) && !saved.devices.contains_key(MAX));
    r.join.abort();
    r.keep = true;
    let r = Rig::start_in(r.dir.clone(), None, None);
    assert!(r.handle.state.borrow().devices.iter().all(|d| d.addr != MAX), "no nameless placeholder");
}

#[tokio::test(start_paused = true)]
async fn cancelled_connection_that_arrives_anyway_is_ended_quietly() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.aap(MAX, headset(2, true)).await;
    r.wait(60).await;
    r.link(MAX, false).await;
    r.notes();
    r.cmd(Command::Connect(MAX.into())).await;
    r.cmd(Command::Disconnect(MAX.into())).await;
    r.bt();
    r.link(MAX, true).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnecting);
    assert!(r.bt().contains(&BtCommand::Disconnect(MAX.into())));
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink", false))).await;
    r.link(MAX, false).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.notes(), []);
    assert_eq!(r.audio(), []);
    // Later on it is a normal connection again.
    r.wait(10).await;
    r.aap(MAX, headset(50, true)).await;
    r.link(MAX, true).await;
    assert_eq!(r.notes(), [Notice::Connected(MAX.into())]);
}

#[tokio::test(start_paused = true)]
async fn block_is_on_disk_before_it_is_sent() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.aap(MAX, headset(2, true)).await;
    r.link(MAX, false).await;
    loop {
        if r.bt.recv().await.unwrap() == BtCommand::SetBlocked(MAX.into(), true) {
            break;
        }
    }
    assert!(r.saved().blocked.contains(MAX));
}

#[tokio::test(start_paused = true)]
async fn no_block_when_state_cannot_be_saved() {
    let mut r = Rig::ready("").await;
    r.wait(400).await;
    let _ = std::fs::remove_file(r.dir.join("state.json"));
    std::fs::create_dir_all(r.dir.join("state.json/x")).unwrap(); // rename onto this fails
    for _ in 0..3 {
        r.flap(MAX).await;
    }
    assert_eq!(r.blocks(), [] as [bool; 0]);
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
}

#[tokio::test(start_paused = true)]
async fn advert_with_enough_charge_releases() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.bt();
    r.notes();
    r.advert(9, true, 2, -80).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    r.ev(BtEvent::Advert { address: "R2".into(), data: vec![90, 1, 2, 1], rssi: None }).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold, "someone else's");
    r.advert(10, true, 2, -80).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.blocks(), [false]);
    assert_eq!(r.notes(), [Notice::Charged(MAX.into())]);
    r.blocked(MAX, false).await;
    r.wait(2).await;
    assert!(r.saved().blocked.is_empty());
}

#[tokio::test(start_paused = true)]
async fn release_leaves_auto_connect_off_devices_blocked() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.bt();
    r.advert(50, true, 2, -80).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.blocks(), [] as [bool; 0]);
    assert!(r.saved().blocked.contains(MAX));
}

#[tokio::test(start_paused = true)]
async fn without_a_reading_it_tries_once_and_holds_again_quietly() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.bt();
    r.notes();
    r.wait(20 * 60 - 10).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    r.wait(7).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.blocks(), [false]);
    r.blocked(MAX, false).await;
    r.link(MAX, true).await;
    r.wait(10).await;
    r.link(MAX, false).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    assert_eq!(r.blocks(), [true]);
    assert_eq!(r.notes(), []);
    // The next try sticks.
    r.blocked(MAX, true).await;
    r.wait(20 * 60).await;
    r.blocked(MAX, false).await;
    r.link(MAX, true).await;
    assert_eq!(r.notes(), []);
    r.wait(46).await;
    assert_eq!(r.notes(), [Notice::Connected(MAX.into())]);
    assert_eq!(r.dev(MAX).link, Link::Connected);
}

#[tokio::test(start_paused = true)]
async fn connect_anyway_bypasses_the_guard() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.bt();
    r.cmd(Command::Connect(MAX.into())).await;
    assert_eq!(r.dev(MAX).link, Link::OnHold);
    assert!(r.dev(MAX).error.is_some());
    assert!(!r.bt().contains(&BtCommand::Connect(MAX.into())));

    r.cmd(Command::ConnectAnyway(MAX.into())).await;
    assert_eq!(r.dev(MAX).link, Link::Connecting);
    let bt = r.bt();
    let at = |c: &BtCommand| bt.iter().position(|x| x == c).unwrap();
    assert!(at(&BtCommand::SetBlocked(MAX.into(), false)) < at(&BtCommand::Connect(MAX.into())));
    r.blocked(MAX, false).await;
    for _ in 0..5 {
        r.flap(MAX).await;
    }
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    r.wait(10 * 60).await;
    for _ in 0..3 {
        r.flap(MAX).await;
    }
    assert_eq!(r.dev(MAX).link, Link::OnHold, "guard is back after ten minutes");
}

#[tokio::test(start_paused = true)]
async fn turning_the_guard_off_releases() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.bt();
    r.configure(MAX, |c| c.charge_guard = false).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.blocks(), [false]);
}

#[tokio::test(start_paused = true)]
async fn user_sleep_and_power_off_are_not_flaps() {
    let mut r = Rig::ready("").await;
    for _ in 0..4 {
        r.cmd(Command::Connect(MAX.into())).await;
        r.link(MAX, true).await;
        r.cmd(Command::Disconnect(MAX.into())).await;
        r.link(MAX, false).await;
    }
    for _ in 0..4 {
        r.link(MAX, true).await;
        r.ev(BtEvent::Sleep(true)).await;
        r.ev(BtEvent::Sleep(false)).await;
        r.link(MAX, false).await;
    }
    for _ in 0..4 {
        r.wait(6).await;
        r.link(MAX, true).await;
        r.ev(BtEvent::Status(BluetoothStatus::PoweredOff)).await;
        r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
        r.link(MAX, false).await;
    }
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.blocks(), [] as [bool; 0]);
}

#[tokio::test(start_paused = true)]
async fn flaps_do_not_steal_the_output_but_a_charged_reconnect_does() {
    let mut r = Rig::ready("").await;
    let default = AudioCommand::MakeDefault(MAX.into());
    r.flap(MAX).await;
    r.audio();
    r.notes();
    r.link(MAX, true).await;
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink", false))).await;
    assert!(!r.audio().contains(&default));
    assert_eq!(r.notes(), []);
    r.aap(MAX, headset(70, false)).await;
    assert!(r.audio().contains(&default));
    assert_eq!(r.notes(), [Notice::Connected(MAX.into())]);
}

#[tokio::test(start_paused = true)]
async fn auto_connect_off_blocks_only_while_disconnected() {
    let mut r = Rig::ready("").await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    assert_eq!(r.blocks(), [true]);
    r.blocked(MAX, true).await;
    r.cmd(Command::Connect(MAX.into())).await;
    let bt: Vec<_> = r.bt().into_iter().filter(|c| !matches!(c, BtCommand::SetScanning(_))).collect();
    assert_eq!(bt, [BtCommand::SetBlocked(MAX.into(), false), BtCommand::Connect(MAX.into())]);
    r.blocked(MAX, false).await;
    assert_eq!(r.dev(MAX).link, Link::Connecting);
    r.link(MAX, true).await;
    r.wait(100).await;
    assert_eq!(r.blocks(), [] as [bool; 0]);
    r.link(MAX, false).await;
    assert_eq!(r.blocks(), [true]);
    r.blocked(MAX, true).await;
    r.configure(MAX, |c| c.auto_connect = true).await;
    assert_eq!(r.blocks(), [false]);
}

#[tokio::test(start_paused = true)]
async fn failed_connect_rolls_back_and_blocks_again() {
    let mut r = Rig::ready("").await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.blocked(MAX, true).await;
    r.cmd(Command::Connect(MAX.into())).await;
    r.blocked(MAX, false).await;
    r.bt();
    r.ev(BtEvent::ConnectFailed(MAX.into(), "Out of range".into())).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.dev(MAX).error.as_deref(), Some("Out of range"));
    assert_eq!(r.notes(), [Notice::Error(MAX.into(), "Out of range".into())]);
    assert_eq!(r.blocks(), [true]);
    // And when Bluetooth never answers at all.
    r.cmd(Command::Connect(PRO.into())).await;
    assert_eq!(r.dev(PRO).link, Link::Connecting);
    r.wait(41).await;
    assert_eq!(r.dev(PRO).link, Link::Disconnected);
    assert!(r.dev(PRO).error.is_some());
}

#[tokio::test(start_paused = true)]
async fn quick_unblock_and_reblock_never_loses_track() {
    let mut r = Rig::ready("").await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.configure(MAX, |c| c.auto_connect = true).await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    assert_eq!(r.blocks(), [true, false, true]);
    // BlueZ works through them; every answer is late.
    for b in [true, false, true] {
        r.blocked(MAX, b).await;
    }
    assert!(r.blocks().iter().all(|b| *b), "asking once more is fine, giving up is not");
    r.wait(60).await;
    assert!(r.saved().blocked.contains(MAX));
    r.configure(MAX, |c| c.auto_connect = true).await;
    assert_eq!(r.blocks().last(), Some(&false));
}

#[tokio::test(start_paused = true)]
async fn blocks_made_elsewhere_are_left_alone() {
    let mut r = Rig::ready("").await;
    r.blocked(MAX, true).await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.configure(MAX, |c| c.auto_connect = true).await;
    r.stop.take().unwrap().send(()).unwrap();
    (&mut r.join).await.unwrap();
    assert_eq!(r.blocks(), [] as [bool; 0]);
}

#[tokio::test(start_paused = true)]
async fn unblocked_elsewhere_is_respected_until_next_connection() {
    let mut r = Rig::ready("").await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.blocked(MAX, true).await;
    r.wait(60).await;
    r.bt();
    r.blocked(MAX, false).await;
    r.wait(60).await;
    assert_eq!(r.blocks(), [] as [bool; 0]);
    r.link(MAX, true).await;
    r.link(MAX, false).await;
    assert_eq!(r.blocks(), [true]);
}

#[tokio::test(start_paused = true)]
async fn ignored_unblock_is_retried_a_few_times() {
    let mut r = Rig::ready("").await;
    r.configure(MAX, |c| c.auto_connect = false).await;
    r.blocked(MAX, true).await;
    r.bt();
    r.configure(MAX, |c| c.auto_connect = true).await;
    r.wait(120).await;
    assert_eq!(r.blocks(), [false; 5]);
    assert!(r.saved().blocked.contains(MAX), "still on record");
}

#[tokio::test(start_paused = true)]
async fn shutdown_unblocks_and_waits_for_confirmation() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.configure(PRO, |c| c.auto_connect = false).await;
    r.blocked(PRO, true).await;
    r.bt();
    r.stop.take().unwrap().send(()).unwrap();
    r.ms(100).await;
    assert_eq!(r.blocks(), [false, false]);
    assert!(!r.join.is_finished());
    r.blocked(MAX, false).await;
    r.blocked(PRO, false).await;
    r.ms(5).await;
    (&mut r.join).await.unwrap();
    assert!(r.saved().blocked.is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_without_answer_keeps_the_record_and_next_start_cleans_up() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.stop.take().unwrap().send(()).unwrap();
    (&mut r.join).await.unwrap();
    assert!(r.saved().blocked.contains(MAX));
    r.keep = true;

    let mut r = Rig::start_in(r.dir.clone(), None, None);
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.blocked(MAX, true).await;
    r.blocked(PRO, true).await; // not on record, so not ours
    let bt = r.bt();
    assert!(bt.contains(&BtCommand::SetBlocked(MAX.into(), false)));
    assert!(!bt.contains(&BtCommand::SetBlocked(PRO.into(), false)));
}

#[tokio::test(start_paused = true)]
async fn bluetoothd_restart_does_not_orphan_a_block() {
    let mut r = Rig::ready("").await;
    r.hold().await;
    r.ev(BtEvent::Removed(MAX.into())).await;
    r.ev(BtEvent::Status(BluetoothStatus::Unavailable)).await;
    r.wait(60).await;
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.blocked(MAX, true).await;
    // Gone for a while with Bluetooth up, such as an unplugged adapter.
    r.ev(BtEvent::Removed(MAX.into())).await;
    r.wait(60).await;
    assert!(r.saved().blocked.contains(MAX));
    r.blocked(MAX, true).await;
    r.bt();
    r.configure(MAX, |c| c.charge_guard = false).await;
    assert_eq!(r.blocks(), [false]);
}

// ───────────── audio ─────────────

#[tokio::test(start_paused = true)]
async fn aac_is_chosen_once_per_change() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", false))).await;
    assert_eq!(r.audio(), [set_profile("a2dp-sink"), AudioCommand::MakeDefault(MAX.into())]);
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink", true))).await;
    r.wait(10).await;
    // Changed in the system mixer: theirs.
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", false))).await;
    // Even when PipeWire then offers a different list.
    let mut c = card("a2dp-sink-sbc", false);
    c.profiles.push(AudioProfile { id: "a2dp-sink-xq".into(), codec: Codec::SbcXq, priority: 17 });
    r.au(AudioEvent::Card(MAX.into(), c)).await;
    assert_eq!(r.audio(), []);
}

#[tokio::test(start_paused = true)]
async fn aac_showing_up_later_is_picked_up() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    let mut c = card("a2dp-sink-sbc", false);
    c.profiles.remove(1);
    r.au(AudioEvent::Card(MAX.into(), c)).await;
    assert_eq!(r.audio(), [AudioCommand::MakeDefault(MAX.into())]);
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", true))).await;
    assert_eq!(r.audio(), [set_profile("a2dp-sink")]);
}

#[tokio::test(start_paused = true)]
async fn manual_profile_lasts_until_reconnect() {
    let mut r = Rig::ready("").await;
    r.up(MAX).await;
    r.cmd(Command::SetProfile(MAX.into(), "a2dp-sink-sbc".into())).await;
    assert_eq!(r.dev(MAX).audio.unwrap().active_profile, "a2dp-sink-sbc");
    r.audio();
    r.au(AudioEvent::CardRemoved(MAX.into())).await;
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", false))).await;
    assert_eq!(r.audio(), []);
    r.wait(60).await;
    r.link(MAX, false).await;
    r.au(AudioEvent::CardRemoved(MAX.into())).await;
    r.link(MAX, true).await;
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", false))).await;
    assert!(r.audio().contains(&set_profile("a2dp-sink")));
}

#[tokio::test(start_paused = true)]
async fn calls_are_not_interrupted() {
    let mut r = Rig::ready("[settings]\nswitch_output_on_connect = false").await;
    r.link(MAX, true).await;
    r.au(AudioEvent::Card(MAX.into(), card("headset-head-unit", true))).await;
    r.aap(MAX, wear(PodPlace::OutOfEar, PodPlace::OutOfEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [], "neither codec nor release");
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink-sbc", true))).await;
    assert_eq!(r.audio(), [AudioCommand::Release(MAX.into())], "after the call");
}

#[tokio::test(start_paused = true)]
async fn output_is_not_switched_for_devices_connected_before_start() {
    let mut r = Rig::start_in(temp_dir(), None, None);
    r.au(AudioEvent::Card(MAX.into(), card("a2dp-sink", false))).await; // audio may be first
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.link(MAX, true).await;
    r.wait(60).await;
    assert!(r.dev(MAX).audio.is_some());
    assert_eq!(r.audio(), []);
    assert_eq!(r.notes(), []);
    r.link(PRO, true).await;
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink", false))).await;
    assert_eq!(r.audio(), [AudioCommand::MakeDefault(PRO.into())], "paired and connected just now");
    assert_eq!(r.dev(MAX).link, Link::Connected, "both stay connected");
}

/// The headphones lie on the desk, connected, and occupy AAC. The pods connect and end up on SBC.
async fn both_connected(max_worn: PodPlace) -> Rig {
    let mut r = Rig::ready("").await;
    r.up(MAX).await;
    r.aap(MAX, wear(PodPlace::InEar, PodPlace::Unknown)).await;
    r.wait(1).await;
    r.aap(MAX, wear(max_worn, PodPlace::Unknown)).await;
    r.wait(1).await;
    if max_worn != PodPlace::InEar {
        r.au(AudioEvent::Card(MAX.into(), card("off", false))).await;
    }
    r.audio();
    r.link(PRO, true).await;
    r.ev(BtEvent::SessionUp(PRO.into())).await;
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", false))).await;
    assert_eq!(r.audio(), [AudioCommand::MakeDefault(PRO.into())], "AAC is taken");
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", true))).await;
    r.bt();
    r.notes();
    r
}

fn pro_profile(id: &str) -> AudioCommand {
    AudioCommand::SetProfile(PRO.into(), id.into())
}

#[tokio::test(start_paused = true)]
async fn an_unused_pair_makes_room_for_the_one_being_worn() {
    let mut r = both_connected(OutOfEar).await;
    r.aap(PRO, wear(InCase, InCase)).await;
    r.wait(10).await;
    assert!(!r.bt().contains(&BtCommand::Disconnect(MAX.into())), "nobody is wearing the pods");
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    let sent = r.bt();
    assert_eq!(sent.iter().filter(|c| **c == BtCommand::Disconnect(MAX.into())).count(), 1);
    r.audio();
    r.link(MAX, false).await;
    assert_eq!(r.dev(MAX).link, Link::Disconnected);
    assert_eq!(r.dev(MAX).error.as_deref(), Some("Disconnected so that Pro can use AAC."));
    assert!(!r.audio().contains(&pro_profile("a2dp-sink")), "a moment for the sound server");
    r.wait(2).await;
    assert_eq!(r.audio(), [pro_profile("a2dp-sink")]);
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink", true))).await;
    r.wait(60).await;
    assert_eq!(r.audio(), []);
    assert!(!r.bt().iter().any(|c| matches!(c, BtCommand::Disconnect(_) | BtCommand::SetBlocked(..))));
}

#[tokio::test(start_paused = true)]
async fn a_pair_in_use_keeps_its_codec() {
    let mut r = both_connected(InEar).await;
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(30).await;
    r.cmd(Command::SetProfile(PRO.into(), "a2dp-sink".into())).await;
    assert!(r.dev(PRO).error.unwrap().contains("using AAC"));
    assert_eq!(r.dev(PRO).audio.unwrap().active_profile, "a2dp-sink-sbc");
    assert_eq!(r.audio(), []);
    assert!(!r.bt().contains(&BtCommand::Disconnect(MAX.into())));
    // It leaves by itself.
    r.link(MAX, false).await;
    r.wait(2).await;
    assert_eq!(r.audio(), [pro_profile("a2dp-sink")]);
}

#[tokio::test(start_paused = true)]
async fn picking_a_codec_by_hand_does_not_ask_who_is_worn() {
    let mut r = both_connected(OutOfEar).await;
    r.cmd(Command::SetProfile(PRO.into(), "a2dp-sink".into())).await;
    assert!(r.bt().contains(&BtCommand::Disconnect(MAX.into())));
}

#[tokio::test(start_paused = true)]
async fn a_switch_that_fails_is_not_shown_as_done() {
    let mut r = Rig::ready("").await;
    r.up(PRO).await;
    r.cmd(Command::SetProfile(PRO.into(), "a2dp-sink-sbc".into())).await;
    assert_eq!(r.dev(PRO).audio.unwrap().active_profile, "a2dp-sink-sbc");
    r.wait(6).await;
    assert_eq!(r.dev(PRO).audio.unwrap().active_profile, "a2dp-sink");
    assert_eq!(r.dev(PRO).error.as_deref(), Some("Could not switch to SBC."));
}

/// After a restart nobody knows what a card that is off occupies, until switching fails.
#[tokio::test(start_paused = true)]
async fn an_unknown_occupant_is_found_out() {
    let mut r = Rig::ready("").await;
    r.link(MAX, true).await;
    r.cmd(Command::SetDeviceConfig(MAX.into(), DeviceConfig { codec: CodecPreference::System, ..Default::default() })).await;
    r.au(AudioEvent::Card(MAX.into(), card("off", false))).await;
    r.link(PRO, true).await;
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    r.audio();
    r.bt();
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", false))).await;
    assert!(r.audio().contains(&pro_profile("a2dp-sink")), "nothing speaks against trying");
    r.wait(6).await;
    assert!(r.bt().contains(&BtCommand::Disconnect(MAX.into())));
    r.link(MAX, false).await;
    r.wait(2).await;
    assert_eq!(r.audio(), [pro_profile("a2dp-sink")]);
    r.wait(60).await;
    assert_eq!(r.audio(), [], "given up after the second try");
}

// ───────────── game mode ─────────────

#[tokio::test(start_paused = true)]
async fn game_mode_asks_once_per_start_of_playback() {
    let playing = |playing| {
        BtEvent::Device(BtDevice { stream: Stream { playing, delay_ms: Some(150) }, ..dev(PRO, true) })
    };
    let ask = |ms| BtCommand::Send(PRO.into(), AapCommand::Buffer(ms));
    let mut r = Rig::ready("").await;
    r.up(PRO).await;
    r.ev(playing(true)).await;
    r.wait(5).await;
    assert_eq!(r.bt(), [], "off by default");
    assert_eq!(r.dev(PRO).delay_ms, Some(150));
    r.configure(PRO, |c| c.game_mode = true).await;
    assert_eq!(r.bt(), [ask(60)]);
    r.wait(2).await;
    assert_eq!(r.bt(), [ask(30)]);
    r.ev(playing(true)).await;
    r.wait(60).await;
    assert_eq!(r.bt(), []);
    r.ev(playing(false)).await;
    r.ev(playing(true)).await;
    r.wait(2).await;
    assert_eq!(r.bt(), [ask(60), ask(30)]);
    // Stopped between the steps.
    r.ev(playing(false)).await;
    r.ev(playing(true)).await;
    r.ev(playing(false)).await;
    r.wait(2).await;
    assert_eq!(r.bt(), [ask(60)]);
    r.ev(playing(true)).await;
    r.wait(2).await;
    r.bt();
    r.configure(PRO, |c| c.game_mode = false).await;
    r.wait(2).await;
    assert_eq!(r.bt(), [ask(150)]);
    r.link(PRO, false).await;
    assert_eq!(r.dev(PRO).delay_ms, None);
}

// ───────────── ear detection ─────────────

use PodPlace::{InCase, InEar, OutOfEar};

async fn worn_and_playing(config: &str) -> Rig {
    let mut r = Rig::ready(config).await;
    r.up(PRO).await;
    r.au(AudioEvent::PlaybackStarted).await;
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink", true))).await;
    r.bt();
    assert_eq!(r.audio(), []);
    r
}

#[tokio::test(start_paused = true)]
async fn one_removed_pauses_and_both_removed_releases() {
    let mut r = worn_and_playing("").await;
    r.aap(PRO, wear(OutOfEar, InEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [AudioCommand::PausePlayers]);
    r.aap(PRO, wear(OutOfEar, InCase)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [AudioCommand::Release(PRO.into())]);
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    r.wait(100).await;
    assert_eq!(r.audio(), [], "stays off");
    r.aap(PRO, wear(InEar, InEar)).await;
    r.ms(500).await;
    assert_eq!(
        r.audio(),
        [AudioCommand::SetProfile(PRO.into(), "a2dp-sink".into()), AudioCommand::MakeDefault(PRO.into())]
    );
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink", true))).await;
    assert_eq!(r.audio(), [AudioCommand::ResumePlayers], "once the sink is back");
}

#[tokio::test(start_paused = true)]
async fn both_removed_mode_ignores_one_pod() {
    let mut r = worn_and_playing("[devices.\"AA:AA:AA:AA:AA:02\"]\near_detection = \"BothRemoved\"\nrelease_when_removed = false").await;
    r.aap(PRO, wear(OutOfEar, InEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), []);
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [AudioCommand::PausePlayers]);
    r.aap(PRO, wear(InEar, OutOfEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [AudioCommand::ResumePlayers]);
}

#[tokio::test(start_paused = true)]
async fn wear_flapping_is_ignored() {
    let mut r = worn_and_playing("").await;
    for _ in 0..5 {
        r.aap(PRO, wear(OutOfEar, InEar)).await;
        r.ms(200).await;
        r.aap(PRO, wear(InEar, InEar)).await;
        r.ms(200).await;
    }
    r.wait(2).await;
    assert_eq!(r.audio(), []);
}

#[tokio::test(start_paused = true)]
async fn user_pressing_play_cancels_our_resume() {
    let mut r = worn_and_playing("").await;
    r.aap(PRO, wear(OutOfEar, InEar)).await;
    r.wait(2).await;
    r.au(AudioEvent::PlaybackStarted).await;
    assert_eq!(r.audio(), [AudioCommand::PausePlayers, AudioCommand::ForgetPaused]);
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(2).await;
    assert_eq!(r.audio(), []);
}

#[tokio::test(start_paused = true)]
async fn ear_detection_leaves_other_outputs_and_off_mode_alone() {
    let mut r = worn_and_playing("").await;
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink", false))).await; // playing on the speakers
    r.aap(PRO, wear(OutOfEar, InEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), []);
    let mut r = worn_and_playing("[devices.\"AA:AA:AA:AA:AA:02\"]\near_detection = \"Off\"").await;
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), []);
}

#[tokio::test(start_paused = true)]
async fn wear_sides_follow_the_primary_pod() {
    let mut r = Rig::ready("").await;
    r.up(PRO).await;
    r.aap(PRO, wear(InEar, InCase)).await;
    let right = Some(Battery { level: 50, charging: false });
    r.aap(PRO, AapEvent::Battery { batteries: Batteries { right, ..Default::default() }, primary: Side::Right }).await;
    assert_eq!(r.dev(PRO).wear, Wear { left: InCase, right: InEar });
    r.up(MAX).await;
    r.aap(MAX, wear(InEar, PodPlace::Unknown)).await;
    assert_eq!(r.dev(MAX).wear, Wear { left: InEar, right: InEar });
}

#[tokio::test(start_paused = true)]
async fn lost_session_and_shutdown_give_audio_back() {
    let mut r = worn_and_playing("").await;
    let back = AudioCommand::SetProfile(PRO.into(), "a2dp-sink".into());
    r.aap(PRO, wear(InCase, InCase)).await;
    r.wait(1).await;
    r.audio();
    r.ev(BtEvent::SessionDown(PRO.into())).await;
    assert_eq!(r.audio(), []);
    r.wait(11).await;
    assert!(r.audio().contains(&back));
    r.ev(BtEvent::SessionUp(PRO.into())).await;
    r.aap(PRO, wear(InCase, InCase)).await;
    r.wait(1).await;
    assert!(r.audio().contains(&AudioCommand::Release(PRO.into())));
    r.stop.take().unwrap().send(()).unwrap();
    (&mut r.join).await.unwrap();
    assert!(r.audio().contains(&back));
}

#[tokio::test(start_paused = true)]
async fn speaking_ducks_until_the_link_is_gone() {
    let mut r = Rig::ready("").await;
    r.up(PRO).await;
    r.aap(PRO, AapEvent::Speaking(true)).await;
    r.aap(PRO, AapEvent::Speaking(true)).await;
    r.link(PRO, false).await;
    assert_eq!(r.audio(), [AudioCommand::Duck(PRO.into(), true), AudioCommand::Duck(PRO.into(), false)]);
}

#[tokio::test(start_paused = true)]
async fn a_released_card_that_goes_first_still_comes_back() {
    let mut r = worn_and_playing(&format!("[devices.\"{PRO}\"]\ncodec = \"System\"")).await;
    let on = |id: &str| AudioCommand::SetProfile(PRO.into(), id.into());
    let default = AudioCommand::MakeDefault(PRO.into());
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", true))).await;
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(1).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    // The audio server restarts while the pods are out, and is back after they are.
    r.au(AudioEvent::CardRemoved(PRO.into())).await;
    r.audio();
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    assert_eq!(r.audio(), [on("a2dp-sink-sbc"), default.clone()]);
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", true))).await;
    assert_eq!(r.audio(), [AudioCommand::ResumePlayers]);
    // Or it is back before they are.
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(1).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    r.au(AudioEvent::CardRemoved(PRO.into())).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    r.audio();
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    assert_eq!(r.audio(), [on("a2dp-sink-sbc"), default.clone()]);
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", true))).await;
    // The connection ends, and the card is the first to go.
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(1).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    r.au(AudioEvent::CardRemoved(PRO.into())).await;
    r.link(PRO, false).await;
    r.wait(400).await;
    assert_eq!(r.saved().devices[PRO].left_off.as_deref(), Some("a2dp-sink-sbc"));
    r.audio();
    r.link(PRO, true).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    assert_eq!(r.audio(), [on("a2dp-sink-sbc"), default]);
}

// ───────────── heart rate ─────────────

fn beat(bpm: u8, settled: bool) -> AapEvent {
    AapEvent::HeartRate { bpm, settled }
}
fn sensor(on: bool) -> BtCommand {
    BtCommand::Send(PRO.into(), AapCommand::HeartRate(on))
}

#[tokio::test(start_paused = true)]
async fn heart_rate_life_cycle() {
    let mut r = worn_and_playing("").await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    assert_eq!(r.bt(), [sensor(true)]);
    r.aap(PRO, beat(200, false)).await;
    let hr = r.dev(PRO).heart_rate;
    assert_eq!((hr.status, hr.bpm), (HeartRateStatus::Starting, None));
    for i in 0..700u32 {
        r.aap(PRO, beat(60 + (i % 10) as u8, true)).await;
    }
    let hr = r.dev(PRO).heart_rate;
    assert_eq!((hr.status, hr.bpm, hr.history.len()), (HeartRateStatus::Live, Some(69), HeartRate::HISTORY));

    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.wait(60).await;
    let hr = r.dev(PRO).heart_rate;
    assert_eq!((hr.status, hr.bpm), (HeartRateStatus::NotWorn, None));
    r.bt();
    r.aap(PRO, wear(InEar, OutOfEar)).await;
    r.ms(500).await;
    assert_eq!(r.bt(), [sensor(true)]);
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Starting);
    r.aap(PRO, beat(61, true)).await;
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Live);

    r.cmd(Command::Disconnect(PRO.into())).await;
    assert_eq!(r.bt(), [sensor(false), BtCommand::Disconnect(PRO.into())]);
    r.link(PRO, false).await;
    assert_eq!(r.dev(PRO).heart_rate, HeartRate::default());
    r.wait(400).await;
    let disk = std::fs::read_to_string(r.dir.join("state.json")).unwrap();
    assert!(!disk.contains("bpm") && !disk.contains("heart"));
}

#[tokio::test(start_paused = true)]
async fn heart_rate_times_out_and_stalls() {
    let mut r = worn_and_playing("").await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    r.aap(PRO, beat(200, false)).await;
    r.wait(19).await;
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Starting);
    r.wait(2).await;
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Failed);
    assert_eq!(r.bt(), [sensor(true), sensor(false)]);
    // Off and on retries. When readings stop, it restarts the sensor once.
    r.cmd(Command::SetHeartRate(PRO.into(), false)).await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    r.aap(PRO, beat(70, true)).await;
    r.bt();
    r.wait(21).await;
    assert_eq!(r.bt(), [sensor(true)]);
    r.wait(21).await;
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Failed);
}

#[tokio::test(start_paused = true)]
async fn unsettled_heart_rate_is_not_a_dead_sensor() {
    let mut r = worn_and_playing("").await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    for _ in 0..30 {
        r.aap(PRO, beat(90, false)).await;
        r.wait(1).await;
    }
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Starting, "slow warm-up");
    r.aap(PRO, beat(70, true)).await;
    for i in 0..45 {
        r.wait(1).await;
        r.aap(PRO, beat(90, false)).await;
        let hr = r.dev(PRO).heart_rate;
        let want = if i < 8 { (HeartRateStatus::Live, Some(70)) } else { (HeartRateStatus::Starting, None) };
        if i != 8 && i != 9 {
            assert_eq!((hr.status, hr.bpm), want, "after {i}");
        }
    }
    r.aap(PRO, beat(72, true)).await;
    assert_eq!(r.dev(PRO).heart_rate.bpm, Some(72));
    assert_eq!(r.bt(), [sensor(true)], "left running all along");
}

#[tokio::test(start_paused = true)]
async fn heart_rate_restarts_when_one_pod_comes_out() {
    let mut r = worn_and_playing("").await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    r.aap(PRO, beat(70, true)).await;
    r.bt();
    r.aap(PRO, wear(OutOfEar, InEar)).await;
    r.ms(500).await;
    assert_eq!(r.bt(), [sensor(true)]);
    let hr = r.dev(PRO).heart_rate;
    assert_eq!((hr.status, hr.bpm), (HeartRateStatus::Starting, None));
}

#[tokio::test(start_paused = true)]
async fn heart_rate_switched_on_during_a_wear_blip() {
    let mut r = worn_and_playing("").await;
    r.aap(PRO, wear(OutOfEar, OutOfEar)).await;
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    r.ms(200).await;
    r.aap(PRO, wear(InEar, InEar)).await;
    r.wait(1).await;
    assert_eq!(r.bt(), [sensor(true)]);
    assert_eq!(r.dev(PRO).heart_rate.status, HeartRateStatus::Starting);
}

#[tokio::test(start_paused = true)]
async fn heart_rate_needs_the_right_model_and_stops_at_shutdown() {
    let mut r = Rig::ready("").await;
    r.up(MAX).await;
    r.cmd(Command::SetHeartRate(MAX.into(), true)).await;
    assert!(r.dev(MAX).error.is_some());
    assert_eq!(r.dev(MAX).heart_rate.status, HeartRateStatus::Off);
    r.up(PRO).await;
    r.aap(PRO, beat(70, true)).await;
    assert_eq!(r.dev(PRO).heart_rate, HeartRate::default(), "not asked for");
    r.cmd(Command::SetHeartRate(PRO.into(), true)).await;
    r.bt();
    r.stop.take().unwrap().send(()).unwrap();
    (&mut r.join).await.unwrap();
    assert!(r.bt().contains(&sensor(false)));
}

// ───────────── scanning, adverts, battery ─────────────

#[tokio::test(start_paused = true)]
async fn scans_only_when_useful() {
    let mut r = Rig::ready("").await;
    assert_eq!(r.scans(), [] as [bool; 0], "no keys, nothing to recognise");
    r.give_keys(MAX).await;
    assert_eq!(r.scans(), [true]);
    r.link(PRO, true).await;
    assert_eq!(r.scans(), [false]);
    r.hold().await; // one connected, one on hold
    assert_eq!(r.scans().last(), Some(&true));

    r.au(AudioEvent::PlaybackStarted).await;
    r.ms(7900).await;
    assert_eq!(r.scans(), [] as [bool; 0]);
    r.ms(200).await;
    assert_eq!(r.scans(), [false]);
    r.wait(51).await;
    assert_eq!(r.scans(), [] as [bool; 0]);
    r.wait(2).await;
    assert_eq!(r.scans(), [true]);
    r.wait(10).await;
    r.au(AudioEvent::PlaybackStopped).await;
    assert_eq!(r.scans(), [false, true]);
    r.ev(BtEvent::Sleep(true)).await;
    assert_eq!(r.scans(), [false]);
    r.ev(BtEvent::Sleep(false)).await;
    assert_eq!(r.scans(), [true]);
}

#[tokio::test(start_paused = true)]
async fn adverts_update_battery_and_offer_to_connect() {
    let mut r = Rig::ready("").await;
    r.give_keys(MAX).await;
    r.advert(47, false, 0, -90).await;
    assert_eq!(r.dev(MAX).batteries.headset.unwrap().level, 47, "precise level");
    assert!(r.dev(MAX).last_seen.is_some());
    assert_eq!(r.notes(), [], "far away");
    r.advert(47, false, 0, -50).await;
    assert_eq!(r.notes(), [Notice::Nearby(MAX.into())]);
    r.advert(47, false, 1, -50).await;
    assert_eq!(r.notes(), [], "rate limited");
    r.wait(90).await;
    r.advert(47, false, 1, -50).await;
    assert_eq!(r.notes(), [], "still open");
    r.advert(47, false, 0, -50).await;
    r.advert(47, false, 1, -50).await;
    assert_eq!(r.notes(), [Notice::Nearby(MAX.into())], "opened again");
    r.up(MAX).await;
    r.aap(MAX, headset(44, false)).await;
    r.wait(1000).await;
    r.advert(90, false, 0, -50).await;
    assert_eq!(r.notes(), []);
    assert_eq!(r.dev(MAX).batteries.headset.unwrap().level, 44, "session knows better");
}

#[tokio::test(start_paused = true)]
async fn battery_notices_and_publishing() {
    let mut r = Rig::ready("[settings]\nnotify_full = true").await;
    r.up(MAX).await;
    let publish = |l| BtCommand::PublishBattery(MAX.into(), l);
    for level in [30, 20, 19, 10, 9] {
        r.aap(MAX, headset(level, false)).await;
    }
    assert_eq!(r.notes(), [Notice::LowBattery(MAX.into(), 20), Notice::LowBattery(MAX.into(), 10)]);
    r.bt();
    r.aap(MAX, headset(100, true)).await;
    assert_eq!(r.notes(), [Notice::FullyCharged(MAX.into())]);
    assert_eq!(r.bt(), [publish(Some(100))]);
    r.wait(3600).await;
    let s = Settings { share_battery: false, ..r.handle.state.borrow().settings.clone() };
    r.cmd(Command::SetSettings(s.clone())).await;
    assert_eq!(r.bt(), [publish(None)]);
    r.cmd(Command::SetSettings(Settings { share_battery: true, ..s })).await;
    assert_eq!(r.bt(), [publish(Some(100))]);
    r.link(MAX, false).await;
    assert!(r.bt().contains(&publish(None)));
}

// ───────────── the rest ─────────────

#[tokio::test(start_paused = true)]
async fn playback_connects_the_chosen_device_once() {
    let mut r = Rig::ready("[devices.\"AA:AA:AA:AA:AA:01\"]\nconnect_on_play = true").await;
    r.au(AudioEvent::PlaybackStarted).await;
    assert_eq!(r.bt(), [BtCommand::Connect(MAX.into())]);
    r.ev(BtEvent::ConnectFailed(MAX.into(), "Out of range".into())).await;
    assert_eq!(r.notes(), [], "nobody asked");
    r.au(AudioEvent::PlaybackStarted).await;
    assert_eq!(r.bt(), []);
    r.wait(130).await;
    r.link(PRO, true).await;
    r.au(AudioEvent::PlaybackStarted).await;
    assert!(!r.bt().contains(&BtCommand::Connect(MAX.into())), "another pair is connected");
    r.cmd(Command::Disconnect(PRO.into())).await;
    r.link(PRO, false).await;
    r.bt();
    r.au(AudioEvent::PlaybackStarted).await;
    assert_eq!(r.bt(), [], "the user has just disconnected");
}

#[tokio::test(start_paused = true)]
async fn controls_are_optimistic_and_need_a_session() {
    let mut r = Rig::ready("").await;
    r.cmd(Command::CycleListeningMode(PRO.into())).await;
    assert!(r.dev(PRO).error.is_some());
    r.up(PRO).await;
    r.cmd(Command::SetListeningMode(PRO.into(), ListeningMode::NoiseCancelling)).await;
    let d = r.dev(PRO);
    assert_eq!((d.listening_mode, d.error), (Some(ListeningMode::NoiseCancelling), None));
    assert_eq!(r.bt(), [BtCommand::Send(PRO.into(), AapCommand::SetControl(Control::ListeningMode, 2))]);
    r.cmd(Command::Rename(PRO.into(), "  Mine ".into())).await;
    r.link(PRO, true).await; // BlueZ still has the old name
    assert_eq!(r.dev(PRO).name, "Mine");
}

#[tokio::test(start_paused = true)]
async fn everything_is_there_again_after_a_restart() {
    use std::os::unix::fs::PermissionsExt;
    let mut r = Rig::ready("").await;
    r.up(MAX).await;
    r.give_keys(MAX).await;
    r.aap(MAX, headset(64, false)).await;
    r.configure(MAX, |c| c.charge_guard_level = 25).await;
    r.wait(2).await;
    assert!(std::fs::read_to_string(r.dir.join("config.toml")).unwrap().contains("charge_guard_level = 25"));
    r.stop.take().unwrap().send(()).unwrap();
    (&mut r.join).await.unwrap();
    let mode = std::fs::metadata(r.dir.join("state.json")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    r.keep = true;

    let mut r = Rig::start_in(r.dir.clone(), None, None);
    let d = r.dev(MAX); // before a single event
    assert_eq!((d.name.as_str(), d.model, d.link), ("Max", Model::AirPodsMax, Link::Disconnected));
    assert_eq!(d.batteries.headset.unwrap().level, 64);
    assert_eq!(d.config.charge_guard_level, 25);
    assert!(r.saved().devices[MAX].keys.is_some());
    // Pro is no longer paired: it goes away once BlueZ has had its say.
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.link(MAX, false).await;
    r.wait(11).await;
    assert_eq!(r.handle.state.borrow().devices.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn corrupt_files_are_kept_aside() {
    let state = format!("{{\"blocked\": [\"{MAX}\"], \"devices\": 5}}");
    let mut r = Rig::start_in(temp_dir(), Some("[settings]\nlow_battery_at = \"lots\""), Some(state));
    assert_eq!(r.handle.state.borrow().settings, Settings::default());
    assert!(r.dir.join("config.toml.corrupt").exists() && r.dir.join("state.json.corrupt").exists());
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.blocked(MAX, true).await;
    assert_eq!(r.blocks(), [false], "the block list survives");
}

#[tokio::test(start_paused = true)]
async fn model_number_is_the_fallback() {
    let mut r = Rig::ready("").await;
    let a = "AA:AA:AA:AA:AA:03";
    r.ev(BtEvent::Device(BtDevice { product_id: None, ..BtDevice { addr: a.into(), ..dev(MAX, true) } })).await;
    let info = DeviceInfo { model_number: "A3063".into(), ..Default::default() };
    r.aap(a, AapEvent::Info { name: "Bob".into(), info }).await;
    assert_eq!((r.dev(a).model, r.dev(a).name.as_str()), (Model::AirPodsPro3, "Bob"));
}

#[tokio::test(start_paused = true)]
async fn a_card_we_switched_off_comes_back_in_the_next_run() {
    let config = format!("[devices.\"{PRO}\"]\ncodec = \"System\"");
    let mut r = Rig::ready(&config).await;
    r.up(PRO).await;
    r.au(AudioEvent::Card(PRO.into(), card("a2dp-sink-sbc", true))).await;
    r.aap(PRO, wear(PodPlace::InEar, PodPlace::InEar)).await;
    r.wait(1).await;
    r.aap(PRO, wear(PodPlace::InCase, PodPlace::InCase)).await;
    r.wait(2).await;
    assert!(r.audio().contains(&AudioCommand::Release(PRO.into())));
    r.link(PRO, false).await;
    r.wait(400).await;
    r.join.abort(); // as after a power cut
    r.keep = true;

    let mut r = Rig::start_in(r.dir.clone(), None, None);
    r.ev(BtEvent::Status(BluetoothStatus::Ready)).await;
    r.link(PRO, true).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    assert!(r.audio().contains(&AudioCommand::SetProfile(PRO.into(), "a2dp-sink-sbc".into())));
}

#[tokio::test(start_paused = true)]
async fn making_a_switched_off_device_the_output_switches_it_on() {
    let mut r = Rig::ready(&format!("[devices.\"{PRO}\"]\ncodec = \"System\"")).await;
    r.up(PRO).await;
    r.au(AudioEvent::Card(PRO.into(), card("off", false))).await;
    r.audio();
    r.cmd(Command::MakeDefaultOutput(PRO.into())).await;
    let on = AudioCommand::SetProfile(PRO.into(), "a2dp-sink-sbc".into());
    assert_eq!(r.audio(), [on, AudioCommand::MakeDefault(PRO.into())]);
}

#[tokio::test(start_paused = true)]
async fn failures_without_a_command_are_told() {
    let mut r = Rig::ready("").await;
    r.link(PRO, true).await;
    r.ev(BtEvent::SessionFailed(PRO.into())).await;
    assert!(r.dev(PRO).error.is_some());
    r.link(PRO, false).await;
    r.link(PRO, true).await;
    assert_eq!(r.dev(PRO).error, None);
    r.notes();
    r.ev(BtEvent::PowerOnFailed).await;
    assert!(matches!(&r.notes()[..], [Notice::Error(a, _)] if a.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_case_only_reading_does_not_swap_the_pods() {
    let mut r = Rig::ready("").await;
    r.up(PRO).await;
    let b = Some(Battery { level: 50, charging: false });
    r.aap(PRO, AapEvent::Battery { batteries: Batteries { right: b, ..Default::default() }, primary: Side::Right }).await;
    r.aap(PRO, wear(PodPlace::InEar, PodPlace::InCase)).await;
    r.aap(PRO, AapEvent::Battery { batteries: Batteries { case: b, ..Default::default() }, primary: Side::Left }).await;
    assert_eq!(r.dev(PRO).wear, Wear { left: PodPlace::InCase, right: PodPlace::InEar });
}
