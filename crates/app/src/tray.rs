//! StatusNotifierItem: battery at a glance, listening modes one click away.
//! Heart rate has an item of its own, and only if asked for: panels end up in screenshots and screen shares.
use crate::client::battery_text;
use crate::icon::{self, Glyph, Look};
use crate::ipc::{is_up, main_device};
use crate::notices::escape;
use crate::resident::Shutdown;
use futures_util::StreamExt;
use ksni::TrayMethods;
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
use model::*;
use std::time::Duration;
use tokio::sync::mpsc;
use ui::UiRequest;

pub async fn run(engine: engine::Handle, ui: Option<mpsc::UnboundedSender<UiRequest>>, shutdown: Shutdown) {
    let mut state = engine.state.clone();
    let (dark_tx, mut dark) = tokio::sync::watch::channel(true);
    let watcher = tokio::spawn(watch_panel_colour(dark_tx));
    let view = View::of(&state.borrow_and_update());
    let mut tray = AirPodsTray { view, dark: true, commands: engine.commands, ui, shutdown: shutdown.clone() };

    // The tray itself outlives a restarting panel. This loop is for a session bus that is not up yet.
    let mut pause = Duration::from_secs(1);
    let handle = loop {
        // The spawned service keeps the original, so retries need a copy.
        match tray.clone().assume_sni_available(true).spawn().await {
            Ok(handle) => break handle,
            Err(e) => log::warn!("no tray icon yet: {e}"),
        }
        tokio::select! {
            () = shutdown.wait() => return,
            () = tokio::time::sleep(pause) => pause = (pause * 2).min(Duration::from_secs(60)),
        }
        tray.view = View::of(&state.borrow_and_update());
    };

    let mut pulse_tray = PulseTray { bpm: None, dark: true, ui: tray.ui };
    let mut pulse: Option<ksni::Handle<PulseTray>> = None;
    let mut shown = (tray.view, tray.dark);
    loop {
        let next = (View::of(&state.borrow_and_update()), *dark.borrow_and_update());
        // The state changes every second while heart rate runs; the panel need not hear of that.
        if next != shown {
            shown = next.clone();
            if handle.update(|t| (t.view, t.dark) = next).await.is_none() {
                log::warn!("the tray icon is gone");
                break;
            }
        }
        let bpm = pulse_of(&state.borrow());
        match (bpm, &pulse) {
            (None, Some(_)) => {
                if let Some(old) = pulse.take() {
                    old.shutdown().await;
                }
            }
            (Some(bpm), None) => {
                (pulse_tray.bpm, pulse_tray.dark) = (bpm, next.1);
                match pulse_tray.clone().assume_sni_available(true).spawn().await {
                    Ok(handle) => pulse = Some(handle),
                    Err(e) => log::warn!("no heart rate in the tray: {e}"),
                }
            }
            (Some(bpm), Some(handle)) if (bpm, next.1) != (pulse_tray.bpm, pulse_tray.dark) => {
                (pulse_tray.bpm, pulse_tray.dark) = (bpm, next.1);
                if handle.update(|t| (t.bpm, t.dark) = (bpm, next.1)).await.is_none() {
                    pulse = None;
                }
            }
            _ => {}
        }
        tokio::select! {
            () = shutdown.wait() => break,
            changed = state.changed() => if changed.is_err() { break },
            Ok(()) = dark.changed() => {}
        }
    }
    watcher.abort();
    if let Some(pulse) = pulse {
        pulse.shutdown().await;
    }
    handle.shutdown().await;
}

/// None: no item. Some(None): being measured, no reading at the moment; the item stays so that the panel does
/// not jump.
fn pulse_of(state: &AppState) -> Option<Option<u8>> {
    let measured = |d: &&DeviceState| is_up(d) && d.heart_rate.status != HeartRateStatus::Off;
    state.devices.iter().filter(|_| state.settings.heart_rate_in_tray).find(measured).map(|d| d.heart_rate.bpm)
}

#[derive(Clone)]
struct PulseTray {
    bpm: Option<u8>,
    dark: bool,
    ui: Option<mpsc::UnboundedSender<UiRequest>>,
}

impl ksni::Tray for PulseTray {
    fn id(&self) -> String {
        format!("{}.heart-rate", crate::APP_ID)
    }
    fn title(&self) -> String {
        "Heart rate".into()
    }
    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon::render_pulse(self.bpm, self.dark)
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let description = self.bpm.map_or_else(|| "No reading yet".into(), |b| format!("{b} beats per minute"));
        ksni::ToolTip { title: "Heart rate".into(), description, ..Default::default() }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        if let Some(ui) = &self.ui {
            let _ = ui.send(UiRequest::Toggle { token: token() });
        }
    }
}

/// The part of the state the tray shows.
#[derive(Debug, Clone, PartialEq)]
struct View {
    bluetooth: BluetoothStatus,
    low_at: u8,
    main: Option<Addr>,
    devices: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq)]
struct Item {
    addr: Addr,
    name: String,
    model: Model,
    link: Link,
    battery: Option<String>,
    lowest: Option<Battery>,
    mode: Option<ListeningMode>,
    /// Empty while they cannot be changed.
    modes: Vec<ListeningMode>,
}

impl View {
    fn of(state: &AppState) -> Self {
        let item = |d: &DeviceState| {
            // "Off" can be taken out of the rotation on the AirPods themselves.
            let no_off = d.controls.get(&Control::AllowOff) == Some(&Control::OFF);
            let offered = |m: &ListeningMode| {
                *m != ListeningMode::Off || !no_off || d.listening_mode == Some(ListeningMode::Off)
            };
            let modes = if d.controls_ready { d.model.listening_modes() } else { &[] };
            Item {
                addr: d.addr.clone(),
                name: d.name.clone(),
                model: d.model,
                link: d.link,
                battery: battery_text(&d.batteries),
                lowest: d.batteries.lowest(),
                mode: d.listening_mode,
                modes: modes.iter().copied().filter(offered).collect(),
            }
        };
        Self {
            bluetooth: state.bluetooth,
            low_at: state.settings.low_battery_at.max(10),
            main: main_device(state).filter(|d| is_up(d)).map(|d| d.addr.clone()),
            devices: state.devices.iter().map(item).collect(),
        }
    }

    fn main(&self) -> Option<&Item> {
        self.devices.iter().find(|d| Some(&d.addr) == self.main.as_ref())
    }

    fn summary(&self) -> String {
        match (self.bluetooth, self.main()) {
            (BluetoothStatus::PoweredOff, _) => "Bluetooth is off".into(),
            (BluetoothStatus::Unavailable, _) => "Bluetooth is not available".into(),
            (_, None) => "Not connected".into(),
            (_, Some(d)) => {
                let lines = [Some(escape(&d.name)), d.battery.clone(), d.mode.map(|m| m.label().to_string())];
                lines.into_iter().flatten().collect::<Vec<_>>().join("<br/>")
            }
        }
    }
}

#[derive(Clone)]
struct AirPodsTray {
    view: View,
    dark: bool,
    commands: mpsc::UnboundedSender<Command>,
    ui: Option<mpsc::UnboundedSender<UiRequest>>,
    shutdown: Shutdown,
}

impl AirPodsTray {
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn window(&self, request: fn(Option<String>) -> UiRequest) {
        if let Some(ui) = &self.ui {
            let _ = ui.send(request(token()));
        }
    }
}

/// Plasma sends the token right after the click rather than with it, and the callback cannot
/// await. Three milliseconds on a worker thread buy a window that really comes to the front.
fn token() -> Option<String> {
    for _ in 0..3 {
        if let Some(token) = ksni::current_xdg_activation_token() {
            return Some(token);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    ksni::current_xdg_activation_token()
}

impl ksni::Tray for AirPodsTray {
    fn id(&self) -> String {
        crate::APP_ID.into()
    }
    fn title(&self) -> String {
        "Aerotyne".into()
    }
    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let main = self.view.main();
        icon::render(&Look {
            glyph: if main.or(self.view.devices.first()).is_some_and(|d| d.model.is_headset()) {
                Glyph::Headset
            } else {
                Glyph::Buds
            },
            connected: main.is_some(),
            battery: main.and_then(|d| d.lowest),
            low_at: self.view.low_at,
            dark_panel: self.dark,
        })
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "Aerotyne".into(), description: self.view.summary(), ..Default::default() }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        self.window(|token| UiRequest::Toggle { token });
    }
    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        if let Some(d) = self.view.main().filter(|d| !d.modes.is_empty()) {
            self.send(Command::CycleListeningMode(d.addr.clone()));
        }
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu = Vec::new();
        match self.view.bluetooth {
            BluetoothStatus::PoweredOff => {
                menu.push(button("Turn on Bluetooth", |_| Command::PowerOnBluetooth, String::new()));
                menu.push(MenuItem::Separator);
            }
            BluetoothStatus::Unavailable => {
                menu.push(note("Bluetooth is not available"));
                menu.push(MenuItem::Separator);
            }
            _ => {}
        }
        for d in &self.view.devices {
            device_menu(d, &mut menu);
            menu.push(MenuItem::Separator);
        }
        if self.ui.is_some() {
            menu.push(
                StandardItem {
                    label: "Open Aerotyne".into(),
                    activate: Box::new(|t: &mut Self| t.window(|token| UiRequest::Show { token })),
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| t.shutdown.trigger()),
                ..Default::default()
            }
            .into(),
        );
        menu
    }
}

fn device_menu(d: &Item, menu: &mut Vec<MenuItem<AirPodsTray>>) {
    let name = label(&d.name);
    match d.link {
        Link::Connected => {
            menu.push(note(&name));
            if let Some(battery) = &d.battery {
                menu.push(note(battery));
            }
            if !d.modes.is_empty() {
                let (addr, modes) = (d.addr.clone(), d.modes.clone());
                menu.push(
                    RadioGroup {
                        selected: d.mode.and_then(|m| modes.iter().position(|x| *x == m)).unwrap_or(usize::MAX),
                        options: modes
                            .iter()
                            .map(|m| RadioItem { label: m.label().into(), ..Default::default() })
                            .collect(),
                        select: Box::new(move |t: &mut AirPodsTray, i| {
                            if let Some(mode) = modes.get(i) {
                                t.send(Command::SetListeningMode(addr.clone(), *mode));
                            }
                        }),
                    }
                    .into(),
                );
            }
            menu.push(button("Disconnect", Command::Disconnect, d.addr.clone()));
        }
        Link::Connecting => {
            menu.push(note(&format!("Connecting to {name}...")));
            menu.push(button("Cancel", Command::Disconnect, d.addr.clone()));
        }
        Link::Disconnecting => menu.push(note(&format!("Disconnecting {name}..."))),
        Link::OnHold => {
            menu.push(note(&format!("{name} on hold until charged")));
            menu.push(button("Connect anyway", Command::ConnectAnyway, d.addr.clone()));
        }
        Link::Disconnected => {
            menu.push(button(&format!("Connect {name}"), Command::Connect, d.addr.clone()));
            if let Some(battery) = &d.battery {
                menu.push(note(battery));
            }
        }
    }
}

/// Text that cannot be clicked.
fn note(text: &str) -> MenuItem<AirPodsTray> {
    StandardItem { label: text.into(), enabled: false, ..Default::default() }.into()
}

fn button(text: &str, command: fn(Addr) -> Command, addr: Addr) -> MenuItem<AirPodsTray> {
    StandardItem {
        label: text.into(),
        activate: Box::new(move |t: &mut AirPodsTray| t.send(command(addr.clone()))),
        ..Default::default()
    }
    .into()
}

/// An underscore marks a keyboard shortcut in menus.
fn label(name: &str) -> String {
    name.replace('_', "__")
}

// ───────────────────────────── panel colour ─────────────────────────────

#[zbus::proxy(
    interface = "org.freedesktop.portal.Settings",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait PortalSettings {
    fn read_one(&self, namespace: &str, key: &str) -> zbus::Result<zbus::OwnedVariant>;
    #[zbus(signal)]
    fn setting_changed(&self, namespace: String, key: String, value: zbus::Variant<'_>) -> zbus::Result<()>;
}

/// A pixmap is not recoloured by the panel, so find out which one it will sit on.
async fn watch_panel_colour(dark: tokio::sync::watch::Sender<bool>) {
    if let Err(e) = follow_portal(&dark).await {
        log::debug!("no colour scheme from the portal: {e}");
        dark.send_if_modified(|d| replace(d, panel_is_dark(None)));
    }
}

async fn follow_portal(dark: &tokio::sync::watch::Sender<bool>) -> zbus::Result<()> {
    const APPEARANCE: &str = "org.freedesktop.appearance";
    let bus = zbus::Connection::session().await?;
    let portal = PortalSettingsProxy::new(&bus).await?;
    let mut changes = portal.receive_setting_changed().await?;
    loop {
        let scheme = portal.read_one(APPEARANCE, "color-scheme").await?;
        let dark_now = panel_is_dark(u32::try_from(&scheme).ok());
        dark.send_if_modified(|d| replace(d, dark_now));
        loop {
            let Some(change) = changes.next().await else { return Ok(()) };
            if change.args().is_ok_and(|a| a.namespace == APPEARANCE || a.namespace.starts_with("org.kde.kdeglobals")) {
                break;
            }
        }
    }
}

fn replace(old: &mut bool, new: bool) -> bool {
    std::mem::replace(old, new) != new
}

/// `scheme`: 1 prefers dark, 2 prefers light, 0 or None do not say.
fn panel_is_dark(scheme: Option<u32>) -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    // GNOME's top bar is dark in both schemes.
    if desktop.contains("GNOME") {
        return true;
    }
    if desktop.contains("KDE")
        && let Some(dark) = plasma_theme().as_deref().and_then(theme_is_dark)
    {
        return dark;
    }
    scheme != Some(2)
}

/// A Plasma style can be fixed to dark or light whatever the applications use.
fn plasma_theme() -> Option<String> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    ["plasmarc", "kdedefaults/plasmarc"].iter().find_map(|file| {
        let text = std::fs::read_to_string(config.join(file)).ok()?;
        let mut section = "";
        text.lines().find_map(|l| {
            let l = l.trim();
            if l.starts_with('[') {
                section = l;
            }
            (section == "[Theme]").then(|| l.strip_prefix("name="))?.map(String::from)
        })
    })
}

/// None for styles that follow the colour scheme.
fn theme_is_dark(name: &str) -> Option<bool> {
    let name = name.to_ascii_lowercase();
    if name.contains("dark") {
        Some(true)
    } else if name.contains("light") {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::tests::device;
    use ksni::Tray;

    fn connected() -> AppState {
        let mut d = device("A", Link::Connected);
        d.name = "My_Pods <3".into();
        d.controls_ready = true;
        d.listening_mode = Some(ListeningMode::Adaptive);
        d.batteries.left = Some(Battery { level: 60, charging: false });
        AppState { bluetooth: BluetoothStatus::Ready, devices: vec![d], ..Default::default() }
    }

    fn tray(state: &AppState) -> (AirPodsTray, mpsc::UnboundedReceiver<Command>) {
        let (commands, rx) = mpsc::unbounded_channel();
        (AirPodsTray { view: View::of(state), dark: true, commands, ui: None, shutdown: Shutdown::new() }, rx)
    }

    #[test]
    fn pulse_is_shown_only_when_asked_for_and_measured() {
        let mut state = connected();
        state.devices[0].heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(72), history: vec![72] };
        assert_eq!(pulse_of(&state), None, "off by default");
        state.settings.heart_rate_in_tray = true;
        assert_eq!(pulse_of(&state), Some(Some(72)));
        state.devices[0].heart_rate = HeartRate { status: HeartRateStatus::NotWorn, ..Default::default() };
        assert_eq!(pulse_of(&state), Some(None), "keeps its place");
        state.devices[0].heart_rate = HeartRate::default();
        assert_eq!(pulse_of(&state), None);
    }

    fn labels(menu: &[MenuItem<AirPodsTray>]) -> Vec<String> {
        menu.iter()
            .map(|m| match m {
                MenuItem::Standard(s) => s.label.clone(),
                MenuItem::RadioGroup(g) => {
                    g.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>().join("|")
                }
                _ => "-".into(),
            })
            .collect()
    }

    #[test]
    fn heart_rate_does_not_touch_the_tray() {
        let mut state = connected();
        let before = View::of(&state);
        state.devices[0].heart_rate = HeartRate { status: HeartRateStatus::Live, bpm: Some(99), history: vec![99] };
        assert_eq!(View::of(&state), before);
    }

    #[test]
    fn menu_follows_the_link() {
        let mut state = connected();
        let (t, _rx) = tray(&state);
        assert_eq!(
            labels(&t.menu()),
            ["My__Pods <3", "Left 60%", "Off|Transparency|Adaptive|Noise cancelling", "Disconnect", "-", "Quit"]
        );
        assert_eq!(t.tool_tip().description, "My_Pods &lt;3<br/>Left 60%<br/>Adaptive");

        state.devices[0].controls.insert(Control::AllowOff, Control::OFF);
        assert!(labels(&tray(&state).0.menu())[2].starts_with("Transparency|"));

        state.devices[0].link = Link::OnHold;
        state.devices[0].controls_ready = false;
        let (mut t, mut rx) = tray(&state);
        let menu = t.menu();
        assert_eq!(labels(&menu)[..2], ["My__Pods <3 on hold until charged", "Connect anyway"]);
        let MenuItem::Standard(anyway) = &menu[1] else { panic!() };
        (anyway.activate)(&mut t);
        assert_eq!(rx.try_recv().unwrap(), Command::ConnectAnyway("A".into()));
        t.secondary_activate(0, 0);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn middle_click_cycles() {
        let (mut t, mut rx) = tray(&connected());
        t.secondary_activate(0, 0);
        assert_eq!(rx.try_recv().unwrap(), Command::CycleListeningMode("A".into()));
    }

    #[test]
    fn plasma_styles() {
        assert_eq!(theme_is_dark("breeze-dark"), Some(true));
        assert_eq!(theme_is_dark("breeze-light"), Some(false));
        assert_eq!(theme_is_dark("default"), None);
    }
}
