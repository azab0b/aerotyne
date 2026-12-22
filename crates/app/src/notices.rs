//! Turns engine notices into a corner popup or a desktop notification.
//!
//! The popup is a separate process (`aerotyne popup --stdin`) that is alive only while something
//! is on screen. One is kept at a time; news about devices goes to the one that is open.
use crate::ipc::Lines;
use crate::resident::Shutdown;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use model::*;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{broadcast, mpsc, watch};
use ui::UiRequest;

const MAX_COMMAND: usize = 64 * 1024;
/// A popup that ends with an error this soon never showed anything.
const STILLBORN: Duration = Duration::from_secs(2);
/// Stop trying after this many in a row (no layer-shell on this desktop, for example).
const GIVE_UP: u32 = 3;

#[derive(Debug, PartialEq)]
enum Route {
    Popup,
    Desktop,
    Nowhere,
}

/// Popups are for the moment of connecting. What should still be there when you look later
/// belongs in the notification history, which also respects do not disturb.
fn route(notice: &Notice, s: &Settings) -> Route {
    let when = |on, route| if on { route } else { Route::Nowhere };
    match notice {
        Notice::Connected(_) => when(s.popup_on_connect, Route::Popup),
        Notice::Nearby(_) => when(s.popup_nearby, Route::Popup),
        Notice::Disconnected(_) => Route::Nowhere,
        Notice::LowBattery(..) => when(s.notifications && s.low_battery_at > 0, Route::Desktop),
        Notice::FullyCharged(_) => when(s.notifications && s.notify_full, Route::Desktop),
        Notice::OnHold(_) | Notice::Charged(_) | Notice::Error(..) => when(s.notifications, Route::Desktop),
    }
}

pub async fn run(
    engine: engine::Handle,
    mut notices: broadcast::Receiver<Notice>,
    ui: Option<mpsc::UnboundedSender<UiRequest>>,
    mut asked: mpsc::UnboundedReceiver<Notice>,
    shutdown: Shutdown,
) {
    let mut state = engine.state.clone();
    let (desktop, desktop_rx) = mpsc::unbounded_channel();
    let desktop_task = tokio::spawn(desktop_notifications(desktop_rx, engine.commands.clone(), ui));
    let mut popup: Option<Popup> = None;
    let mut failures = 0;

    loop {
        let (notice, route) = tokio::select! {
            () = shutdown.wait() => break,
            // Asked for by hand: always the popup, whatever the settings say.
            Some(notice) = asked.recv() => {
                failures = 0;
                (notice, Route::Popup)
            }
            notice = notices.recv() => match notice {
                Ok(notice) => {
                    let route = route(&notice, &state.borrow().settings);
                    (notice, route)
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            Ok(()) = state.changed() => {
                let now = state.borrow_and_update().clone();
                if let Some(p) = &mut popup
                    && let Some(d) = device(&now, p.notice.addr())
                    && d != p.shown
                    && let Err(e) = p.show(p.notice.clone(), d).await
                {
                    log::debug!("popup: {e:#}");
                    popup = None;
                }
                continue;
            }
            event = next_event(&mut popup) => {
                match event {
                    Event::Command(command) => {
                        let _ = engine.commands.send(command);
                    }
                    Event::Closed { failed } => {
                        let Some(p) = popup.take() else { continue };
                        if failed && p.started.elapsed() < STILLBORN {
                            failures += 1;
                            log::info!("the popup could not be shown, using a notification");
                            tokio::spawn(fall_back(p.notice, state.clone(), desktop.clone()));
                        } else {
                            failures = 0;
                        }
                    }
                }
                continue;
            }
        };

        let now = state.borrow().clone();
        if let (Notice::Disconnected(addr), Some(p)) = (&notice, &popup)
            && p.notice.addr() == addr
        {
            popup = None;
            continue;
        }
        let d = device(&now, notice.addr()).unwrap_or_default();
        // An error about the device in the open popup is best told right there.
        let answers_popup = matches!(notice, Notice::Error(..))
            && popup.as_ref().is_some_and(|p| p.notice.addr() == notice.addr());
        match route {
            Route::Nowhere if !answers_popup => {}
            Route::Desktop if !answers_popup => {
                let _ = desktop.send((notice, d));
            }
            _ if failures >= GIVE_UP => {
                tokio::spawn(fall_back(notice, state.clone(), desktop.clone()));
            }
            _ => {
                if let Some(p) = &mut popup
                    && p.show(notice.clone(), d.clone()).await.is_ok()
                {
                    continue;
                }
                match Popup::open(notice.clone(), d.clone()).await {
                    Ok(p) => popup = Some(p),
                    Err(e) => {
                        log::warn!("popup: {e:#}");
                        popup = None;
                        tokio::spawn(fall_back(notice, state.clone(), desktop.clone()));
                    }
                }
            }
        }
    }
    if let Some(mut p) = popup {
        let _ = p.child.kill().await;
    }
    desktop_task.abort();
}

/// A popup fills in the battery when it arrives; a notification is sent once, so give it a moment.
async fn fall_back(
    notice: Notice,
    mut state: watch::Receiver<Arc<AppState>>,
    desktop: mpsc::UnboundedSender<(Notice, DeviceState)>,
) {
    let known = |s: &Arc<AppState>| device(s, notice.addr()).is_none_or(|d| d.batteries.lowest().is_some());
    let _ = tokio::time::timeout(Duration::from_secs(2), state.wait_for(known)).await;
    let d = device(&state.borrow(), notice.addr()).unwrap_or_default();
    let _ = desktop.send((notice, d));
}

/// Heart rate stays out of popups and notifications.
fn device(state: &AppState, addr: &str) -> Option<DeviceState> {
    let d = state.devices.iter().find(|d| d.addr == addr)?;
    Some(DeviceState { heart_rate: HeartRate::default(), ..d.clone() })
}

struct Popup {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<ChildStdout>,
    notice: Notice,
    shown: DeviceState,
    started: Instant,
}

enum Event {
    Command(Command),
    Closed { failed: bool },
}

impl Popup {
    async fn open(notice: Notice, device: DeviceState) -> Result<Self> {
        // Not by name: after an upgrade this still runs the version we are.
        let mut child = tokio::process::Command::new("/proc/self/exe")
            .args(["popup", "--stdin"])
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start the popup")?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let mut popup = Self {
            child,
            stdin,
            lines: Lines::new(stdout, MAX_COMMAND),
            notice: notice.clone(),
            shown: device.clone(),
            started: Instant::now(),
        };
        popup.show(notice, device).await?;
        Ok(popup)
    }

    async fn show(&mut self, notice: Notice, device: DeviceState) -> Result<()> {
        let mut line = serde_json::to_vec(&(&notice, &device))?;
        line.push(b'\n');
        tokio::time::timeout(Duration::from_millis(500), self.stdin.write_all(&line)).await??;
        (self.notice, self.shown) = (notice, device);
        Ok(())
    }
}

async fn next_event(popup: &mut Option<Popup>) -> Event {
    let Some(p) = popup else { return std::future::pending().await };
    loop {
        match p.lines.next().await {
            Ok(Some(line)) => match serde_json::from_slice(&line) {
                Ok(command) => return Event::Command(command),
                Err(e) => log::warn!("popup sent something unexpected: {e}"),
            },
            _ => {
                let status = tokio::time::timeout(Duration::from_secs(1), p.child.wait()).await;
                return Event::Closed { failed: !matches!(status, Ok(Ok(s)) if s.success()) };
            }
        }
    }
}

// ───────────────────── org.freedesktop.Notifications ─────────────────────

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, zbus::Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn activation_token(&self, id: u32, activation_token: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

struct Text {
    summary: String,
    body: String,
    button: Option<(&'static str, Command)>,
    urgent: bool,
}

fn text(notice: &Notice, d: &DeviceState) -> Text {
    let name = if d.name.is_empty() { "Aerotyne" } else { &d.name };
    let addr = || notice.addr().to_string();
    let plain = |summary: String, body: String| Text { summary, body, button: None, urgent: false };
    match notice {
        Notice::Connected(_) => {
            plain(format!("{name} connected"), crate::client::battery_text(&d.batteries).unwrap_or_default())
        }
        Notice::Disconnected(_) => plain(format!("{name} disconnected"), String::new()),
        Notice::Nearby(_) => Text {
            button: Some(("Connect", Command::Connect(addr()))),
            ..plain(format!("{name} nearby"), crate::client::battery_text(&d.batteries).unwrap_or_default())
        },
        Notice::OnHold(_) => Text {
            button: Some(("Connect anyway", Command::ConnectAnyway(addr()))),
            ..plain(
                format!("{name} on hold"),
                format!("They kept reconnecting while charging. They can connect again at {}%.", d.config.charge_guard_level),
            )
        },
        Notice::Charged(_) => plain(format!("{name} can connect again"), "Charged enough to stay connected.".into()),
        Notice::LowBattery(_, level) => {
            Text { urgent: true, ..plain(format!("{name} battery is low"), format!("{level}% left")) }
        }
        Notice::FullyCharged(_) => plain(format!("{name} fully charged"), String::new()),
        Notice::Error(_, e) => plain(name.to_string(), e.clone()),
    }
}

async fn desktop_notifications(
    mut queue: mpsc::UnboundedReceiver<(Notice, DeviceState)>,
    commands: mpsc::UnboundedSender<Command>,
    ui: Option<mpsc::UnboundedSender<UiRequest>>,
) {
    // Connecting waits for the first notification; most sessions never need it.
    while let Some(first) = queue.recv().await {
        if let Err(e) = desktop_session(first, &mut queue, &commands, &ui).await {
            log::warn!("notifications: {e:#}");
        }
    }
}

async fn desktop_session(
    first: (Notice, DeviceState),
    queue: &mut mpsc::UnboundedReceiver<(Notice, DeviceState)>,
    commands: &mpsc::UnboundedSender<Command>,
    ui: &Option<mpsc::UnboundedSender<UiRequest>>,
) -> Result<()> {
    let bus = zbus::Connection::session().await?;
    let proxy = NotificationsProxy::new(&bus).await?;
    let mut invoked = proxy.receive_action_invoked().await?;
    let mut tokens = proxy.receive_activation_token().await?;
    let mut closed = proxy.receive_notification_closed().await?;
    // Only one per device and kind stays on screen.
    let mut last: HashMap<(std::mem::Discriminant<Notice>, Addr), u32> = HashMap::new();
    let mut buttons: HashMap<u32, Option<Command>> = HashMap::new();
    let mut token: Option<(u32, String)> = None;
    let mut next = Some(first);
    loop {
        if let Some((notice, d)) = next.take() {
            let t = text(&notice, &d);
            let key = (std::mem::discriminant(&notice), notice.addr().to_string());
            let mut actions = Vec::new();
            if ui.is_some() {
                actions.extend(["default", "Open"]);
            }
            if let Some((label, _)) = &t.button {
                actions.extend(["button", label]);
            }
            let hints = HashMap::from([
                ("desktop-entry", crate::APP_ID.into()),
                ("urgency", (if t.urgent { 2u8 } else { 1 }).into()),
            ]);
            let replaces = last.get(&key).copied().unwrap_or(0);
            let id = proxy
                .notify("Aerotyne", replaces, crate::APP_ID, &t.summary, &escape(&t.body), &actions, hints, -1)
                .await?;
            last.insert(key, id);
            buttons.insert(id, t.button.map(|(_, command)| command));
        }
        tokio::select! {
            more = queue.recv() => match more {
                Some(more) => next = Some(more),
                None => return Ok(()),
            },
            Some(signal) = tokens.next() => {
                if let Ok(a) = signal.args() && buttons.contains_key(&a.id) {
                    token = Some((a.id, a.activation_token.clone()));
                }
            }
            Some(signal) = invoked.next() => {
                // Everybody's notifications come by here, not just ours.
                let Ok(a) = signal.args() else { continue };
                let Some(command) = buttons.get(&a.id) else { continue };
                match (a.action_key.as_str(), command, ui) {
                    ("button", Some(command), _) => {
                        let _ = commands.send(command.clone());
                    }
                    ("default", _, Some(ui)) => {
                        let token = token.take().filter(|(id, _)| *id == a.id).map(|(_, t)| t);
                        let _ = ui.send(UiRequest::Show { token });
                    }
                    _ => {}
                }
            }
            Some(signal) = closed.next() => {
                if let Ok(a) = signal.args() {
                    buttons.remove(&a.id);
                    last.retain(|_, id| *id != a.id);
                }
            }
        }
    }
}

/// Bodies and tray tooltips are markup, device names are not.
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_decide_where_notices_go() {
        let a = || "A".to_string();
        let on = Settings { notify_full: true, ..Default::default() };
        let off = Settings {
            popup_on_connect: false,
            popup_nearby: false,
            notifications: false,
            low_battery_at: 0,
            ..Default::default()
        };
        assert_eq!(route(&Notice::Connected(a()), &on), Route::Popup);
        assert_eq!(route(&Notice::Nearby(a()), &on), Route::Popup);
        assert_eq!(route(&Notice::LowBattery(a(), 9), &on), Route::Desktop);
        assert_eq!(route(&Notice::FullyCharged(a()), &on), Route::Desktop);
        assert_eq!(route(&Notice::FullyCharged(a()), &Settings::default()), Route::Nowhere);
        for n in [
            Notice::Connected(a()), Notice::Nearby(a()), Notice::OnHold(a()), Notice::LowBattery(a(), 9),
            Notice::Error(a(), "x".into()),
        ] {
            assert_eq!(route(&n, &off), Route::Nowhere, "{n:?}");
        }
    }

    #[test]
    fn hold_can_be_overridden_from_the_notification() {
        let d = DeviceState { name: "Max".into(), ..Default::default() };
        let t = text(&Notice::OnHold("A".into()), &d);
        assert_eq!(t.button.unwrap().1, Command::ConnectAnyway("A".into()));
        assert!(t.body.contains("10%"));
    }

    #[test]
    fn heart_rate_never_leaves_for_the_popup() {
        let mut d = DeviceState { addr: "A".into(), ..Default::default() };
        d.heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(70), history: vec![70] };
        let state = AppState { devices: vec![d], ..Default::default() };
        assert_eq!(device(&state, "A").unwrap().heart_rate, HeartRate::default());
    }
}
