//! Battery levels offered to BlueZ, which passes them on to UPower and from there to the desktop.
use crate::bluez::{BATTERY_MANAGER, Bluez};
use model::Addr;
use std::collections::{BTreeMap, HashSet};
use zbus::{Connection, ObjectPath, OwnedObjectPath, fdo::ObjectManager, interface};

const ROOT: &str = "/org/aerotyne/battery";
/// Shows up as `Battery1.Source`, which is how we tell our own battery from others.
pub const SOURCE: &str = "Aerotyne";

struct Battery {
    device: OwnedObjectPath,
    percentage: u8,
}

#[interface(name = "org.bluez.BatteryProvider1")]
impl Battery {
    #[zbus(property(emits_changed_signal = "const"))]
    fn device(&self) -> OwnedObjectPath {
        self.device.clone()
    }
    #[zbus(property)]
    fn percentage(&self) -> u8 {
        self.percentage
    }
    #[zbus(property(emits_changed_signal = "const"))]
    fn source(&self) -> &str {
        SOURCE
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Level {
    pub device: String,
    pub percentage: u8,
}

#[derive(Default)]
pub struct Provider {
    serving: bool,
    registered: HashSet<String>,
    published: BTreeMap<Addr, Level>,
}

impl Provider {
    /// Make what we offer equal `wanted`. `managers` are the adapters that accept providers.
    pub async fn sync(
        &mut self,
        conn: &Connection,
        bluez: Option<&Bluez>,
        wanted: BTreeMap<Addr, Level>,
        managers: HashSet<String>,
    ) {
        if let Err(e) = self.try_sync(conn, wanted).await {
            log::warn!("sharing battery: {e}");
        }
        // Forget adapters that are gone, so they are registered with again when they return.
        self.registered.retain(|path| managers.contains(path));
        let Some(bluez) = bluez.filter(|_| !self.published.is_empty()) else { return };
        for path in managers {
            if self.registered.insert(path.clone()) {
                let bluez = bluez.clone();
                tokio::spawn(async move {
                    let root = (ObjectPath::from_static_str_unchecked(ROOT),);
                    let register = bluez.call(&path, BATTERY_MANAGER, "RegisterBatteryProvider", &root);
                    if let Err(e) = register.await {
                        log::warn!("BlueZ does not take our battery levels: {e}");
                    }
                });
            }
        }
    }

    async fn try_sync(&mut self, conn: &Connection, wanted: BTreeMap<Addr, Level>) -> zbus::Result<()> {
        if self.published == wanted {
            return Ok(());
        }
        let server = conn.object_server();
        if !self.serving {
            server.at(ROOT, ObjectManager).await?;
            self.serving = true;
        }
        let stale: Vec<Addr> = self
            .published
            .iter()
            .filter(|(addr, old)| wanted.get(*addr).is_none_or(|new| new.device != old.device))
            .map(|(addr, _)| addr.clone())
            .collect();
        for addr in stale {
            self.published.remove(&addr);
            server.remove::<Battery, _>(object_path(&addr)).await?;
        }
        for (addr, level) in wanted {
            let path = object_path(&addr);
            match self.published.get(&addr) {
                Some(old) if *old == level => continue,
                Some(_) => {
                    let battery = server.interface::<_, Battery>(path).await?;
                    let mut guard = battery.get_mut().await;
                    guard.percentage = level.percentage;
                    guard.percentage_changed(battery.signal_emitter()).await?;
                }
                None => {
                    let device = OwnedObjectPath::try_from(level.device.as_str())?;
                    server.at(path, Battery { device, percentage: level.percentage }).await?;
                }
            }
            self.published.insert(addr, level);
        }
        Ok(())
    }
}

fn object_path(addr: &str) -> String {
    format!("{ROOT}/dev_{}", addr.replace(':', "_"))
}
