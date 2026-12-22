//! The popup on its own, exactly as `aerotyne popup` runs it, with the log on stderr.
struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        if record.target().starts_with("aerotyne") {
            eprintln!("{}: {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    let _ = log::set_logger(&Stderr);
    log::set_max_level(log::LevelFilter::Debug);
    if let Err(e) = aerotyne_popup::run() {
        eprintln!("{e:#}");
        std::process::exit(match e.downcast_ref::<aerotyne_popup::Unsupported>() {
            Some(_) => aerotyne_popup::EXIT_UNSUPPORTED,
            None => 1,
        });
    }
}
