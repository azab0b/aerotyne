//! libpulse client (also what PipeWire speaks) on a thread of its own.
//!
//! libpulse is a callback library around its own main loop. The callbacks only queue what they
//! were told; `Client::turn` then does the thinking outside of them. A socket pair in the same
//! main loop wakes it for commands, so the thread sleeps whenever nothing happens.
use crate::cards::{self, Action, Card, Cards, Sink};
use libpulse_binding as pa;
use model::*;
use pa::callbacks::ListResult;
use pa::context::introspect::{CardInfo, SinkInfo};
use pa::context::subscribe::{Facility, InterestMaskSet, Operation};
use pa::context::{Context, FlagSet, State};
use pa::mainloop::api::Mainloop as _;
use pa::mainloop::events::io::FlagSet as IoFlags;
use pa::mainloop::standard::Mainloop;
use pa::time::MicroSeconds;
use pa::volume::{ChannelVolumes, Volume};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(15);
const FINISH_WAIT: Duration = Duration::from_secs(1);

pub struct Handle {
    // Dropped in this order, so the thread sees the closed channel when the socket wakes it.
    commands: Sender<AudioCommand>,
    wake: UnixStream,
}

impl Handle {
    pub fn send(&self, command: AudioCommand) {
        let _ = self.commands.send(command);
        // Non-blocking: when the buffer is full the thread is due to wake up anyway.
        let _ = (&self.wake).write(&[0]);
    }
}

/// `server` is for tests; `None` is the user's sound server.
pub fn spawn(server: Option<String>, events: UnboundedSender<AudioEvent>) -> Option<Handle> {
    let start = || -> std::io::Result<Handle> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        let (commands, command_rx) = channel();
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || run(server.as_deref(), &command_rx, woken, &events))?;
        Ok(Handle { commands, wake })
    };
    start().inspect_err(|e| log::error!("cannot start the audio thread: {e}")).ok()
}

enum Msg {
    Event(Facility, Operation, u32),
    Card(Card),
    Sink(Sink),
    DefaultSink(Option<String>),
    Loaded,
}

type Queue = Rc<RefCell<VecDeque<Msg>>>;

#[derive(PartialEq)]
enum Flow {
    Continue,
    Lost,
    Quit,
}

fn run(server: Option<&str>, commands: &Receiver<AudioCommand>, mut woken: UnixStream, events: &UnboundedSender<AudioEvent>) {
    let Some(mut mainloop) = Mainloop::new() else {
        return log::error!("cannot create the PulseAudio main loop");
    };
    let fd = woken.as_raw_fd();
    let wake = mainloop.new_io_event(fd, IoFlags::INPUT, Box::new(move |_, _, _| {
        let mut buffer = [0; 64];
        loop {
            match woken.read(&mut buffer) {
                Ok(0) => break,
                Err(e) if e.kind() != ErrorKind::Interrupted => break,
                _ => {}
            }
        }
    }));
    if wake.is_none() {
        return log::error!("cannot watch for audio commands");
    }

    let mut client = Client { mainloop, context: None, queue: Queue::default(), cards: Cards::default(), commands, events };
    let mut retry = RETRY_MIN;
    loop {
        let mut was_ready = false;
        match client.session(server, &mut was_ready) {
            Flow::Quit => return,
            _ if was_ready => {
                log::info!("sound server went away");
                retry = RETRY_MIN;
            }
            _ => log::debug!("no sound server, next try in {retry:?}"),
        }
        client.close();
        if client.wait(retry) == Flow::Quit {
            return;
        }
        retry = (retry * 2).min(RETRY_MAX);
    }
}

struct Client<'a> {
    mainloop: Mainloop,
    context: Option<Context>,
    queue: Queue,
    cards: Cards,
    commands: &'a Receiver<AudioCommand>,
    events: &'a UnboundedSender<AudioEvent>,
}

impl Client<'_> {
    /// One connection, from connecting to losing it.
    fn session(&mut self, server: Option<&str>, was_ready: &mut bool) -> Flow {
        let Some(mut context) = Context::new(&self.mainloop, "Aerotyne") else { return Flow::Lost };
        if context.connect(server, FlagSet::NOAUTOSPAWN, None).is_err() {
            return Flow::Lost;
        }
        self.context = Some(context);
        loop {
            match self.state() {
                State::Ready if !*was_ready => {
                    *was_ready = true;
                    self.start();
                }
                State::Failed | State::Terminated => return Flow::Lost,
                _ => {}
            }
            match self.turn(None) {
                Flow::Continue => {}
                Flow::Quit => {
                    self.finish();
                    return Flow::Quit;
                }
                Flow::Lost => return Flow::Lost,
            }
        }
    }

    fn state(&self) -> State {
        self.context.as_ref().map_or(State::Terminated, Context::get_state)
    }

    /// Subscribes first and lists second, so nothing falls between the two.
    fn start(&mut self) {
        let Some(context) = &mut self.context else { return };
        let queue = self.queue.clone();
        context.set_subscribe_callback(Some(Box::new(move |facility, operation, index| {
            if let (Some(f), Some(o)) = (facility, operation) {
                queue.borrow_mut().push_back(Msg::Event(f, o, index));
            }
        })));
        context.subscribe(InterestMaskSet::CARD | InterestMaskSet::SINK | InterestMaskSet::SERVER, |ok| {
            if !ok {
                log::warn!("the sound server refused to send events");
            }
        });
        let introspect = context.introspect();
        introspect.get_card_info_list(on_card(&self.queue));
        introspect.get_sink_info_list(on_sink(&self.queue));
        self.query_server();
        // Replies come in order, so this one means that all three are in.
        let queue = self.queue.clone();
        introspect.get_server_info(move |_| queue.borrow_mut().push_back(Msg::Loaded));
    }

    fn query_server(&self) {
        let Some(context) = &self.context else { return };
        let queue = self.queue.clone();
        context.introspect().get_server_info(move |info| {
            let name = info.default_sink_name.as_ref().map(|n| n.to_string());
            queue.borrow_mut().push_back(Msg::DefaultSink(name));
        });
    }

    /// Sleeps until something happens (or `timeout`) and handles all of it.
    fn turn(&mut self, timeout: Option<Duration>) -> Flow {
        let timeout = timeout.map(|t| MicroSeconds(t.as_micros() as u64));
        let turned = self.mainloop.prepare(timeout)
            .and_then(|()| self.mainloop.poll())
            .and_then(|_| self.mainloop.dispatch());
        if let Err(e) = turned {
            log::warn!("PulseAudio main loop: {e}");
            return Flow::Lost;
        }

        loop {
            // Not in the `while let` condition: the borrow would last through the body.
            let msg = self.queue.borrow_mut().pop_front();
            let Some(msg) = msg else { break };
            self.message(msg);
        }
        let quit = self.take_commands();
        for event in self.cards.changes() {
            let _ = self.events.send(event);
        }
        if quit { Flow::Quit } else { Flow::Continue }
    }

    fn message(&mut self, msg: Msg) {
        match msg {
            Msg::Card(card) => self.cards.set_card(card),
            Msg::Sink(sink) => {
                let actions = self.cards.set_sink(sink, Instant::now());
                self.act(actions);
            }
            Msg::DefaultSink(name) => self.cards.set_default_sink(name),
            Msg::Loaded => self.cards.set_loaded(true),
            Msg::Event(Facility::Card, Operation::Removed, index) => self.cards.remove_card(index),
            Msg::Event(Facility::Sink, Operation::Removed, index) => self.cards.remove_sink(index),
            // libpulse asserts on calls to a context that is not ready.
            Msg::Event(..) if self.state() != State::Ready => {}
            Msg::Event(facility, _, index) => {
                let Some(introspect) = self.context.as_ref().map(Context::introspect) else { return };
                match facility {
                    Facility::Card => drop(introspect.get_card_info_by_index(index, on_card(&self.queue))),
                    Facility::Sink => drop(introspect.get_sink_info_by_index(index, on_sink(&self.queue))),
                    Facility::Server => self.query_server(),
                    _ => {}
                }
            }
        }
    }

    /// True when the other end is gone.
    fn take_commands(&mut self) -> bool {
        // Dragging a slider sends more volumes than the server needs to see.
        let mut volumes = BTreeMap::new();
        let quit = loop {
            match self.commands.try_recv() {
                Ok(AudioCommand::SetVolume(addr, volume)) => {
                    volumes.insert(addr, volume);
                }
                Ok(command) => {
                    self.flush_volumes(&mut volumes);
                    self.command(command);
                }
                Err(TryRecvError::Empty) => break false,
                Err(TryRecvError::Disconnected) => break true,
            }
        };
        self.flush_volumes(&mut volumes);
        quit
    }

    fn flush_volumes(&mut self, volumes: &mut BTreeMap<Addr, u8>) {
        while let Some((addr, volume)) = volumes.pop_first() {
            self.command(AudioCommand::SetVolume(addr, volume));
        }
    }

    fn command(&mut self, command: AudioCommand) {
        let actions = self.cards.command(command, Instant::now());
        self.act(actions);
    }

    fn act(&mut self, actions: Vec<Action>) {
        if self.state() != State::Ready {
            return;
        }
        let Some(context) = &mut self.context else { return };
        for action in actions {
            log::debug!("{action:?}");
            let done = |what: &'static str| move |ok: bool| {
                if !ok {
                    log::warn!("the sound server refused to change the {what}");
                }
            };
            match action {
                Action::Profile { card, profile } => {
                    context.introspect().set_card_profile_by_index(card, &profile, Some(Box::new(done("profile"))));
                }
                Action::Volume { sink, channels } => {
                    let mut volumes = ChannelVolumes::default();
                    let count = channels.len().min(usize::from(ChannelVolumes::CHANNELS_MAX));
                    if count == 0 {
                        continue;
                    }
                    volumes.set(count as u8, Volume::MUTED);
                    for (to, from) in volumes.get_mut().iter_mut().zip(channels) {
                        *to = Volume(from);
                    }
                    context.introspect().set_sink_volume_by_index(sink, &volumes, Some(Box::new(done("volume"))));
                }
                Action::Unmute { sink } => {
                    context.introspect().set_sink_mute_by_index(sink, false, Some(Box::new(done("mute switch"))));
                }
                Action::DefaultSink(name) => {
                    context.set_default_sink(&name, done("default output"));
                }
            }
        }
    }

    /// Restores ducked volumes and waits until the server has them.
    fn finish(&mut self) {
        let actions = self.cards.finish();
        if actions.is_empty() || self.state() != State::Ready {
            return;
        }
        self.act(actions);
        let done = Rc::new(Cell::new(false));
        let drained = done.clone();
        let Some(_operation) = self.context.as_mut().and_then(|c| c.drain(move || drained.set(true))) else { return };
        let deadline = Instant::now() + FINISH_WAIT;
        while !done.get() && self.state() == State::Ready {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.turn(Some(left)) == Flow::Lost {
                return;
            }
        }
    }

    fn close(&mut self) {
        if let Some(mut context) = self.context.take() {
            context.set_subscribe_callback(None);
            context.disconnect();
        }
        self.queue.borrow_mut().clear();
        self.cards.reset();
        for event in self.cards.changes() {
            let _ = self.events.send(event);
        }
        self.cards.set_loaded(false);
    }

    /// Commands still count while there is no server: a duck may end, or everything may.
    fn wait(&mut self, time: Duration) -> Flow {
        let deadline = Instant::now() + time;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Flow::Continue;
            }
            match self.turn(Some(left)) {
                Flow::Continue => {}
                // The main loop itself is broken; do not spin on it.
                Flow::Lost => std::thread::sleep(left),
                Flow::Quit => return Flow::Quit,
            }
        }
    }
}

fn on_card(queue: &Queue) -> impl FnMut(ListResult<&CardInfo>) + 'static {
    let queue = queue.clone();
    move |result| {
        if let ListResult::Item(info) = result
            && let Some(card) = card(info)
        {
            queue.borrow_mut().push_back(Msg::Card(card));
        }
    }
}

fn on_sink(queue: &Queue) -> impl FnMut(ListResult<&SinkInfo>) + 'static {
    let queue = queue.clone();
    move |result| {
        if let ListResult::Item(info) = result
            && let Some(sink) = sink(info)
        {
            queue.borrow_mut().push_back(Msg::Sink(sink));
        }
    }
}

fn card(info: &CardInfo) -> Option<Card> {
    let name = info.name.as_deref().unwrap_or_default();
    if !name.starts_with("bluez_card.") {
        return None;
    }
    let properties = ["api.bluez5.address", "device.string"].map(|key| info.proplist.get_str(key));
    Some(Card {
        index: info.index,
        addr: cards::address(properties, name)?,
        profiles: info.profiles.iter()
            .filter(|p| p.available)
            .filter_map(|p| cards::profile(p.name.as_deref()?, p.description.as_deref().unwrap_or_default(), p.n_sinks, p.priority))
            .collect(),
        active: info.active_profile.as_ref().and_then(|p| p.name.as_deref()).unwrap_or("off").into(),
    })
}

fn sink(info: &SinkInfo) -> Option<Sink> {
    let name = info.name.as_deref().unwrap_or_default();
    // "bluez_sink." is PulseAudio proper.
    if !name.starts_with("bluez_output.") && !name.starts_with("bluez_sink.") {
        return None;
    }
    let properties = ["api.bluez5.address", "device.string"].map(|key| info.proplist.get_str(key));
    Some(Sink {
        index: info.index,
        addr: cards::address(properties, name)?,
        name: name.into(),
        volume: info.volume.get().iter().map(|v| v.0).collect(),
        muted: info.mute,
        codec: info.proplist.get_str("api.bluez5.codec"),
    })
}

#[cfg(test)]
#[path = "pulse_tests.rs"]
mod tests;
