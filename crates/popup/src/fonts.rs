//! Font discovery is the slowest part of the first frame, so it runs while Wayland connects.
use slint::fontique_012::fontique::{Collection, CollectionOptions};
use std::thread::JoinHandle;

pub struct Fonts(Option<JoinHandle<Collection>>);

pub fn prefetch() -> Fonts {
    let scan = || {
        Collection::new(CollectionOptions {
            shared: true,
            system_fonts: true,
        })
    };
    Fonts(std::thread::Builder::new().spawn(scan).ok())
}

impl Fonts {
    /// Before the first component exists. If anything fails, Slint does its own search.
    pub fn supply(self) {
        if let Some(fonts) = self.0.and_then(|t| t.join().ok())
            && let Err(e) = slint::fontique_012::set_shared_collection(fonts)
        {
            log::debug!("fonts: {e}");
        }
    }
}
