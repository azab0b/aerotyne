//! The Slint side: turns a [`View`] into premultiplied pixels.
use crate::art::{self, Art};
use crate::view::{self, View};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, PlatformError, VecModel};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

slint::include_modules!();

/// Gap between card and surface edge, in logical pixels. Matches popup.slint.
pub const MARGIN: u32 = 24;
const CARD_WIDTH: u32 = 340;
pub const WIDTH: u32 = CARD_WIDTH + 2 * MARGIN;

/// What the user did to the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Dismiss,
    Accept,
}

struct Headless {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

pub struct Card {
    window: Rc<MinimalSoftwareWindow>,
    ui: Popup,
    press: Rc<Cell<Option<Press>>>,
    art: Vec<Art>,
    scale: f32,
    /// Logical height of the surface.
    height: u32,
    pointer: Cell<Option<LogicalPosition>>,
    pub pixels: Vec<PremultipliedRgbaColor>,
    pub size: (u32, u32),
}

impl Card {
    /// Only once per thread: Slint keeps its platform for good.
    pub fn new(scale: f32) -> Result<Self, PlatformError> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let platform = Headless {
            window: window.clone(),
            start: Instant::now(),
        };
        slint::platform::set_platform(Box::new(platform))
            .map_err(|e| PlatformError::Other(e.to_string()))?;
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        let ui = Popup::new()?;
        let press = Rc::new(Cell::new(None));
        let set = |p| {
            let press = press.clone();
            move || press.set(Some(p))
        };
        ui.on_dismiss(set(Press::Dismiss));
        ui.on_accept(set(Press::Accept));
        ui.show()?;
        Ok(Self {
            window,
            ui,
            press,
            art: vec![],
            scale,
            height: 0,
            pointer: Cell::new(None),
            pixels: vec![],
            size: (0, 0),
        })
    }

    pub fn set_view(&mut self, view: &View) {
        let ui = &self.ui;
        ui.set_heading(view.title.as_str().into());
        ui.set_detail(view.detail.as_str().into());
        ui.set_art_dim(view.dim);
        ui.set_accent(match view.accent {
            view::Accent::InEar => Accent::InEar,
            view::Accent::Headset => Accent::Headset,
            view::Accent::Hold => Accent::Hold,
        });
        let bars: Vec<Bar> = view
            .bars
            .iter()
            .map(|b| Bar {
                percent: b.percent.into(),
                label: b.label.as_str().into(),
                low: b.tone == view::Tone::Low,
            })
            .collect();
        ui.set_bars(ModelRc::new(VecModel::from(bars)));
        let (secondary, primary) = view
            .action
            .as_ref()
            .map_or(("", ""), |a| (a.dismiss, a.accept));
        ui.set_secondary(secondary.into());
        ui.set_primary(primary.into());
        if self.art != view.art {
            self.art.clone_from(&view.art);
            self.load_art();
        }
        self.layout();
    }

    pub fn set_scale(&mut self, scale: f32) {
        if self.scale != scale {
            self.scale = scale;
            self.window.dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            self.load_art();
            self.layout();
        }
    }

    fn load_art(&self) {
        let scale = self.scale;
        // Decoding takes a few milliseconds each, so do the pictures side by side.
        let art: Vec<_> = std::thread::scope(|s| {
            let jobs: Vec<_> = self
                .art
                .iter()
                .map(|a| s.spawn(move || a.load(scale)))
                .collect();
            jobs.into_iter()
                .filter_map(|j| j.join().ok())
                .map(art::to_slint)
                .collect()
        });
        self.ui.set_art(ModelRc::new(VecModel::from(art)));
    }

    fn layout(&mut self) {
        // Slint creates the items of `for` and `if` lazily, on input or while drawing. Without
        // them the height below would be that of the previous view.
        self.dispatch(match self.pointer.get() {
            Some(position) => WindowEvent::PointerMoved { position },
            None => WindowEvent::PointerExited,
        });
        // A multiple of four logical pixels is a whole number of device pixels at every
        // quarter scale, so the compositor never has to resample.
        let height = self.ui.get_card_height().ceil() as u32 + 2 * MARGIN;
        self.height = height.next_multiple_of(4);
        self.size = (device(WIDTH, self.scale), device(self.height, self.scale));
        self.window
            .set_size(PhysicalSize::new(self.size.0, self.size.1));
        self.window.request_redraw();
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Logical size the surface needs.
    pub fn surface_size(&self) -> (u32, u32) {
        (WIDTH, self.height)
    }

    /// Logical x, y, width, height of the card within the surface.
    pub fn bounds(&self) -> (i32, i32, i32, i32) {
        let height = self.ui.get_card_height().ceil() as i32;
        let margin = MARGIN as i32;
        (
            margin,
            self.height as i32 - margin - height,
            CARD_WIDTH as i32,
            height,
        )
    }

    /// Repaints `pixels` if anything changed.
    pub fn render(&mut self) -> bool {
        slint::platform::update_timers_and_animations();
        let (w, h) = self.size;
        let pixels = &mut self.pixels;
        self.window.draw_if_needed(|renderer| {
            pixels.clear();
            pixels.resize((w * h) as usize, PremultipliedRgbaColor::default());
            renderer.render(pixels, w as usize);
        })
    }

    /// Whether the pointer is over a button.
    pub fn over_button(&self) -> bool {
        self.ui.get_over_button()
    }

    pub fn pointer_moved(&self, position: (f64, f64)) {
        let position = self.point(position);
        self.dispatch(WindowEvent::PointerMoved { position });
    }

    pub fn pointer_left(&self) {
        self.pointer.set(None);
        self.dispatch(WindowEvent::PointerExited);
    }

    /// Returns what a completed click meant.
    pub fn pointer_button(&self, position: (f64, f64), down: bool) -> Option<Press> {
        let position = self.point(position);
        let button = PointerEventButton::Left;
        self.dispatch(match down {
            true => WindowEvent::PointerPressed { position, button },
            false => WindowEvent::PointerReleased { position, button },
        });
        self.press.take()
    }

    fn point(&self, (x, y): (f64, f64)) -> LogicalPosition {
        let position = LogicalPosition::new(x as f32, y as f32);
        self.pointer.set(Some(position));
        position
    }

    fn dispatch(&self, event: WindowEvent) {
        self.window.dispatch_event(event);
        // Runs the `changed` handlers behind `over_button`.
        slint::platform::update_timers_and_animations();
    }
}

/// Logical to device pixels, rounded the way wp_fractional_scale asks for.
pub fn device(logical: u32, scale: f32) -> u32 {
    (logical as f32 * scale).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shots::samples;

    fn view(name: &str) -> View {
        let (_, notice, device) = samples().into_iter().find(|s| s.0 == name).unwrap();
        View::new(&notice, &device)
    }

    #[test]
    fn height_follows_the_view_and_clicks_land() {
        let mut card = Card::new(1.25).unwrap();
        let mut height = |name| {
            card.set_view(&view(name));
            card.surface_size().1
        };
        let plain = height("connected");
        let empty = height("connected-no-battery");
        let nearby = height("nearby");
        assert!(empty < plain && plain < nearby);
        assert_eq!(height("connected"), plain);
        height("nearby");

        let (x, y, w, h) = card.bounds();
        let click = |dx: i32, dy: i32| {
            let at = ((x + dx) as f64, (y + dy) as f64);
            assert_eq!(card.pointer_button(at, true), None);
            card.pointer_button(at, false)
        };
        assert_eq!(click(w - 80, h - 40), Some(Press::Accept));
        assert!(card.over_button());
        assert_eq!(click(80, h - 40), Some(Press::Dismiss));
        assert_eq!(click(w / 2, 100), Some(Press::Dismiss));
        assert!(!card.over_button());

        // Transparent corners, opaque middle, whole device pixels at 1.25.
        assert!(card.render() && !card.render());
        assert_eq!(card.size, (485, card.surface_size().1 * 5 / 4));
        assert_eq!(card.pixels[0].alpha, 0);
        assert_eq!(card.pixels[(card.size.1 / 2 * card.size.0 + card.size.0 / 2) as usize].alpha, 255);
    }
}
