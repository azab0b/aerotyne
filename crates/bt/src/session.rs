//! AAP session of one connected device: open, handshake, exchange packets, reopen.
use crate::{
    Timing,
    transport::{RECEIVE_MTU, SeqPacket, Transport},
};
use model::*;
use proto::{Encoder, SessionStep};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};

/// Attempts in a row without a lasting session before giving up until the next connection.
const MAX_FAILURES: u32 = 8;
/// A session this long clears the failure count.
const LASTING: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long commands sent just before a stop get to reach the device.
const LINGER: Duration = Duration::from_millis(200);
/// Answers to handshake acks that arrive after we stopped waiting for them.
const LATE_ACKS: u8 = 4;

/// Runs until dropped or stopped.
pub(crate) struct Session {
    pub path: String,
    commands: mpsc::UnboundedSender<AapCommand>,
    up: Arc<AtomicBool>,
    _stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

pub(crate) struct Peer {
    pub path: String,
    pub adapter: String,
    pub addr: Addr,
}

impl Session {
    /// `previous` is the task of an earlier session with this device; its last event goes first.
    pub fn start(
        peer: Peer,
        transport: Arc<dyn Transport>,
        timing: Timing,
        events: mpsc::UnboundedSender<BtEvent>,
        previous: Option<JoinHandle<()>>,
    ) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let up = Arc::new(AtomicBool::new(false));
        let path = peer.path.clone();
        let worker = Worker { peer, transport, timing, events, up: up.clone(), commands: command_rx };
        let task = tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            worker.run(stopped).await;
        });
        Self { path, commands, up, _stop: stop, task }
    }

    /// False when there is no session to send on.
    pub fn send(&self, command: AapCommand) -> bool {
        self.up.load(Ordering::Acquire) && self.commands.send(command).is_ok()
    }

    pub fn stop(self) -> JoinHandle<()> {
        self.task
    }
}

struct Worker {
    peer: Peer,
    transport: Arc<dyn Transport>,
    timing: Timing,
    events: mpsc::UnboundedSender<BtEvent>,
    up: Arc<AtomicBool>,
    commands: mpsc::UnboundedReceiver<AapCommand>,
}

impl Worker {
    async fn run(mut self, stopped: oneshot::Receiver<()>) {
        let up = self.up.clone();
        let stopped = async move {
            let _ = stopped.await;
            if up.load(Ordering::Acquire) {
                sleep(LINGER).await;
            }
        };
        tokio::select! {
            biased;
            () = stopped => {}
            () = self.keep_open() => {}
        }
        self.down();
    }

    fn down(&self) -> bool {
        let was_up = self.up.swap(false, Ordering::AcqRel);
        if was_up {
            self.emit(BtEvent::SessionDown(self.peer.addr.clone()));
        }
        was_up
    }

    fn emit(&self, event: BtEvent) {
        let _ = self.events.send(event);
    }

    async fn keep_open(&mut self) {
        let mut failures = 0;
        loop {
            let started = Instant::now();
            let connect = self.transport.connect(&self.peer.adapter, &self.peer.addr);
            let error = match timeout(self.timing.channel, connect).await {
                Ok(Ok(socket)) => Channel::new(&socket, self).drive().await,
                Ok(Err(e)) => e,
                Err(_) => io::ErrorKind::TimedOut.into(),
            };
            let was_up = self.down();
            if self.commands.is_closed() {
                return;
            }
            if was_up && started.elapsed() >= LASTING {
                failures = 0;
            }
            failures += 1;
            log::info!("AAP session with {} ended: {error}", self.peer.addr);
            if failures >= MAX_FAILURES {
                log::warn!("giving up on AAP with {} until it reconnects", self.peer.addr);
                self.emit(BtEvent::SessionFailed(self.peer.addr.clone()));
                return;
            }
            // Never reopen at once: when the whole link went down, BlueZ needs a moment to say so,
            // and connecting then would call the device back.
            sleep(self.timing.backoff(failures)).await;
        }
    }
}

/// One open channel.
struct Channel<'a> {
    socket: &'a SeqPacket,
    worker: &'a mut Worker,
    encoder: Encoder,
    heard: bool,
    /// Events decoded before `SessionUp`, which has to come first.
    early: Option<Vec<AapEvent>>,
}

impl<'a> Channel<'a> {
    fn new(socket: &'a SeqPacket, worker: &'a mut Worker) -> Self {
        Self { socket, worker, encoder: Encoder::default(), heard: false, early: Some(Vec::new()) }
    }

    async fn drive(mut self) -> io::Error {
        match self.exchange().await {
            Ok(()) => io::Error::other("stopped"),
            Err(e) => e,
        }
    }

    async fn exchange(&mut self) -> io::Result<()> {
        self.handshake().await?;

        let mut late_acks = LATE_ACKS;
        let mut buf = [0; RECEIVE_MTU as usize];
        loop {
            tokio::select! {
                n = self.socket.recv(&mut buf) => match self.receive(&buf[..n?]) {
                    Some(step) if late_acks > 0 => {
                        late_acks -= 1;
                        self.answer(step).await?;
                    }
                    _ => {}
                },
                command = self.worker.commands.recv() => {
                    let Some(command) = command else { return Ok(()) };
                    self.command(&command).await?;
                }
            }
        }
    }

    /// Acks set the pace, but some firmware never sends them, so time does too.
    async fn handshake(&mut self) -> io::Result<()> {
        let ack = self.worker.timing.ack;
        self.send(&proto::HANDSHAKE).await?;
        if !self.wait_for(SessionStep::HandshakeAck, ack).await? {
            log::debug!("no handshake ack from {}", self.worker.peer.addr);
        }
        self.answer(SessionStep::HandshakeAck).await?;
        if !self.wait_for(SessionStep::FeaturesAck, ack).await? {
            log::debug!("no features ack from {}", self.worker.peer.addr);
        }
        self.answer(SessionStep::FeaturesAck).await?;
        let sensors = self.encoder.list_sensors();
        self.send(&sensors).await?;
        self.command(&AapCommand::RequestKeys).await?;

        if !self.heard {
            let mut buf = [0; RECEIVE_MTU as usize];
            let n = timeout(self.worker.timing.first_packet, self.socket.recv(&mut buf))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer to the handshake"))??;
            if let Some(step) = self.receive(&buf[..n]) {
                self.answer(step).await?;
            }
        }

        // Meant for an earlier channel.
        while self.worker.commands.try_recv().is_ok() {}
        let addr = self.worker.peer.addr.clone();
        self.worker.up.store(true, Ordering::Release);
        self.worker.emit(BtEvent::SessionUp(addr.clone()));
        for event in self.early.take().into_iter().flatten() {
            self.worker.emit(BtEvent::Aap(addr.clone(), event));
        }
        Ok(())
    }

    async fn wait_for(&mut self, wanted: SessionStep, limit: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + limit;
        let mut buf = [0; RECEIVE_MTU as usize];
        while let Ok(n) = timeout_at(deadline, self.socket.recv(&mut buf)).await {
            match self.receive(&buf[..n?]) {
                Some(step) if step == wanted => return Ok(true),
                // Its ack was late and our first go at the features came too early.
                Some(SessionStep::HandshakeAck) => self.answer(SessionStep::HandshakeAck).await?,
                _ => {}
            }
        }
        Ok(false)
    }

    async fn answer(&mut self, step: SessionStep) -> io::Result<()> {
        match step {
            SessionStep::HandshakeAck => self.send(&proto::set_features()).await,
            SessionStep::FeaturesAck => self.send(&proto::request_notifications()).await,
        }
    }

    fn receive(&mut self, packet: &[u8]) -> Option<SessionStep> {
        self.heard = true;
        let step = proto::session_step(packet);
        if step.is_none()
            && let Some(event) = proto::decode(packet)
        {
            if let AapEvent::Info { info, .. } = &event {
                self.encoder.firmware.clone_from(&info.firmware);
            }
            match &mut self.early {
                Some(early) => early.push(event),
                None => self.worker.emit(BtEvent::Aap(self.worker.peer.addr.clone(), event)),
            }
        }
        step
    }

    async fn command(&mut self, command: &AapCommand) -> io::Result<()> {
        for packet in self.encoder.encode(command) {
            self.send(&packet).await?;
        }
        Ok(())
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        match timeout(WRITE_TIMEOUT, self.socket.send(packet)).await {
            Ok(Err(e)) if e.raw_os_error() == Some(libc::EMSGSIZE) => {
                log::warn!("dropped a {} byte packet, too large for the device", packet.len());
                Ok(())
            }
            Ok(result) => result,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "device stopped reading")),
        }
    }
}
