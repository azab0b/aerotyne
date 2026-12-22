//! The long-running process: Slint on the main thread, everything else on a small tokio runtime.
use crate::instance::Instance;
use crate::ipc::{self, Front};
use crate::{autostart, demo, doctor, logger, notices, tray};
use anyhow::{Context, Result};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use ui::UiRequest;

/// The engine unblocks held devices on the way out. Do not let a stuck bluetoothd keep us alive.
const ENGINE_CAP: Duration = Duration::from_secs(4);
/// After that, a window that does not close gets no more time.
const UI_CAP: Duration = Duration::from_secs(1);

pub struct Options {
    pub visible: bool,
    pub demo: bool,
    pub headless: bool,
}

/// A one-way switch everybody can wait for.
#[derive(Clone)]
pub struct Shutdown(Arc<watch::Sender<bool>>);

impl Shutdown {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
    pub fn trigger(&self) {
        self.0.send_replace(true);
    }
    pub async fn wait(&self) {
        // Cannot fail: we hold a sender.
        let _ = self.0.subscribe().wait_for(|down| *down).await;
    }
}

pub fn run(instance: Instance, options: Options) -> Result<u8> {
    logger::init();
    // Slint's D-Bus library starts a tokio runtime of its own with a thread per core. One will do.
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("TOKIO_WORKER_THREADS", "1") };
    let Instance { listener, socket, lock } = instance;
    listener.set_nonblocking(true)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("aerotyne")
        .enable_all()
        .build()
        .context("cannot start the runtime")?;
    let shutdown = Shutdown::new();
    let demo_dir = options.demo.then(demo::Dir::create).transpose()?;

    let guard = runtime.enter();
    watch_signals(shutdown.clone())?;

    let paths = match &demo_dir {
        Some(dir) => dir.paths(),
        None => engine::Paths::default_locations(),
    };
    let ((bt_tx, bt_rx), (audio_tx, audio_rx)) =
        if options.demo { demo::spawn() } else { (bt::spawn(), audio::spawn()) };
    let (stop_engine, engine_stopped) = oneshot::channel();
    let (engine, engine_task) =
        engine::spawn(engine::Ports { bt_tx, bt_rx, audio_tx, audio_rx }, paths, engine_stopped);

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let ui = (!options.headless).then(|| ui_tx.clone());
    let (popup_tx, popup_rx) = mpsc::unbounded_channel();
    let front = Front {
        engine: engine.clone(),
        ui: ui.clone(),
        popup: popup_tx,
        shutdown: shutdown.clone(),
        watchers: Default::default(),
    };

    let server = tokio::spawn(ipc::serve(tokio::net::UnixListener::from_std(listener)?, front));
    let tray = tokio::spawn(tray::run(engine.clone(), ui.clone(), shutdown.clone()));
    let notices = tokio::spawn(notices::run(engine.clone(), engine.notices.subscribe(), ui, popup_rx, shutdown.clone()));
    if !options.demo {
        tokio::spawn(autostart::run(engine.clone()));
        tokio::spawn(warn_about_old_app(engine.notices.clone()));
    }

    // Runs on the workers, so held devices are let go even when the window hangs.
    let (stopped_tx, stopped) = oneshot::channel();
    let stopping = shutdown.clone();
    tokio::spawn(async move {
        let mut engine_task = engine_task;
        let mut code = 0;
        tokio::select! {
            () = stopping.wait() => {}
            result = &mut engine_task => {
                log::error!("the engine stopped by itself: {result:?}");
                code = crate::EXIT_FAILED;
                stopping.trigger();
            }
        }
        // First, so a click from now on waits for our lock and starts afresh.
        server.abort();
        let _ = std::fs::remove_file(&socket);
        let _ = ui_tx.send(UiRequest::Quit);
        let _ = stop_engine.send(());
        if !engine_task.is_finished() && tokio::time::timeout(ENGINE_CAP, engine_task).await.is_err() {
            log::warn!("Bluetooth did not finish cleaning up in time");
        }
        let _ = tokio::time::timeout(UI_CAP, async { (notices.await, tray.await) }).await;
        let _ = stopped_tx.send(code);
        tokio::time::sleep(UI_CAP).await;
        log::warn!("the window did not close in time");
        std::process::exit(code.into());
    });
    drop(guard);

    let mut failure = None;
    if !options.headless {
        let ports = ui::Ports { state: engine.state.clone(), commands: engine.commands.clone(), requests: ui_rx };
        // A panic in the UI must not skip the clean-up below.
        match catch_unwind(AssertUnwindSafe(|| ui::run(ports, options.visible))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failure = Some(e.context("the window failed")),
            Err(_) => failure = Some(anyhow::anyhow!("the window crashed")),
        }
        shutdown.trigger();
    }
    let code = runtime.block_on(stopped).unwrap_or(crate::EXIT_FAILED);
    runtime.shutdown_timeout(Duration::from_millis(200));
    drop(demo_dir);
    drop(lock);
    failure.map_or(Ok(code), Err)
}

fn watch_signals(shutdown: Shutdown) -> Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = hup.recv() => {}
        }
        shutdown.trigger();
    });
    Ok(())
}

/// Two programs steering the same AirPods undo each other's work. Only say so; it is not ours to stop.
async fn warn_about_old_app(notices: tokio::sync::broadcast::Sender<model::Notice>) {
    let old = tokio::task::spawn_blocking(doctor::old_app_pid).await.ok().flatten();
    if let Some(pid) = old {
        log::warn!("LibrePods is also running (pid {pid}). Quit it, or the two will fight over your AirPods");
        let _ = notices.send(model::Notice::Error(
            String::new(),
            "LibrePods is still running. Quit it so the two do not fight over your AirPods.".into(),
        ));
    }
}
