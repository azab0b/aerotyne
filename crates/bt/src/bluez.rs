//! BlueZ calls, signals and error texts.
use model::{BluetoothStatus, Stream};
use std::collections::HashMap;
use zbus::{
    Connection, DynamicType, Message, OwnedObjectPath, OwnedVariant, Variant, fdo, message::Type,
};

pub const SERVICE: &str = "org.bluez";
pub const ADAPTER: &str = "org.bluez.Adapter1";
pub const DEVICE: &str = "org.bluez.Device1";
pub const TRANSPORT: &str = "org.bluez.MediaTransport1";
pub const BATTERY: &str = "org.bluez.Battery1";
pub const BATTERY_MANAGER: &str = "org.bluez.BatteryProviderManager1";
const AAP_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
const APPLE: u16 = 0x004C;
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";

pub type Props = HashMap<String, OwnedVariant>;
pub type Interfaces = HashMap<String, Props>;

pub fn prop<T: TryFrom<OwnedVariant>>(props: &Props, name: &str) -> Option<T> {
    T::try_from(props.get(name)?.try_clone().ok()?).ok()
}

/// A running bluetoothd. Calls go to its unique name, so they can neither start the service nor
/// reach a later instance.
#[derive(Clone)]
pub struct Bluez {
    pub conn: Connection,
    pub owner: String,
}

impl Bluez {
    pub async fn call<B>(&self, path: &str, interface: &str, method: &str, body: &B) -> zbus::Result<Message>
    where
        B: serde::Serialize + DynamicType,
    {
        self.conn.call_method(Some(self.owner.as_str()), path, Some(interface), method, body).await
    }

    pub async fn set(&self, path: &str, interface: &str, name: &str, value: bool) -> zbus::Result<()> {
        self.call(path, PROPERTIES, "Set", &(interface, name, Variant::from(value))).await.map(drop)
    }

    pub async fn is_connected(&self, path: &str) -> bool {
        let reply = self.call(path, PROPERTIES, "Get", &(DEVICE, "Connected")).await;
        reply
            .ok()
            .and_then(|m| bool::try_from(m.body().deserialize::<OwnedVariant>().ok()?).ok())
            .unwrap_or(false)
    }

    pub async fn objects(&self) -> zbus::Result<Message> {
        self.call("/", OBJECT_MANAGER, "GetManagedObjects", &()).await
    }
}

pub fn parse_objects(reply: &Message) -> zbus::Result<HashMap<OwnedObjectPath, Interfaces>> {
    reply.body().deserialize()
}

#[derive(Debug)]
pub enum Signal {
    Added(String, Interfaces),
    Removed(String, Vec<String>),
    Changed { path: String, interface: String, props: Props, invalidated: Vec<String> },
    /// bluetoothd (dis)appeared.
    Owner(Option<String>),
    Sleep(bool),
}

/// Subscribe on a raw connection, so that everything arrives on one stream in bus order.
pub async fn subscribe(conn: &Connection) -> zbus::Result<()> {
    let mut rules = vec![
        format!("type='signal',sender='{SERVICE}',interface='{OBJECT_MANAGER}'"),
        format!("type='signal',sender='{DBUS}',interface='{DBUS}',member='NameOwnerChanged',arg0='{SERVICE}'"),
        "type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',\
         member='PrepareForSleep'"
            .into(),
    ];
    rules.extend([ADAPTER, DEVICE, BATTERY, TRANSPORT].map(|i| {
        format!("type='signal',sender='{SERVICE}',interface='{PROPERTIES}',member='PropertiesChanged',arg0='{i}'")
    }));
    for rule in rules {
        conn.call_method(Some(DBUS), "/org/freedesktop/DBus", Some(DBUS), "AddMatch", &rule.as_str()).await?;
    }
    Ok(())
}

pub async fn current_owner(conn: &Connection) -> Option<String> {
    let reply = conn
        .call_method(Some(DBUS), "/org/freedesktop/DBus", Some(DBUS), "GetNameOwner", &SERVICE)
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// `owner` is bluetoothd's unique name: signals can be sent to us directly by anyone.
pub fn parse_signal(msg: &Message, owner: Option<&str>) -> Option<Signal> {
    if msg.message_type() != Type::Signal {
        return None;
    }
    let header = msg.header();
    let sender = header.sender()?.as_str();
    let path = || header.path().map(|p| p.to_string());
    let body = msg.body();
    match (header.interface()?.as_str(), header.member()?.as_str()) {
        (DBUS, "NameOwnerChanged") if sender == DBUS => {
            let (name, _, new): (String, String, String) = body.deserialize().ok()?;
            (name == SERVICE).then(|| Signal::Owner((!new.is_empty()).then_some(new)))
        }
        ("org.freedesktop.login1.Manager", "PrepareForSleep") => {
            Some(Signal::Sleep(body.deserialize().ok()?))
        }
        _ if Some(sender) != owner => None,
        (OBJECT_MANAGER, "InterfacesAdded") => {
            let (path, interfaces): (OwnedObjectPath, Interfaces) = body.deserialize().ok()?;
            Some(Signal::Added(path.to_string(), interfaces))
        }
        (OBJECT_MANAGER, "InterfacesRemoved") => {
            let (path, interfaces): (OwnedObjectPath, Vec<String>) = body.deserialize().ok()?;
            Some(Signal::Removed(path.to_string(), interfaces))
        }
        (PROPERTIES, "PropertiesChanged") => {
            let (interface, props, invalidated) = body.deserialize().ok()?;
            Some(Signal::Changed { path: path()?, interface, props, invalidated })
        }
        _ => None,
    }
}

#[derive(Debug, Default, Clone)]
pub struct Adapter {
    pub address: String,
    pub powered: bool,
    pub discovering: bool,
    pub battery_manager: bool,
}

impl Adapter {
    pub fn apply(&mut self, props: &Props) {
        set(&mut self.address, prop(props, "Address"));
        set(&mut self.powered, prop(props, "Powered"));
        set(&mut self.discovering, prop(props, "Discovering"));
    }
}

#[derive(Debug, Default, Clone)]
pub struct Device {
    pub address: String,
    pub name: String,
    pub adapter: String,
    pub paired: bool,
    pub connected: bool,
    pub blocked: bool,
    pub airpods: bool,
    pub product_id: Option<u16>,
    pub rssi: Option<i16>,
    /// Someone else already provides a battery for it.
    pub foreign_battery: bool,
}

impl Device {
    pub fn apply(&mut self, props: &Props, invalidated: &[String]) {
        set(&mut self.address, prop(props, "Address"));
        set(&mut self.name, prop(props, "Alias"));
        set(&mut self.adapter, prop::<OwnedObjectPath>(props, "Adapter").map(|p| p.to_string()));
        set(&mut self.paired, prop(props, "Paired"));
        set(&mut self.connected, prop(props, "Connected"));
        set(&mut self.blocked, prop(props, "Blocked"));
        if let Some(uuids) = prop::<Vec<String>>(props, "UUIDs") {
            self.airpods = uuids.iter().any(|u| u.eq_ignore_ascii_case(AAP_UUID));
        }
        if let Some(modalias) = prop::<String>(props, "Modalias") {
            self.product_id = product_id(&modalias);
        }
        if invalidated.iter().any(|p| p == "RSSI") {
            self.rssi = None;
        }
        if let Some(rssi) = prop(props, "RSSI") {
            self.rssi = Some(rssi);
        }
    }
}

pub fn apply_stream(stream: &mut Stream, props: &Props) {
    set(&mut stream.playing, prop::<String>(props, "State").map(|s| s == "active"));
    // Tenths of a millisecond. Zero is what BlueZ says before the device has.
    set(&mut stream.delay_ms, prop::<u16>(props, "Delay").map(|d| (d > 0).then_some((d + 5) / 10)));
}

fn set<T>(slot: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *slot = value;
    }
}

/// `bluetooth:v004Cp2027d242F` → 0x2027.
fn product_id(modalias: &str) -> Option<u16> {
    let id = modalias.strip_prefix("bluetooth:v004Cp")?.get(..4)?;
    u16::from_str_radix(id, 16).ok()
}

pub fn apple_data(props: &Props) -> Option<Vec<u8>> {
    let mut data: HashMap<u16, Variant<'static>> = prop(props, "ManufacturerData")?;
    Vec::<u8>::try_from(data.remove(&APPLE)?).ok()
}

pub fn status<'a>(adapters: impl IntoIterator<Item = &'a Adapter>) -> BluetoothStatus {
    let mut status = BluetoothStatus::Unavailable;
    for adapter in adapters {
        if adapter.powered {
            return BluetoothStatus::Ready;
        }
        status = BluetoothStatus::PoweredOff;
    }
    status
}

/// D-Bus error name and message.
pub fn error_parts(error: &zbus::Error) -> (String, String) {
    match error {
        zbus::Error::MethodError(name, detail, _) => (name.to_string(), detail.clone().unwrap_or_default()),
        zbus::Error::FDO(e) => match &**e {
            fdo::Error::UnknownObject(d) => ("UnknownObject".into(), d.clone()),
            fdo::Error::UnknownMethod(d) => ("UnknownObject".into(), d.clone()),
            fdo::Error::ServiceUnknown(d) | fdo::Error::NameHasNoOwner(d) => ("ServiceUnknown".into(), d.clone()),
            other => (String::new(), other.to_string()),
        },
        other => (String::new(), other.to_string()),
    }
}

pub const NOT_REACHABLE: &str = "Not in range or in use by another device";
pub const NOT_PAIRED: &str = "Not paired with this computer";
pub const BLUETOOTH_OFF: &str = "Bluetooth is off";
pub const NO_BLUETOOTH: &str = "Bluetooth is not available";

/// Why `Device1.Connect` failed, for people. None when it did not really fail.
pub fn connect_error(name: &str, detail: &str) -> Option<&'static str> {
    let name = name.rsplit('.').next().unwrap_or_default();
    let detail = detail.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| detail.contains(n));
    Some(match name {
        "AlreadyConnected" => return None,
        "UnknownObject" | "DoesNotExist" => NOT_PAIRED,
        "ServiceUnknown" => NO_BLUETOOTH,
        "NotReady" => BLUETOOTH_OFF,
        _ if has(&["already-connected"]) => return None,
        _ if has(&["not-powered"]) => BLUETOOTH_OFF,
        _ if has(&["key-missing"]) || name.starts_with("Authentication") => {
            "Pairing no longer works. Remove the AirPods in Bluetooth settings and pair them again"
        }
        "InProgress" => "Already connecting. Try again in a moment",
        _ if has(&["busy", "in progress", "concurrent", "cncr"]) => "Bluetooth is busy. Try again in a moment",
        _ if has(&["profile-unavailable", "protocol not available"]) => {
            "No audio service for the AirPods. Check that PipeWire is running"
        }
        _ if has(&["refused", "aborted-by-remote", "abort-by-remote", "reset by peer"]) => {
            "The AirPods refused. They may be in use by another device"
        }
        _ if has(&["canceled", "aborted-by-local", "abort-by-local"]) => "Connecting was cancelled",
        _ if has(&["timeout", "timed out", "host is down", "br-connection-unknown", "no route"]) => NOT_REACHABLE,
        _ => "Could not connect",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modalias() {
        assert_eq!(product_id("bluetooth:v004Cp2027d242F"), Some(0x2027));
        assert_eq!(product_id("bluetooth:v004Cp200AdD419"), Some(0x200A));
        assert_eq!(product_id("usb:v054Cp09CCd0001"), None);
        assert_eq!(product_id("bluetooth:v004Cp20"), None);
        assert_eq!(product_id("bluetooth:v004Cpéééé"), None);
    }

    #[test]
    fn errors_read_like_sentences() {
        let failed = |d| connect_error("org.bluez.Error.Failed", d);
        assert_eq!(failed("br-connection-page-timeout"), Some(NOT_REACHABLE));
        assert_eq!(failed("Host is down"), Some(NOT_REACHABLE));
        assert_eq!(failed("br-connection-adapter-not-powered"), Some(BLUETOOTH_OFF));
        assert_eq!(failed("br-connection-already-connected"), None);
        assert_eq!(failed("something new"), Some("Could not connect"));
        assert_eq!(connect_error("org.bluez.Error.AlreadyConnected", ""), None);
        assert_eq!(connect_error("org.bluez.Error.NotReady", "Resource Not Ready"), Some(BLUETOOTH_OFF));
        assert_eq!(connect_error("UnknownObject", ""), Some(NOT_PAIRED));
    }

    #[test]
    fn status_prefers_a_powered_adapter() {
        let on = Adapter { powered: true, ..Default::default() };
        let off = Adapter::default();
        assert_eq!(status([]), BluetoothStatus::Unavailable);
        assert_eq!(status([&off]), BluetoothStatus::PoweredOff);
        assert_eq!(status([&off, &on]), BluetoothStatus::Ready);
    }
}
