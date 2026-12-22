use crate::sensor;
use model::*;

/// First packet after the L2CAP connection opens.
pub const HANDSHAKE: [u8; 16] = [0, 0, 4, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];

const HEADER: [u8; 4] = [4, 0, 4, 0];
/// Bluetooth's limit for a device name.
const MAX_NAME_BYTES: usize = 248;

/// What the session layer must do when it sees a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStep {
    /// Accessory accepted the handshake: send `set_features()`.
    HandshakeAck,
    /// Features accepted: send `request_notifications()`.
    FeaturesAck,
}

pub fn session_step(packet: &[u8]) -> Option<SessionStep> {
    if packet.starts_with(&[1, 0, 4, 0]) {
        Some(SessionStep::HandshakeAck)
    } else if packet.starts_with(&[4, 0, 4, 0, 0x2b, 0]) {
        Some(SessionStep::FeaturesAck)
    } else {
        None
    }
}

/// Unlocks Adaptive and conversation awareness. 0xD7 is what the old app and upstream Android
/// send. 0xFF also claims that the host adjusts volume itself (personalized volume), we do not.
pub fn set_features() -> Vec<u8> {
    message(0x4d, &[0xd7, 0, 0, 0, 0, 0, 0, 0])
}

pub fn request_notifications() -> Vec<u8> {
    message(0x0f, &[0xff; 5])
}

/// Per-connection encoder state (sensor message counter, firmware for the service id).
#[derive(Debug, Default)]
pub struct Encoder {
    pub seq: u32,
    /// `DeviceInfo::firmware`, or either raw version string. May stay empty.
    pub firmware: String,
}

impl Encoder {
    /// Harmless first 0x17 message; makes the accessory list its sensor services.
    /// Send once per connection right after the session is up.
    pub fn list_sensors(&mut self) -> Vec<u8> {
        sensor::list_services(self.next_seq())
    }

    /// One command can need several packets, sent in order.
    pub fn encode(&mut self, cmd: &AapCommand) -> Vec<Vec<u8>> {
        match cmd {
            AapCommand::SetControl(c, v) => {
                let v = match c {
                    Control::ToneVolume | Control::AdaptiveStrength => (*v).min(100),
                    _ => *v,
                };
                vec![control(*c as u8, v)]
            }
            AapCommand::Rename(name) => rename(name).into_iter().collect(),
            AapCommand::Buffer(ms) => vec![control(0x0b, *ms)],
            // Bit mask: 1 = IRK, 4 = encryption key.
            AapCommand::RequestKeys => vec![message(0x30, &[0x05, 0])],
            AapCommand::HeartRate(on) => {
                // 0x30 allows the sensor. It is not cleared on stop: it is a setting of the
                // accessory, and clearing it could take heart rate away from the owner's phone.
                let allow = on.then(|| control(0x30, Control::ON));
                let services = sensor::heart_rate_services(&self.firmware);
                let streams = services.iter().map(|s| sensor::heart_rate_stream(self.next_seq(), *s, *on));
                allow.into_iter().chain(streams).collect()
            }
        }
    }

    /// The accessory expects the counter to change; the field is a protobuf int32.
    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1) & 0x7fff_ffff;
        self.seq
    }
}

fn message(opcode: u8, payload: &[u8]) -> Vec<u8> {
    [&HEADER, &[opcode, 0][..], payload].concat()
}

fn control(id: u8, value: u8) -> Vec<u8> {
    message(0x09, &[id, value, 0, 0, 0])
}

/// Opcode 0x1A in the old app and both upstreams (the 0x1E in docs/opcodes.md is wrong).
fn rename(name: &str) -> Option<Vec<u8>> {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    let clean = clean[..clean.floor_char_boundary(MAX_NAME_BYTES)].trim_end();
    if clean.is_empty() {
        return None;
    }
    let mut payload = vec![0x01, clean.len() as u8, 0x00];
    payload.extend(clean.as_bytes());
    Some(message(0x1a, &payload))
}

/// Never panics on malformed input; unknown packets give None.
pub fn decode(packet: &[u8]) -> Option<AapEvent> {
    let ([opcode, 0], payload) = packet.strip_prefix(&HEADER)?.split_first_chunk::<2>()? else {
        return None;
    };
    match opcode {
        0x04 => battery(payload),
        0x06 => match payload {
            [primary, secondary, ..] => {
                Some(AapEvent::Wear { primary: place(*primary), secondary: place(*secondary) })
            }
            _ => None,
        },
        0x09 => match payload {
            [id, value, ..] => Some(AapEvent::Control(Control::from_wire(*id)?, *value)),
            _ => None,
        },
        0x17 => sensor::decode(payload),
        0x1d => information(payload),
        0x31 => keys(payload),
        0x4b => match payload {
            [2, 0, 1, 1 | 2, ..] => Some(AapEvent::Speaking(true)),
            // 3 is "stopped", then the level climbs back to normal at 8 or 9.
            [2, 0, 1, 3..=9, ..] => Some(AapEvent::Speaking(false)),
            _ => None,
        },
        _ => None,
    }
}

fn place(v: u8) -> PodPlace {
    match v {
        0 => PodPlace::InEar,
        1 => PodPlace::OutOfEar,
        2 => PodPlace::InCase,
        _ => PodPlace::Unknown,
    }
}

/// `count`, then per part: component, 01, level, status, 01. The first pod listed is the primary.
fn battery(payload: &[u8]) -> Option<AapEvent> {
    let (&count, parts) = payload.split_first()?;
    let parts = parts.get(..usize::from(count) * 5)?;
    let mut batteries = Batteries::default();
    let mut primary = None;
    let mut known = false;
    for part in parts.as_chunks::<5>().0 {
        let (slot, side) = match part[0] {
            0x01 => (&mut batteries.headset, Some(Side::Headset)),
            0x02 => (&mut batteries.right, Some(Side::Right)),
            0x04 => (&mut batteries.left, Some(Side::Left)),
            0x08 => (&mut batteries.case, None),
            _ => continue,
        };
        known = true;
        primary = primary.or(side);
        let charging = match part[3] {
            // 5 is optimised charging.
            1 | 5 => true,
            2 => false,
            // 0 unknown (a crashed pod), 4 disconnected.
            _ => continue,
        };
        *slot = (part[2] <= 100).then_some(Battery { level: part[2], charging });
    }
    known.then(|| AapEvent::Battery { batteries, primary: primary.unwrap_or_default() })
}

/// `02, u16 length, 04 00`, then NUL-terminated strings: name, model number, manufacturer, serial,
/// version1, version2, hardware, updater id, left serial, right serial, version3, binary data.
fn information(payload: &[u8]) -> Option<AapEvent> {
    let mut strings = payload.get(5..)?.split(|b| *b == 0).map(String::from_utf8_lossy);
    let mut next = || strings.next().map(|s| s.trim().to_owned());
    let (name, model_number, _manufacturer, serial) = (next()?, next()?, next()?, next()?);
    let version1 = next().unwrap_or_default();
    let version3 = strings.nth(5).unwrap_or_default();
    if model_number.is_empty() {
        return None;
    }
    let firmware = readable_firmware(&version1, &version3);
    Some(AapEvent::Info { name, info: DeviceInfo { model_number, serial, firmware } })
}

/// version1 is "90.3431000002000000.2713"; people quote it as "90.3431". version3 ("9442752"), which
/// upstream uses to pick the heart rate service, is only the fallback: both carry the major version
/// and `sensor::heart_rate_services` reads either.
fn readable_firmware(version1: &str, version3: &str) -> String {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match version1.split_once('.') {
        Some((major, rest)) if digits(major) => match rest.get(..4) {
            Some(build) if digits(build) => format!("{major}.{build}"),
            _ => version1.to_owned(),
        },
        _ if digits(version3) => version3.to_owned(),
        _ => version1.to_owned(),
    }
}

/// `count`, then per key: type, 00, length, 00, bytes.
fn keys(payload: &[u8]) -> Option<AapEvent> {
    let (&count, mut rest) = payload.split_first()?;
    let (mut irk, mut enc_key) = (None, None);
    for _ in 0..count {
        let ([kind, _, len, _], tail) = rest.split_first_chunk::<4>()?;
        let (key, tail) = tail.split_at_checked(usize::from(*len))?;
        rest = tail;
        match kind {
            1 => irk = key.try_into().ok(),
            4 => enc_key = key.try_into().ok(),
            _ => {}
        }
    }
    Some(AapEvent::Keys(ProximityKeys { irk: irk?, enc_key: enc_key? }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Rng, hex, mangle};

    // From docs/AAP Definitions.md.
    const BATTERY: &str = "040004000400 03 0201640201 0401630101 0801110201";
    const INFO: &str = "040004001d0002d5000400416972506f64732050726f004133303438004170706c6520496e632e0051584e52484859585036\
        0036312e313836383034303030323030303030302e323731330036312e313836383034303030323030303030302e3237313300312e302e3000\
        636f6d2e6170706c652e6163636573736f72792e757064617465722e6170702e3731004859394c5432454632364a59004833504c5748444a32\
        364b3000363335373533360089312a6567a5400f84a3ca234947efd40b90d78436ae5946748d70273e66066a2589300035333935303630363400";
    const HEART_RATE: &str = "040004001700 00001000 1d00 08c5071001 3a160814 1a12 013aca070002e873b1d1710e000000100000";

    fn keys_packet() -> Vec<u8> {
        let mut p = hex("040004003100 02 01001000");
        p.extend([0x11; 16]);
        p.extend(hex("04001000"));
        p.extend([0x44; 16]);
        p
    }

    fn bat(level: u8, charging: bool) -> Option<Battery> {
        Some(Battery { level, charging })
    }

    #[test]
    fn battery_pods() {
        let batteries =
            Batteries { left: bat(99, true), right: bat(100, false), case: bat(17, false), headset: None };
        assert_eq!(decode(&hex(BATTERY)), Some(AapEvent::Battery { batteries, primary: Side::Right }));
    }

    #[test]
    fn battery_absent_parts_and_headset() {
        // Left disconnected, right on optimised charging, case at an impossible level.
        let batteries = Batteries { right: bat(80, true), ..Default::default() };
        assert_eq!(
            decode(&hex("040004000400 03 0401000401 0201500501 0801ff0201")),
            Some(AapEvent::Battery { batteries, primary: Side::Left })
        );
        let batteries = Batteries { headset: bat(0, true), ..Default::default() };
        assert_eq!(
            decode(&hex("040004000400 01 0101000101")),
            Some(AapEvent::Battery { batteries, primary: Side::Headset })
        );
        assert_eq!(decode(&hex("040004000400 00")), None);
        assert_eq!(decode(&hex("040004000400 02 0401630101")), None, "count larger than the data");
    }

    #[test]
    fn wear_and_controls() {
        assert_eq!(
            decode(&hex("040004000600 0002")),
            Some(AapEvent::Wear { primary: PodPlace::InEar, secondary: PodPlace::InCase })
        );
        assert_eq!(
            decode(&hex("040004000600 0103")),
            Some(AapEvent::Wear { primary: PodPlace::OutOfEar, secondary: PodPlace::Unknown })
        );
        assert_eq!(
            decode(&hex("040004000900 0d02000000")),
            Some(AapEvent::Control(Control::ListeningMode, 2))
        );
        assert_eq!(decode(&hex("040004000900 0601000000")), None, "control we do not model");
        assert_eq!(decode(&hex("040004000901 0d02000000")), None, "opcode is 16 bits");
    }

    #[test]
    fn information_fields() {
        let Some(AapEvent::Info { name, info }) = decode(&hex(INFO)) else { panic!() };
        assert_eq!(name, "AirPods Pro");
        assert_eq!(info.model_number, "A3048");
        assert_eq!(info.serial, "QXNRHHYXP6");
        assert_eq!(info.firmware, "61.1868");
        assert_eq!(Model::from_model_number(&info.model_number), Model::AirPodsPro2UsbC);
    }

    #[test]
    fn firmware_falls_back() {
        assert_eq!(readable_firmware("90.3431000002000000.2713", "9442752"), "90.3431");
        assert_eq!(readable_firmware("", "9442752"), "9442752");
        assert_eq!(readable_firmware("7A305", ""), "7A305");
        assert_eq!(readable_firmware("90.é€", ""), "90.é€");
    }

    #[test]
    fn keys_need_both() {
        assert_eq!(
            decode(&keys_packet()),
            Some(AapEvent::Keys(ProximityKeys { irk: [0x11; 16], enc_key: [0x44; 16] }))
        );
        let mut only_irk = keys_packet();
        only_irk[6] = 1;
        assert_eq!(decode(&only_irk), None);
    }

    #[test]
    fn speaking() {
        let level = |l: u8| decode(&[&hex("040004004b00 020001")[..], &[l]].concat());
        assert_eq!(level(1), Some(AapEvent::Speaking(true)));
        assert_eq!(level(3), Some(AapEvent::Speaking(false)));
        assert_eq!(level(9), Some(AapEvent::Speaking(false)));
        assert_eq!(level(0), None);
    }

    #[test]
    fn session() {
        assert_eq!(session_step(&hex("0100040000000000")), Some(SessionStep::HandshakeAck));
        assert_eq!(session_step(&hex("040004002b0001")), Some(SessionStep::FeaturesAck));
        assert_eq!(session_step(&hex(BATTERY)), None);
        assert_eq!(set_features(), hex("040004004d00d700000000000000"));
        assert_eq!(request_notifications(), hex("040004000f00ffffffffff"));
    }

    #[test]
    fn commands() {
        let mut e = Encoder::default();
        assert_eq!(
            e.encode(&AapCommand::SetControl(Control::AdaptiveStrength, 200)),
            [hex("040004000900 2e64000000")]
        );
        assert_eq!(e.encode(&AapCommand::Buffer(30)), [hex("0400040009000b1e000000")]);
        assert_eq!(e.encode(&AapCommand::RequestKeys), [hex("0400040030000500")]);
        assert_eq!(e.encode(&AapCommand::Rename(" Åsa\n ".into())), [hex("040004001a00 010400 c3857361")]);
        assert!(e.encode(&AapCommand::Rename(" \0 ".into())).is_empty());
        // 2 byte characters after 1 byte: the cut must land on a boundary.
        let long = &e.encode(&AapCommand::Rename(format!("a{}", "é".repeat(200))))[0];
        assert_eq!((long[7], long.len()), (247, 9 + 247));
        assert!(std::str::from_utf8(&long[9..]).is_ok());
    }

    #[test]
    fn heart_rate_commands() {
        let mut e = Encoder { firmware: "90.3431".into(), ..Default::default() };
        e.list_sensors();
        let start = e.encode(&AapCommand::HeartRate(true));
        assert_eq!(start, [
            hex("040004000900 3001000000"),
            hex("040004001700 00001000 0f00 0802420b085410021a050140420f00"),
        ]);
        let stop = e.encode(&AapCommand::HeartRate(false));
        assert_eq!(stop, [hex("040004001700 00001000 0f00 0803420b085410021a050100000000")]);
        assert_eq!(decode(&hex(HEART_RATE)), Some(AapEvent::HeartRate { bpm: 58, settled: true }));

        let mut wrap = Encoder { seq: u32::MAX >> 1, ..Default::default() };
        assert_eq!(wrap.next_seq(), 0);
    }

    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng(0x5eed);
        for seed in [hex(BATTERY), hex(INFO), hex(HEART_RATE), keys_packet(), hex("040004004b0002000103")] {
            mangle(&seed, &mut rng, |p| {
                decode(p);
                session_step(p);
            });
        }
        for _ in 0..50_000 {
            let body = rng.bytes(64);
            decode(&body);
            let opcode = [0x04, 0x06, 0x09, 0x17, 0x1d, 0x31, 0x4b][rng.next() as usize % 7];
            decode(&message(opcode, &body));
            // Reach the protobuf walker with a valid envelope.
            let envelope = [&[0, 0, 0x10, 0, body.len() as u8, 0][..], &body].concat();
            decode(&message(0x17, &envelope));
        }
    }
}
