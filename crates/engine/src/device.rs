//! Everything we know and decide about one pair of AirPods.
use crate::{
    battery::{Alerts, Discharge},
    guard::{self, Facts, Guard, Verdict},
    policy::{self, OFF},
    store::KnownDevice,
};
use model::*;
use std::time::Duration;
use tokio::time::Instant;

/// A codec change takes about a second when it works.
const SWITCH_WAIT: Duration = Duration::from_secs(5);
/// How long a new connection gets to say whether it is worn.
const WEAR_WAIT: Duration = Duration::from_secs(5);
/// From a device being gone until its codec can be used by another one.
const FREE_WAIT: Duration = Duration::from_secs(1);
/// Two steps, as an iPhone does it: AirPods can end up with a wrong delay when the target drops at once.
const GAME_BUFFERS: [u8; 2] = [60, 30];
const GAME_STEP: Duration = Duration::from_secs(1);
const NORMAL_BUFFER: u8 = 150;
/// A connection this soon after the user cancelled was already on its way.
const CANCELLED: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WEAR_DEBOUNCE: Duration = Duration::from_millis(400);
/// After re-insertion playback waits for the sink to come back, but not for ever.
const RESUME_WAIT: Duration = Duration::from_secs(2);
const HEART_RATE_WAIT: Duration = Duration::from_secs(20);
/// A pulse this old is not shown as current while the sensor is looking for a new one.
const HEART_RATE_STALE: Duration = Duration::from_secs(10);
/// Without a session we would never see the pods go back in, so do not keep audio released.
const SESSION_GRACE: Duration = Duration::from_secs(10);
const BLOCK_WAIT: Duration = Duration::from_secs(5);
const BLOCK_TRIES: u8 = 5;
/// A battery reading this old says nothing about why a connection dropped.
const FRESH: Duration = Duration::from_secs(15 * 60);
/// PipeWire may re-announce profiles after each switch; never chase it round in circles.
const MAX_AUTO_PROFILES: u8 = 3;
const NEARBY_RSSI: i16 = -60;
const NEARBY_GAP: Duration = Duration::from_secs(5 * 60);
const NEARBY_EVERY: Duration = Duration::from_secs(10 * 60);
const LID_EVERY: Duration = Duration::from_secs(60);
const AFTER_DISCONNECT: Duration = Duration::from_secs(15);

const SOON: Duration = Duration::from_secs(1);
/// For things that change all the time and do not matter much.
const LATER: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct Outbox {
    pub bt: Vec<BtCommand>,
    pub audio: Vec<AudioCommand>,
    pub notices: Vec<Notice>,
}

/// What every device shares: the clock, global state and the outbox.
pub struct Cx {
    pub now: Instant,
    /// Unix seconds.
    pub wall: u64,
    pub settings: Settings,
    pub bluetooth: BluetoothStatus,
    /// Shutting down: nothing may stay blocked.
    pub closing: bool,
    pub asleep: bool,
    /// Links that drop just after waking up were cut by the sleep.
    pub awake_since: Option<Instant>,
    pub out: Outbox,
    pub state_due: Option<Instant>,
    pub config_due: Option<Instant>,
    /// Who occupies which codec, as of the start of this step.
    pub slots: Vec<Slot>,
}

/// The sound server has one place per codec, and a connected device keeps its place even while its card is
/// off. A second device cannot use that codec until the first one disconnects.
pub struct Slot {
    pub addr: Addr,
    /// None: the card has been off for as long as we know it.
    pub codec: Option<Codec>,
    /// Nobody is listening on it.
    pub idle: bool,
}

impl Cx {
    pub fn drowsy(&self) -> bool {
        self.asleep || self.awake_since.is_some_and(|t| self.now - t < Duration::from_secs(10))
    }
    /// Who keeps `addr` from using `codec`? `tried`: it did not work, so suspect the unknown ones as well.
    pub fn holder(&self, addr: &str, codec: &Codec, tried: bool) -> Option<&Slot> {
        let others = || self.slots.iter().filter(|s| s.addr != addr);
        others().find(|s| s.codec.as_ref() == Some(codec)).or_else(|| others().find(|s| tried && s.codec.is_none()))
    }
    fn save_state(&mut self, within: Duration) {
        let at = self.now + within;
        self.state_due = Some(self.state_due.map_or(at, |d| d.min(at)));
    }
    pub fn save_config(&mut self) {
        // Not pushed back by further changes, so a slider being dragged still gets saved.
        self.config_due.get_or_insert(self.now + SOON);
    }
}

struct BlockRequest {
    value: bool,
    deadline: Instant,
    tries: u8,
}

/// BlueZ `Blocked`, and whether it is ours. `ours` is what state.json records.
#[derive(Default)]
struct Block {
    actual: bool,
    ours: bool,
    /// BlueZ has shown our latest block as done.
    seen: bool,
    request: Option<BlockRequest>,
    last_request: Option<Instant>,
    /// Someone unblocked it behind our back. Respect that until the next connection.
    waived: bool,
}

struct Released {
    profile: Option<String>,
    was_default: bool,
    /// The card has been seen with profile "off".
    confirmed: bool,
}

#[derive(Default)]
struct Ear {
    raw: (PodPlace, PodPlace),
    primary: Side,
    settle_at: Option<Instant>,
    /// Debounced number of worn pods.
    worn: Option<u8>,
    /// We paused playback when this many pods were worn.
    paused_from: Option<u8>,
    paused_at: Option<Instant>,
    resume_at: Option<Instant>,
    release_due: bool,
    released: Option<Released>,
    /// The released card is gone, and it was the default output.
    was_default: bool,
}

#[derive(Default)]
struct Audio {
    card: Option<AudioState>,
    /// Codec set the preference was last applied to.
    applied_to: Option<Vec<String>>,
    auto_switches: u8,
    /// The user picked a profile; hands off until reconnect.
    manual: bool,
    set_at: Option<Instant>,
    want_default: bool,
    /// Profile to go back to if the card returns switched off by our last release.
    left_off: Option<String>,
    /// Active profile and codec as the sound server last told us; `card` runs ahead of it.
    seen: Option<(String, Option<Codec>)>,
    /// Last codec the card really used on this connection.
    slot: Option<Codec>,
    /// Codec asked for, and when it should have arrived.
    asked: Option<(Codec, Instant)>,
    waiting: Option<Waiting>,
}

/// Wants a codec that another device occupies.
struct Waiting {
    codec: Codec,
    /// The user picked it, so it does not matter whether the device is worn.
    manual: bool,
    since: Instant,
    /// Switching failed although nobody was known to be in the way.
    tried: bool,
    /// The other device has been told to go; once is enough.
    evicted: bool,
    /// Nobody is in the way any more; switch then.
    free_at: Option<Instant>,
}

#[derive(Default)]
struct Nearby {
    last_close: Option<Instant>,
    last_notice: Option<Instant>,
    lid_open: bool,
    disconnected_at: Option<Instant>,
}

pub struct Dev {
    /// As published, except for `audio`, which lives in `sound.card`.
    pub st: DeviceState,
    pub keys: Option<ProximityKeys>,
    bt_name: String,
    /// BlueZ has this device right now; otherwise it is a placeholder from disk.
    pub present: bool,
    pub hidden: bool,
    /// Removed by BlueZ, as opposed to not seen yet.
    pub removed: bool,
    pub gone_at: Option<Instant>,
    pub connected: bool,
    link_deadline: Option<Instant>,
    /// The connection attempt was our own idea, so failing is not worth a notice.
    own_idea: bool,
    cancelled_at: Option<Instant>,
    pub play_attempt: Option<Instant>,
    /// Connected, but may be a charge-guard flap: no popup, no switching of outputs.
    quiet: bool,
    guard: Guard,
    block: Block,
    ear: Ear,
    sound: Audio,
    nearby: Nearby,
    battery_at: Option<Instant>,
    discharge: Discharge,
    alerts: Alerts,
    published: Option<u8>,
    ducked: bool,
    heart_wanted: bool,
    heart_deadline: Option<Instant>,
    /// Time of the last settled reading.
    heart_at: Option<Instant>,
    session_deadline: Option<Instant>,
    playing: bool,
    /// Time for the second step of `GAME_BUFFERS`.
    buffer_at: Option<Instant>,
}

impl Dev {
    pub fn new(addr: Addr, known: KnownDevice, config: DeviceConfig, ours: bool) -> Self {
        Self {
            st: DeviceState {
                addr,
                name: known.name,
                model: known.model,
                batteries: known.batteries,
                battery_updated: known.battery_updated,
                last_seen: known.last_seen,
                info: known.info,
                config,
                ..Default::default()
            },
            keys: known.keys,
            bt_name: known.bt_name,
            present: false,
            hidden: false,
            removed: false,
            gone_at: None,
            connected: false,
            link_deadline: None,
            own_idea: false,
            cancelled_at: None,
            play_attempt: None,
            quiet: false,
            guard: Guard::default(),
            block: Block { ours, ..Default::default() },
            ear: Ear::default(),
            sound: Audio { left_off: known.left_off, ..Default::default() },
            nearby: Nearby::default(),
            battery_at: None,
            discharge: Discharge::default(),
            alerts: Alerts::default(),
            published: None,
            ducked: false,
            heart_wanted: false,
            heart_deadline: None,
            heart_at: None,
            session_deadline: None,
            playing: false,
            buffer_at: None,
        }
    }

    pub fn known(&self) -> KnownDevice {
        KnownDevice {
            name: self.st.name.clone(),
            bt_name: self.bt_name.clone(),
            model: self.st.model,
            info: self.st.info.clone(),
            batteries: self.st.batteries,
            battery_updated: self.st.battery_updated,
            last_seen: self.st.last_seen,
            keys: self.keys.clone(),
            left_off: self.ear.released.as_ref().and_then(|r| r.profile.clone()).or(self.sound.left_off.clone()),
        }
    }

    /// BlueZ has forgotten this device, but maybe not our block (it may be on an adapter that was unplugged).
    /// Keep that, and nothing about the user.
    pub fn forget(&mut self) {
        let new = Self::new(self.addr(), KnownDevice::default(), self.st.config.clone(), self.block.ours);
        let old = std::mem::replace(self, Self { hidden: true, removed: true, ..new });
        self.guard = old.guard;
        self.st.link = old.st.link;
    }

    pub fn snapshot(&self) -> DeviceState {
        let mut st = self.st.clone();
        st.audio = self.sound.card.clone().filter(|_| self.connected);
        if st.name.is_empty() {
            st.name = st.model.label().into();
        }
        st
    }

    pub fn held(&self) -> bool {
        self.guard.held()
    }
    pub fn blocked_by_us(&self) -> bool {
        self.block.ours
    }
    pub fn blocked_elsewhere(&self) -> bool {
        self.block.actual && !self.block.ours
    }

    fn addr(&self) -> Addr {
        self.st.addr.clone()
    }
    fn send(&self, cx: &mut Cx, c: AapCommand) {
        cx.out.bt.push(BtCommand::Send(self.addr(), c));
    }

    pub fn fail(&mut self, cx: &mut Cx, why: impl Into<String>) {
        let why = why.into();
        cx.out.notices.push(Notice::Error(self.addr(), why.clone()));
        self.st.error = Some(why);
    }

    // ───────────── connection ─────────────

    pub fn on_device(&mut self, b: BtDevice, starting: bool, cx: &mut Cx) {
        let first = !self.present;
        self.present = true;
        self.hidden = false;
        self.gone_at = None;
        if std::mem::take(&mut self.removed) && !b.blocked && self.held() {
            // Removed and paired again. BlueZ has dropped the block, and the user wants to use it.
            self.guard.reset();
            self.st.link = self.resting_link();
        }
        if !b.name.is_empty() && b.name != self.bt_name {
            self.st.name = b.name.clone();
            self.bt_name = b.name;
            cx.save_state(SOON);
        }
        let model = b.product_id.map_or(Model::Unknown, Model::from_product_id);
        if model != Model::Unknown && model != self.st.model {
            self.st.model = model;
            cx.save_state(SOON);
        }
        self.on_blocked(b.blocked, first, cx);
        match (self.connected, b.connected) {
            (false, true) => self.on_connected(first && starting, cx),
            (true, false) => self.on_disconnected(false, cx),
            _ => {}
        }
        self.on_stream(b.stream, cx);
        self.sync_block(cx);
    }

    fn on_connected(&mut self, initial: bool, cx: &mut Cx) {
        let asked = self.st.link == Link::Connecting;
        self.connected = true;
        self.block.waived = false;
        self.link_deadline = None;
        self.sound = Audio { card: self.sound.card.take(), left_off: self.sound.left_off.take(), ..Default::default() };
        self.battery_at = self.battery_at.filter(|t| cx.now - *t < FRESH);
        self.touch(cx);
        if self.held() {
            return; // slipped in before the block took effect; BlueZ is about to drop it
        }
        self.st.error = None;
        if self.cancelled_at.take().is_some_and(|t| cx.now - t < CANCELLED) && !asked {
            // Not a connection to tell anyone about, unless it turns out to stay.
            self.guard.connected(cx.now);
            self.quiet = true;
            return self.disconnect(cx);
        }
        self.st.link = Link::Connected;
        if !initial {
            // How long an existing connection has lasted is unknown, so it is not judged.
            self.guard.connected(cx.now);
            let facts = self.facts(cx);
            if !asked && self.guard.suspicious(cx.now, facts) {
                self.quiet = true;
            } else {
                self.announce(cx);
            }
        }
        self.sync_audio(cx);
        self.publish_battery(cx);
    }

    /// The connection is real: tell the user and take over audio.
    fn announce(&mut self, cx: &mut Cx) {
        self.quiet = false;
        cx.out.notices.push(Notice::Connected(self.addr()));
        self.sound.want_default = cx.settings.switch_output_on_connect;
        self.sync_audio(cx);
    }

    /// `expected`: the adapter went away, so this says nothing about the device.
    pub fn on_disconnected(&mut self, expected: bool, cx: &mut Cx) {
        let expected = expected || self.st.link == Link::Disconnecting || cx.drowsy();
        let quiet = std::mem::take(&mut self.quiet);
        self.connected = false;
        self.link_deadline = None;
        self.st.minutes_left = None;
        self.discharge.clear();
        self.on_session_down(cx);
        self.session_deadline = None;
        self.heart_wanted = false;
        self.heart_deadline = None;
        self.st.heart_rate = HeartRate::default();
        self.playing = false;
        self.st.delay_ms = None;
        if self.ear.paused_from.is_some() {
            cx.out.audio.push(AudioCommand::ForgetPaused);
        }
        if let Some(r) = std::mem::take(&mut self.ear).released {
            self.sound.left_off = r.profile;
        }
        self.sound.want_default = false;
        self.sound.slot = None;
        self.sound.asked = None;
        self.sound.waiting = None;
        self.publish_battery(cx);
        self.nearby.disconnected_at = Some(cx.now);
        self.nearby.last_close = Some(cx.now);
        self.nearby.lid_open = false;
        self.touch(cx);

        let facts = self.facts(cx);
        let verdict = self.guard.dropped(cx.now, expected, facts);
        if self.held() {
            self.st.link = Link::OnHold;
            self.block.waived = false;
            if verdict == (Verdict::Hold { tell: true }) {
                cx.out.notices.push(Notice::OnHold(self.addr()));
            }
        } else {
            self.st.link = Link::Disconnected;
            if !quiet {
                cx.out.notices.push(Notice::Disconnected(self.addr()));
            }
        }
    }

    pub fn connect(&mut self, own_idea: bool, cx: &mut Cx) {
        if self.connected || self.st.link == Link::Connecting {
            return;
        }
        match cx.bluetooth {
            BluetoothStatus::PoweredOff => return self.fail(cx, "Bluetooth is off."),
            BluetoothStatus::Unavailable => return self.fail(cx, "Bluetooth is not available."),
            _ if self.held() => return self.fail(cx, "On hold until it has charged a little."),
            _ => {}
        }
        self.own_idea = own_idea;
        self.cancelled_at = None;
        self.st.link = Link::Connecting;
        self.link_deadline = Some(cx.now + CONNECT_TIMEOUT);
        self.sync_block(cx);
        cx.out.bt.push(BtCommand::Connect(self.addr()));
    }

    pub fn connect_anyway(&mut self, cx: &mut Cx) {
        self.guard.bypass(cx.now);
        if self.st.link == Link::OnHold {
            self.st.link = self.resting_link();
        }
        self.connect(false, cx);
        self.sync_block(cx);
    }

    pub fn connect_failed(&mut self, why: String, cx: &mut Cx) {
        if self.st.link != Link::Connecting {
            return;
        }
        self.st.link = Link::Disconnected;
        self.link_deadline = None;
        if !std::mem::take(&mut self.own_idea) {
            self.fail(cx, why);
        }
        self.sync_block(cx);
    }

    pub fn disconnect(&mut self, cx: &mut Cx) {
        if !self.connected && self.st.link != Link::Connecting {
            return;
        }
        if self.heart_wanted && self.st.controls_ready {
            self.send(cx, AapCommand::HeartRate(false));
        }
        self.st.link = if self.connected { Link::Disconnecting } else { Link::Disconnected };
        self.cancelled_at = (!self.connected).then_some(cx.now);
        self.link_deadline = self.connected.then_some(cx.now + DISCONNECT_TIMEOUT);
        cx.out.bt.push(BtCommand::Disconnect(self.addr()));
        self.sync_block(cx);
    }

    fn resting_link(&self) -> Link {
        if self.connected { Link::Connected } else { Link::Disconnected }
    }

    /// The adapter or bluetoothd is gone and took every link with it.
    pub fn on_bluetooth_lost(&mut self, unavailable: bool, cx: &mut Cx) {
        if self.connected {
            self.on_disconnected(true, cx);
        }
        if self.st.link == Link::Connecting {
            self.st.link = Link::Disconnected;
            self.link_deadline = None;
        }
        // Links go down before the adapter says that it did, so that drop has already been judged.
        let forgiven = self.guard.forgive(cx.now) && self.st.link == Link::OnHold && !self.held();
        if forgiven {
            self.st.link = Link::Disconnected;
        }
        if forgiven && !unavailable {
            self.sync_block(cx); // take the block back
        } else {
            self.block.request = None;
        }
        self.present &= !unavailable;
    }

    // ───────────── blocking ─────────────

    fn want_block(&self, cx: &Cx) -> bool {
        if cx.closing || self.block.waived {
            return false;
        }
        self.held()
            || (!self.st.config.auto_connect
                && !self.connected
                && self.st.link != Link::Connecting
                // No new blocks around sleep; waking up comes back here.
                && (self.block.ours || !cx.asleep))
    }

    /// Bring BlueZ in line with what we want, touching only blocks that are ours.
    pub fn sync_block(&mut self, cx: &mut Cx) {
        if !self.present {
            return;
        }
        let want = self.want_block(cx);
        let pending = self.block.request.as_ref().map(|r| r.value);
        if want && pending != Some(true) && (!self.block.actual || pending == Some(false)) {
            // `actual` with nothing pending and not ours is somebody else's block: it already does the job.
            self.block.ours = true;
            self.block.seen = false;
            self.request_block(true, 1, cx);
        } else if !want && self.block.ours && pending != Some(false) {
            if self.block.actual || pending == Some(true) {
                self.request_block(false, 1, cx);
            } else {
                self.disown(cx);
            }
        }
    }

    fn request_block(&mut self, value: bool, tries: u8, cx: &mut Cx) {
        self.block.request = Some(BlockRequest { value, deadline: cx.now + BLOCK_WAIT, tries });
        self.block.last_request = Some(cx.now);
        cx.out.bt.push(BtCommand::SetBlocked(self.addr(), value));
        cx.save_state(SOON);
    }

    fn disown(&mut self, cx: &mut Cx) {
        self.block.ours = false;
        self.block.request = None;
        cx.save_state(SOON);
    }

    /// Events can be older than our latest request, so a value only counts once it cannot be stale.
    fn on_blocked(&mut self, now_blocked: bool, first: bool, cx: &mut Cx) {
        let was = std::mem::replace(&mut self.block.actual, now_blocked);
        let just_asked = self.block.last_request.is_some_and(|t| cx.now - t < BLOCK_WAIT * 2);
        match (self.block.request.as_ref().map(|r| r.value), now_blocked) {
            (Some(true), true) => {
                self.block.seen = true;
                self.block.request = None;
            }
            // Blocked and now not any more: our unblock went through. If the block itself was never seen it may
            // still be on its way, so keep the record until the request times out.
            (Some(false), false) if self.block.seen || was => self.disown(cx),
            (Some(false), true) => self.block.seen = true,
            (None, true) if !self.block.ours && just_asked && !first => self.block.ours = true,
            (None, true) if self.block.ours => self.block.seen = true,
            (None, false) if self.block.ours => {
                if first || !just_asked {
                    self.disown(cx);
                }
                if !first && was && !just_asked {
                    self.block.waived = true;
                    self.guard.reset();
                    if self.st.link == Link::OnHold {
                        self.st.link = self.resting_link();
                    }
                }
            }
            _ => {}
        }
    }

    /// state.json could not be written, so the block was not sent.
    pub fn block_abandoned(&mut self) {
        self.block.ours = self.block.actual;
        self.block.request = None;
        self.block.waived = true;
        self.guard.reset();
        if self.st.link == Link::OnHold {
            self.st.link = self.resting_link();
        }
    }

    pub fn waiting_for_unblock(&self) -> bool {
        self.present && self.block.ours && self.block.request.is_some()
    }

    // ───────────── charge guard ─────────────

    /// What the link runs on: one pod with enough charge can hold it, whatever the other one is doing.
    fn reading(&self, cx: &Cx) -> Option<Battery> {
        let b = &self.st.batteries;
        let best = b.headset.or([b.left, b.right].into_iter().flatten().max_by_key(|b| b.level));
        best.filter(|_| self.battery_at.is_some_and(|t| cx.now - t < FRESH))
    }

    fn facts(&self, cx: &Cx) -> Facts {
        let c = &self.st.config;
        Facts {
            enabled: c.charge_guard,
            level: c.charge_guard_level,
            reading: self.reading(cx),
            browns_out: self.st.batteries.headset.is_some(),
        }
    }

    fn check_charged(&mut self, cx: &mut Cx) {
        let charged = self.reading(cx).is_some_and(|b| b.level >= self.st.config.charge_guard_level);
        if !charged {
            return;
        }
        if self.held() {
            self.end_hold(cx);
            cx.out.notices.push(Notice::Charged(self.addr()));
        }
        if self.quiet && self.st.link == Link::Connected {
            self.announce(cx);
        }
    }

    fn end_hold(&mut self, cx: &mut Cx) {
        self.guard.reset();
        self.st.link = self.resting_link();
        self.sync_block(cx);
    }

    // ───────────── AAP session ─────────────

    pub fn on_session_up(&mut self, cx: &mut Cx) {
        self.st.controls_ready = true;
        self.session_deadline = None;
        self.send(cx, AapCommand::RequestKeys);
        if self.heart_wanted {
            self.start_heart_rate(cx);
        }
        self.shrink_buffer(cx);
    }

    pub fn on_session_failed(&mut self) {
        if self.connected && !self.st.controls_ready {
            self.st.error = Some("Connected, but its controls do not answer. Reconnect to try again.".into());
        }
    }

    pub fn on_session_down(&mut self, cx: &mut Cx) {
        self.buffer_at = None;
        self.st.controls_ready = false;
        self.st.wear = Wear::default();
        self.ear.raw = Default::default();
        self.ear.settle_at = None;
        self.ear.worn = None;
        self.duck(false, cx);
        if self.ear.released.is_some() || self.ear.release_due {
            self.session_deadline = Some(cx.now + SESSION_GRACE);
        }
        if self.heart_wanted {
            self.st.heart_rate.status = HeartRateStatus::Starting;
            self.st.heart_rate.bpm = None;
            self.heart_deadline = Some(cx.now + HEART_RATE_WAIT);
        }
    }

    pub fn on_aap(&mut self, e: AapEvent, cx: &mut Cx) {
        match e {
            AapEvent::Battery { batteries, primary } => {
                if batteries.lowest().is_some() {
                    self.ear.primary = primary;
                }
                self.show_wear();
                self.discharge_sample(&batteries, cx);
                self.on_batteries(batteries, cx);
            }
            AapEvent::Wear { primary, secondary } => {
                self.ear.raw = (primary, secondary);
                self.show_wear();
                // Restarted by every change: only a state that holds still counts.
                self.ear.settle_at = (self.worn_now() != self.ear.worn).then_some(cx.now + WEAR_DEBOUNCE);
            }
            AapEvent::Control(c, v) => self.control_changed(c, v, cx),
            AapEvent::Info { name, info } => {
                if !name.is_empty() {
                    self.st.name = name;
                }
                if self.st.model == Model::Unknown {
                    self.st.model = Model::from_model_number(&info.model_number);
                }
                self.st.info = info;
                cx.save_state(SOON);
            }
            AapEvent::Keys(k) => {
                if self.keys.as_ref() != Some(&k) {
                    self.keys = Some(k);
                    cx.save_state(SOON);
                }
            }
            AapEvent::Speaking(on) => self.duck(on, cx),
            AapEvent::HeartRate { bpm, settled } => self.on_heart_rate(bpm, settled, cx),
        }
    }

    fn duck(&mut self, on: bool, cx: &mut Cx) {
        if self.ducked != on {
            self.ducked = on;
            cx.out.audio.push(AudioCommand::Duck(self.addr(), on));
        }
    }

    fn control_changed(&mut self, c: Control, v: u8, cx: &mut Cx) {
        self.st.controls.insert(c, v);
        match c {
            Control::ListeningMode => self.st.listening_mode = ListeningMode::from_wire(v),
            Control::ConversationAwareness if v == Control::OFF => self.duck(false, cx),
            _ => {}
        }
    }

    fn need_session(&mut self, cx: &mut Cx) -> bool {
        if !self.st.controls_ready {
            self.fail(cx, "Connect it first.");
        }
        self.st.controls_ready
    }

    pub fn set_control(&mut self, c: Control, v: u8, cx: &mut Cx) {
        if self.need_session(cx) {
            self.control_changed(c, v, cx);
            self.send(cx, AapCommand::SetControl(c, v));
        }
    }

    pub fn set_mode(&mut self, mode: ListeningMode, cx: &mut Cx) {
        if self.st.model != Model::Unknown && !self.st.model.listening_modes().contains(&mode) {
            return self.fail(cx, format!("{} is not available on this model.", mode.label()));
        }
        self.set_control(Control::ListeningMode, mode.to_wire(), cx);
    }

    pub fn cycle_mode(&mut self, cx: &mut Cx) {
        let allow_off = self.st.controls.get(&Control::AllowOff).copied();
        match policy::next_mode(self.st.model, self.st.listening_mode, allow_off) {
            Some(m) => self.set_mode(m, cx),
            None => self.fail(cx, "This model has no listening modes."),
        }
    }

    pub fn rename(&mut self, name: &str, cx: &mut Cx) {
        let name = name.trim();
        if name.is_empty() {
            return self.fail(cx, "Enter a name.");
        }
        if self.need_session(cx) {
            let mut end = name.len().min(63);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            self.st.name = name[..end].to_string();
            self.send(cx, AapCommand::Rename(self.st.name.clone()));
            cx.save_state(SOON);
        }
    }

    // ───────────── game mode ─────────────

    fn on_stream(&mut self, stream: Stream, cx: &mut Cx) {
        self.st.delay_ms = stream.delay_ms;
        // Once per start: repeating the target while playing can make the delay grow.
        if !std::mem::replace(&mut self.playing, stream.playing) && stream.playing {
            self.shrink_buffer(cx);
        }
    }

    fn shrink_buffer(&mut self, cx: &mut Cx) {
        if self.st.config.game_mode && self.playing && self.st.controls_ready {
            self.send(cx, AapCommand::Buffer(GAME_BUFFERS[0]));
            self.buffer_at = Some(cx.now + GAME_STEP);
        }
    }

    // ───────────── heart rate ─────────────

    pub fn set_heart_rate(&mut self, on: bool, cx: &mut Cx) {
        if !on {
            self.stop_heart_rate(cx);
        } else if !self.st.model.has_heart_rate() {
            self.fail(cx, "Heart rate needs AirPods Pro 3.");
        } else if self.need_session(cx) {
            self.heart_wanted = true;
            self.st.heart_rate = HeartRate::default();
            self.start_heart_rate(cx);
        }
    }

    pub fn stop_heart_rate(&mut self, cx: &mut Cx) {
        if self.heart_wanted && self.st.controls_ready {
            self.send(cx, AapCommand::HeartRate(false));
        }
        self.heart_wanted = false;
        self.heart_deadline = None;
        self.st.heart_rate = HeartRate::default();
    }

    fn start_heart_rate(&mut self, cx: &mut Cx) {
        self.st.heart_rate.bpm = None;
        // The settled count, as only a change of that gets us out of NotWorn.
        if self.ear.worn == Some(0) {
            self.st.heart_rate.status = HeartRateStatus::NotWorn;
            self.heart_deadline = None;
        } else {
            self.st.heart_rate.status = HeartRateStatus::Starting;
            self.heart_deadline = Some(cx.now + HEART_RATE_WAIT);
            self.send(cx, AapCommand::HeartRate(true));
        }
    }

    fn on_heart_rate(&mut self, bpm: u8, settled: bool, cx: &Cx) {
        let hr = &mut self.st.heart_rate;
        if !self.heart_wanted || hr.status == HeartRateStatus::NotWorn {
            return;
        }
        if !settled || bpm == 0 {
            // Movement or a loose fit. The sensor is alive, so leave it running.
            if hr.status == HeartRateStatus::Live && self.heart_at.is_none_or(|t| cx.now - t >= HEART_RATE_STALE) {
                hr.status = HeartRateStatus::Starting;
                hr.bpm = None;
            }
            if hr.status != HeartRateStatus::Failed {
                self.heart_deadline = Some(cx.now + HEART_RATE_WAIT);
            }
            return;
        }
        self.heart_at = Some(cx.now);
        hr.status = HeartRateStatus::Live;
        hr.bpm = Some(bpm);
        if hr.history.len() >= HeartRate::HISTORY {
            hr.history.remove(0);
        }
        hr.history.push(bpm);
        self.heart_deadline = Some(cx.now + HEART_RATE_WAIT);
    }

    fn heart_rate_overdue(&mut self, cx: &mut Cx) {
        if self.st.heart_rate.status == HeartRateStatus::Live && self.st.controls_ready {
            return self.start_heart_rate(cx); // readings dried up: one more go
        }
        self.st.heart_rate.status = HeartRateStatus::Failed;
        self.st.heart_rate.bpm = None;
        self.heart_deadline = None;
        if self.st.controls_ready {
            self.send(cx, AapCommand::HeartRate(false));
        }
    }

    // ───────────── ear detection ─────────────

    fn worn_now(&self) -> Option<u8> {
        policy::worn(self.ear.raw, self.st.model.is_headset())
    }

    fn show_wear(&mut self) {
        self.st.wear = policy::wear(self.ear.raw, self.ear.primary, self.st.model.is_headset());
    }

    fn wear_settled(&mut self, cx: &mut Cx) {
        let Some(new) = self.worn_now() else { return };
        let old = self.ear.worn.replace(new);
        if old == Some(new) {
            return;
        }
        let before = old.unwrap_or(0);
        if self.heart_wanted && self.st.controls_ready {
            if new < before {
                // NotWorn, or one pod left: taking the other one out ends the stream.
                self.start_heart_rate(cx);
            } else if new > before {
                match self.st.heart_rate.status {
                    // The stall timer notices if this pod does not take over.
                    HeartRateStatus::Live => self.send(cx, AapCommand::HeartRate(true)),
                    // First wear report after switching on: already asked.
                    HeartRateStatus::Starting if old.is_none() => {}
                    _ => self.start_heart_rate(cx),
                }
            }
        }

        let mode = self.st.config.ear_detection;
        if mode == EarDetection::Off {
            return;
        }
        if new < before {
            self.ear.resume_at = None;
            let playing_here = self.sound.card.as_ref().is_some_and(|c| c.is_default_output && c.active_profile != OFF);
            let enough = mode == EarDetection::OneRemoved || new == 0;
            if self.ear.paused_from.is_none() && playing_here && enough {
                cx.out.audio.push(AudioCommand::PausePlayers);
                self.ear.paused_from = Some(before);
                self.ear.paused_at = Some(cx.now);
            }
        }
        if new == 0 {
            self.ear.release_due = self.st.config.release_when_removed && self.ear.released.is_none();
        } else {
            let restored = self.restore(cx);
            let back = |from| mode == EarDetection::BothRemoved || new >= from;
            if new > before && self.ear.paused_from.is_some_and(back) {
                if restored {
                    self.ear.resume_at = Some(cx.now + RESUME_WAIT);
                } else {
                    self.resume(cx);
                }
            }
        }
        self.sync_audio(cx);
    }

    fn resume(&mut self, cx: &mut Cx) {
        self.ear.resume_at = None;
        if self.ear.paused_from.take().is_some() {
            cx.out.audio.push(AudioCommand::ResumePlayers);
        }
    }

    /// Something started playing. If we had paused, the user has taken over.
    pub fn on_playback_started(&mut self, cx: &mut Cx) {
        // A start reported just before our pause took effect is not the user.
        let echo = self.ear.paused_at.is_some_and(|t| cx.now - t < Duration::from_millis(500));
        if self.ear.paused_from.is_some() && !echo {
            self.ear.paused_from = None;
            self.ear.resume_at = None;
            cx.out.audio.push(AudioCommand::ForgetPaused);
        }
    }

    /// Take audio back after a release. True if there was one.
    fn restore(&mut self, cx: &mut Cx) -> bool {
        self.ear.release_due = false;
        if std::mem::take(&mut self.ear.was_default) {
            self.sound.want_default = true;
            return true; // the card is still away; `left_off` switches it back on
        }
        let Some(r) = self.ear.released.take() else { return false };
        let Some(card) = &self.sound.card else { return false };
        let had = r.profile.as_deref().filter(|id| card.profiles.iter().any(|p| p.id == **id));
        let pref = if self.sound.manual { None } else { policy::choose_profile(self.st.config.codec, &card.profiles) };
        let Some(id) = pref.or(had).or_else(|| policy::best_a2dp(&card.profiles)).map(str::to_string) else {
            return false;
        };
        self.sound.applied_to = Some(policy::codec_set(card));
        self.switch_profile(id, cx);
        cx.save_state(SOON);
        self.sound.want_default |= r.was_default;
        true
    }

    // ───────────── audio ─────────────

    fn switch_profile(&mut self, id: String, cx: &mut Cx) {
        self.sound.waiting = None;
        self.sound.asked = None;
        let Some(card) = &mut self.sound.card else { return };
        let mut id = id;
        let codec = |card: &AudioState, id: &str| policy::codec_of(card, id).filter(|_| id.starts_with("a2dp")).cloned();
        if let Some(wanted) = codec(card, &id)
            && cx.holder(&self.st.addr, &wanted, false).is_some()
        {
            let manual = self.sound.manual;
            self.sound.waiting =
                Some(Waiting { codec: wanted, manual, since: cx.now, tried: false, evicted: false, free_at: None });
            if card.active_profile != OFF {
                return;
            }
            // Any sound is better than none meanwhile.
            let free = |p: &&AudioProfile| cx.holder(&self.st.addr, &p.codec, false).is_none();
            let profiles: Vec<_> = card.profiles.iter().filter(free).cloned().collect();
            let Some(other) = policy::best_a2dp(&profiles) else { return };
            id = other.into();
        }
        self.sound.asked = codec(card, &id).map(|c| (c, cx.now + SWITCH_WAIT));
        self.sound.set_at = Some(cx.now);
        cx.out.audio.push(AudioCommand::SetProfile(self.st.addr.clone(), id.clone()));
        card.active_profile = id;
    }

    /// What this device occupies at the sound server, if it is connected at all.
    pub fn slot(&self) -> Option<Slot> {
        let card = self.sound.card.as_ref().filter(|_| self.connected)?;
        let before = self.ear.released.as_ref().and_then(|r| r.profile.as_deref()).or(self.sound.left_off.as_deref());
        let codec = self.sound.slot.clone().or_else(|| before.and_then(|id| policy::codec_of(card, id)).cloned());
        let off = card.active_profile == OFF;
        let unused = self.ear.worn == Some(0) && !card.is_default_output && !policy::is_call(card);
        // On a call profile without a known codec there is nothing to say about it.
        (codec.is_some() || off).then(|| Slot { addr: self.addr(), codec, idle: off || unused })
    }

    /// The device that has to go for this one to get its codec. Also switches once the way is free.
    pub fn wait_for_codec(&mut self, cx: &mut Cx) -> Option<Addr> {
        let call = self.sound.card.as_ref().is_none_or(policy::is_call);
        let worn = self.ear.worn;
        let w = self.sound.waiting.as_mut().filter(|_| self.connected && !call)?;
        if let Some(holder) = cx.holder(&self.st.addr, &w.codec, w.tried) {
            w.free_at = None;
            let in_use = w.manual || worn.is_some_and(|n| n > 0) || worn.is_none() && cx.now >= w.since + WEAR_WAIT;
            if !holder.idle || !in_use || w.evicted {
                return None;
            }
            w.evicted = true;
            return Some(holder.addr.clone());
        }
        // The sound server needs a moment to notice as well.
        if cx.now >= *w.free_at.get_or_insert(cx.now + FREE_WAIT) {
            let codec = self.sound.waiting.take()?.codec;
            let card = self.sound.card.as_ref()?;
            let id = card.profiles.iter().filter(|p| p.codec == codec && p.id.starts_with("a2dp"));
            let id = id.max_by_key(|p| p.priority)?.id.clone();
            if id != card.active_profile && self.ear.released.is_none() {
                self.switch_profile(id, cx);
            }
        }
        None
    }

    /// Make room for `other`.
    pub fn give_way(&mut self, other: &str, codec: &str, cx: &mut Cx) {
        log::info!("disconnecting an idle device that occupies {codec}");
        self.disconnect(cx);
        self.st.error = Some(format!("Disconnected so that {other} can use {codec}."));
    }

    /// Codec this device is waiting for.
    pub fn awaited(&self) -> Option<String> {
        self.sound.waiting.as_ref().map(|w| w.codec.label())
    }

    /// The sound server had its time. It says nothing when a switch fails.
    fn check_switch(&mut self, codec: Codec, cx: &mut Cx) {
        let (Some(card), Some((id, seen))) = (&mut self.sound.card, &self.sound.seen) else { return };
        if seen.as_ref() == Some(&codec) && id != OFF {
            return;
        }
        log::warn!("the sound server did not switch to {}", codec.label());
        card.active_profile = id.clone();
        if cx.holder(&self.st.addr, &codec, true).is_some() {
            let manual = self.sound.manual;
            self.sound.waiting =
                Some(Waiting { codec, manual, since: cx.now, tried: true, evicted: false, free_at: None });
        } else if self.sound.manual {
            self.fail(cx, format!("Could not switch to {}.", codec.label()));
        }
    }

    pub fn on_card(&mut self, new: AudioState, cx: &mut Cx) {
        let off = new.active_profile == OFF;
        if let Some(r) = &mut self.ear.released {
            if off {
                r.confirmed = true;
            } else if r.confirmed {
                self.ear.released = None; // switched back on by the user: theirs now
            }
        }
        if let Some(old) = &self.sound.card {
            let was = policy::codec_of(old, &old.active_profile);
            let is = policy::codec_of(&new, &new.active_profile);
            let a2dp = |c: Option<&Codec>| c.is_some_and(|c| !matches!(c, Codec::Call(_)));
            let ours = self.sound.set_at.is_some_and(|t| cx.now - t < Duration::from_secs(3));
            let same_list = policy::codec_set(old) == policy::codec_set(&new);
            if same_list && !ours && a2dp(was) && a2dp(is) && was != is && !off && old.active_profile != OFF {
                self.sound.manual = true; // changed in the system's own settings
                self.sound.waiting = None;
            }
        }
        let codec = policy::codec_of(&new, &new.active_profile).cloned();
        if new.active_profile.starts_with("a2dp") {
            self.sound.slot = codec.clone();
        }
        self.sound.seen = Some((new.active_profile.clone(), codec));
        self.sound.card = Some(new);
        self.sync_audio(cx);
        if self.ear.resume_at.is_some() && !off {
            self.resume(cx);
        }
    }

    pub fn on_card_removed(&mut self) {
        self.sound.card = None;
        self.sound.applied_to = None;
        self.sound.seen = None;
        self.sound.slot = None;
        self.sound.asked = None;
        self.sound.waiting = None;
        // Same connection, new card (audio server restart): release that one too. Or the connection is about
        // to end. Either way the sound server remembers "off", so remember what was there before.
        if let Some(r) = self.ear.released.take() {
            self.ear.release_due = true;
            self.ear.was_default |= r.was_default;
            self.sound.left_off = r.profile.or(self.sound.left_off.take());
        }
    }

    /// Everything that is waiting for the card to be there and in the right state.
    fn sync_audio(&mut self, cx: &mut Cx) {
        let Some(card) = self.sound.card.as_ref().filter(|_| self.connected && !self.held()) else { return };
        let call = policy::is_call(card);
        if self.ear.release_due && !call {
            self.ear.release_due = false;
            self.sound.asked = None;
            self.sound.waiting = None;
            let off = card.active_profile == OFF;
            let left_off = self.sound.left_off.take();
            self.ear.released = Some(Released {
                profile: if off { left_off } else { Some(card.active_profile.clone()) },
                was_default: card.is_default_output | std::mem::take(&mut self.ear.was_default),
                confirmed: off,
            });
            if !off {
                cx.out.audio.push(AudioCommand::Release(self.addr()));
                // The sound server remembers "off"; a later run has to know that it was us.
                cx.save_state(SOON);
                if let Some(card) = &mut self.sound.card {
                    card.active_profile = OFF.into();
                }
            }
        }
        if self.ear.released.is_some() {
            return;
        }
        self.apply_codec(call, cx);
        let Some(card) = &mut self.sound.card else { return };
        if self.sound.want_default && card.active_profile != OFF && !self.ear.release_due {
            self.sound.want_default = false;
            card.is_default_output = true;
            cx.out.audio.push(AudioCommand::MakeDefault(self.st.addr.clone()));
        }
    }

    fn apply_codec(&mut self, call: bool, cx: &mut Cx) {
        let Some(card) = &self.sound.card else { return };
        let set = policy::codec_set(card);
        // During a call nothing is marked as applied, so this runs again when the call ends.
        if call || set.is_empty() || self.sound.applied_to.as_ref() == Some(&set) {
            return;
        }
        self.sound.applied_to = Some(set);
        if self.sound.left_off.is_some() {
            cx.save_state(SOON);
        }
        let left_off = self.sound.left_off.take().filter(|_| card.active_profile == OFF);
        // What we switched off we switch on again, whoever chose the profile.
        if left_off.is_none() && (self.sound.manual || self.sound.auto_switches >= MAX_AUTO_PROFILES) {
            return;
        }
        let id = policy::choose_profile(self.st.config.codec, &card.profiles)
            .filter(|_| !self.sound.manual)
            .or(left_off.as_deref().filter(|id| card.profiles.iter().any(|p| p.id == *id)))
            .or(left_off.as_deref().and_then(|_| policy::best_a2dp(&card.profiles)));
        if let Some(id) = id.filter(|id| *id != card.active_profile).map(str::to_string) {
            self.sound.auto_switches += 1;
            self.switch_profile(id, cx);
        }
    }

    fn need_card(&mut self, cx: &mut Cx) -> bool {
        let ok = self.connected && self.sound.card.is_some();
        if !ok {
            self.fail(cx, "No audio connection yet.");
        }
        ok
    }

    pub fn set_profile(&mut self, id: String, cx: &mut Cx) {
        if self.need_card(cx) {
            let codec = self.sound.card.as_ref().and_then(|c| policy::codec_of(c, &id));
            if let Some(codec) = codec.filter(|_| id.starts_with("a2dp"))
                && cx.holder(&self.st.addr, codec, false).is_some_and(|s| !s.idle)
            {
                let codec = codec.label();
                return self.fail(cx, format!("Your other AirPods are using {codec}. Only one pair can at a time."));
            }
            self.sound.manual = true;
            self.ear.released = None;
            self.ear.release_due = false;
            self.ear.was_default = false;
            self.switch_profile(id, cx);
        }
    }

    pub fn set_volume(&mut self, v: u8, cx: &mut Cx) {
        if self.need_card(cx) {
            let v = v.min(100);
            if let Some(card) = &mut self.sound.card {
                card.volume = Some(v);
            }
            cx.out.audio.push(AudioCommand::SetVolume(self.addr(), v));
        }
    }

    /// True if the output moved here.
    pub fn make_default(&mut self, cx: &mut Cx) -> bool {
        if !self.need_card(cx) {
            return false;
        }
        self.restore(cx);
        // A device that is switched off has no output to move to.
        let off = self.sound.card.as_ref().filter(|c| c.active_profile == OFF);
        let on = off.and_then(|c| {
            policy::choose_profile(self.st.config.codec, &c.profiles).or_else(|| policy::best_a2dp(&c.profiles))
        });
        if let Some(id) = on.map(str::to_string) {
            self.switch_profile(id, cx);
        }
        self.sound.want_default = false;
        if let Some(card) = &mut self.sound.card {
            card.is_default_output = true;
        }
        cx.out.audio.push(AudioCommand::MakeDefault(self.addr()));
        true
    }

    /// The user sent audio to another device.
    pub fn yield_output(&mut self) {
        self.sound.want_default = false;
        self.ear.was_default = false;
        if let Some(r) = &mut self.ear.released {
            r.was_default = false;
        }
        if let Some(card) = &mut self.sound.card {
            card.is_default_output = false;
        }
    }

    // ───────────── battery ─────────────

    fn discharge_sample(&mut self, b: &Batteries, cx: &Cx) {
        self.st.minutes_left = self.discharge.sample(cx.now, b);
    }

    fn on_batteries(&mut self, b: Batteries, cx: &mut Cx) {
        self.battery_at = Some(cx.now);
        let changed = self.st.batteries != b;
        // Coarse timestamps: every new one redraws the UI.
        if changed || self.st.battery_updated.is_none_or(|t| cx.wall.abs_diff(t) >= 30) {
            self.st.battery_updated = Some(cx.wall);
            cx.save_state(LATER);
        }
        self.st.batteries = b;
        self.touch(cx);
        self.check_charged(cx);
        if self.connected
            && let Some(level) = self.alerts.low(&b, cx.settings.low_battery_at)
        {
            cx.out.notices.push(Notice::LowBattery(self.addr(), level));
        }
        if self.alerts.full(&b) && cx.settings.notify_full {
            cx.out.notices.push(Notice::FullyCharged(self.addr()));
        }
        self.publish_battery(cx);
    }

    pub fn publish_battery(&mut self, cx: &mut Cx) {
        // Levels from an earlier connection are not worth publishing.
        let live = cx.settings.share_battery && self.connected && !cx.closing;
        let level = self.st.batteries.lowest().filter(|_| live && self.battery_at.is_some()).map(|b| b.level);
        if level != self.published {
            self.published = level;
            cx.out.bt.push(BtCommand::PublishBattery(self.addr(), level));
        }
    }

    fn touch(&mut self, cx: &mut Cx) {
        if self.st.last_seen.is_none_or(|t| cx.wall.abs_diff(t) >= 30) {
            self.st.last_seen = Some(cx.wall);
            cx.save_state(LATER);
        }
    }

    // ───────────── adverts ─────────────

    pub fn on_advert(&mut self, a: &BleAdvert, precise: Option<Batteries>, rssi: Option<i16>, cx: &mut Cx) {
        self.touch(cx);
        if self.st.model == Model::Unknown {
            self.st.model = a.model;
        }
        // The session's own readings are better than anything in an advert.
        if !self.st.controls_ready {
            let new = precise.unwrap_or(a.batteries);
            let merge = |old: Option<Battery>, new: Option<Battery>| match (old, new) {
                // A 10% step that agrees with the finer reading we have adds nothing.
                (Some(o), Some(n))
                    if precise.is_none() && o.charging == n.charging && o.level.abs_diff(n.level) < 10 => Some(o),
                (old, new) => new.or(old),
            };
            let old = self.st.batteries;
            if [new.left, new.right, new.case, new.headset].iter().any(Option::is_some) {
                let merged = Batteries {
                    left: merge(old.left, new.left),
                    right: merge(old.right, new.right),
                    case: merge(old.case, new.case),
                    headset: merge(old.headset, new.headset),
                };
                if new.lowest().is_some() {
                    self.on_batteries(merged, cx);
                } else {
                    self.st.batteries = merged; // case only: says nothing about the pods
                }
            }
        }
        self.check_nearby(a, rssi, cx);
    }

    fn check_nearby(&mut self, a: &BleAdvert, rssi: Option<i16>, cx: &mut Cx) {
        let n = &mut self.nearby;
        let ago = |t: Option<Instant>, d: Duration| t.is_none_or(|t| cx.now - t >= d);
        let opened = a.lid_open.is_some_and(|open| !std::mem::replace(&mut n.lid_open, open) && open);
        let close = rssi.is_some_and(|r| r >= NEARBY_RSSI);
        let arrived = close && ago(n.last_close, NEARBY_GAP);
        if close {
            n.last_close = Some(cx.now);
        }
        let due = (opened && ago(n.last_notice, LID_EVERY) && ago(n.disconnected_at, AFTER_DISCONNECT))
            || (arrived && ago(n.last_notice, NEARBY_EVERY));
        let idle = self.present && !self.connected && self.st.link == Link::Disconnected;
        if due && idle && cx.settings.popup_nearby && !self.guard.suspicious(cx.now, self.facts(cx)) {
            self.nearby.last_notice = Some(cx.now);
            cx.out.notices.push(Notice::Nearby(self.addr()));
        }
    }

    // ───────────── settings, timers, shutdown ─────────────

    pub fn set_config(&mut self, mut new: DeviceConfig, cx: &mut Cx) {
        new.charge_guard_level = new.charge_guard_level.clamp(1, 100);
        let old = std::mem::replace(&mut self.st.config, new);
        let c = self.st.config.clone();
        if !c.charge_guard {
            if self.held() {
                self.end_hold(cx);
            }
            self.guard.reset();
            if self.quiet && self.st.link == Link::Connected {
                self.announce(cx);
            }
        }
        self.check_charged(cx);
        if old.codec != c.codec {
            self.sound.manual = false;
            self.sound.applied_to = None;
            self.sound.waiting = None;
            self.sound.auto_switches = 0;
        }
        if !old.game_mode && c.game_mode {
            self.shrink_buffer(cx);
        } else if old.game_mode && !c.game_mode {
            self.buffer_at = None;
            if self.playing && self.st.controls_ready {
                self.send(cx, AapCommand::Buffer(NORMAL_BUFFER));
            }
        }
        if c.ear_detection == EarDetection::Off {
            self.on_playback_started(cx); // forget what we paused
        }
        if c.ear_detection == EarDetection::Off || !c.release_when_removed {
            self.restore(cx);
        }
        if old.auto_connect != c.auto_connect {
            self.block.waived = false;
        }
        self.sync_audio(cx);
        self.sync_block(cx);
        cx.save_config();
    }

    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        [
            self.gone_at,
            self.link_deadline,
            self.block.request.as_ref().map(|r| r.deadline),
            self.guard.deadline(),
            self.quiet_deadline(),
            self.ear.settle_at,
            self.ear.resume_at,
            self.heart_deadline,
            self.session_deadline,
            self.buffer_at,
            self.sound.asked.as_ref().map(|a| a.1),
            self.waiting_deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn waiting_deadline(&self, now: Instant) -> Option<Instant> {
        let w = self.sound.waiting.as_ref()?;
        w.free_at.or(Some(w.since + WEAR_WAIT)).filter(|t| *t > now)
    }

    fn quiet_deadline(&self) -> Option<Instant> {
        self.quiet.then(|| self.guard.up_since().map(|t| t + guard::SHORT)).flatten()
    }

    pub fn tick(&mut self, cx: &mut Cx) {
        let now = cx.now;
        let due = |t: &mut Option<Instant>| t.take_if(|t| *t <= now).is_some();
        if due(&mut self.link_deadline) {
            match self.st.link {
                Link::Connecting => self.connect_failed("No answer. Is it nearby and switched on?".into(), cx),
                Link::Disconnecting => {
                    self.st.link = self.resting_link();
                    self.fail(cx, "Could not disconnect.");
                }
                _ => {}
            }
        }
        let lasted = self.quiet_deadline().is_some_and(|t| now >= t);
        if self.guard.tick(now) {
            self.st.link = self.resting_link();
            self.sync_block(cx);
        }
        if lasted {
            self.announce(cx);
        }
        if due(&mut self.ear.settle_at) {
            self.wear_settled(cx);
        }
        if due(&mut self.ear.resume_at) {
            self.resume(cx);
        }
        if due(&mut self.heart_deadline) {
            self.heart_rate_overdue(cx);
        }
        if due(&mut self.buffer_at) && self.playing && self.st.controls_ready {
            self.send(cx, AapCommand::Buffer(GAME_BUFFERS[1]));
        }
        if due(&mut self.session_deadline) && !self.st.controls_ready {
            self.restore(cx);
            self.sync_audio(cx);
        }
        if let Some((codec, _)) = self.sound.asked.take_if(|a| a.1 <= now) {
            self.check_switch(codec, cx);
        }
        self.retry_block(cx);
    }

    fn retry_block(&mut self, cx: &mut Cx) {
        let Some(r) = self.block.request.take_if(|r| r.deadline <= cx.now) else { return };
        if self.block.actual == r.value {
            if !r.value {
                self.disown(cx);
            }
        } else if r.tries < BLOCK_TRIES {
            self.request_block(r.value, r.tries + 1, cx);
        } else {
            log::warn!("bluetooth ignored a request to set blocked={}", r.value);
            // An unblock that failed stays on record and is tried again with the next event or start.
        }
    }

    pub fn on_wake(&mut self, cx: &mut Cx) {
        self.discharge.clear();
        self.st.minutes_left = None;
        self.sync_block(cx);
    }

    /// Give back everything we took.
    pub fn close(&mut self, cx: &mut Cx) {
        self.stop_heart_rate(cx);
        self.duck(false, cx);
        self.restore(cx);
        self.publish_battery(cx);
        self.sync_block(cx);
    }
}
