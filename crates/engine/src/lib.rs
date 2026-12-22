//! All decisions live here: state, policy, persistence.
//!
//! One task owns everything. Each step takes one event, mutates `Engine`, and leaves its commands in an
//! outbox; the loop below then publishes the state and sends them. That keeps policy synchronous, and is
//! what lets us get state.json onto disk before a device is blocked.
use model::*;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout, timeout_at},
};

mod battery;
mod device;
mod engine;
mod guard;
mod policy;
mod store;
#[cfg(test)]
mod tests;

use engine::{Beacon, Engine};

/// How long shutdown waits for BlueZ to confirm that our blocks are gone.
const UNBLOCK_WAIT: Duration = Duration::from_millis(2500);
/// And then for both ports to finish what they were asked last (volume back up, sensor off).
const DRAIN_WAIT: Duration = Duration::from_millis(500);

pub struct Ports {
    pub bt_tx: mpsc::UnboundedSender<BtCommand>,
    pub bt_rx: mpsc::UnboundedReceiver<BtEvent>,
    pub audio_tx: mpsc::UnboundedSender<AudioCommand>,
    pub audio_rx: mpsc::UnboundedReceiver<AudioEvent>,
}

#[derive(Clone)]
pub struct Paths {
    /// config.toml
    pub config: PathBuf,
    /// state.json, mode 0600: keys, last battery, devices we have blocked.
    pub state: PathBuf,
}

impl Paths {
    /// XDG locations under `aerotyne/`.
    pub fn default_locations() -> Self {
        let base = |var: &str, fallback: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()) // the spec says to ignore relative paths
                .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback))
                .join("aerotyne")
        };
        Self {
            config: base("XDG_CONFIG_HOME", ".config").join("config.toml"),
            state: base("XDG_STATE_HOME", ".local/state").join("state.json"),
        }
    }
}

#[derive(Clone)]
pub struct Handle {
    pub commands: mpsc::UnboundedSender<Command>,
    pub state: watch::Receiver<Arc<AppState>>,
    pub notices: broadcast::Sender<Notice>,
}

/// Returns immediately with a state already filled from disk, so the UI has content at once.
/// The join handle finishes after `shutdown` fires and everything we blocked is unblocked.
/// Keep the bt backend alive until then. Dropping the shutdown sender counts as firing it.
pub fn spawn(ports: Ports, paths: Paths, shutdown: oneshot::Receiver<()>) -> (Handle, tokio::task::JoinHandle<()>) {
    spawn_with(ports, paths, shutdown, Beacon::default())
}

fn spawn_with(
    ports: Ports,
    paths: Paths,
    shutdown: oneshot::Receiver<()>,
    beacon: Beacon,
) -> (Handle, tokio::task::JoinHandle<()>) {
    let engine = Engine::new(store::load_config(&paths.config), store::load_state(&paths.state), beacon);
    let (state_tx, state) = watch::channel(Arc::new(engine.snapshot()));
    let (commands, cmd_rx) = mpsc::unbounded_channel();
    let (notices, _) = broadcast::channel(64);
    let handle = Handle { commands, state, notices: notices.clone() };
    let (writer, writer_task) = store::Writer::spawn(paths);
    let runner = Runner {
        engine,
        bt_tx: ports.bt_tx,
        audio_tx: ports.audio_tx,
        state_tx,
        notices,
        writer,
    };
    let join = tokio::spawn(async move {
        runner.run(cmd_rx, ports.bt_rx, ports.audio_rx, shutdown).await;
        // The runner, and with it the last sender, is gone: this waits for pending writes only.
        let _ = writer_task.await;
    });
    (handle, join)
}

struct Runner {
    engine: Engine,
    bt_tx: mpsc::UnboundedSender<BtCommand>,
    audio_tx: mpsc::UnboundedSender<AudioCommand>,
    state_tx: watch::Sender<Arc<AppState>>,
    notices: broadcast::Sender<Notice>,
    writer: store::Writer,
}

impl Runner {
    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<Command>,
        mut bt_rx: mpsc::UnboundedReceiver<BtEvent>,
        mut audio_rx: mpsc::UnboundedReceiver<AudioEvent>,
        mut shutdown: oneshot::Receiver<()>,
    ) {
        let (mut cmd_open, mut bt_open, mut audio_open) = (true, true, true);
        loop {
            let deadline = self.engine.next_deadline();
            tokio::select! {
                _ = &mut shutdown => break,
                c = cmd_rx.recv(), if cmd_open => match c {
                    Some(c) => { self.engine.begin(Instant::now()); self.engine.command(c) }
                    None => cmd_open = false,
                },
                e = bt_rx.recv(), if bt_open => match e {
                    Some(e) => { self.engine.begin(Instant::now()); self.engine.bt_event(e) }
                    None => bt_open = false,
                },
                e = audio_rx.recv(), if audio_open => match e {
                    Some(e) => { self.engine.begin(Instant::now()); self.engine.audio_event(e) }
                    None => audio_open = false,
                },
                _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.engine.begin(Instant::now());
                }
            }
            self.engine.finish();
            self.flush().await;
        }

        self.engine.begin(Instant::now());
        self.engine.close();
        self.flush().await;
        let give_up = Instant::now() + UNBLOCK_WAIT;
        while bt_open && self.engine.waiting_for_unblock() {
            match timeout_at(give_up, bt_rx.recv()).await {
                Ok(Some(e)) => {
                    self.engine.begin(Instant::now());
                    self.engine.bt_event(e);
                    self.flush().await;
                }
                Ok(None) => bt_open = false,
                Err(_) => {
                    log::warn!("bluetooth did not confirm every unblock; will retry on next start");
                    break;
                }
            }
        }
        if self.engine.config_unsaved() {
            self.writer.config(self.engine.config_file());
        }
        self.writer.state(self.engine.state_file());

        // Both ports carry on until their queue is empty, then close the event channel.
        let Self { bt_tx, audio_tx, .. } = self;
        drop((bt_tx, audio_tx));
        let bt = async { while bt_open && bt_rx.recv().await.is_some() {} };
        let audio = async { while audio_open && audio_rx.recv().await.is_some() {} };
        let _ = timeout(DRAIN_WAIT, async { tokio::join!(bt, audio) }).await;
    }

    async fn flush(&mut self) {
        let snapshot = self.engine.snapshot();
        self.state_tx.send_if_modified(|cur| {
            let changed = **cur != snapshot;
            if changed {
                *cur = Arc::new(snapshot);
            }
            changed
        });
        let out = self.engine.take_outbox();
        for n in out.notices {
            let _ = self.notices.send(n);
        }
        for c in out.audio {
            let _ = self.audio_tx.send(c);
        }
        if self.engine.config_due() {
            self.writer.config(self.engine.config_file());
        }
        if self.engine.state_due() {
            self.writer.state(self.engine.state_file());
        }
        // Once a device is blocked, only state.json tells a later run that the block is ours. So no record,
        // no block. Everything queued before the block does not have to wait for the disk.
        let mut recorded = None;
        for c in out.bt {
            if let BtCommand::SetBlocked(addr, true) = &c {
                if recorded.is_none() {
                    recorded = Some(self.writer.state_durable(self.engine.state_file()).await);
                }
                if recorded == Some(false) {
                    log::error!("cannot save state, so not blocking");
                    self.engine.block_abandoned(addr);
                    continue;
                }
            }
            let _ = self.bt_tx.send(c);
        }
    }
}
