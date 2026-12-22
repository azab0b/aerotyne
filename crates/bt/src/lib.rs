//! BlueZ over D-Bus plus the AAP L2CAP session.
//!
//! One actor (`actor`) owns all state and never waits for a reply: anything that can take time
//! runs in its own task (`ops` per device, `scan`, `session` per connected device).
mod actor;
mod battery;
mod bluez;
mod ops;
mod scan;
mod session;
#[cfg(test)]
mod tests;
pub mod transport;

use model::*;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use transport::{L2cap, Transport};

/// Where the backend touches the outside world. `Default` is the real thing.
#[derive(Clone)]
pub struct Config {
    /// D-Bus address; None is the system bus.
    pub bus: Option<String>,
    pub transport: Arc<dyn Transport>,
    /// Used to lift a soft block (which is how Plasma turns Bluetooth off) on `PowerOn`.
    pub rfkill: Option<PathBuf>,
    pub timing: Timing,
}

#[derive(Clone, Debug)]
pub struct Timing {
    /// Limit for `Device1.Connect`.
    pub connect: Duration,
    /// Limit for opening the L2CAP channel.
    pub channel: Duration,
    /// Wait for each handshake ack before going on without it.
    pub ack: Duration,
    /// Wait for any packet at all after the handshake before giving up on the channel.
    pub first_packet: Duration,
    /// First retry delay; doubles up to 16 times this.
    pub retry: Duration,
    /// How long a vanished device may take to come back before it counts as removed.
    pub removal_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(25),
            channel: Duration::from_secs(10),
            ack: Duration::from_secs(1),
            first_packet: Duration::from_secs(5),
            retry: Duration::from_secs(1),
            removal_grace: Duration::from_secs(2),
        }
    }
}

impl Timing {
    /// Delay before retry number `failures` (1-based).
    fn backoff(&self, failures: u32) -> Duration {
        self.retry * (1 << failures.saturating_sub(1).min(4))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bus: None,
            transport: Arc::new(L2cap),
            rfkill: Some("/dev/rfkill".into()),
            timing: Timing::default(),
        }
    }
}

/// Spawns the backend on the current tokio runtime. Returns at once; survives bluetoothd
/// being absent or restarting. Dropping the sender stops it: commands already sent are still
/// carried out (for a few seconds at most), then the event channel closes.
pub fn spawn() -> (mpsc::UnboundedSender<BtCommand>, mpsc::UnboundedReceiver<BtEvent>) {
    spawn_with(Config::default())
}

pub fn spawn_with(
    config: Config,
) -> (mpsc::UnboundedSender<BtCommand>, mpsc::UnboundedReceiver<BtEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    tokio::spawn(actor::run(config, cmd_rx, event_tx));
    (cmd_tx, event_rx)
}
