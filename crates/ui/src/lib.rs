//! Main window (Slint).
//!
//! The component lives as long as the process; showing it only creates a surface and paints. While
//! hidden there is no surface, no timer and no property update: the latest state is applied on show.
use model::*;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::fmt::Write;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, watch};

mod art;
mod bind;
mod pending;
mod raise;
pub mod view;
#[cfg(test)]
mod tests;

#[allow(clippy::all)]
mod generated {
    slint::include_modules!();
}
use generated::*;
use art::Part;
use pending::{Pending, Power as Waiting, Throttle};
use view::{Action, Input, Key};

pub const APP_NAME: &str = "Aerotyne";
/// Right after the window opens or Bluetooth starts, devices may still be reported one by one.
const SETTLE: Duration = Duration::from_secs(1);
pub const APP_ID: &str = "io.github.azab0b.aerotyne";

#[derive(Debug, Clone)]
pub enum UiRequest {
    /// Show and raise. Token is XDG_ACTIVATION_TOKEN from the launcher, when there is one.
    Show { token: Option<String> },
    Toggle { token: Option<String> },
    Quit,
}

pub struct Ports {
    pub state: watch::Receiver<Arc<AppState>>,
    pub commands: mpsc::UnboundedSender<Command>,
    pub requests: mpsc::UnboundedReceiver<UiRequest>,
}

/// Runs the event loop on the calling (main) thread until `UiRequest::Quit`.
/// Closing the window only hides it. `visible`: show the window right away.
pub fn run(ports: Ports, visible: bool) -> anyhow::Result<()> {
    let Ports { mut state, commands, mut requests } = ports;
    // Software: no GL driver to load, so the first frame is several times faster and the process
    // several times smaller. SLINT_BACKEND still overrides this when built with other renderers.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()?;
    }
    let ui = Ui::new(commands)?;
    slint::set_xdg_app_id(APP_ID)?;
    ui.set_state(state.borrow_and_update().clone());

    let follow = ui.clone();
    slint::spawn_local(async move {
        while state.changed().await.is_ok() {
            follow.set_state(state.borrow_and_update().clone());
        }
    })?;
    let serve = ui.clone();
    slint::spawn_local(async move {
        while let Some(request) = requests.recv().await {
            match request {
                UiRequest::Show { token } => serve.show(token),
                // Without a token we cannot raise, so a second click hides.
                UiRequest::Toggle { token } if serve.is_visible() && (serve.has_focus() || token.is_none()) => {
                    serve.hide();
                }
                UiRequest::Toggle { token } => serve.show(token),
                UiRequest::Quit => break,
            }
        }
        serve.hide();
        let _ = slint::quit_event_loop();
    })?;
    if visible {
        ui.show(std::env::var("XDG_ACTIVATION_TOKEN").ok());
    }
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// The window and everything behind it. Public for `examples/`, which render it without a display.
#[derive(Clone)]
pub struct Ui(Rc<Inner>);

struct Inner {
    window: MainWindow,
    commands: mpsc::UnboundedSender<Command>,
    visible: Cell<bool>,
    /// As reported by the engine.
    reported: RefCell<Arc<AppState>>,
    /// `reported` with `pending` laid over it: what is on screen.
    shown: RefCell<AppState>,
    pending: RefCell<Pending>,
    power: Cell<Waiting>,
    selected: RefCell<Option<Addr>>,
    /// The user chose `selected`; else it is only the device the page happened to open with.
    picked: Cell<bool>,
    /// Since when the devices have been on screen.
    settling: Cell<Option<Instant>>,
    /// Card order, kept while the user is busy with the window.
    order: RefCell<Vec<Addr>>,
    drag: RefCell<Throttle<Command>>,
    drag_timer: Timer,
    give_up_timer: Timer,
    clock: Timer,
    art: RefCell<art::Art>,
    options: RefCell<bind::Options>,
    history: RefCell<Vec<u8>>,
    models: Models,
}

#[derive(Default)]
struct Models {
    cards: Rc<VecModel<DeviceCard>>,
    levels: Rc<VecModel<Level>>,
    sound: Rc<VecModel<Row>>,
    connection: Rc<VecModel<Row>>,
    controls: Rc<VecModel<Row>>,
    about: Rc<VecModel<Row>>,
    app: Rc<VecModel<Row>>,
    notifications: Rc<VecModel<Row>>,
    audio: Rc<VecModel<Row>>,
}

impl Ui {
    pub fn new(commands: mpsc::UnboundedSender<Command>) -> anyhow::Result<Self> {
        let window = MainWindow::new()?;
        let ui = Self(Rc::new(Inner {
            window,
            commands,
            visible: Cell::new(false),
            reported: Default::default(),
            shown: Default::default(),
            pending: Default::default(),
            power: Default::default(),
            selected: Default::default(),
            picked: Default::default(),
            settling: Default::default(),
            order: Default::default(),
            drag: RefCell::new(Throttle::default()),
            drag_timer: Timer::default(),
            give_up_timer: Timer::default(),
            clock: Timer::default(),
            art: Default::default(),
            options: Default::default(),
            history: Default::default(),
            models: Models::default(),
        }));
        ui.0.connect();
        Ok(ui)
    }

    pub fn window(&self) -> &slint::Window {
        self.0.window.window()
    }

    pub fn set_state(&self, state: Arc<AppState>) {
        *self.0.reported.borrow_mut() = state;
        self.0.refresh();
    }

    pub fn select(&self, addr: &str) {
        self.0.select(addr);
    }

    pub fn open_settings(&self) {
        self.0.window.global::<Store>().set_tab(Tab::Settings);
    }

    pub fn is_visible(&self) -> bool {
        self.0.visible.get()
    }

    fn has_focus(&self) -> bool {
        self.window().with_winit_window(|w| w.has_focus()).unwrap_or(false)
    }

    pub fn show(&self, token: Option<String>) {
        let ui = &self.0;
        if ui.visible.get() {
            self.window().with_winit_window(|w| {
                w.set_minimized(false);
                if !token.is_some_and(|t| raise::activate(w, &t)) {
                    w.focus_window();
                }
            });
            return;
        }
        if let Some(token) = token {
            // winit reads the token from here when it creates the window, then clears it.
            // SAFETY: Rust's own environment access is locked, and glibc's getenv tolerates a
            // concurrent setenv; nothing else in this process walks `environ`.
            unsafe { std::env::set_var("XDG_ACTIVATION_TOKEN", token) };
        }
        ui.visible.set(true);
        ui.refresh();
        // Keeps "2 min ago" honest.
        let weak = Rc::downgrade(ui);
        ui.clock.start(TimerMode::Repeated, Duration::from_secs(30), move || {
            with(&weak, |ui| ui.refresh());
        });
        if let Err(e) = ui.window.show() {
            log::error!("cannot show the window: {e}");
            ui.hidden();
        }
    }

    pub fn hide(&self) {
        self.0.hidden();
        if let Err(e) = self.0.window.hide() {
            log::warn!("cannot hide the window: {e}");
        }
    }
}

fn with(weak: &Weak<Inner>, f: impl FnOnce(&Rc<Inner>)) {
    if let Some(ui) = weak.upgrade() {
        f(&ui);
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Inner {
    fn connect(self: &Rc<Self>) {
        let store = self.window.global::<Store>();
        store.set_app_name(APP_NAME.into());
        let m = &self.models;
        fn rc<T: Clone + 'static>(m: &Rc<VecModel<T>>) -> ModelRc<T> {
            ModelRc::from(m.clone())
        }
        store.set_cards(rc(&m.cards));
        store.set_levels(rc(&m.levels));
        store.set_sound(rc(&m.sound));
        store.set_connection(rc(&m.connection));
        store.set_controls(rc(&m.controls));
        store.set_about(rc(&m.about));
        store.set_app(rc(&m.app));
        store.set_notifications(rc(&m.notifications));
        store.set_audio(rc(&m.audio));

        let weak = || Rc::downgrade(self);
        let w = weak();
        store.on_select(move |addr| with(&w, |ui| ui.select(&addr)));
        let w = weak();
        store.on_act(move |addr| with(&w, |ui| ui.act(&addr)));
        let w = weak();
        store.on_toggle(move |id, on| with(&w, |ui| ui.input(id, Input::Toggle(on))));
        let w = weak();
        store.on_pick(move |id, i| with(&w, |ui| ui.input(id, Input::Pick(i.max(0) as usize))));
        let w = weak();
        store.on_edit(move |id, text| with(&w, |ui| ui.input(id, Input::Text(text.into()))));
        let w = weak();
        store.on_press(move |id| with(&w, |ui| ui.input(id, Input::Press)));
        let w = weak();
        store.on_slide(move |id, v, done| with(&w, |ui| ui.slide(id, v, done)));
        let w = weak();
        store.on_power_on(move || with(&w, |ui| {
            ui.power.set(Waiting::Waiting(Instant::now()));
            ui.send([Command::PowerOnBluetooth]);
        }));
        let w = weak();
        store.on_close(move || with(&w, |ui| Ui(ui.clone()).hide()));
        let w = weak();
        store.on_heart_line(move |_, width, height| {
            w.upgrade().map(|ui| svg_path(&view::heart_line(&ui.history.borrow(), width, height))).unwrap_or_default()
                .into()
        });
        let w = weak();
        store.on_heart_area(move |_, width, height| {
            let area = w.upgrade().map(|ui| {
                let line = view::heart_line(&ui.history.borrow(), width, height);
                let (Some(first), Some(last)) = (line.first(), line.last()) else { return String::new() };
                format!("{} L{:.1} {height:.1} L{:.1} {height:.1} Z", svg_path(&line), last.0, first.0)
            });
            area.unwrap_or_default().into()
        });
        let w = weak();
        store.on_heart_end(move |_, width, height| {
            w.upgrade()
                .and_then(|ui| view::heart_line(&ui.history.borrow(), width, height).last().map(|p| p.1))
                .unwrap_or_default()
        });

        let window = self.window.window();
        let w = weak();
        window.on_close_requested(move || {
            with(&w, |ui| ui.hidden());
            CloseRequestResponse::HideWindow
        });
        let w = weak();
        window.on_winit_window_event(move |_, event| {
            if let WindowEvent::ScaleFactorChanged { .. } = event {
                let w = w.clone();
                // Slint learns the new factor after this hook.
                Timer::single_shot(Duration::ZERO, move || with(&w, |ui| ui.refresh()));
            }
            EventResult::Propagate
        });
    }

    fn hidden(&self) {
        self.visible.set(false);
        self.order.borrow_mut().clear();
        self.settling.set(None);
        if !self.picked.get() {
            self.selected.take();
        }
        self.clock.stop();
        self.give_up_timer.stop();
    }

    fn pick(&self, addr: &str) {
        *self.selected.borrow_mut() = Some(addr.into());
        self.picked.set(true);
    }

    /// Keeps the page on the device it shows: the engine's order changes when devices come and go,
    /// and the page may not change under someone who reads or uses it.
    fn pin(&self) {
        if self.selected.borrow().is_none() {
            *self.selected.borrow_mut() = self.shown.borrow().devices.first().map(|d| d.addr.clone());
        }
    }

    fn select(self: &Rc<Self>, addr: &str) {
        self.pick(addr);
        self.window.global::<Store>().set_tab(Tab::Device);
        self.refresh();
    }

    fn act(self: &Rc<Self>, addr: &str) {
        let action = {
            let shown = self.shown.borrow();
            let view = view::view(&shown, None, 0);
            view.cards.iter().find(|c| c.addr == addr).and_then(|c| c.action)
        };
        let addr = addr.to_string();
        self.pick(&addr);
        self.window.global::<Store>().set_tab(Tab::Device);
        self.send(action.map(|a| match a {
            Action::Connect => Command::Connect(addr),
            Action::ConnectAnyway => Command::ConnectAnyway(addr),
            Action::Disconnect => Command::Disconnect(addr),
        }));
    }

    fn commands_for(&self, id: i32, input: &Input) -> Vec<Command> {
        let Some(key) = Key::from_id(id) else { return Vec::new() };
        view::commands(&self.shown.borrow(), self.selected.borrow().as_deref(), key, input)
    }

    fn input(self: &Rc<Self>, id: i32, input: Input) {
        self.pin();
        self.send(self.commands_for(id, &input));
    }

    fn slide(self: &Rc<Self>, id: i32, value: i32, done: bool) {
        self.pin();
        let commands = self.commands_for(id, &Input::Slide(value));
        let now = Instant::now();
        if done {
            self.drag_timer.stop();
            self.drag.borrow_mut().finish(now);
            return self.send(commands);
        }
        let Some(command) = commands.into_iter().next() else { return };
        let ready = self.drag.borrow_mut().offer(command, now);
        if ready.is_some() {
            self.send(ready);
        } else if !self.drag_timer.running() {
            let weak = Rc::downgrade(self);
            self.drag_timer.start(TimerMode::SingleShot, Throttle::<Command>::EVERY, move || {
                with(&weak, |ui| {
                    let last = ui.drag.borrow_mut().flush(Instant::now());
                    ui.send(last);
                });
            });
        }
    }

    fn send(self: &Rc<Self>, commands: impl IntoIterator<Item = Command>) {
        for c in commands {
            self.pending.borrow_mut().push(c.clone(), Instant::now());
            if self.commands.send(c).is_err() {
                log::warn!("the engine is gone, command dropped");
            }
        }
        self.refresh();
    }

    /// Brings every property up to date. Slint repaints only what actually changed.
    fn refresh(self: &Rc<Self>) {
        if !self.visible.get() {
            return;
        }
        let now = Instant::now();
        let mut state = AppState::clone(&self.reported.borrow());
        let mut power = self.power.get();
        let power_due = power.update(state.bluetooth, now);
        self.power.set(power);
        let give_up = self.pending.borrow_mut().overlay(&mut state, now).into_iter().chain(power_due).min();
        match give_up {
            Some(at) => {
                let weak = Rc::downgrade(self);
                self.give_up_timer.start(TimerMode::SingleShot, at.saturating_duration_since(Instant::now()),
                    move || with(&weak, |ui| ui.refresh()));
            }
            None => self.give_up_timer.stop(),
        }
        // Connected devices come first, but no card may jump away from under the pointer.
        if state.bluetooth == BluetoothStatus::Starting || state.devices.is_empty() {
            self.settling.set(None);
        } else if self.settling.get().is_none() {
            self.settling.set(Some(now));
        } else if self.settling.get().is_some_and(|since| now.duration_since(since) >= SETTLE) {
            self.pin();
        }
        if self.selected.borrow().is_some() {
            view::keep_order(&mut state, &self.order.borrow());
        }
        *self.order.borrow_mut() = state.devices.iter().map(|d| d.addr.clone()).collect();
        let view = view::view(&state, self.selected.borrow().as_deref(), unix_now());
        *self.shown.borrow_mut() = state;
        self.apply(&view);
    }

    fn apply(&self, view: &view::View) {
        let store = self.window.global::<Store>();
        let (mut art, mut options) = (self.art.borrow_mut(), self.options.borrow_mut());
        let scale = self.window.window().scale_factor();
        store.set_scale(scale);
        let px = |v: f32| (v * scale).round() as u32;

        let cards = view.cards.iter().map(|c| DeviceCard {
            addr: c.addr.as_str().into(),
            name: c.name.as_str().into(),
            status: c.status.as_str().into(),
            brief: c.brief.as_str().into(),
            button: c.button.into(),
            primary: matches!(c.action, Some(Action::Connect | Action::ConnectAnyway)),
            enabled: c.busy || c.action.is_some(),
            busy: c.busy,
            headset: c.headset,
            selected: c.selected,
            art: art.get(c.model, Part::Worn, px(48.0), px(48.0)),
        }).collect();
        bind::sync(&self.models.cards, cards, |c| c.addr.clone());

        let models = &self.models;
        let mut rows = |model: &VecModel<Row>, rows: &[view::Row]| bind::sync(model, options.rows(rows), |r| r.id);
        rows(&models.app, &view.app);
        rows(&models.notifications, &view.notifications);
        rows(&models.audio, &view.audio);
        if let Some(p) = &view.page {
            rows(&models.sound, &p.sound);
            rows(&models.connection, &p.connection);
            rows(&models.controls, &p.controls);
            rows(&models.about, &p.about);
            bind::sync(&models.levels, p.levels.iter().map(bind::level).collect(), |_| ());
            if let Some(m) = &p.mode {
                store.set_mode(options.row(m));
            }
            if let Some(s) = &p.strength {
                store.set_strength(options.row(s));
            }
            if *self.history.borrow() != p.heart.history {
                self.history.replace(p.heart.history.clone());
                store.set_heart_revision(store.get_heart_revision().wrapping_add(1));
            }
            store.set_heart(bind::heart(&p.heart));
            store.set_guard(bind::guard(p.guard.as_ref()));
            if let Some(g) = &p.guard {
                store.set_guard_level(options.row(&g.level));
            }
            store.set_page(bind::page(p));
        }
        let model = view.page.as_ref().map_or(Model::AirPodsPro3, |p| p.model);
        store.set_hero(art.get(model, Part::Worn, px(176.0), px(176.0)));
        if view.page.as_ref().is_some_and(|p| !p.headset) {
            store.set_hero_case(art.get(model, Part::Case, px(104.0), px(104.0)));
        }
        store.set_power(match self.power.get() {
            Waiting::Idle => Power::Idle,
            Waiting::Waiting(_) => Power::Waiting,
            Waiting::Failed => Power::Failed,
        });
        store.set_screen(bind::screen(view.screen));
    }
}

fn svg_path(points: &[(f32, f32)]) -> String {
    let mut s = String::with_capacity(points.len() * 14);
    for (i, (x, y)) in points.iter().enumerate() {
        let _ = write!(s, "{}{x:.1} {y:.1}", if i == 0 { "M" } else { " L" });
    }
    s
}
