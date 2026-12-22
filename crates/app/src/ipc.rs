//! JSON lines over the instance socket. One `Request` per line in, one or more `Reply` out:
//!
//! ```text
//! > {"Command":{"SetListeningMode":["AA:BB:CC:DD:EE:FF","Adaptive"]}}
//! < "Ok"
//! > "Subscribe"
//! < {"State":{...}}      now, and again after every change
//! < {"Notice":{...}}     as they happen
//! ```
use crate::resident::Shutdown;
use anyhow::{Result, bail};
use model::{Addr, AppState, Command, DeviceState, HeartRateStatus, Link, Notice};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use ui::UiRequest;

pub const MAX_REQUEST: usize = 64 * 1024;
/// State carries every device with its heart rate history.
pub const MAX_REPLY: usize = 4 * 1024 * 1024;
const MAX_CLIENTS: usize = 64;
/// Clients that neither ask nor subscribe are let go.
const IDLE: Duration = Duration::from_secs(30);
/// Clients that do not read are let go too.
const STUCK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Ping,
    Show { token: Option<String> },
    Toggle { token: Option<String> },
    Popup,
    State,
    Subscribe,
    Command(Command),
    /// Heart rate on for as long as this connection lasts, unless it was on already.
    WatchHeartRate(Addr),
    Quit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    /// Accepted. How a command turned out shows in the state (`link`, `error`, ...).
    Ok,
    Error(String),
    Pong { pid: u32, version: String },
    State(Box<AppState>),
    Notice(Notice),
}

/// What requests are allowed to touch.
#[derive(Clone)]
pub struct Front {
    pub engine: engine::Handle,
    /// None when running without a window.
    pub ui: Option<mpsc::UnboundedSender<UiRequest>>,
    pub popup: mpsc::UnboundedSender<Notice>,
    pub shutdown: Shutdown,
    pub watchers: Watchers,
}

/// How many connections share a heart rate sensor that was switched on for them.
pub type Watchers = Arc<Mutex<HashMap<Addr, usize>>>;

/// Switches the sensor off when the last watcher is gone, however it went.
struct Watch {
    addr: Addr,
    front: Front,
}

impl Watch {
    /// None when someone else has switched it on: then it is not ours to switch off.
    fn start(addr: Addr, front: &Front) -> Option<Self> {
        let status = front.engine.state.borrow().devices.iter().find(|d| d.addr == addr)?.heart_rate.status;
        let mut watchers = front.watchers.lock().unwrap_or_else(PoisonError::into_inner);
        let off = matches!(status, HeartRateStatus::Off | HeartRateStatus::Failed);
        if !off && !watchers.contains_key(&addr) {
            return None;
        }
        if off {
            let set = |on| drop(front.engine.commands.send(Command::SetHeartRate(addr.clone(), on)));
            if status == HeartRateStatus::Failed {
                set(false); // off and on again is how a retry is asked for
            }
            set(true);
        }
        *watchers.entry(addr.clone()).or_default() += 1;
        Some(Self { addr, front: front.clone() })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut watchers = self.front.watchers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(count) = watchers.get_mut(&self.addr) else { return };
        *count -= 1;
        if *count == 0 {
            watchers.remove(&self.addr);
            let _ = self.front.engine.commands.send(Command::SetHeartRate(self.addr.clone(), false));
        }
    }
}

pub async fn serve(listener: UnixListener, front: Front) {
    let slots = Arc::new(Semaphore::new(MAX_CLIENTS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Out of file descriptors, most likely. Do not spin on it.
                log::warn!("cannot accept a client: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            log::warn!("too many clients, turning one away");
            continue;
        };
        let front = front.clone();
        tokio::spawn(async move {
            if let Err(e) = client(stream, front).await {
                log::debug!("client: {e:#}");
            }
            drop(slot);
        });
    }
}

struct Subscription {
    state: watch::Receiver<Arc<AppState>>,
    notices: broadcast::Receiver<Notice>,
}

async fn client(stream: UnixStream, front: Front) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut lines = Lines::new(read, MAX_REQUEST);
    let mut subscription: Option<Subscription> = None;
    let mut watch: Option<Watch> = None;
    loop {
        let subscribed = subscription.is_some();
        let reply = tokio::select! {
            line = lines.next() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => return Ok(()),
                    Err(e) => {
                        send(&mut write, &Reply::Error(e.to_string())).await?;
                        return Err(e);
                    }
                };
                match serde_json::from_slice(&line) {
                    Ok(Request::Subscribe) => {
                        let mut state = front.engine.state.clone();
                        let now = state.borrow_and_update().clone();
                        subscription = Some(Subscription { state, notices: front.engine.notices.subscribe() });
                        Reply::State(Box::new(AppState::clone(&now)))
                    }
                    Ok(Request::WatchHeartRate(addr)) => {
                        if watch.is_none() {
                            watch = Watch::start(addr, &front);
                        }
                        Reply::Ok
                    }
                    Ok(request) => handle(request, &front),
                    Err(e) => Reply::Error(format!("bad request: {e}")),
                }
            }
            reply = next_change(&mut subscription), if subscribed => match reply {
                Some(reply) => reply,
                None => return Ok(()),
            },
            () = tokio::time::sleep(IDLE), if !subscribed => return Ok(()),
        };
        send(&mut write, &reply).await?;
    }
}

/// None when the engine is gone.
async fn next_change(subscription: &mut Option<Subscription>) -> Option<Reply> {
    let Some(sub) = subscription else { return std::future::pending().await };
    loop {
        tokio::select! {
            changed = sub.state.changed() => {
                changed.ok()?;
                let now = sub.state.borrow_and_update().clone();
                return Some(Reply::State(Box::new(AppState::clone(&now))));
            }
            notice = sub.notices.recv() => match notice {
                Ok(notice) => return Some(Reply::Notice(notice)),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

fn handle(request: Request, front: &Front) -> Reply {
    let to_ui = |request| match &front.ui {
        Some(ui) if ui.send(request).is_ok() => Reply::Ok,
        Some(_) => Reply::Error("the window is closing down".into()),
        None => Reply::Error("Aerotyne is running without a window (--headless)".into()),
    };
    match request {
        Request::Ping => Reply::Pong { pid: std::process::id(), version: env!("CARGO_PKG_VERSION").into() },
        Request::Show { token } => to_ui(UiRequest::Show { token }),
        Request::Toggle { token } => to_ui(UiRequest::Toggle { token }),
        Request::State => Reply::State(Box::new(AppState::clone(&front.engine.state.borrow()))),
        Request::Command(command) => match front.engine.commands.send(command) {
            Ok(()) => Reply::Ok,
            Err(_) => Reply::Error("Aerotyne is shutting down".into()),
        },
        Request::Popup => {
            let state = front.engine.state.borrow().clone();
            let Some(device) = main_device(&state) else {
                return Reply::Error("no AirPods are paired".into());
            };
            let addr = device.addr.clone();
            let notice = match device.link {
                Link::Connected => Notice::Connected(addr),
                Link::OnHold => Notice::OnHold(addr),
                _ => Notice::Nearby(addr),
            };
            match front.popup.send(notice) {
                Ok(()) => Reply::Ok,
                Err(_) => Reply::Error("Aerotyne is shutting down".into()),
            }
        }
        Request::Quit => {
            front.shutdown.trigger();
            Reply::Ok
        }
        Request::Subscribe | Request::WatchHeartRate(_) => unreachable!("handled by the connection"),
    }
}

pub fn is_up(d: &DeviceState) -> bool {
    d.link == Link::Connected
}

/// The device a command, the tray icon or the popup means when none is named: the one you are
/// listening to, else any connected one, else the one seen last. One on hold is seen all the time
/// but cannot be used, so it comes after the others.
pub fn main_device(state: &AppState) -> Option<&DeviceState> {
    let up = |d: &&DeviceState| is_up(d);
    let playing = |d: &&DeviceState| d.audio.as_ref().is_some_and(|a| a.is_default_output);
    let devices = &state.devices;
    devices
        .iter()
        .filter(up)
        .find(playing)
        .or_else(|| devices.iter().find(up))
        .or_else(|| devices.iter().max_by_key(|d| (d.link != Link::OnHold, d.last_seen)))
}

async fn send(w: &mut (impl AsyncWrite + Unpin), reply: &Reply) -> Result<()> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    tokio::time::timeout(STUCK, w.write_all(&line)).await??;
    Ok(())
}

/// Line reader with a length limit. `next` can be cancelled without losing data.
pub struct Lines<R> {
    inner: R,
    buf: Vec<u8>,
    /// How much of `buf` is known to hold no newline.
    scanned: usize,
    limit: usize,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub fn new(inner: R, limit: usize) -> Self {
        Self { inner, buf: Vec::new(), scanned: 0, limit }
    }

    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(at) = self.buf[self.scanned..].iter().position(|b| *b == b'\n') {
                let end = self.scanned + at;
                let mut line: Vec<u8> = self.buf.drain(..=end).collect();
                line.pop();
                self.scanned = 0;
                return Ok(Some(line));
            }
            self.scanned = self.buf.len();
            if self.buf.len() > self.limit {
                bail!("line is too long");
            }
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use model::*;
    use std::os::unix::net::UnixStream as StdStream;

    pub struct Rig {
        pub front: Front,
        pub commands: mpsc::UnboundedReceiver<Command>,
        pub ui: mpsc::UnboundedReceiver<UiRequest>,
        pub popup: mpsc::UnboundedReceiver<Notice>,
        pub state: watch::Sender<Arc<AppState>>,
    }

    pub fn rig(state: AppState) -> Rig {
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (ui_tx, ui) = mpsc::unbounded_channel();
        let (popup_tx, popup) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(Arc::new(state));
        let front = Front {
            engine: engine::Handle { commands: commands_tx, state: state_rx, notices: broadcast::channel(16).0 },
            ui: Some(ui_tx),
            popup: popup_tx,
            shutdown: Shutdown::new(),
            watchers: Watchers::default(),
        };
        Rig { front, commands, ui, popup, state: state_tx }
    }

    pub fn device(addr: &str, link: Link) -> DeviceState {
        DeviceState { addr: addr.into(), name: addr.into(), model: Model::AirPodsPro3, link, ..Default::default() }
    }

    async fn ask(s: &mut UnixStream, line: &str) {
        s.write_all(line.as_bytes()).await.unwrap();
        s.write_all(b"\n").await.unwrap();
    }

    async fn hear(lines: &mut Lines<impl AsyncRead + Unpin>) -> Option<Reply> {
        lines.next().await.unwrap().map(|l| serde_json::from_slice(&l).unwrap())
    }

    #[tokio::test]
    async fn requests_and_errors() {
        let mut rig = rig(AppState { devices: vec![device("A", Link::Connected)], ..Default::default() });
        let (mut c, s) = UnixStream::pair().unwrap();
        tokio::spawn(client(s, rig.front.clone()));
        let (r, mut w) = c.split();
        let mut r = Lines::new(r, MAX_REPLY);
        for (line, ok) in [
            (r#"{"Show":{"token":"t1"}}"#, true),
            (r#"{"Command":{"CycleListeningMode":"A"}}"#, true),
            (r#""Popup""#, true),
            ("not json", false),
            (r#"{"Command":{"Explode":"A"}}"#, false),
            (r#""Quit""#, true),
        ] {
            w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            let reply = hear(&mut r).await.unwrap();
            assert_eq!(reply == Reply::Ok, ok, "{line}: {reply:?}");
        }
        assert!(matches!(rig.ui.recv().await, Some(UiRequest::Show { token: Some(t) }) if t == "t1"));
        assert_eq!(rig.commands.recv().await, Some(Command::CycleListeningMode("A".into())));
        assert_eq!(rig.popup.recv().await, Some(Notice::Connected("A".into())));
        rig.front.shutdown.wait().await;
    }

    #[tokio::test]
    async fn subscription_follows_state_and_notices() {
        let rig = rig(AppState::default());
        let (mut c, s) = UnixStream::pair().unwrap();
        tokio::spawn(client(s, rig.front.clone()));
        ask(&mut c, r#""Subscribe""#).await;
        let mut lines = Lines::new(&mut c, MAX_REPLY);
        assert_eq!(hear(&mut lines).await, Some(Reply::State(Box::default())));
        let next = AppState { bluetooth: BluetoothStatus::Ready, ..Default::default() };
        rig.state.send(Arc::new(next.clone())).unwrap();
        assert_eq!(hear(&mut lines).await, Some(Reply::State(Box::new(next))));
        rig.front.engine.notices.send(Notice::Charged("A".into())).unwrap();
        assert_eq!(hear(&mut lines).await, Some(Reply::Notice(Notice::Charged("A".into()))));
    }

    #[tokio::test]
    async fn heart_rate_goes_off_with_the_last_watcher() {
        let mut rig = rig(AppState { devices: vec![device("A", Link::Connected)], ..Default::default() });
        let set = |on| Some(Command::SetHeartRate("A".into(), on));
        let watch = |front: Front| async move {
            let (mut c, s) = UnixStream::pair().unwrap();
            let served = tokio::spawn(client(s, front));
            ask(&mut c, r#""Subscribe""#).await;
            ask(&mut c, r#"{"WatchHeartRate":"A"}"#).await;
            let mut lines = Lines::new(&mut c, MAX_REPLY);
            while hear(&mut lines).await != Some(Reply::Ok) {}
            (c, served)
        };
        let status = |status| {
            let mut d = device("A", Link::Connected);
            d.heart_rate.status = status;
            Arc::new(AppState { devices: vec![d], ..Default::default() })
        };
        let (one, served_one) = watch(rig.front.clone()).await;
        assert_eq!(rig.commands.recv().await, set(true));
        rig.state.send(status(HeartRateStatus::Live)).unwrap();
        let (two, served_two) = watch(rig.front.clone()).await;
        drop(one);
        let _ = served_one.await;
        assert!(rig.commands.try_recv().is_err(), "still being watched");
        drop(two); // as when killed: no goodbye
        let _ = served_two.await;
        assert_eq!(rig.commands.recv().await, set(false));

        // Switched on by someone else.
        let (three, served_three) = watch(rig.front.clone()).await;
        drop(three);
        let _ = served_three.await;
        assert!(rig.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn endless_line_is_cut_off() {
        let rig = rig(AppState::default());
        let (mut c, s) = UnixStream::pair().unwrap();
        let served = tokio::spawn(client(s, rig.front.clone()));
        let (r, mut w) = c.split();
        let mut r = Lines::new(r, MAX_REPLY);
        // The far end hangs up part way through, so errors are expected here.
        let flood = async { while w.write_all(&[b'x'; 8192]).await.is_ok() {} };
        let (_, reply) = tokio::join!(flood, hear(&mut r));
        assert!(matches!(reply, Some(Reply::Error(_))));
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn half_a_request_survives_state_changes() {
        let mut rig = rig(AppState::default());
        let (mut c, s) = UnixStream::pair().unwrap();
        tokio::spawn(client(s, rig.front.clone()));
        ask(&mut c, r#""Subscribe""#).await;
        c.write_all(br#"{"Command":"PowerOn"#).await.unwrap();
        for i in 0..5 {
            let settings = Settings { low_battery_at: i, ..Default::default() };
            rig.state.send(Arc::new(AppState { settings, ..Default::default() })).unwrap();
            tokio::task::yield_now().await;
        }
        ask(&mut c, r#"Bluetooth"}"#).await;
        assert_eq!(rig.commands.recv().await, Some(Command::PowerOnBluetooth));
    }

    /// The path of a taskbar click, end to end over a real socket.
    #[test]
    fn blocking_client_reaches_the_async_server() {
        let (ours, theirs) = StdStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                let mut rig = rig(AppState::default());
                theirs.set_nonblocking(true).unwrap();
                tokio::spawn(client(UnixStream::from_std(theirs).unwrap(), rig.front.clone()));
                rig.ui.recv().await
            })
        });
        crate::client::send(ours, &Request::Toggle { token: None }).unwrap();
        assert!(matches!(server.join().unwrap(), Some(UiRequest::Toggle { token: None })));
    }

    #[test]
    fn main_device_prefers_what_is_playing() {
        let mut a = device("A", Link::Connected);
        let mut b = device("B", Link::Connected);
        b.audio = Some(AudioState { is_default_output: true, ..Default::default() });
        let mut state = AppState { devices: vec![a.clone(), b.clone()], ..Default::default() };
        assert_eq!(main_device(&state).unwrap().addr, "B");
        a.link = Link::Disconnected;
        a.last_seen = Some(5);
        b.link = Link::Disconnected;
        b.last_seen = Some(2);
        state.devices = vec![b, a];
        assert_eq!(main_device(&state).unwrap().addr, "A");
        assert!(main_device(&AppState::default()).is_none());
    }
}
