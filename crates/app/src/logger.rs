//! Stderr logger. `AEROTYNE_LOG=debug` (or trace, warn, ...) changes the level.
use log::{LevelFilter, Log, Metadata, Record};

struct Stderr(LevelFilter);

impl Log for Stderr {
    fn enabled(&self, m: &Metadata) -> bool {
        // Other people's crates only get to speak when something is wrong.
        let limit = match m.target() {
            t if t.starts_with("aerotyne") => self.0,
            // Warns on every raise that Wayland has no "unminimize".
            t if t.starts_with("winit") => LevelFilter::Error.min(self.0),
            _ => LevelFilter::Warn.min(self.0),
        };
        m.level() <= limit
    }
    fn log(&self, r: &Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{:<5} {}: {}", r.level(), r.target(), r.args());
        }
    }
    fn flush(&self) {}
}

pub fn init() {
    let level = std::env::var("AEROTYNE_LOG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(LevelFilter::Info);
    if log::set_boxed_logger(Box::new(Stderr(level))).is_ok() {
        log::set_max_level(level);
    }
}
