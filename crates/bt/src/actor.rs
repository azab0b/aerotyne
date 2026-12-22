//! Owns the picture of BlueZ, tells the outside about changes, and starts everything else.
use crate::{
    Config,
    battery::{Level, Provider, SOURCE},
    bluez::{self, *},
    ops::{self, Op},
    scan,
    session::{Peer, Session},
};
use futures_util::{StreamExt, future::join_all};
use model::*;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::{AbortHandle, JoinHandle},
    time::{Instant, sleep_until, timeout},
};
use zbus::{Connection, Message, MessageStream};

/// For calls BlueZ answers from memory.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const BUS_RETRY: Duration = Duration::from_secs(5);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(3);

type Events = mpsc::UnboundedSender<BtEvent>;
type Queue = (mpsc::UnboundedSender<(Op, String)>, JoinHandle<()>);

pub(crate) async fn run(config: Config, mut commands: mpsc::UnboundedReceiver<BtCommand>, events: Events) {
    let mut actor = Actor::new(config, events);
    loop {
        match connect_bus(&actor.config).await {
            Ok(conn) => {
                if actor.serve(conn, &mut commands).await == End::Stopped {
                    return;
                }
                log::warn!("lost the D-Bus connection");
            }
            Err(e) => log::warn!("no D-Bus system bus: {e}"),
        }
        actor.set_status(BluetoothStatus::Unavailable);
        let retry_at = Instant::now() + BUS_RETRY;
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => actor.command(command).await,
                    None => return,
                },
                () = sleep_until(retry_at) => break,
            }
        }
    }
}

async fn connect_bus(config: &Config) -> zbus::Result<Connection> {
    let builder = match &config.bus {
        Some(address) => zbus::connection::Builder::address(address.as_str()),
        None => zbus::connection::Builder::system(),
    };
    let conn = builder.method_timeout(CALL_TIMEOUT).build().await?;
    Ok(conn)
}

#[derive(PartialEq)]
enum End {
    Stopped,
    BusLost,
}

/// bluetoothd's objects, fetched by a task of its own.
struct Loaded {
    owner: String,
    result: zbus::Result<Message>,
}

/// Lives as long as one D-Bus connection.
struct Online {
    conn: Connection,
    bluez: Option<Bluez>,
    /// Signals that arrived while the objects were being fetched.
    loading: Option<Vec<Message>>,
    loaded: mpsc::UnboundedSender<Loaded>,
    settled: ops::Settled,
    provider: Provider,
    scanner: Option<(watch::Sender<scan::Target>, JoinHandle<()>)>,
    queues: HashMap<Addr, Queue>,
}

struct Actor {
    config: Config,
    events: Events,
    status: BluetoothStatus,
    adapters: BTreeMap<String, Adapter>,
    /// Every device BlueZ knows, including the ones that only advertise.
    devices: HashMap<String, Device>,
    /// By path, which starts with that of the device.
    streams: BTreeMap<String, Stream>,
    /// What we told the outside last.
    told: BTreeMap<Addr, BtDevice>,
    /// Told, but gone from BlueZ; `Removed` follows at the given time.
    missing: HashMap<Addr, Instant>,
    sessions: HashMap<Addr, Session>,
    ending: HashMap<Addr, JoinHandle<()>>,
    want_scan: bool,
    battery: HashMap<Addr, u8>,
    online: Option<Online>,
}

struct AbortOnDrop(AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Actor {
    fn new(config: Config, events: Events) -> Self {
        Self {
            config,
            events,
            status: BluetoothStatus::Starting,
            adapters: BTreeMap::new(),
            devices: HashMap::new(),
            streams: BTreeMap::new(),
            told: BTreeMap::new(),
            missing: HashMap::new(),
            sessions: HashMap::new(),
            ending: HashMap::new(),
            want_scan: false,
            battery: HashMap::new(),
            online: None,
        }
    }

    fn emit(&self, event: BtEvent) {
        let _ = self.events.send(event);
    }

    fn set_status(&mut self, status: BluetoothStatus) {
        if self.status != status {
            self.status = status;
            self.emit(BtEvent::Status(status));
        }
    }

    async fn serve(&mut self, conn: Connection, commands: &mut mpsc::UnboundedReceiver<BtCommand>) -> End {
        // zbus stalls the whole connection when a stream is not read, so this task does nothing
        // else. One stream for everything keeps signals in the order the bus sent them.
        let (signal_tx, mut signals) = mpsc::unbounded_channel();
        let mut stream = MessageStream::from(&conn);
        let _pump = AbortOnDrop(
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    if msg.message_type() == zbus::message::Type::Signal && signal_tx.send(msg).is_err() {
                        break;
                    }
                }
            })
            .abort_handle(),
        );
        if let Err(e) = bluez::subscribe(&conn).await {
            log::warn!("could not subscribe to BlueZ: {e}");
            return End::BusLost;
        }
        let (loaded_tx, mut loaded) = mpsc::unbounded_channel();
        let (settled_tx, mut settled) = mpsc::unbounded_channel();
        let owner = bluez::current_owner(&conn).await;
        self.online = Some(Online {
            conn,
            bluez: None,
            loading: None,
            loaded: loaded_tx,
            settled: settled_tx,
            provider: Provider::default(),
            scanner: None,
            queues: HashMap::new(),
        });
        self.set_owner(owner).await;

        loop {
            let removal = self.missing.values().min().copied().filter(|_| !self.adapters.is_empty());
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => {
                        self.shutdown().await;
                        return End::Stopped;
                    }
                },
                msg = signals.recv() => match msg {
                    Some(msg) => self.message(msg).await,
                    None => {
                        self.forget_bluez().await;
                        self.online = None;
                        return End::BusLost;
                    }
                },
                Some(loaded) = loaded.recv() => self.loaded(loaded).await,
                Some((addr, connected)) = settled.recv() => self.settled(&addr, connected),
                () = sleep_until(removal.unwrap_or_else(Instant::now)), if removal.is_some() => {
                    self.report_removed();
                }
            }
        }
    }

    // ─── bluetoothd coming and going ───

    async fn set_owner(&mut self, owner: Option<String>) {
        self.forget_bluez().await;
        let Some(online) = &mut self.online else { return };
        match owner {
            Some(owner) => {
                online.bluez = Some(Bluez { conn: online.conn.clone(), owner });
                online.loading = Some(Vec::new());
                self.load(Duration::ZERO);
            }
            None => self.set_status(BluetoothStatus::Unavailable),
        }
    }

    fn load(&self, delay: Duration) {
        let Some(online) = &self.online else { return };
        let (Some(bluez), reply) = (online.bluez.clone(), online.loaded.clone()) else { return };
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let result = bluez.objects().await;
            let _ = reply.send(Loaded { owner: bluez.owner, result });
        });
    }

    async fn loaded(&mut self, Loaded { owner, result }: Loaded) {
        let Some(online) = &mut self.online else { return };
        if online.bluez.as_ref().is_none_or(|b| b.owner != owner) {
            return;
        }
        let parsed = result.and_then(|reply| Ok((reply.recv_position(), parse_objects(&reply)?)));
        let (position, objects) = match parsed {
            Ok(parsed) => parsed,
            Err(e) => {
                log::warn!("could not list Bluetooth devices: {e}");
                return self.load(BUS_RETRY);
            }
        };
        let pending = online.loading.take().unwrap_or_default();
        for (path, interfaces) in objects {
            self.added(path.to_string(), interfaces, true);
        }
        for msg in pending.into_iter().filter(|m| m.recv_position() > position) {
            if let Some(signal) = parse_signal(&msg, Some(&owner)) {
                self.apply(signal);
            }
        }
        self.refresh().await;
    }

    /// bluetoothd is gone: nothing is connected any more, but paired devices stay paired.
    async fn forget_bluez(&mut self) {
        // First, so nobody takes the drops that follow for the devices' own doing.
        if self.online.as_ref().is_some_and(|o| o.bluez.is_some()) {
            self.set_status(BluetoothStatus::Unavailable);
        }
        self.adapters.clear();
        self.devices.clear();
        self.streams.clear();
        self.missing.clear();
        if let Some(online) = &mut self.online {
            online.bluez = None;
            online.loading = None;
            online.scanner = None;
            online.queues.clear();
        }
        self.refresh_devices().await;
    }

    // ─── signals ───

    async fn message(&mut self, msg: Message) {
        let Some(online) = &mut self.online else { return };
        let owner = online.bluez.as_ref().map(|b| b.owner.as_str());
        match parse_signal(&msg, owner) {
            Some(Signal::Owner(new)) => {
                if new.as_deref() != owner {
                    self.set_owner(new).await;
                }
            }
            Some(Signal::Sleep(sleeping)) => self.emit(BtEvent::Sleep(sleeping)),
            Some(signal) => {
                if let Some(pending) = &mut online.loading {
                    pending.push(msg);
                } else if self.apply(signal) {
                    self.refresh().await;
                }
            }
            None => {}
        }
    }

    /// Returns whether anything but adverts changed.
    fn apply(&mut self, signal: Signal) -> bool {
        match signal {
            Signal::Added(path, interfaces) => self.added(path, interfaces, false),
            Signal::Removed(path, interfaces) => {
                let has = |name: &str| interfaces.iter().any(|i| i == name);
                let mut relevant = false;
                if has(ADAPTER) {
                    relevant |= self.adapters.remove(&path).is_some();
                }
                if has(BATTERY_MANAGER)
                    && let Some(adapter) = self.adapters.get_mut(&path)
                {
                    adapter.battery_manager = false;
                    relevant = true;
                }
                if has(TRANSPORT) {
                    relevant |= self.streams.remove(&path).is_some();
                }
                if has(DEVICE) {
                    relevant |= self.devices.remove(&path).is_some_and(|d| d.airpods);
                } else if has(BATTERY)
                    && let Some(device) = self.devices.get_mut(&path)
                {
                    relevant |= std::mem::take(&mut device.foreign_battery);
                }
                relevant
            }
            Signal::Changed { path, interface, props, invalidated } => match interface.as_str() {
                ADAPTER => {
                    let adapter = self.adapters.get_mut(&path);
                    adapter.map(|a| a.apply(&props)).is_some()
                }
                DEVICE => self.device_changed(&path, &props, &invalidated, true),
                TRANSPORT => {
                    self.streams.get_mut(&path).map(|s| bluez::apply_stream(s, &props)).is_some()
                }
                BATTERY if props.contains_key("Source") => self.battery_seen(&path, &props),
                _ => false,
            },
            Signal::Owner(_) | Signal::Sleep(_) => false,
        }
    }

    /// `cached`: from the initial listing, where manufacturer data can be from long ago.
    fn added(&mut self, path: String, interfaces: Interfaces, cached: bool) -> bool {
        let mut relevant = false;
        if let Some(props) = interfaces.get(ADAPTER) {
            self.adapters.entry(path.clone()).or_default().apply(props);
            // Its devices follow one by one.
            let grace = Instant::now() + self.config.timing.removal_grace;
            self.missing.values_mut().for_each(|at| *at = grace);
            relevant = true;
        }
        if interfaces.contains_key(BATTERY_MANAGER) {
            self.adapters.entry(path.clone()).or_default().battery_manager = true;
            relevant = true;
        }
        if let Some(props) = interfaces.get(DEVICE) {
            self.devices.entry(path.clone()).or_default();
            // BlueZ only keeps the RSSI while discovery is seeing the device.
            let fresh = !cached || props.contains_key("RSSI");
            relevant |= self.device_changed(&path, props, &[], fresh);
        }
        if let Some(props) = interfaces.get(TRANSPORT) {
            bluez::apply_stream(self.streams.entry(path.clone()).or_default(), props);
            relevant = true;
        }
        if let Some(props) = interfaces.get(BATTERY) {
            relevant |= self.battery_seen(&path, props);
        }
        relevant
    }

    fn device_changed(&mut self, path: &str, props: &Props, invalidated: &[String], fresh: bool) -> bool {
        let Some(device) = self.devices.get_mut(path) else { return false };
        let was_airpods = device.airpods;
        device.apply(props, invalidated);
        let relevant = (was_airpods || device.airpods)
            && props.keys().any(|k| k != "RSSI" && k != "ManufacturerData" && k != "TxPower");
        if fresh
            && self.want_scan
            && let Some(data) = apple_data(props)
        {
            let advert = BtEvent::Advert { address: device.address.clone(), data, rssi: device.rssi };
            self.emit(advert);
        }
        relevant
    }

    fn battery_seen(&mut self, path: &str, props: &Props) -> bool {
        let Some(device) = self.devices.get_mut(path) else { return false };
        let foreign = prop::<String>(props, "Source").as_deref() != Some(SOURCE);
        std::mem::replace(&mut device.foreign_battery, foreign) != foreign
    }

    // ─── from the picture to the outside ───

    /// Paired AirPods by address. One paired on two adapters counts where it is connected.
    fn airpods(&self) -> BTreeMap<Addr, (&str, &Device)> {
        let mut found: BTreeMap<Addr, (&str, &Device)> = BTreeMap::new();
        for (path, device) in self.devices.iter().filter(|(_, d)| d.airpods && d.paired) {
            let entry = found.entry(device.address.to_ascii_uppercase()).or_insert((path, device));
            if (device.connected, path.as_str()) > (entry.1.connected, entry.0) {
                *entry = (path, device);
            }
        }
        found
    }

    async fn refresh(&mut self) {
        self.set_status(bluez::status(self.adapters.values()));
        self.refresh_devices().await;
    }

    async fn refresh_devices(&mut self) {
        let mut now: BTreeMap<Addr, BtDevice> = BTreeMap::new();
        let mut peers: BTreeMap<Addr, Peer> = BTreeMap::new();
        let mut levels: BTreeMap<Addr, Level> = BTreeMap::new();
        for (addr, (path, device)) in self.airpods() {
            if device.connected {
                let adapter = self.adapters.get(&device.adapter).map(|a| a.address.clone());
                peers.insert(
                    addr.clone(),
                    Peer { path: path.into(), adapter: adapter.unwrap_or_default(), addr: addr.clone() },
                );
                if let Some(&percentage) = self.battery.get(&addr).filter(|_| !device.foreign_battery) {
                    levels.insert(addr.clone(), Level { device: path.into(), percentage });
                }
            }
            let below = |p: &str| p.strip_prefix(path).is_some_and(|rest| rest.starts_with('/'));
            let stream = self.streams.iter().find(|(p, _)| device.connected && below(p));
            let device = BtDevice {
                stream: stream.map(|(_, s)| *s).unwrap_or_default(),
                addr: addr.clone(),
                name: device.name.clone(),
                connected: device.connected,
                blocked: device.blocked,
                product_id: device.product_id,
            };
            now.insert(addr, device);
        }

        // One that was away is told again even if nothing about it is new.
        let back: HashSet<Addr> = self.missing.keys().filter(|a| now.contains_key(*a)).cloned().collect();
        self.missing.retain(|addr, _| !back.contains(addr));
        let mut changed: Vec<BtDevice> = Vec::new();
        for (addr, old) in &self.told {
            if !now.contains_key(addr) {
                self.missing
                    .entry(addr.clone())
                    .or_insert_with(|| Instant::now() + self.config.timing.removal_grace);
                if old.connected {
                    changed.push(BtDevice { connected: false, stream: Stream::default(), ..old.clone() });
                }
            }
        }
        changed.extend(now.into_values().filter(|d| back.contains(&d.addr) || self.told.get(&d.addr) != Some(d)));
        for device in changed {
            self.told.insert(device.addr.clone(), device.clone());
            self.emit(BtEvent::Device(device));
        }

        self.refresh_sessions(peers);
        self.refresh_scan();
        if let Some(online) = &mut self.online {
            let managers: HashSet<String> =
                self.adapters.iter().filter(|(_, a)| a.battery_manager).map(|(p, _)| p.clone()).collect();
            online.provider.sync(&online.conn, online.bluez.as_ref(), levels, managers).await;
        }
    }

    fn report_removed(&mut self) {
        let now = Instant::now();
        let gone: Vec<Addr> =
            self.missing.iter().filter(|(_, at)| **at <= now).map(|(addr, _)| addr.clone()).collect();
        for addr in gone {
            self.missing.remove(&addr);
            self.told.remove(&addr);
            self.battery.remove(&addr);
            self.emit(BtEvent::Removed(addr));
        }
    }

    fn refresh_sessions(&mut self, peers: BTreeMap<Addr, Peer>) {
        let stale: Vec<Addr> = self
            .sessions
            .iter()
            .filter(|(addr, session)| peers.get(*addr).is_none_or(|p| p.path != session.path))
            .map(|(addr, _)| addr.clone())
            .collect();
        for addr in stale {
            if let Some(session) = self.sessions.remove(&addr) {
                self.ending.insert(addr, session.stop());
            }
        }
        self.ending.retain(|_, task| !task.is_finished());
        for (addr, peer) in peers {
            if !self.sessions.contains_key(&addr) {
                let previous = self.ending.remove(&addr);
                let session = Session::start(
                    peer,
                    self.config.transport.clone(),
                    self.config.timing.clone(),
                    self.events.clone(),
                    previous,
                );
                self.sessions.insert(addr, session);
            }
        }
    }

    fn refresh_scan(&mut self) {
        let Some(online) = &mut self.online else { return };
        let Some(bluez) = &online.bluez else { return };
        let adapter = self.adapters.iter().find(|(_, a)| a.powered && self.want_scan);
        let target = scan::Target {
            discovering: adapter.is_some_and(|(_, a)| a.discovering),
            adapter: adapter.map(|(path, _)| path.clone()),
        };
        match &online.scanner {
            Some((tx, _)) => {
                tx.send_if_modified(|t| std::mem::replace(t, target.clone()) != target);
            }
            None if target.adapter.is_some() => {
                let (tx, rx) = watch::channel(target);
                let task = tokio::spawn(scan::run(bluez.clone(), self.config.timing.retry, rx));
                online.scanner = Some((tx, task));
            }
            None => {}
        }
    }

    // ─── commands ───

    async fn command(&mut self, command: BtCommand) {
        match command {
            BtCommand::Connect(addr) => {
                let error = if self.status != BluetoothStatus::Ready {
                    let off = self.status == BluetoothStatus::PoweredOff;
                    Some(if off { BLUETOOTH_OFF } else { NO_BLUETOOTH })
                } else {
                    (!self.enqueue(&addr, Op::Connect)).then_some(NOT_PAIRED)
                };
                if let Some(error) = error {
                    self.emit(BtEvent::ConnectFailed(addr, error.into()));
                }
            }
            BtCommand::Disconnect(addr) => self.enqueue_or_warn(&addr, Op::Disconnect),
            BtCommand::SetBlocked(addr, blocked) => self.enqueue_or_warn(&addr, Op::SetBlocked(blocked)),
            BtCommand::Send(addr, command) => {
                if !self.sessions.get(&addr).is_some_and(|s| s.send(command)) {
                    log::warn!("no AAP session with {addr}, command dropped");
                }
            }
            BtCommand::SetScanning(on) => {
                self.want_scan = on;
                self.refresh_scan();
            }
            BtCommand::PublishBattery(addr, level) => {
                match level {
                    Some(level) => self.battery.insert(addr, level.min(100)),
                    None => self.battery.remove(&addr),
                };
                self.refresh_devices().await;
            }
            BtCommand::PowerOn => {
                if self.status == BluetoothStatus::Ready {
                    return;
                }
                let bluez = self.online.as_ref().and_then(|o| o.bluez.clone());
                let adapters = self.adapters.keys().cloned().collect();
                let (rfkill, events) = (self.config.rfkill.clone(), self.events.clone());
                tokio::spawn(async move {
                    if !ops::power_on(bluez, adapters, rfkill).await {
                        let _ = events.send(BtEvent::PowerOnFailed);
                    }
                });
            }
        }
    }

    fn enqueue_or_warn(&mut self, addr: &str, op: Op) {
        if !self.enqueue(addr, op) {
            log::warn!("{op:?}: {addr} is not a paired device right now");
        }
    }

    fn enqueue(&mut self, addr: &str, op: Op) -> bool {
        let Some(path) = self.airpods().get(addr).map(|(path, _)| path.to_string()) else { return false };
        let Some(online) = &mut self.online else { return false };
        let Some(bluez) = &online.bluez else { return false };
        let (queue, _) = online.queues.entry(addr.to_owned()).or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let limit = self.config.timing.connect;
            let task = ops::device_queue(bluez.clone(), addr.to_owned(), limit, rx, online.settled.clone(), self.events.clone());
            (tx, tokio::spawn(task))
        });
        queue.send((op, path)).is_ok()
    }

    fn settled(&self, addr: &str, connected: bool) {
        // Otherwise the signal saying so is still on its way.
        if let Some(device) = self.told.get(addr).filter(|d| d.connected == connected) {
            self.emit(BtEvent::Device(device.clone()));
        }
    }

    /// Carry out what was already asked for, most of all unblocking devices.
    async fn shutdown(&mut self) {
        let mut tasks: Vec<JoinHandle<()>> = self.sessions.drain().map(|(_, s)| s.stop()).collect();
        tasks.extend(self.ending.drain().map(|(_, task)| task));
        if let Some(online) = &mut self.online {
            tasks.extend(online.queues.drain().map(|(_, (_, task))| task));
            tasks.extend(online.scanner.take().map(|(_, task)| task));
        }
        if timeout(SHUTDOWN_LIMIT, join_all(tasks)).await.is_err() {
            log::warn!("Bluetooth did not finish in time");
        }
        self.online = None;
    }
}
