//! Renders the window in many states to PNG files, without a display:
//! `cargo run -p aerotyne-ui --example gallery -- <output dir> [scale] [name filter]`
#[path = "fake/mod.rs"]
mod fake;

use aerotyne_ui::Ui;
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent, software_renderer as sw};
use std::{cell::Cell, path::Path, rc::Rc, sync::Arc, time::Duration};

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

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("output directory");
    let scale: f32 = args.next().map_or(Ok(1.25), |s| s.parse())?;
    let filter = args.next().unwrap_or_default();
    std::fs::create_dir_all(&dir)?;

    let window = sw::MinimalSoftwareWindow::new(sw::RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(Headless { window: window.clone(), clock: clock.clone() }))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });

    for shot in fake::shots().into_iter().filter(|s| s.name.contains(&filter)) {
        let (commands, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let ui = Ui::new(commands)?;
        window.set_size(slint::LogicalSize::new(shot.width, shot.height));
        ui.set_state(Arc::new(shot.state));
        ui.show(None);
        if let Some(addr) = shot.select {
            ui.select(addr);
        }
        if shot.settings {
            ui.open_settings();
        }
        let settle = || {
            for _ in 0..4 {
                clock.set(clock.get() + Duration::from_millis(400));
                slint::platform::update_timers_and_animations();
                window.draw_if_needed(|_| {});
            }
        };
        settle();
        for event in shot.events {
            window.dispatch_event(event);
            settle();
        }
        while let Ok(c) = sent.try_recv() {
            println!("{}: sent {c:?}", shot.name);
        }

        let size = window.size();
        let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(size.width, size.height);
        window.request_redraw();
        let started = std::time::Instant::now();
        window.draw_if_needed(|r| {
            r.render(buffer.make_mut_slice(), size.width as usize);
        });
        println!("{}: {}x{} painted in {:?}", shot.name, size.width, size.height, started.elapsed());
        image::save_buffer(Path::new(&dir).join(format!("{}.png", shot.name)), buffer.as_bytes(),
            size.width, size.height, image::ColorType::Rgb8)?;
        ui.hide();
    }
    Ok(())
}
