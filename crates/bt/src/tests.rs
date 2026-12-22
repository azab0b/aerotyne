//! The whole backend against a private dbus-daemon, a mock bluetoothd and socketpair "AirPods".
use crate::{
    Config, Timing,
    bluez::{NOT_PAIRED, NOT_REACHABLE},
    spawn_with,
    transport::{SeqPacket, Transport},
};
use futures_util::{StreamExt, future::BoxFuture};
use model::*;
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader},
    os::fd::{FromRawFd, OwnedFd},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};
use zbus::{
    Connection, MessageStream, ObjectPath, OwnedObjectPath, OwnedVariant, Variant,
    fdo::ObjectManager,
    interface,
    message::{Header, Type},
    object_server::SignalEmitter,
};

const HCI: &str = "/org/bluez/hci0";
const PRO: &str = "AA:BB:CC:00:00:01";
const MAX: &str = "AA:BB:CC:00:00:02";
const AAP: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
const HANDSHAKE_ACK: &[u8] = &[1, 0, 4, 0, 0, 0, 0, 0];
const FEATURES_ACK: &[u8] = &[4, 0, 4, 0, 0x2b, 0, 0, 0];
const WEAR: &[u8] = &[4, 0, 4, 0, 6, 0, 0, 2];

// ─────────────── private bus ───────────────

struct Bus {
    daemon: Child,
    dir: PathBuf,
    address: String,
}

impl Bus {
    fn start() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir()
            .join(format!("aerotyne-bt-{}-{}", std::process::id(), COUNT.fetch_add(1, SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("bus.conf");
        // No service directories, so nothing real can be activated.
        let xml = format!(
            r#"<busconfig><type>session</type><listen>unix:path={}/bus</listen><auth>EXTERNAL</auth>
            <policy context="default"><allow send_destination="*" eavesdrop="true"/><allow own="*"/>
            <allow eavesdrop="true"/></policy></busconfig>"#,
            dir.display()
        );
        std::fs::write(&config, xml).unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("these tests need dbus-daemon");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut address).unwrap();
        Self { daemon, dir, address: address.trim().into() }
    }

    async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str()).build().await.unwrap()
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ─────────────── mock bluetoothd ───────────────

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum BluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    InProgress(String),
}

type Log = Arc<Mutex<Vec<String>>>;

struct Adapter {
    powered: bool,
    discovering: bool,
    log: Log,
}

#[interface(name = "org.bluez.Adapter1")]
impl Adapter {
    #[zbus(property)]
    fn address(&self) -> &str {
        "AA:BB:CC:FF:FF:FF"
    }
    #[zbus(property)]
    fn powered(&self) -> bool {
        self.powered
    }
    #[zbus(property)]
    fn set_powered(&mut self, on: bool) {
        self.powered = on;
    }
    #[zbus(property)]
    fn discovering(&self) -> bool {
        self.discovering
    }
    fn set_discovery_filter(&self, filter: HashMap<String, OwnedVariant>) {
        let transport = String::try_from(filter["Transport"].try_clone().unwrap()).unwrap();
        let duplicates = bool::try_from(filter["DuplicateData"].try_clone().unwrap()).unwrap();
        self.log.lock().unwrap().push(format!("filter {transport} {duplicates}"));
    }
    async fn start_discovery(&mut self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> Result<(), BluezError> {
        self.log.lock().unwrap().push("start".into());
        if self.discovering {
            return Err(BluezError::InProgress("Operation already in progress".into()));
        }
        self.discovering = true;
        self.discovering_changed(&emitter).await?;
        Ok(())
    }
    async fn stop_discovery(&mut self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> Result<(), BluezError> {
        self.log.lock().unwrap().push("stop".into());
        self.discovering = false;
        self.discovering_changed(&emitter).await?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum OnConnect {
    Work,
    PageTimeout,
    Hang,
}

struct Device {
    address: &'static str,
    airpods: bool,
    connected: AtomicBool,
    blocked: AtomicBool,
    on_connect: OnConnect,
    apple_data: Mutex<Vec<u8>>,
    log: Log,
}

#[interface(name = "org.bluez.Device1")]
impl Device {
    #[zbus(property)]
    fn address(&self) -> &str {
        self.address
    }
    #[zbus(property)]
    fn alias(&self) -> String {
        format!("Pods {}", &self.address[15..])
    }
    #[zbus(property)]
    fn adapter(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(HCI).unwrap()
    }
    #[zbus(property)]
    fn paired(&self) -> bool {
        self.airpods
    }
    #[zbus(property)]
    fn modalias(&self) -> &str {
        "bluetooth:v004Cp2027d242F"
    }
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        if self.airpods { vec!["0000110b-0000-1000-8000-00805f9b34fb".into(), AAP.into()] } else { vec![] }
    }
    #[zbus(property)]
    fn connected(&self) -> bool {
        self.connected.load(SeqCst)
    }
    #[zbus(property)]
    fn blocked(&self) -> bool {
        self.blocked.load(SeqCst)
    }
    #[zbus(property)]
    fn set_blocked(&self, blocked: bool) {
        self.log.lock().unwrap().push(format!("blocked {blocked}"));
        self.blocked.store(blocked, SeqCst);
    }
    #[zbus(property, name = "RSSI")]
    fn rssi(&self) -> i16 {
        -40
    }
    #[zbus(property)]
    fn manufacturer_data(&self) -> HashMap<u16, Variant<'static>> {
        HashMap::from([(0x004C, Variant::from(self.apple_data.lock().unwrap().clone()))])
    }
    async fn connect(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> Result<(), BluezError> {
        self.log.lock().unwrap().push("connect".into());
        match self.on_connect {
            OnConnect::Work => {
                self.connected.store(true, SeqCst);
                self.connected_changed(&emitter).await?;
                Ok(())
            }
            OnConnect::PageTimeout => Err(BluezError::Failed("br-connection-page-timeout".into())),
            OnConnect::Hang => std::future::pending().await,
        }
    }
    async fn disconnect(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> Result<(), BluezError> {
        self.log.lock().unwrap().push("disconnect".into());
        self.connected.store(false, SeqCst);
        self.connected_changed(&emitter).await?;
        Ok(())
    }
}

struct Battery1(&'static str);
#[interface(name = "org.bluez.Battery1")]
impl Battery1 {
    #[zbus(property)]
    fn percentage(&self) -> u8 {
        50
    }
    #[zbus(property)]
    fn source(&self) -> &str {
        self.0
    }
}

struct Transport1 {
    state: &'static str,
    delay: u16,
}
#[interface(name = "org.bluez.MediaTransport1")]
impl Transport1 {
    #[zbus(property)]
    fn state(&self) -> &str {
        self.state
    }
    #[zbus(property)]
    fn delay(&self) -> u16 {
        self.delay
    }
}

struct BatteryManager(mpsc::UnboundedSender<(String, String)>);
#[interface(name = "org.bluez.BatteryProviderManager1")]
impl BatteryManager {
    fn register_battery_provider(&self, provider: ObjectPath<'_>, #[zbus(header)] header: Header<'_>) {
        let _ = self.0.send((header.sender().unwrap().to_string(), provider.to_string()));
    }
}

struct Bluetoothd {
    conn: Connection,
    log: Log,
    providers: mpsc::UnboundedReceiver<(String, String)>,
}

fn device_path(address: &str) -> String {
    format!("{HCI}/dev_{}", address.replace(':', "_"))
}

impl Bluetoothd {
    async fn start(bus: &Bus, powered: bool, devices: &[(&'static str, OnConnect)]) -> Self {
        let conn = bus.connect().await;
        let log = Log::default();
        let (tx, providers) = mpsc::unbounded_channel();
        let server = conn.object_server();
        server.at("/", ObjectManager).await.unwrap();
        server.at(HCI, Adapter { powered, discovering: false, log: log.clone() }).await.unwrap();
        server.at(HCI, BatteryManager(tx)).await.unwrap();
        let this = Self { conn: conn.clone(), log, providers };
        for (address, on_connect) in devices {
            this.add(address, true, *on_connect).await;
        }
        conn.request_name("org.bluez").await.unwrap();
        this
    }

    async fn add(&self, address: &'static str, airpods: bool, on_connect: OnConnect) {
        let device = Device {
            address,
            airpods,
            connected: false.into(),
            blocked: false.into(),
            on_connect,
            apple_data: Mutex::new(vec![7, 1]),
            log: self.log.clone(),
        };
        self.conn.object_server().at(device_path(address), device).await.unwrap();
    }

    async fn set_connected(&self, address: &str, connected: bool) {
        let device = self.conn.object_server().interface::<_, Device>(device_path(address)).await.unwrap();
        let guard = device.get().await;
        guard.connected.store(connected, SeqCst);
        guard.connected_changed(device.signal_emitter()).await.unwrap();
    }

    async fn advertise(&self, address: &str, data: &[u8]) {
        let device = self.conn.object_server().interface::<_, Device>(device_path(address)).await.unwrap();
        let guard = device.get().await;
        *guard.apple_data.lock().unwrap() = data.to_vec();
        guard.manufacturer_data_changed(device.signal_emitter()).await.unwrap();
    }

    async fn set_adapter(&self, change: impl FnOnce(&mut Adapter)) {
        let adapter = self.conn.object_server().interface::<_, Adapter>(HCI).await.unwrap();
        let mut guard = adapter.get_mut().await;
        change(&mut guard);
        guard.powered_changed(adapter.signal_emitter()).await.unwrap();
        guard.discovering_changed(adapter.signal_emitter()).await.unwrap();
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    async fn wait_log(&self, wanted: &[&str]) {
        let done = async {
            while self.log() != wanted {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        if timeout(Duration::from_secs(5), done).await.is_err() {
            panic!("wanted {wanted:?}, got {:?}", self.log());
        }
    }

    async fn stop(self) {
        self.conn.close().await.unwrap();
    }
}

// ─────────────── fake AirPods and the backend under test ───────────────

struct FakeTransport(mpsc::UnboundedSender<SeqPacket>);

impl Transport for FakeTransport {
    fn connect<'a>(&'a self, adapter: &'a str, _: &'a str) -> BoxFuture<'a, io::Result<SeqPacket>> {
        Box::pin(async move {
            assert_eq!(adapter, "AA:BB:CC:FF:FF:FF");
            let mut fds = [0; 2];
            // SAFETY: socketpair fills in two descriptors that we then own.
            let (ours, theirs) = unsafe {
                assert_eq!(libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()), 0);
                (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
            };
            self.0.send(SeqPacket::new(theirs)?).map_err(io::Error::other)?;
            SeqPacket::new(ours)
        })
    }
}

struct Pods(SeqPacket);

impl Pods {
    async fn read(&self) -> Vec<u8> {
        let mut buf = [0; 2048];
        let n = timeout(Duration::from_secs(5), self.0.recv(&mut buf)).await.expect("packet").unwrap();
        buf[..n].to_vec()
    }
    async fn write(&self, packet: &[u8]) {
        self.0.send(packet).await.unwrap();
    }
    /// Plays the accessory's part and checks ours.
    async fn handshake(&self) {
        assert_eq!(self.read().await, proto::HANDSHAKE);
        self.write(HANDSHAKE_ACK).await;
        assert_eq!(self.read().await, proto::set_features());
        self.write(FEATURES_ACK).await;
        self.after_features().await;
    }
    async fn after_features(&self) {
        let mut encoder = proto::Encoder::default();
        assert_eq!(self.read().await, proto::request_notifications());
        assert_eq!(self.read().await, encoder.list_sensors());
        assert_eq!(self.read().await, encoder.encode(&AapCommand::RequestKeys)[0]);
    }
}

struct Backend {
    commands: mpsc::UnboundedSender<BtCommand>,
    events: mpsc::UnboundedReceiver<BtEvent>,
    channels: mpsc::UnboundedReceiver<SeqPacket>,
}

impl Backend {
    fn start(bus: &Bus) -> Self {
        let (tx, channels) = mpsc::unbounded_channel();
        let ms = Duration::from_millis;
        let timing = Timing {
            connect: ms(400),
            channel: ms(400),
            ack: ms(60),
            first_packet: ms(100),
            retry: ms(10),
            removal_grace: ms(200),
        };
        let config = Config {
            bus: Some(bus.address.clone()),
            transport: Arc::new(FakeTransport(tx)),
            rfkill: None,
            timing,
        };
        let (commands, events) = spawn_with(config);
        Self { commands, events, channels }
    }

    fn send(&self, command: BtCommand) {
        self.commands.send(command).unwrap();
    }

    async fn next(&mut self) -> BtEvent {
        timeout(Duration::from_secs(5), self.events.recv()).await.expect("event in time").expect("open")
    }

    async fn expect(&mut self, wanted: BtEvent) {
        assert_eq!(self.next().await, wanted);
    }

    async fn quiet(&mut self, ms: u64) {
        if let Ok(event) = timeout(Duration::from_millis(ms), self.events.recv()).await {
            panic!("unexpected {event:?}");
        }
    }

    /// For events whose order or repetition depends on timing: each one of `wanted` comes, except
    /// that a repeated device record may be missing, and nothing else does.
    async fn settle(&mut self, wanted: &[BtEvent]) {
        let mut seen = Vec::new();
        while let Ok(event) = timeout(Duration::from_millis(150), self.events.recv()).await {
            seen.push(event.expect("open"));
        }
        for event in &seen {
            assert!(wanted.contains(event), "unexpected {event:?}");
        }
        for event in wanted.iter().filter(|e| !matches!(e, BtEvent::Device(_))) {
            assert_eq!(seen.iter().filter(|s| *s == event).count(), 1, "{event:?}");
        }
    }

    async fn pods(&mut self) -> Pods {
        Pods(timeout(Duration::from_secs(5), self.channels.recv()).await.expect("channel in time").unwrap())
    }
}

fn device(addr: &str, connected: bool) -> BtEvent {
    streaming(addr, connected, Stream::default())
}

fn streaming(addr: &str, connected: bool, stream: Stream) -> BtEvent {
    BtEvent::Device(BtDevice {
        stream,
        addr: addr.into(),
        name: format!("Pods {}", &addr[15..]),
        connected,
        blocked: false,
        product_id: Some(0x2027),
    })
}

fn up(addr: &str) -> BtEvent {
    BtEvent::SessionUp(addr.into())
}

fn wear() -> BtEvent {
    BtEvent::Aap(PRO.into(), AapEvent::Wear { primary: PodPlace::InEar, secondary: PodPlace::InCase })
}

/// Backend with a ready adapter and a connected PRO.
async fn connected(bus: &Bus) -> (Bluetoothd, Backend) {
    let bluez = Bluetoothd::start(bus, true, &[(PRO, OnConnect::Work)]).await;
    let mut backend = Backend::start(bus);
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    backend.expect(device(PRO, false)).await;
    bluez.set_connected(PRO, true).await;
    backend.expect(device(PRO, true)).await;
    (bluez, backend)
}

// ─────────────── tests ───────────────

#[tokio::test]
async fn connect_talk_disconnect() {
    let bus = Bus::start();
    let mut backend = Backend::start(&bus);
    backend.expect(BtEvent::Status(BluetoothStatus::Unavailable)).await;
    let bluez = Bluetoothd::start(&bus, true, &[(PRO, OnConnect::Work)]).await;
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    backend.expect(device(PRO, false)).await;

    backend.send(BtCommand::Connect(PRO.into()));
    backend.expect(device(PRO, true)).await;
    let pods = backend.pods().await;
    bluez.wait_log(&["blocked false", "connect"]).await;
    // Something decoded before the session is up is reported after it.
    pods.write(WEAR).await;
    pods.handshake().await;
    let mut event = backend.next().await;
    if event == device(PRO, true) {
        // Repeated once the call returns.
        event = backend.next().await;
    }
    assert_eq!(event, up(PRO));
    backend.expect(wear()).await;

    let mut encoder = proto::Encoder { seq: 1, ..Default::default() };
    for level in 0..50 {
        backend.send(BtCommand::Send(PRO.into(), AapCommand::SetControl(Control::ToneVolume, level)));
    }
    for level in 0..50 {
        let packets = encoder.encode(&AapCommand::SetControl(Control::ToneVolume, level));
        assert_eq!(pods.read().await, packets[0]);
    }

    backend.send(BtCommand::Disconnect(PRO.into()));
    backend.expect(device(PRO, false)).await;
    backend.settle(&[BtEvent::SessionDown(PRO.into()), device(PRO, false)]).await;
}

#[tokio::test]
async fn session_without_acks_learns_firmware_and_reopens() {
    let bus = Bus::start();
    let (_bluez, mut backend) = connected(&bus).await;
    let pods = backend.pods().await;
    assert_eq!(pods.read().await, proto::HANDSHAKE);
    assert_eq!(pods.read().await, proto::set_features());
    pods.after_features().await;
    let mut info = vec![4, 0, 4, 0, 0x1d, 0, 2, 0, 0, 4, 0];
    info.extend(b"Pods\0A3064\0Apple Inc.\0SERIAL\090.3431000002000000.2713\0");
    pods.write(&info).await;
    backend.expect(up(PRO)).await;
    assert!(matches!(backend.next().await, BtEvent::Aap(_, AapEvent::Info { .. })));

    backend.send(BtCommand::Send(PRO.into(), AapCommand::HeartRate(true)));
    let mut encoder = proto::Encoder { seq: 1, firmware: "90.3431".into() };
    for packet in encoder.encode(&AapCommand::HeartRate(true)) {
        assert_eq!(pods.read().await, packet);
    }

    drop(pods);
    backend.expect(BtEvent::SessionDown(PRO.into())).await;
    // Not carried over to the next session.
    backend.send(BtCommand::Send(PRO.into(), AapCommand::HeartRate(true)));
    let pods = backend.pods().await;
    pods.handshake().await;
    backend.expect(up(PRO)).await;
    pods.write(WEAR).await;
    backend.expect(wear()).await;
}

#[tokio::test]
async fn streams_are_told_with_their_device() {
    let bus = Bus::start();
    let (bluez, mut backend) = connected(&bus).await;
    let _pods = backend.pods().await;
    let path = format!("{}/fd3", device_path(PRO));
    let server = bluez.conn.object_server();
    server.at(path.as_str(), Transport1 { state: "idle", delay: 0 }).await.unwrap();
    // Nothing to tell yet.
    let transport = server.interface::<_, Transport1>(path.as_str()).await.unwrap();
    transport.get_mut().await.state = "active";
    transport.get().await.state_changed(transport.signal_emitter()).await.unwrap();
    backend.expect(streaming(PRO, true, Stream { playing: true, delay_ms: None })).await;
    transport.get_mut().await.delay = 1346;
    transport.get().await.delay_changed(transport.signal_emitter()).await.unwrap();
    backend.expect(streaming(PRO, true, Stream { playing: true, delay_ms: Some(135) })).await;
    server.remove::<Transport1, _>(path.as_str()).await.unwrap();
    backend.expect(device(PRO, true)).await;
}

#[tokio::test]
async fn late_ack_repeats_the_features() {
    let bus = Bus::start();
    let (_bluez, mut backend) = connected(&bus).await;
    let pods = backend.pods().await;
    assert_eq!(pods.read().await, proto::HANDSHAKE);
    assert_eq!(pods.read().await, proto::set_features());
    pods.write(HANDSHAKE_ACK).await;
    assert_eq!(pods.read().await, proto::set_features());
    pods.write(FEATURES_ACK).await;
    pods.after_features().await;
    backend.expect(up(PRO)).await;
}

#[tokio::test]
async fn mute_device_is_retried_a_bounded_number_of_times() {
    let bus = Bus::start();
    let (_bluez, mut backend) = connected(&bus).await;
    let mut attempts = 0;
    while let Ok(Some(channel)) = timeout(Duration::from_millis(1500), backend.channels.recv()).await {
        attempts += 1;
        // Keep it open but silent until our side gives up.
        tokio::spawn(async move { while channel.recv(&mut [0; 2048]).await.is_ok() {} });
    }
    assert_eq!(attempts, 8);
    backend.expect(BtEvent::SessionFailed(PRO.into())).await;
    backend.quiet(50).await;
}

#[tokio::test]
async fn connect_failures() {
    let bus = Bus::start();
    let bluez = Bluetoothd::start(&bus, true, &[(PRO, OnConnect::PageTimeout), (MAX, OnConnect::Hang)]).await;
    let mut backend = Backend::start(&bus);
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    backend.expect(device(PRO, false)).await;
    backend.expect(device(MAX, false)).await;
    let failed = |addr: &str, text: &str| BtEvent::ConnectFailed(addr.into(), text.into());

    backend.send(BtCommand::Connect("AA:BB:CC:00:00:99".into()));
    backend.expect(failed("AA:BB:CC:00:00:99", NOT_PAIRED)).await;
    backend.send(BtCommand::Connect(PRO.into()));
    backend.expect(failed(PRO, NOT_REACHABLE)).await;

    // Times out, and takes the attempt back so it cannot succeed later.
    bluez.log.lock().unwrap().clear();
    backend.send(BtCommand::Connect(MAX.into()));
    backend.expect(failed(MAX, NOT_REACHABLE)).await;
    bluez.wait_log(&["blocked false", "connect", "disconnect"]).await;

    // The user changes their mind: no failure, and the final word is "not connected".
    bluez.log.lock().unwrap().clear();
    backend.send(BtCommand::Connect(MAX.into()));
    bluez.wait_log(&["blocked false", "connect"]).await;
    backend.send(BtCommand::Disconnect(MAX.into()));
    backend.expect(device(MAX, false)).await;
    backend.quiet(500).await;
}

#[tokio::test]
async fn power() {
    let bus = Bus::start();
    let _bluez = Bluetoothd::start(&bus, false, &[(PRO, OnConnect::Work)]).await;
    let mut backend = Backend::start(&bus);
    backend.expect(BtEvent::Status(BluetoothStatus::PoweredOff)).await;
    backend.expect(device(PRO, false)).await;
    backend.send(BtCommand::Connect(PRO.into()));
    backend.expect(BtEvent::ConnectFailed(PRO.into(), "Bluetooth is off".into())).await;
    backend.send(BtCommand::PowerOn);
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
}

#[tokio::test]
async fn scanning_survives_being_stopped() {
    let bus = Bus::start();
    let bluez = Bluetoothd::start(&bus, true, &[]).await;
    let mut backend = Backend::start(&bus);
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    let advert = |address: &str, data: &[u8]| BtEvent::Advert {
        address: address.into(),
        data: data.into(),
        rssi: Some(-40),
    };

    backend.send(BtCommand::SetScanning(true));
    backend.send(BtCommand::SetScanning(true));
    bluez.wait_log(&["filter le true", "start"]).await;
    bluez.add("4A:00:00:00:00:09", false, OnConnect::Work).await;
    backend.expect(advert("4A:00:00:00:00:09", &[7, 1])).await;
    bluez.advertise("4A:00:00:00:00:09", &[7, 2]).await;
    backend.expect(advert("4A:00:00:00:00:09", &[7, 2])).await;

    bluez.log.lock().unwrap().clear();
    bluez.set_adapter(|a| a.discovering = false).await;
    bluez.wait_log(&["filter le true", "start"]).await;

    bluez.log.lock().unwrap().clear();
    bluez.set_adapter(|a| (a.powered, a.discovering) = (false, false)).await;
    backend.expect(BtEvent::Status(BluetoothStatus::PoweredOff)).await;
    bluez.set_adapter(|a| a.powered = true).await;
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    timeout(Duration::from_secs(5), async {
        while bluez.log().last().is_none_or(|l| l != "start") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("scanning again after power returned");

    bluez.log.lock().unwrap().clear();
    backend.send(BtCommand::SetScanning(false));
    bluez.wait_log(&["stop"]).await;
    bluez.advertise("4A:00:00:00:00:09", &[7, 3]).await;
    backend.quiet(100).await;
}

/// (device, percentage) of everything the provider offers.
async fn offered(conn: &Connection, provider: &(String, String)) -> Vec<(String, u8)> {
    let reply = conn
        .call_method(
            Some(provider.0.as_str()),
            provider.1.as_str(),
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .await
        .unwrap();
    let objects = crate::bluez::parse_objects(&reply).unwrap();
    let batteries = objects.values().filter_map(|i| i.get("org.bluez.BatteryProvider1"));
    batteries
        .map(|p| {
            assert_eq!(crate::bluez::prop::<String>(p, "Source").as_deref(), Some("Aerotyne"));
            let device: OwnedObjectPath = crate::bluez::prop(p, "Device").unwrap();
            (device.to_string(), crate::bluez::prop(p, "Percentage").unwrap())
        })
        .collect()
}

#[tokio::test]
async fn battery_is_shared_unless_someone_else_does() {
    let bus = Bus::start();
    let (mut bluez, backend) = connected(&bus).await;
    let path = device_path(PRO);
    let conn = bus.connect().await;
    let mut signals = MessageStream::from(&bluez.conn);
    let rule = "type='signal',arg0='org.bluez.BatteryProvider1'";
    bluez
        .conn
        .call_method(Some("org.freedesktop.DBus"), "/", Some("org.freedesktop.DBus"), "AddMatch", &rule)
        .await
        .unwrap();

    backend.send(BtCommand::PublishBattery(PRO.into(), Some(80)));
    let provider = timeout(Duration::from_secs(5), bluez.providers.recv()).await.unwrap().unwrap();
    assert_eq!(offered(&conn, &provider).await, [(path.clone(), 80)]);

    backend.send(BtCommand::PublishBattery(PRO.into(), Some(79)));
    timeout(Duration::from_secs(5), async {
        loop {
            let msg = signals.next().await.unwrap().unwrap();
            if msg.message_type() == Type::Signal
                && msg.header().member().is_some_and(|m| m.as_str() == "PropertiesChanged")
                && msg.header().sender().is_some_and(|s| s.as_str() == provider.0)
            {
                return;
            }
        }
    })
    .await
    .expect("BlueZ hears about the new level");
    assert_eq!(offered(&conn, &provider).await, [(path.clone(), 79)]);

    let wait = async |count: usize| {
        timeout(Duration::from_secs(5), async {
            while offered(&conn, &provider).await.len() != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("battery offered or withdrawn");
    };
    let server = bluez.conn.object_server();
    // BlueZ showing our own battery is not a reason to withdraw it.
    server.at(path.as_str(), Battery1("Aerotyne")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    wait(1).await;
    server.remove::<Battery1, _>(path.as_str()).await.unwrap();
    server.at(path.as_str(), Battery1("HFP 1.7")).await.unwrap();
    wait(0).await;
    server.remove::<Battery1, _>(path.as_str()).await.unwrap();
    wait(1).await;
    backend.send(BtCommand::PublishBattery(PRO.into(), None));
    wait(0).await;
    assert!(bluez.providers.try_recv().is_err(), "registered once");
}

#[tokio::test]
async fn bluetoothd_restart() {
    let bus = Bus::start();
    let bluez = Bluetoothd::start(&bus, true, &[(PRO, OnConnect::Work), (MAX, OnConnect::Work)]).await;
    let mut backend = Backend::start(&bus);
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    backend.expect(device(PRO, false)).await;
    backend.expect(device(MAX, false)).await;
    bluez.set_connected(PRO, true).await;
    backend.expect(device(PRO, true)).await;
    let pods = backend.pods().await;
    pods.handshake().await;
    backend.expect(up(PRO)).await;

    bluez.stop().await;
    // In this order, or the engine takes the drop for the device's own doing.
    backend.expect(BtEvent::Status(BluetoothStatus::Unavailable)).await;
    backend.expect(device(PRO, false)).await;
    backend.settle(&[BtEvent::SessionDown(PRO.into())]).await;
    backend.quiet(400).await;

    // MAX was removed meanwhile. PRO is unchanged, but the engine has to hear that it is still there.
    let _bluez = Bluetoothd::start(&bus, true, &[(PRO, OnConnect::Work)]).await;
    backend.expect(BtEvent::Status(BluetoothStatus::Ready)).await;
    backend.expect(device(PRO, false)).await;
    backend.expect(BtEvent::Removed(MAX.into())).await;
    backend.quiet(100).await;
}

#[tokio::test]
async fn shutdown_still_unblocks() {
    let bus = Bus::start();
    let (bluez, mut backend) = connected(&bus).await;
    let pods = backend.pods().await;
    pods.handshake().await;
    backend.expect(up(PRO)).await;
    for blocked in [true, false, true, false] {
        backend.send(BtCommand::SetBlocked(PRO.into(), blocked));
    }
    let Backend { commands, mut events, .. } = backend;
    drop(commands);
    timeout(Duration::from_secs(2), async { while events.recv().await.is_some() {} }).await.expect("closes");
    assert_eq!(bluez.log(), ["blocked true", "blocked false", "blocked true", "blocked false"]);
}

#[tokio::test]
async fn sleep_and_stray_signals() {
    let bus = Bus::start();
    let (_bluez, mut backend) = connected(&bus).await;
    let logind = bus.connect().await;
    // Anyone can send signals; only bluetoothd's count.
    let fake: (&str, HashMap<&str, Variant<'_>>, Vec<&str>) =
        ("org.bluez.Device1", HashMap::from([("Connected", Variant::from(false))]), vec![]);
    let path = device_path(PRO);
    let props = "org.freedesktop.DBus.Properties";
    let dbus = "org.freedesktop.DBus";
    let names = logind.call_method(Some(dbus), "/", Some(dbus), "ListNames", &()).await.unwrap();
    let names: Vec<String> = names.body().deserialize().unwrap();
    // Straight to every connection, the backend's included, past its match rules.
    for name in names.iter().filter(|n| n.starts_with(':')) {
        logind.emit_signal(Some(name.as_str()), path.as_str(), props, "PropertiesChanged", &fake).await.unwrap();
    }
    logind.request_name("org.freedesktop.login1").await.unwrap();
    for sleeping in [true, false] {
        logind
            .emit_signal(
                None::<&str>,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                &sleeping,
            )
            .await
            .unwrap();
    }
    backend.expect(BtEvent::Sleep(true)).await;
    backend.expect(BtEvent::Sleep(false)).await;
}

#[tokio::test]
async fn last_commands_reach_the_device() {
    let bus = Bus::start();
    let (_bluez, mut backend) = connected(&bus).await;
    let pods = backend.pods().await;
    pods.write(WEAR).await;
    pods.handshake().await;
    backend.expect(up(PRO)).await;
    backend.expect(wear()).await;
    let mut encoder = proto::Encoder { seq: 1, ..Default::default() };
    backend.send(BtCommand::Send(PRO.into(), AapCommand::HeartRate(false)));
    let Backend { commands, mut events, .. } = backend;
    drop(commands);
    for packet in encoder.encode(&AapCommand::HeartRate(false)) {
        assert_eq!(pods.read().await, packet);
    }
    while events.recv().await.is_some() {}
}
