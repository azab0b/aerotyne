//! Corner popup, runs as its own short-lived process: `aerotyne popup`.
//! stdin: one JSON `(Notice, DeviceState)` per line, later lines update the popup in place.
//! stdout: one JSON `Command` per line for button presses. EOF on stdin closes the popup.
//!
//! [`run`] fails with [`Unsupported`] (use `err.downcast_ref()`) when this desktop cannot show
//! the popup. The process should then exit with [`EXIT_UNSUPPORTED`], so that its parent knows
//! to send a plain notification instead.
use model::{Command, DeviceState, Notice};
use smithay_client_toolkit::reexports::calloop::channel::Sender;
use std::io::{self, BufRead, Read, Write};

mod art;
mod card;
mod fonts;
mod life;
#[doc(hidden)]
pub mod shots;
mod surface;
mod view;

/// Exit code for [`Unsupported`].
pub const EXIT_UNSUPPORTED: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// X11, or no display at all.
    NoWayland,
    /// GNOME, for one.
    NoLayerShell,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoWayland => "no Wayland display",
            Self::NoLayerShell => "the compositor has no layer shell",
        })
    }
}

impl std::error::Error for Unsupported {}

pub fn run() -> anyhow::Result<()> {
    surface::run()
}

type Update = (Notice, DeviceState);

/// Longest line worth parsing. A device with full heart rate history is about 5 kB.
const MAX_LINE: u64 = 1 << 20;

/// Reads stdin on its own thread, because it may be a plain file, which cannot be polled.
/// Dropping the sender at the end is what tells the event loop to close.
fn spawn_reader(sender: Sender<Update>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            read_updates(io::stdin().lock(), |update| sender.send(update).is_ok());
        })?;
    Ok(())
}

fn read_updates(mut input: impl BufRead, mut emit: impl FnMut(Update) -> bool) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) => return log::warn!("reading stdin: {e}"),
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(update) => {
                if !emit(update) {
                    return;
                }
            }
            // Position only: the line itself holds personal data.
            Err(e) => log::warn!("bad popup update at column {}", e.column()),
        }
    }
}

fn send(command: &Command) {
    let result = serde_json::to_string(command)
        .map_err(io::Error::from)
        .and_then(|json| {
            let mut out = io::stdout().lock();
            writeln!(out, "{json}")?;
            out.flush()
        });
    if let Err(e) = result {
        log::warn!("sending a command: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_lines_are_skipped() {
        let good = serde_json::to_string(&(Notice::Nearby("A".into()), DeviceState::default()));
        let input = format!("nonsense\n\n{{}}\n{}\n[1", good.unwrap());
        let mut got = vec![];
        read_updates(input.as_bytes(), |(n, _)| {
            got.push(n);
            true
        });
        assert_eq!(got, [Notice::Nearby("A".into())]);
    }
}
