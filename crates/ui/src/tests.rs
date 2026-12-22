//! The window as a user drives it: keys, scrolling and what stays on screen. No display needed.
use super::*;
use slint::SharedString;
use slint::platform::{Key as K, Platform, PlatformError, WindowAdapter, WindowEvent as Event, software_renderer as sw};

const PRO: &str = "AA:00";
const MAX: &str = "BB:00";

struct Headless {
    window: Rc<sw::MinimalSoftwareWindow>,
    clock: Rc<Cell<Duration>>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.clock.get()
    }
}

struct Rig {
    ui: Ui,
    window: Rc<sw::MinimalSoftwareWindow>,
    clock: Rc<Cell<Duration>>,
    sent: mpsc::UnboundedReceiver<Command>,
}

fn device(addr: &str, model: Model, link: Link) -> DeviceState {
    let connected = link == Link::Connected;
    DeviceState { addr: addr.into(), name: addr.into(), model, link, controls_ready: connected, ..Default::default() }
}
fn pro(link: Link) -> DeviceState {
    device(PRO, Model::AirPodsPro3, link)
}
fn max(link: Link) -> DeviceState {
    device(MAX, Model::AirPodsMax, link)
}

impl Rig {
    /// Once per test: Slint keeps one platform per thread.
    fn new(devices: Vec<DeviceState>) -> Self {
        let window = sw::MinimalSoftwareWindow::new(sw::RepaintBufferType::NewBuffer);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        slint::platform::set_platform(Box::new(Headless { window: window.clone(), clock: clock.clone() })).unwrap();
        let (commands, sent) = mpsc::unbounded_channel();
        let ui = Ui::new(commands).unwrap();
        window.set_size(slint::LogicalSize::new(1000.0, 600.0));
        let mut rig = Self { ui, window, clock, sent };
        rig.state(devices);
        rig.ui.show(None);
        rig.settle();
        rig.ui.0.settling.set(Instant::now().checked_sub(SETTLE));
        rig
    }
    fn state(&mut self, devices: Vec<DeviceState>) {
        self.ui.set_state(Arc::new(AppState { devices, bluetooth: BluetoothStatus::Ready, ..Default::default() }));
        self.settle();
    }
    fn pass(&self, ms: u64) {
        self.clock.set(self.clock.get() + Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    }
    fn settle(&self) {
        for _ in 0..4 {
            self.pass(400);
            self.window.draw_if_needed(|_| {});
        }
    }
    fn key(&self, key: impl Into<SharedString>) {
        let text = key.into();
        self.window.dispatch_event(Event::KeyPressed { text: text.clone() });
        self.window.dispatch_event(Event::KeyReleased { text });
        self.settle();
    }
    fn sent(&mut self) -> Vec<Command> {
        std::iter::from_fn(|| self.sent.try_recv().ok()).collect()
    }
    fn page(&self) -> SharedString {
        self.ui.0.window.global::<Store>().get_page().addr
    }
    fn scrolled(&self) -> f32 {
        self.ui.0.window.get_scrolled()
    }
    /// Colour of the hero block, next to its left edge.
    fn accent(&self) -> [u8; 3] {
        let size = self.window.size();
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(size.width, size.height);
        self.window.request_redraw();
        self.window.draw_if_needed(|r| {
            r.render(buffer.make_mut_slice(), size.width as usize);
        });
        let p = buffer.as_slice()[(120 * size.width + 236 + 28 + 6) as usize];
        [p.r, p.g, p.b]
    }
}

#[test]
fn page_stays_on_the_device_it_opened_with() {
    let mut rig = Rig::new(vec![pro(Link::Connected), max(Link::Disconnected)]);
    assert_eq!(rig.page(), PRO);
    // The engine sorts differently now, nobody clicked a card.
    rig.state(vec![max(Link::Connected), pro(Link::Connected)]);
    assert_eq!(rig.page(), PRO);
    assert_eq!(rig.ui.0.shown.borrow().devices[0].addr, PRO);
    rig.state(vec![max(Link::Connected), pro(Link::Disconnected)]);
    assert_eq!(rig.page(), PRO);
    rig.ui.0.input(Key::AutoConnect as i32, Input::Toggle(false));
    assert!(matches!(&rig.sent()[..], [Command::SetDeviceConfig(a, _)] if a == PRO));
    // Opened again it starts with the connected one.
    rig.ui.hide();
    rig.ui.show(None);
    assert_eq!(rig.page(), MAX);
}

#[test]
fn page_follows_while_devices_are_still_being_found() {
    let mut rig = Rig::new(vec![max(Link::Disconnected)]);
    rig.ui.0.settling.set(Some(Instant::now()));
    rig.state(vec![pro(Link::Connected), max(Link::Disconnected)]);
    assert_eq!(rig.page(), PRO);
}

#[test]
fn keys_scroll_and_another_page_starts_at_its_top() {
    let rig = Rig::new(vec![pro(Link::Connected), max(Link::Connected)]);
    rig.key(K::PageDown);
    let one = rig.scrolled();
    assert!(one > 300.0);
    rig.key(K::End);
    let end = rig.scrolled();
    assert!(end > one);
    rig.key(K::DownArrow);
    assert_eq!(rig.scrolled(), end);
    rig.key(K::Home);
    assert_eq!(rig.scrolled(), 0.0);
    rig.key(K::End);
    rig.ui.open_settings();
    rig.settle();
    assert_eq!(rig.scrolled(), 0.0);
    rig.ui.select(PRO);
    rig.settle();
    rig.key(K::End);
    rig.ui.select(MAX);
    rig.settle();
    assert_eq!(rig.scrolled(), 0.0);
}

#[test]
fn a_busy_button_keeps_the_focus() {
    let mut rig = Rig::new(vec![max(Link::OnHold)]);
    rig.key(K::Tab);
    rig.key(K::Tab);
    rig.key(K::Return);
    assert_eq!(rig.sent(), [Command::ConnectAnyway(MAX.into())]);
    rig.state(vec![max(Link::Connecting)]);
    rig.key(K::Return);
    assert_eq!(rig.sent(), []);
    rig.state(vec![max(Link::Connected)]);
    rig.key(K::Return);
    assert_eq!(rig.sent(), [Command::Disconnect(MAX.into())]);
}

#[test]
fn rename_gives_the_focus_back() {
    let mut rig = Rig::new(vec![max(Link::Connected)]);
    // Tab until Return opens the name field, which then takes text.
    let mut tabs = 0;
    loop {
        rig.key(K::Tab);
        tabs += 1;
        assert!(tabs < 60, "no Rename button");
        if tabs <= 4 {
            continue; // the sidebar, where Return would disconnect
        }
        rig.key(K::Return);
        rig.key("Z");
        rig.key(K::Return);
        if rig.sent().contains(&Command::Rename(MAX.into(), "Z".into())) {
            break;
        }
        // Return may have pressed something that opened another page.
        rig.ui.select(MAX);
        rig.settle();
    }
    // Still on the button: Return starts over, Escape cancels and comes back too.
    rig.key(K::Return);
    rig.key("Y");
    rig.key(K::Escape);
    assert_eq!(rig.sent(), []);
    rig.key(K::Return);
    rig.key("X");
    rig.key(K::Return);
    assert_eq!(rig.sent(), [Command::Rename(MAX.into(), "X".into())]);
}

#[test]
fn accent_fades_over() {
    let rig = Rig::new(vec![pro(Link::Connected), max(Link::Connected)]);
    let blue = rig.accent();
    assert_eq!(blue, [0x2f, 0x4b, 0xf0]);
    rig.ui.select(MAX);
    rig.accent();
    rig.pass(75);
    let between = rig.accent();
    rig.settle();
    let orange = rig.accent();
    assert_eq!(orange, [0xff, 0x8a, 0x3d]);
    assert!(between != blue && between != orange, "{between:?}");
    assert!(!rig.window.has_active_animations());
}
