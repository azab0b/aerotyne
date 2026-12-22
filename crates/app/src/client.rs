//! Command line side of the socket. Blocking std I/O on purpose: nothing here needs a runtime.
use crate::cli::{Action, HeartRateAction, Mode};
use crate::instance::Endpoint;
use crate::ipc::{self, MAX_REPLY, Reply, Request};
use crate::{EXIT_FAILED, EXIT_NOT_RUNNING};
use anyhow::{Context, Result, anyhow, bail};
use model::*;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// How long a healthy instance may take to answer. It may still be starting up.
const ANSWER: Duration = Duration::from_secs(5);
const CONNECT: Duration = Duration::from_secs(30);
const SETTLE: Duration = Duration::from_secs(3);

struct Line {
    reader: BufReader<UnixStream>,
    /// A line cut short by a timeout continues on the next read.
    partial: Vec<u8>,
}

impl Line {
    fn new(stream: UnixStream) -> Self {
        Self { reader: BufReader::new(stream), partial: Vec::new() }
    }

    fn write(&mut self, request: &Request) -> Result<()> {
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        let stream = self.reader.get_mut();
        stream.set_write_timeout(Some(ANSWER))?;
        stream.write_all(&line).context("Aerotyne is running but does not answer")
    }

    /// None when `within` passes without a full line.
    fn read(&mut self, within: Duration) -> Result<Option<Reply>> {
        self.reader.get_mut().set_read_timeout(Some(within.max(Duration::from_millis(1))))?;
        let room = MAX_REPLY.saturating_sub(self.partial.len()) as u64;
        match self.reader.by_ref().take(room).read_until(b'\n', &mut self.partial) {
            Ok(_) if self.partial.ends_with(b"\n") => {
                let line = std::mem::take(&mut self.partial);
                Ok(Some(serde_json::from_slice(&line).context("Aerotyne sent something unexpected")?))
            }
            Ok(_) => bail!("Aerotyne closed the connection"),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn answer(&mut self) -> Result<Reply> {
        match self.read(ANSWER)?.ok_or_else(|| anyhow!("Aerotyne is running but does not answer"))? {
            Reply::Error(e) => Err(anyhow!(e)),
            reply => Ok(reply),
        }
    }

    fn state(&mut self) -> Result<AppState> {
        match self.answer()? {
            Reply::State(state) => Ok(*state),
            other => bail!("unexpected answer: {other:?}"),
        }
    }

    /// Follows a subscription until `done` gives a verdict or `within` has passed.
    fn follow<T>(&mut self, within: Duration, mut done: impl FnMut(&AppState) -> Option<T>) -> Result<Option<T>> {
        self.follow_all(within, |reply| if let Reply::State(state) = reply { done(state) } else { None })
    }

    /// The same, with notices.
    fn follow_all<T>(&mut self, within: Duration, mut done: impl FnMut(&Reply) -> Option<T>) -> Result<Option<T>> {
        let end = Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            match self.read(left)? {
                Some(Reply::Error(e)) => bail!(e),
                Some(reply) => {
                    if let Some(verdict) = done(&reply) {
                        return Ok(Some(verdict));
                    }
                }
                None => {}
            }
        }
    }
}

/// One request that only needs an acknowledgement.
pub fn send(stream: UnixStream, request: &Request) -> Result<()> {
    let mut line = Line::new(stream);
    line.write(request)?;
    line.answer().map(drop)
}

/// Pid of the resident, when there is one that answers.
pub fn ping(ep: &Endpoint) -> Option<u32> {
    let mut line = Line::new(ep.connect().ok()??);
    line.write(&Request::Ping).ok()?;
    match line.answer().ok()? {
        Reply::Pong { pid, .. } => Some(pid),
        _ => None,
    }
}

pub fn run(action: Action, ep: &Endpoint) -> Result<u8> {
    let Some(stream) = ep.connect()? else {
        eprintln!("Aerotyne is not running. Start it with: aerotyne --hidden");
        return Ok(EXIT_NOT_RUNNING);
    };
    match action {
        Action::Quit => return send(stream, &Request::Quit).map(|()| 0),
        Action::Popup => return send(stream, &Request::Popup).map(|()| 0),
        _ => {}
    }

    let mut line = Line::new(stream);
    line.write(&Request::Subscribe)?;
    let state = line.state()?;
    let command = |line: &mut Line, command| line.write(&Request::Command(command));

    match action {
        Action::Status { json: true } => println!("{}", serde_json::to_string(&state)?),
        Action::Status { json: false } => print!("{}", describe(&state)),

        Action::Connect { device, anyway } => {
            let d = pick(&state, device.as_deref(), Want::Disconnected)?;
            if ipc::is_up(d) {
                println!("{} is already connected", d.name);
                return Ok(0);
            }
            if d.link == Link::OnHold && !anyway {
                bail!("{} is held off until it has charged. Use --anyway to connect now", d.name);
            }
            let addr = d.addr.clone();
            command(&mut line, if anyway { Command::ConnectAnyway(addr) } else { Command::Connect(addr) })?;
            let mut outcome = Outcome::new(d);
            match line.follow_all(CONNECT, |r| outcome.hear(r))? {
                Some(Ok(())) => println!("Connected to {}", d.name),
                Some(Err(e)) => bail!("{}: {e}", d.name),
                None => bail!("{} did not connect in time", d.name),
            }
        }
        Action::Disconnect { device } => {
            let d = pick(&state, device.as_deref(), Want::Connected)?;
            if matches!(d.link, Link::Disconnected | Link::OnHold) {
                println!("{} is not connected", d.name);
                return Ok(0);
            }
            command(&mut line, Command::Disconnect(d.addr.clone()))?;
            let gone = |s: &AppState| {
                find(s, &d.addr).is_none_or(|d| matches!(d.link, Link::Disconnected | Link::OnHold)).then_some(())
            };
            match line.follow(CONNECT, gone)? {
                Some(()) => println!("Disconnected {}", d.name),
                None => bail!("{} did not disconnect in time", d.name),
            }
        }
        Action::Mode { mode, device } => {
            let d = pick(&state, device.as_deref(), Want::Connected)?;
            let modes = d.model.listening_modes();
            if modes.is_empty() {
                bail!("{} has no listening modes", d.name);
            }
            if !d.controls_ready {
                bail!("{} is not connected", d.name);
            }
            let before = d.listening_mode;
            let addr = d.addr.clone();
            match mode {
                Mode::Set(m) if !modes.contains(&m) => bail!("{} does not have {}", d.name, m.label().to_lowercase()),
                Mode::Set(m) if before == Some(m) => {
                    println!("{}", m.label());
                    return Ok(0);
                }
                Mode::Set(m) => command(&mut line, Command::SetListeningMode(addr, m))?,
                Mode::Cycle => command(&mut line, Command::CycleListeningMode(addr))?,
            }
            let changed = |s: &AppState| {
                let now = find(s, &d.addr)?.listening_mode;
                match mode {
                    Mode::Set(m) => (now == Some(m)).then_some(m),
                    Mode::Cycle => now.filter(|_| now != before),
                }
            };
            match line.follow(SETTLE, changed)? {
                Some(m) => println!("{}", m.label()),
                None => bail!("{} did not confirm the change", d.name),
            }
        }
        Action::Volume { percent, device } => {
            let d = pick(&state, device.as_deref(), Want::Connected)?;
            if d.audio.is_none() {
                bail!("{} is not playing audio here", d.name);
            }
            command(&mut line, Command::SetVolume(d.addr.clone(), percent))?;
            accepted(&mut line)?;
        }
        Action::HeartRate { what, device } => {
            let d = pick_heart_rate(&state, device.as_deref())?;
            match what {
                HeartRateAction::Watch => return watch_heart_rate(line, d),
                HeartRateAction::On if !ipc::is_up(d) => bail!("{} is not connected", d.name),
                _ => {
                    command(&mut line, Command::SetHeartRate(d.addr.clone(), what == HeartRateAction::On))?;
                    accepted(&mut line)?;
                }
            }
        }
        other => bail!("{other:?} is not a client action"),
    }
    Ok(0)
}

/// Waits for the acknowledgement, which may come after state updates.
fn accepted(line: &mut Line) -> Result<()> {
    let end = Instant::now() + ANSWER;
    while Instant::now() < end {
        match line.answer()? {
            Reply::Ok => return Ok(()),
            _ => continue,
        }
    }
    bail!("Aerotyne is running but does not answer")
}

/// Tells the result of *this* connection attempt from an error that was already showing.
struct Outcome {
    addr: Addr,
    old_error: Option<String>,
}

impl Outcome {
    fn new(d: &DeviceState) -> Self {
        Self { addr: d.addr.clone(), old_error: d.error.clone() }
    }
    fn hear(&mut self, reply: &Reply) -> Option<Result<(), String>> {
        match reply {
            Reply::State(state) => self.see(state),
            // Refused at once with the error already on show, the state does not change at all.
            Reply::Notice(Notice::Error(addr, e)) if *addr == self.addr => Some(Err(e.clone())),
            _ => None,
        }
    }
    fn see(&mut self, state: &AppState) -> Option<Result<(), String>> {
        let Some(d) = find(state, &self.addr) else { return Some(Err("is no longer paired".into())) };
        if d.error.is_none() || d.link == Link::Connecting {
            self.old_error = None;
        }
        match (&d.link, &d.error) {
            (Link::Connected, _) => Some(Ok(())),
            (Link::Connecting, _) => None,
            (_, Some(e)) if self.old_error.as_ref() != Some(e) => Some(Err(e.clone())),
            _ => None,
        }
    }
}

fn watch_heart_rate(mut line: Line, d: &DeviceState) -> Result<u8> {
    if !ipc::is_up(d) {
        bail!("{} is not connected", d.name);
    }
    // The other end leaves the sensor as it was once we are gone, even if we get killed.
    line.write(&Request::WatchHeartRate(d.addr.clone()))?;
    let addr = d.addr.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        loop {
            // The engine may answer with states that predate our request; the thread just relays.
            let message = match line.read(Duration::from_secs(3600)) {
                Ok(Some(Reply::State(s))) => match find(&s, &addr) {
                    Some(d) if ipc::is_up(d) => Ok(d.heart_rate.clone()),
                    _ => Err(anyhow!("disconnected")),
                },
                Ok(Some(Reply::Error(e))) => Err(anyhow!(e)),
                Ok(_) => continue,
                Err(e) => Err(e),
            };
            let last = message.is_err();
            if tx.send(message).is_err() || last {
                return;
            }
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut shown = None;
        loop {
            let rate = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(0),
                _ = term.recv() => return Ok(0),
                message = rx.recv() => message.context("Aerotyne closed the connection")??,
            };
            if shown.as_ref() == Some(&rate) {
                continue;
            }
            let text = match (rate.status, rate.bpm) {
                (HeartRateStatus::Live, Some(bpm)) => format!("{bpm} bpm"),
                (HeartRateStatus::Live | HeartRateStatus::Starting, _) => "Measuring...".into(),
                (HeartRateStatus::NotWorn, _) => "Not worn".into(),
                (HeartRateStatus::Failed, _) => {
                    eprintln!("No reading from the sensor");
                    return Ok(EXIT_FAILED);
                }
                // Before our request is handled, or someone turned it off elsewhere.
                (HeartRateStatus::Off, _) if shown.is_none() => continue,
                (HeartRateStatus::Off, _) => return Ok(0),
            };
            // A closed pipe (`| head`) is a normal way to stop.
            if writeln!(std::io::stdout(), "{text}").is_err() {
                return Ok(0);
            }
            shown = Some(rate);
        }
    })
}

fn find<'a>(state: &'a AppState, addr: &str) -> Option<&'a DeviceState> {
    state.devices.iter().find(|d| d.addr == addr)
}

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Connected,
    Disconnected,
}

fn pick<'a>(state: &'a AppState, name: Option<&str>, want: Want) -> Result<&'a DeviceState> {
    if let Some(name) = name {
        return by_name(state, name);
    }
    if state.devices.is_empty() {
        bail!(match state.bluetooth {
            BluetoothStatus::Ready => "no AirPods are paired",
            BluetoothStatus::Starting => "still starting, try again in a moment",
            BluetoothStatus::PoweredOff => "Bluetooth is off",
            BluetoothStatus::Unavailable => "Bluetooth is not available",
        });
    }
    let main = ipc::main_device(state).expect("there are devices");
    match want {
        Want::Connected if ipc::is_up(main) => Ok(main),
        Want::Connected => state
            .devices
            .iter()
            .find(|d| d.link == Link::Connecting)
            .ok_or_else(|| anyhow!("no AirPods are connected")),
        // Everything connected: hand back one of them so the caller can say so.
        Want::Disconnected => Ok(state
            .devices
            .iter()
            .filter(|d| !ipc::is_up(d))
            .max_by_key(|d| (d.link != Link::OnHold, d.last_seen))
            .unwrap_or(main)),
    }
}

fn pick_heart_rate<'a>(state: &'a AppState, name: Option<&str>) -> Result<&'a DeviceState> {
    if let Some(name) = name {
        let d = by_name(state, name)?;
        if !d.model.has_heart_rate() {
            bail!("{} has no heart rate sensor", d.name);
        }
        return Ok(d);
    }
    state
        .devices
        .iter()
        .filter(|d| d.model.has_heart_rate())
        .max_by_key(|d| ipc::is_up(d))
        .ok_or_else(|| anyhow!("none of your AirPods has a heart rate sensor"))
}

fn by_name<'a>(state: &'a AppState, name: &str) -> Result<&'a DeviceState> {
    let wanted = name.to_lowercase();
    let exact = |d: &&DeviceState| d.addr.eq_ignore_ascii_case(name) || d.name.to_lowercase() == wanted;
    if let Some(d) = state.devices.iter().find(exact) {
        return Ok(d);
    }
    let partly = |d: &&DeviceState| {
        d.name.to_lowercase().contains(&wanted) || d.model.label().to_lowercase().contains(&wanted)
    };
    let found: Vec<_> = state.devices.iter().filter(partly).collect();
    match found.as_slice() {
        [d] => Ok(d),
        [] => bail!("no paired AirPods match '{name}'"),
        many => bail!(
            "'{name}' could be any of: {}",
            many.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// "Left 80%, right 75% charging, case 50%", or None when nothing is known.
pub fn battery_text(b: &Batteries) -> Option<String> {
    let parts: Vec<String> = [("left", b.left), ("right", b.right), ("case", b.case), ("", b.headset)]
        .into_iter()
        .filter_map(|(part, battery)| battery.map(|b| (part, b)))
        .map(|(part, b)| {
            let gap = if part.is_empty() { "" } else { " " };
            format!("{part}{gap}{}%{}", b.level, if b.charging { " charging" } else { "" })
        })
        .collect();
    let text = parts.join(", ");
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
}

fn describe(state: &AppState) -> String {
    let mut out = String::new();
    match state.bluetooth {
        BluetoothStatus::Ready => {}
        BluetoothStatus::Starting => out += "Bluetooth is starting\n",
        BluetoothStatus::PoweredOff => out += "Bluetooth is off\n",
        BluetoothStatus::Unavailable => out += "Bluetooth is not available\n",
    }
    if state.devices.is_empty() {
        out += "No AirPods are paired\n";
    }
    for d in &state.devices {
        let link = match d.link {
            Link::Disconnected => "not connected",
            Link::Connecting => "connecting",
            Link::Connected => "connected",
            Link::Disconnecting => "disconnecting",
            Link::OnHold => "held off until charged",
        };
        out += &format!("{} ({}): {link}\n", d.name, d.model.label());
        let mut row = |label: &str, value: Option<String>| {
            if let Some(value) = value {
                out += &format!("  {:<11}{value}\n", format!("{label}:"));
            }
        };
        row("Battery", battery_text(&d.batteries));
        if ipc::is_up(d) {
            row("Time left", d.minutes_left.map(|m| format!("about {}:{:02} h", m / 60, m % 60)));
            row("Mode", d.listening_mode.map(|m| m.label().to_string()));
            if let Some(a) = &d.audio {
                let codec = a.profiles.iter().find(|p| p.id == a.active_profile).map(|p| p.codec.label());
                row("Codec", codec);
                row("Volume", a.volume.map(|v| format!("{v}%{}", if a.muted { " (muted)" } else { "" })));
            }
        }
        row("Problem", d.error.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::tests::device;

    fn two() -> AppState {
        let mut pro = device("AA:00:00:00:00:01", Link::Connected);
        pro.name = "Allu's AirPods".into();
        pro.last_seen = Some(9);
        let mut max = device("AA:00:00:00:00:02", Link::Disconnected);
        max.name = "Big AirPods".into();
        max.model = Model::AirPodsMax;
        AppState { bluetooth: BluetoothStatus::Ready, devices: vec![pro, max], ..Default::default() }
    }

    #[test]
    fn picking_a_device() {
        let s = two();
        let addr = |r: Result<&DeviceState>| r.map(|d| d.addr[16..].to_string()).map_err(|e| e.to_string());
        assert_eq!(addr(pick(&s, None, Want::Connected)), Ok("1".into()));
        assert_eq!(addr(pick(&s, None, Want::Disconnected)), Ok("2".into()));
        assert_eq!(addr(pick(&s, Some("max"), Want::Connected)), Ok("2".into()));
        assert_eq!(addr(pick(&s, Some("aa:00:00:00:00:02"), Want::Connected)), Ok("2".into()));
        assert!(addr(pick(&s, Some("airpods"), Want::Connected)).unwrap_err().contains("Allu's AirPods, Big AirPods"));
        assert!(addr(pick(&s, Some("beats"), Want::Connected)).is_err());
        assert!(pick(&AppState::default(), None, Want::Connected).is_err());
        assert!(addr(pick_heart_rate(&s, Some("big"))).is_err());
        assert_eq!(addr(pick_heart_rate(&s, None)), Ok("1".into()));
    }

    #[test]
    fn an_old_error_is_not_this_failure() {
        let mut s = two();
        s.devices[1].error = Some("Page timeout".into());
        let mut o = Outcome::new(&s.devices[1]);
        assert_eq!(o.see(&s), None);
        s.devices[1].error = None;
        s.devices[1].link = Link::Connecting;
        assert_eq!(o.see(&s), None);
        s.devices[1].error = Some("Page timeout".into());
        s.devices[1].link = Link::Disconnected;
        assert_eq!(o.see(&s), Some(Err("Page timeout".into())));
        s.devices[1].link = Link::Connected;
        assert_eq!(o.see(&s), Some(Ok(())));
    }

    #[test]
    fn refused_with_the_error_already_showing() {
        let mut s = two();
        s.devices[1].error = Some("Bluetooth is off.".into());
        let mut o = Outcome::new(&s.devices[1]);
        assert_eq!(o.hear(&Reply::State(Box::new(s.clone()))), None);
        let error = |i: usize| Reply::Notice(Notice::Error(s.devices[i].addr.clone(), "Bluetooth is off.".into()));
        assert_eq!(o.hear(&error(0)), None);
        assert_eq!(o.hear(&error(1)), Some(Err("Bluetooth is off.".into())));
    }

    #[test]
    fn battery_sentences() {
        let b = |level, charging| Some(Battery { level, charging });
        assert_eq!(battery_text(&Batteries::default()), None);
        let all = Batteries { left: b(80, false), right: b(7, true), case: b(50, false), headset: None };
        assert_eq!(battery_text(&all).unwrap(), "Left 80%, right 7% charging, case 50%");
        assert_eq!(battery_text(&Batteries { headset: b(4, true), ..Default::default() }).unwrap(), "4% charging");
    }

    #[test]
    fn status_text_leaves_heart_rate_out() {
        let mut s = two();
        s.devices[0].heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(201), history: vec![201] };
        let text = describe(&s);
        assert!(text.contains("Allu's AirPods (AirPods Pro 3): connected"));
        assert!(!text.contains("201"));
    }
}
