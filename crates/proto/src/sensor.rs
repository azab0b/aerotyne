//! Opcode 0x17: a little-endian u32 stream id, a u16 length and, for stream 0x100000,
//! one protobuf message (`SensorDataWX` in upstream's rtbuddy.proto):
//!
//! ```text
//! 1: seq (varint)
//! 7: report  { 1: service, 3: bytes }
//! 8: setting { 1: service, 2: 2 = report interval, 3: 01 + u32 LE microseconds }
//! ```
use model::AapEvent;

const SENSOR_DATA: [u8; 4] = [0x00, 0x00, 0x10, 0x00];
const SECOND_US: u32 = 1_000_000;

/// Activity classifier. We never start it, so stopping it changes nothing.
const ACTIVITY: u8 = 14;
const HEART_RATE: u8 = 19;
const HEART_RATE_V2: u8 = 20;
/// Accepts the start command on newer firmware; readings then arrive as service 20.
const HEART_RATE_COMMAND: u8 = 84;

/// Which service takes the start command. Firmware 9x wants 84 (upstream Android, and the
/// Windows port, both on real Pro 3) and answers 19 with "bad argument"; older firmware only
/// has 19. While the firmware is unknown we ask both, as only one of them can work.
/// PR 80 started 20 directly on 90.3431, which also worked there, but 84 has more evidence.
pub fn heart_rate_services(firmware: &str) -> &'static [u8] {
    match is_firmware_9(firmware) {
        Some(true) => &[HEART_RATE_COMMAND],
        Some(false) => &[HEART_RATE],
        None => &[HEART_RATE_COMMAND, HEART_RATE],
    }
}

/// Upstream tests the first digit of version3 ("9442752"). version1 ("90.3431...") carries the
/// same major version, so either string is accepted.
fn is_firmware_9(firmware: &str) -> Option<bool> {
    match firmware.trim().split_once('.') {
        Some((major, _)) => major.parse::<u32>().ok().map(|v| v >= 90),
        None => firmware.trim().parse::<u64>().ok().map(|v| v >= 9_000_000),
    }
}

pub fn heart_rate_stream(seq: u32, service: u8, on: bool) -> Vec<u8> {
    report_interval(seq, service, if on { SECOND_US } else { 0 })
}

pub fn list_services(seq: u32) -> Vec<u8> {
    report_interval(seq, ACTIVITY, 0)
}

fn report_interval(seq: u32, service: u8, micros: u32) -> Vec<u8> {
    let mut setting = vec![0x08];
    push_varint(&mut setting, service.into());
    setting.extend([0x10, 0x02, 0x1a, 0x05, 0x01]);
    setting.extend(micros.to_le_bytes());

    let mut body = vec![0x08];
    push_varint(&mut body, seq.into());
    body.extend([0x42, setting.len() as u8]);
    body.extend(setting);

    let mut packet = vec![4, 0, 4, 0, 0x17, 0];
    packet.extend(SENSOR_DATA);
    packet.extend((body.len() as u16).to_le_bytes());
    packet.extend(body);
    packet
}

/// `payload` is what follows the opcode.
pub fn decode(payload: &[u8]) -> Option<AapEvent> {
    let rest = payload.strip_prefix(&SENSOR_DATA)?;
    let (len, body) = rest.split_first_chunk::<2>()?;
    let body = body.get(..u16::from_le_bytes(*len).into())?;

    let mut event = None;
    for field in Fields(body) {
        if let (7, Value::Bytes(report)) = field? {
            event = heart_rate(report)?.or(event);
        }
    }
    event
}

/// Outer None: malformed protobuf. Inner None: some other sensor.
///
/// An 18 byte report is `01, bpm, confidence, ..., 3 status bytes`. When is a reading real?
/// Upstream wants the last byte to be 0, but the Windows port sees good readings ending in
/// `10 00 80`, `20 02 80` and `20 82 80`: the status bytes change with firmware and with how many
/// pods are worn. The confidence byte does not: about 20 while warming up (169 bpm at rest),
/// 160 to 240 once locked, in every capture we have. So it alone decides, plus a sane range.
fn heart_rate(report: &[u8]) -> Option<Option<AapEvent>> {
    let (mut service, mut data) = (0, &[][..]);
    for field in Fields(report) {
        match field? {
            (1, Value::Varint(v)) => service = v,
            (3, Value::Bytes(b)) => data = b,
            _ => {}
        }
    }
    let ours = [HEART_RATE, HEART_RATE_V2, HEART_RATE_COMMAND].iter().any(|s| u64::from(*s) == service);
    if !ours || data.len() != 18 {
        return Some(None);
    }
    let (bpm, confidence) = (data[1], data[2]);
    let settled = confidence >= 0x80 && (30..=220).contains(&bpm);
    Some(Some(AapEvent::HeartRate { bpm, settled }))
}

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn take_varint(data: &mut &[u8]) -> Option<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = data.split_first()?;
        *data = rest;
        v |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(v);
        }
    }
    None
}

fn take<'a>(data: &mut &'a [u8], len: u64) -> Option<&'a [u8]> {
    let (head, rest) = data.split_at_checked(usize::try_from(len).ok()?)?;
    *data = rest;
    Some(head)
}

enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// Fields of one protobuf message; yields a single None and stops when it is malformed.
struct Fields<'a>(&'a [u8]);

impl<'a> Iterator for Fields<'a> {
    type Item = Option<(u64, Value<'a>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let field = self.field();
        if field.is_none() {
            self.0 = &[];
        }
        Some(field)
    }
}

impl<'a> Fields<'a> {
    fn field(&mut self) -> Option<(u64, Value<'a>)> {
        let key = take_varint(&mut self.0)?;
        let value = match key & 7 {
            0 => Value::Varint(take_varint(&mut self.0)?),
            1 => take(&mut self.0, 8).map(|_| Value::Fixed)?,
            2 => {
                let len = take_varint(&mut self.0)?;
                Value::Bytes(take(&mut self.0, len)?)
            }
            5 => take(&mut self.0, 4).map(|_| Value::Fixed)?,
            _ => return None,
        };
        Some((key >> 3, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::hex;

    // Captured from an A3064 on firmware 90.3431 (hr-pr80.diff).
    const SETTLED: &str = "00001000 1d00 08c5071001 3a160814 1a12 013aca070002e873b1d1710e000000100000";
    const WARM_UP: &str = "00001000 1d00 08be071001 3a160814 1a12 01a914000002e8e77630700e000001108281";

    fn reading(bpm: u8, settled: bool) -> Option<AapEvent> {
        Some(AapEvent::HeartRate { bpm, settled })
    }

    #[test]
    fn stream_packets_match_captures() {
        assert_eq!(heart_rate_stream(1, 20, true), hex("040004001700 00001000 0f00 0801420b081410021a050140420f00"));
        assert_eq!(heart_rate_stream(2, 20, false), hex("040004001700 00001000 0f00 0802420b081410021a050100000000"));
        assert_eq!(list_services(134), hex("040004001700 00001000 1000 088601420b080e10021a050100000000"));
        assert_eq!(heart_rate_stream(300, 84, true)[10..15], hex("1000 08ac02"));
    }

    #[test]
    fn service_follows_firmware() {
        for new in ["9442752", "90.3431", "90.3431000002000000.2713", "100.1"] {
            assert_eq!(heart_rate_services(new), [84], "{new}");
        }
        for old in ["8454371", "81.2675000075000000.6814"] {
            assert_eq!(heart_rate_services(old), [19], "{old}");
        }
        for unknown in ["", "8B34", "x.y"] {
            assert_eq!(heart_rate_services(unknown), [84, 19], "{unknown}");
        }
    }

    #[test]
    fn readings() {
        assert_eq!(decode(&hex(SETTLED)), reading(58, true));
        assert_eq!(decode(&hex(WARM_UP)), reading(169, false));
    }

    #[test]
    fn status_bytes_do_not_matter() {
        for tail in ["100000", "100080", "200000", "208000", "200280", "208280"] {
            let mut p = hex(SETTLED);
            let at = p.len() - 3;
            p[at..].copy_from_slice(&hex(tail));
            assert_eq!(decode(&p), reading(58, true), "{tail}");
        }
    }

    #[test]
    fn absurd_bpm_is_not_settled() {
        let mut p = hex(SETTLED);
        let at = p.len() - 17;
        for bpm in [0, 29, 221] {
            p[at] = bpm;
            assert_eq!(decode(&p), reading(bpm, false));
        }
    }

    #[test]
    fn marker_inside_other_data_is_ignored() {
        // The exact bytes of a heart rate report, but as the payload of a motion report.
        let inner = hex("3a160814 1a12 013aca070002e873b1d1710e000000100000");
        let mut report = vec![0x08, 16, 0x1a, inner.len() as u8];
        report.extend(&inner);
        let mut body = vec![0x08, 1, 0x3a, report.len() as u8];
        body.extend(report);
        let mut p = hex("00001000");
        p.extend((body.len() as u16).to_le_bytes());
        p.extend(body);
        assert_eq!(decode(&p), None);
    }

    #[test]
    fn service_list_and_other_streams_are_ignored() {
        assert_eq!(decode(&hex("00001000 0d00 08bb0710016202081362020814")), None);
        let mut other_stream = hex(SETTLED);
        other_stream[2] = 0x08;
        assert_eq!(decode(&other_stream), None);
    }

    #[test]
    fn field_order_does_not_matter() {
        assert_eq!(
            decode(&hex("00001000 1b00 3a16 1a12 013aca070002e873b1d1710e000000100000 0814 0801 10")),
            None,
            "dangling key"
        );
        assert_eq!(
            decode(&hex("00001000 1a00 3a16 1a12 013aca070002e873b1d1710e000000100000 0814 0801")),
            reading(58, true)
        );
    }
}
