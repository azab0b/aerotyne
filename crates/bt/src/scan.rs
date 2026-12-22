//! Keeps LE discovery running for as long as it is wanted.
use crate::bluez::{ADAPTER, Bluez};
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};
use zbus::Variant;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    /// Powered adapter to scan on; None while scanning is not wanted or not possible.
    pub adapter: Option<String>,
    /// The adapter's `Discovering`, whoever asked for it.
    pub discovering: bool,
}

/// Discovery that ran this long clears the failure count.
const LASTING: Duration = Duration::from_secs(60);
/// Ask again when `Discovering` has not turned true by then. Harmless when it is running.
const CONFIRM: Duration = Duration::from_secs(10);

/// Ends, stopping discovery, when the sender is dropped.
pub async fn run(bluez: Bluez, retry: Duration, mut target: watch::Receiver<Target>) {
    let backoff = |failures: u32| retry * (1 << failures.min(5));
    let mut active: Option<String> = None;
    let mut running_since: Option<Instant> = None;
    let mut failures = 0u32;
    let mut retry_at = Instant::now();
    loop {
        let now = Instant::now();
        let Target { adapter, discovering } = target.borrow_and_update().clone();

        if active.is_some() && active != adapter {
            stop(&bluez, active.take()).await;
            running_since = None;
            failures = 0;
            retry_at = now;
        }
        if active.is_some() {
            if discovering {
                running_since.get_or_insert(now);
            } else if let Some(since) = running_since.take() {
                failures = if since.elapsed() >= LASTING { 0 } else { failures + 1 };
                retry_at = now + backoff(failures);
                active = None;
                log::debug!("discovery was stopped by something else");
            }
        }
        if let (Some(path), None) = (&adapter, &active)
            && now >= retry_at
        {
            match start(&bluez, path).await {
                Ok(()) => active = adapter.clone(),
                Err(e) => {
                    failures += 1;
                    retry_at = Instant::now() + backoff(failures);
                    log::info!("could not start discovery: {e}");
                }
            }
        }

        let wake = match (&adapter, &active) {
            (Some(_), None) => Some(retry_at),
            (Some(_), Some(_)) if running_since.is_none() => Some(Instant::now() + CONFIRM),
            _ => None,
        };
        tokio::select! {
            changed = target.changed() => if changed.is_err() {
                return stop(&bluez, active).await;
            },
            () = sleep_until(wake.unwrap_or(now)), if wake.is_some() => {
                if active.take().is_some() {
                    retry_at = Instant::now();
                }
            }
        }
    }
}

async fn start(bluez: &Bluez, adapter: &str) -> zbus::Result<()> {
    let filter = HashMap::from([
        ("Transport", Variant::from("le")),
        ("DuplicateData", Variant::from(true)),
    ]);
    bluez.call(adapter, ADAPTER, "SetDiscoveryFilter", &(filter,)).await?;
    match bluez.call(adapter, ADAPTER, "StartDiscovery", &()).await {
        // Our earlier request still stands.
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.bluez.Error.InProgress" => Ok(()),
        result => result.map(drop),
    }
}

async fn stop(bluez: &Bluez, adapter: Option<String>) {
    if let Some(adapter) = adapter
        && let Err(e) = bluez.call(&adapter, ADAPTER, "StopDiscovery", &()).await
    {
        log::debug!("stopping discovery: {e}");
    }
}
