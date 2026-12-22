//! Against real D-Bus, on a dbus-daemon of our own.
use super::*;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::unbounded_channel;
use zbus::interface;

struct Bus {
    address: String,
    daemon: tokio::process::Child,
}

async fn bus() -> Bus {
    let mut daemon = tokio::process::Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap()).read_line(&mut address).await.unwrap();
    let address = address.trim().to_owned();
    assert_ne!(Some(&address), std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_ref());
    Bus { address, daemon }
}

struct Fake {
    status: &'static str,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

// Without `spawn = false` zbus may run two calls in the wrong order.
#[interface(name = "org.mpris.MediaPlayer2.Player", spawn = false)]
impl Fake {
    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.status.into()
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    async fn pause(&mut self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
        self.calls.lock().unwrap().push("pause");
        self.status = "Paused";
        let _ = self.playback_status_changed(&emitter).await;
    }
    async fn play(&mut self, #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>) {
        self.calls.lock().unwrap().push("play");
        self.status = "Playing";
        let _ = self.playback_status_changed(&emitter).await;
    }
}

struct Player {
    bus: Connection,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl Player {
    async fn new(address: &str, name: &str, status: &'static str) -> Self {
        let calls = Arc::default();
        let bus = zbus::connection::Builder::address(address)
            .serve_at(PATH, Fake { status, calls: Arc::clone(&calls) })
            .name(format!("{PREFIX}.{name}"))
            .build()
            .await
            .unwrap();
        Self { bus, calls }
    }

    async fn set(&self, status: &'static str) {
        let fake = self.bus.object_server().interface::<_, Fake>(PATH).await.unwrap();
        let mut player = fake.get_mut().await;
        player.status = status;
        player.playback_status_changed(fake.signal_emitter()).await.unwrap();
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

async fn quiet(events: &mut UnboundedReceiver<AudioEvent>) {
    let event = tokio::time::timeout(Duration::from_millis(600), events.recv()).await;
    assert!(event.is_err(), "unexpected {event:?}");
}

async fn next(events: &mut UnboundedReceiver<AudioEvent>) -> AudioEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv()).await.expect("no event").unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_pauses_and_resumes_players() {
    let bus = bus().await;
    let old = Player::new(&bus.address, "old", "Playing").await;
    let idle = Player::new(&bus.address, "idle", "Paused").await;
    let proxy = Player::new(&bus.address, "playerctld", "Playing").await;
    let (commands, command_rx) = unbounded_channel();
    let (event_tx, mut events) = unbounded_channel();
    let task = tokio::spawn(run(Some(bus.address.clone()), command_rx, event_tx));
    quiet(&mut events).await;

    commands.send(AudioCommand::PausePlayers).unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStopped);
    commands.send(AudioCommand::ResumePlayers).unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStarted);
    commands.send(AudioCommand::ResumePlayers).unwrap();

    // Back to back: Play must arrive after Pause.
    commands.send(AudioCommand::PausePlayers).unwrap();
    commands.send(AudioCommand::ResumePlayers).unwrap();
    quiet(&mut events).await;
    assert_eq!(old.calls(), ["pause", "play", "pause", "play"]);
    assert!(idle.calls().is_empty() && proxy.calls().is_empty());

    // Flapping.
    old.set("Paused").await;
    old.set("Playing").await;
    quiet(&mut events).await;

    // Forgotten players stay paused.
    commands.send(AudioCommand::PausePlayers).unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStopped);
    commands.send(AudioCommand::ForgetPaused).unwrap();
    commands.send(AudioCommand::ResumePlayers).unwrap();
    quiet(&mut events).await;

    // A player that comes, plays and quits.
    let new = Player::new(&bus.address, "new", "Playing").await;
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStarted);
    new.bus.close().await.unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStopped);

    drop(commands);
    tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn survives_silent_and_broken_players_and_a_lost_bus() {
    let mut bus = bus().await;
    // Owns a name without a player behind it, like an idle browser.
    let empty = zbus::connection::Builder::address(bus.address.as_str())
        .name(format!("{PREFIX}.empty")).build().await.unwrap();
    let hung = hung_player(&bus, &empty).await;
    let real = Player::new(&bus.address, "real", "Playing").await;
    let (commands, command_rx) = unbounded_channel();
    let (event_tx, mut events) = unbounded_channel();
    tokio::spawn(run(Some(bus.address.clone()), command_rx, event_tx));
    quiet(&mut events).await;

    // Garbage in a signal.
    empty.emit_signal(None::<&str>, PATH, PROPERTIES, "PropertiesChanged", &(PLAYER, 5u32)).await.unwrap();
    commands.send(AudioCommand::PausePlayers).unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStopped);
    assert_eq!(real.calls(), ["pause"]);

    real.set("Playing").await;
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStarted);
    bus.daemon.kill().await.unwrap();
    assert_eq!(next(&mut events).await, AudioEvent::PlaybackStopped);
    drop(hung);
}

struct Stopped(Child);
impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A process that owns a player name and never answers.
async fn hung_player(bus: &Bus, probe: &Connection) -> Stopped {
    let name = format!("{PREFIX}.hung");
    let child = Command::new("dbus-test-tool")
        .args(["black-hole", "--session", &format!("--name={name}")])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .spawn()
        .unwrap();
    let child = Stopped(child);
    for _ in 0..100 {
        if probe.call_method(Some(BUS), "/", Some(BUS), "GetNameOwner", &(&name,)).await.is_ok() {
            return child;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("dbus-test-tool did not start");
}
