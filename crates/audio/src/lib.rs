//! PulseAudio/PipeWire cards and sinks, plus MPRIS players.
//!
//! ```text
//!   AudioCommand ─▶ router ─┬─▶ pulse thread (libpulse main loop) ─┬─▶ AudioEvent
//!                           └─▶ mpris task (session bus)          ─┘
//! ```
//! Both sides sleep until something happens: there are no polling timers.
use model::*;
use tokio::sync::mpsc;

mod cards;
mod mpris;
mod players;
mod pulse;

/// Spawns the backend on the current tokio runtime. Returns at once; reconnects by itself.
///
/// To quit cleanly, drop the sender and read events until `None` (give up after a second or so):
/// by then a ducked volume has been restored.
pub fn spawn() -> (mpsc::UnboundedSender<AudioCommand>, mpsc::UnboundedReceiver<AudioEvent>) {
    let (command_tx, mut commands) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (mpris_tx, mpris_rx) = mpsc::unbounded_channel();

    let pulse = pulse::spawn(None, event_tx.clone());
    tokio::spawn(mpris::run(None, mpris_rx, event_tx));
    tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            use AudioCommand::*;
            match command {
                PausePlayers | ResumePlayers | ForgetPaused => {
                    let _ = mpris_tx.send(command);
                }
                SetProfile(..) | SetVolume(..) | MakeDefault(_) | Release(_) | Duck(..) => {
                    if let Some(pulse) = &pulse {
                        pulse.send(command);
                    }
                }
            }
        }
    });
    (command_tx, event_rx)
}
