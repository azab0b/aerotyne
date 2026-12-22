//! Media players on the session bus.
use crate::players::{PREFIX, Players, Query, Status};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use model::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use zbus::message::Flags;
use zbus::{Connection, MatchRule, Message, MessageStream, Variant, message};

const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
/// For players that hang.
const REPLY_WAIT: Duration = Duration::from_secs(3);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Runs until the command channel closes. `address` is for tests; `None` is the user's bus.
pub async fn run(address: Option<String>, mut commands: UnboundedReceiver<AudioCommand>, events: UnboundedSender<AudioEvent>) {
    let mut players = Players::default();
    let mut retry = RETRY_MIN;
    loop {
        let started = Instant::now();
        let Err(e) = session(address.as_deref(), &mut players, &mut commands, &events).await else { return };
        log::warn!("media players are out of reach: {e:#}");
        if let Some(event) = players.reset() {
            let _ = events.send(event);
        }
        if started.elapsed() > RETRY_MAX {
            retry = RETRY_MIN;
        }
        let retry_at = tokio::time::Instant::now() + retry;
        retry = (retry * 2).min(RETRY_MAX);
        // Commands are dropped meanwhile; pausing something a minute late would be worse.
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(retry_at) => break,
                command = commands.recv() => if command.is_none() { return },
            }
        }
    }
}

async fn session(
    address: Option<&str>,
    players: &mut Players,
    commands: &mut UnboundedReceiver<AudioCommand>,
    events: &UnboundedSender<AudioEvent>,
) -> Result<()> {
    let builder = match address {
        Some(address) => zbus::connection::Builder::address(address),
        None => zbus::connection::Builder::session(),
    };
    let bus = builder.method_timeout(REPLY_WAIT).build().await.context("no session bus")?;

    // Subscribe before listing, so no player falls between the two.
    let owners = MatchRule::builder().msg_type(message::Type::Signal)
        .sender(BUS).interface(BUS).member("NameOwnerChanged").arg0ns(PREFIX).build()?;
    let mut owners = MessageStream::for_match_rule(owners, &bus, None).await?;
    let properties = MatchRule::builder().msg_type(message::Type::Signal)
        .path(PATH).interface(PROPERTIES).member("PropertiesChanged").arg(0, PLAYER).build()?;
    let mut properties = MessageStream::for_match_rule(properties, &bus, None).await?;

    let mut answers = FuturesUnordered::new();
    let names = bus.call_method(Some(BUS), "/org/freedesktop/DBus", Some(BUS), "ListNames", &()).await?;
    for name in names.body().deserialize::<Vec<String>>()? {
        if !name.starts_with(PREFIX) {
            continue;
        }
        let Ok(owner) = bus.call_method(Some(BUS), "/org/freedesktop/DBus", Some(BUS), "GetNameOwner", &(&name,)).await else {
            continue; // Quit just now.
        };
        if let Some(query) = players.appeared(&name, &owner.body().deserialize::<String>()?, true) {
            answers.push(ask(&bus, query));
        }
    }

    loop {
        let settles = players.next_deadline();
        let settled = async move {
            match settles {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = commands.recv() => match command {
                Some(AudioCommand::PausePlayers) => tell(&bus, players.pause(), "Pause").await?,
                Some(AudioCommand::ResumePlayers) => tell(&bus, players.resume(), "Play").await?,
                Some(AudioCommand::ForgetPaused) => drop(players.resume()),
                Some(_) => {}
                None => return Ok(()),
            },
            signal = owners.next() => {
                let signal = signal.context("session bus closed")??;
                let body = signal.body();
                let Ok((name, old, new)) = body.deserialize::<(&str, &str, &str)>() else { continue };
                if !old.is_empty() && let Some(event) = players.vanished(name, old) {
                    let _ = events.send(event);
                }
                if !new.is_empty() && let Some(query) = players.appeared(name, new, false) {
                    answers.push(ask(&bus, query));
                }
            }
            signal = properties.next() => {
                let signal = signal.context("session bus closed")??;
                let header = signal.header();
                let Some(owner) = header.sender().map(|s| s.as_str()) else { continue };
                let body = signal.body();
                let Ok((_, changed, invalidated)) = body.deserialize::<(&str, HashMap<&str, Variant>, Vec<&str>)>() else {
                    continue;
                };
                let (status, can_pause) = read(&changed);
                players.report(owner, status, can_pause, Instant::now());
                if invalidated.contains(&"PlaybackStatus") && let Some(query) = players.query(owner) {
                    answers.push(ask(&bus, query));
                }
            }
            Some((query, status, can_pause)) = answers.next() => {
                players.answer(&query, status, can_pause, Instant::now());
            }
            () = settled => if let Some(event) = players.settle(Instant::now()) {
                let _ = events.send(event);
            },
        }
    }
}

fn read(properties: &HashMap<&str, Variant>) -> (Option<Status>, Option<bool>) {
    let status = match properties.get("PlaybackStatus") {
        Some(Variant::Str(s)) => Some(Status::parse(s.as_str())),
        _ => None,
    };
    let can_pause = match properties.get("CanPause") {
        Some(Variant::Bool(b)) => Some(*b),
        _ => None,
    };
    (status, can_pause)
}

/// Browsers own a name long before they have a player on it, so an error just means "stopped".
async fn ask(bus: &Connection, query: Query) -> (Query, Status, Option<bool>) {
    let reply = bus.call_method(Some(query.owner.as_str()), PATH, Some(PROPERTIES), "GetAll", &(PLAYER,)).await;
    let (status, can_pause) = match &reply {
        Ok(reply) => reply.body().deserialize().map(|p| read(&p)).unwrap_or_default(),
        Err(e) => {
            log::debug!("no state from media player {}: {e}", query.owner);
            (None, None)
        }
    };
    (query, status.unwrap_or_default(), can_pause)
}

/// One after the other and without waiting for replies: a Play must not overtake a Pause, and a
/// hanging player must not hold up the rest.
async fn tell(bus: &Connection, owners: impl IntoIterator<Item = String>, method: &str) -> Result<()> {
    for owner in owners {
        let call = Message::method_call(PATH, method)
            .destination(owner.as_str())
            .interface(PLAYER)
            .with_flags(Flags::NO_REPLY_EXPECTED | Flags::NO_AUTO_START)
            .build(&())?;
        bus.send(&call).await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "mpris_tests.rs"]
mod tests;
