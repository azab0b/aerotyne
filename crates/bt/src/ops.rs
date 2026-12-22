//! Device operations, one queue per device so that they reach BlueZ in the order they were asked.
use crate::bluez::*;
use model::*;
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Connect,
    Disconnect,
    SetBlocked(bool),
}

/// Sent when an operation is over and the device should now be connected or not. It may have been
/// so all along, in which case BlueZ signals nothing and nobody would hear that it worked.
pub type Settled = mpsc::UnboundedSender<(Addr, bool)>;

/// Ends when the queue is closed and empty. Each item carries the device's current object path.
pub async fn device_queue(
    bluez: Bluez,
    addr: Addr,
    limit: Duration,
    mut queue: mpsc::UnboundedReceiver<(Op, String)>,
    settled: Settled,
    events: mpsc::UnboundedSender<BtEvent>,
) {
    let mut next = queue.recv().await;
    while let Some((op, path)) = next.take() {
        let result = match op {
            Op::Connect => {
                let connect = connect(&bluez, &path, limit);
                tokio::pin!(connect);
                loop {
                    tokio::select! {
                        outcome = &mut connect => {
                            match outcome {
                                Ok(()) => drop(settled.send((addr.clone(), true))),
                                Err(e) => drop(events.send(BtEvent::ConnectFailed(addr.clone(), e))),
                            }
                            break;
                        }
                        // Anything that is not already implied by connecting replaces it. BlueZ
                        // drops its own pending attempt on Disconnect and on Blocked.
                        newer = queue.recv() => match newer {
                            Some((Op::Connect | Op::SetBlocked(false), _)) => {}
                            None => {
                                let error = NO_BLUETOOTH.into();
                                let _ = events.send(BtEvent::ConnectFailed(addr, error));
                                return;
                            }
                            newer => {
                                next = newer;
                                break;
                            }
                        }
                    }
                }
                Ok(())
            }
            Op::Disconnect => {
                let result = bluez.call(&path, DEVICE, "Disconnect", &()).await.map(drop);
                let _ = settled.send((addr.clone(), bluez.is_connected(&path).await));
                result
            }
            Op::SetBlocked(blocked) => bluez.set(&path, DEVICE, "Blocked", blocked).await,
        };
        if let Err(e) = result {
            log::warn!("{op:?} for {addr} failed: {e}");
        }
        if next.is_none() {
            next = queue.recv().await;
        }
    }
}

async fn connect(bluez: &Bluez, path: &str, limit: Duration) -> Result<(), String> {
    let attempt = async {
        // A no-op in BlueZ when it is not blocked.
        bluez.set(path, DEVICE, "Blocked", false).await?;
        bluez.call(path, DEVICE, "Connect", &()).await
    };
    match timeout(limit, attempt).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            let (name, detail) = error_parts(&e);
            log::info!("connect failed: {name} {detail}");
            connect_error(&name, &detail).map_or(Ok(()), |text| Err(text.into()))
        }
        // The link can be up while some profile is still being negotiated.
        Err(_) if bluez.is_connected(path).await => Ok(()),
        Err(_) => {
            // Cancels the attempt, or the device might still connect long after we said it failed.
            let _ = bluez.call(path, DEVICE, "Disconnect", &()).await;
            Err(NOT_REACHABLE.into())
        }
    }
}

/// `adapters` may be empty: a soft block can hide the adapter altogether.
/// False when Bluetooth certainly stays off.
pub async fn power_on(bluez: Option<Bluez>, adapters: Vec<String>, rfkill: Option<PathBuf>) -> bool {
    const ATTEMPTS: u32 = 6;
    for attempt in 0..ATTEMPTS {
        let mut failed = adapters.is_empty();
        if let Some(bluez) = &bluez {
            for path in &adapters {
                if let Err(e) = bluez.set(path, ADAPTER, "Powered", true).await {
                    log::info!("could not power on {path}: {e}");
                    failed = true;
                }
            }
        }
        if !failed {
            return true;
        }
        if attempt == 0 {
            let Some(rfkill) = rfkill.clone() else { return false };
            match tokio::task::spawn_blocking(move || unblock_radio(&rfkill)).await {
                Ok(Ok(())) if !adapters.is_empty() => {}
                Ok(Ok(())) => return true,
                Ok(Err(e)) => {
                    log::warn!("could not lift the Bluetooth soft block: {e}");
                    return false;
                }
                Err(e) => {
                    log::warn!("{e}");
                    return false;
                }
            }
        }
        sleep(Duration::from_millis(400)).await;
    }
    log::warn!("Bluetooth did not power on");
    false
}

/// `struct rfkill_event`: u32 index, type 2 = Bluetooth, op 3 = change all, soft, hard.
fn unblock_radio(device: &Path) -> std::io::Result<()> {
    OpenOptions::new().write(true).open(device)?.write_all(&[0, 0, 0, 0, 2, 3, 0, 0])
}
