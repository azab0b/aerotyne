use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use model::*;

const PROXIMITY_PAIRING: u8 = 0x07;
/// 01 = paired pods. 00 (pairing mode) and 06 (charging case) have other layouts.
const PAIRED: u8 = 0x01;
const PAIRED_LEN: usize = 25;

/// `data` is Apple manufacturer data without the company id. None unless proximity pairing (0x07).
///
/// ```text
/// 07 19 01 | model LE | status | pods | flags,case | lid | color | state | 16 bytes encrypted
/// ```
/// Paired bits and nibbles are primary first: the low one is the pod that broadcasts.
pub fn parse_advert(data: &[u8]) -> Option<BleAdvert> {
    let [PROXIMITY_PAIRING, len, body @ ..] = data else { return None };
    let body = body.get(..usize::from(*len))?;
    let [PAIRED, m0, m1, status, pods, flags_case, lid, _color, _state, ..] = *body else { return None };

    let model = Model::from_product_id(u16::from_le_bytes([m0, m1]));
    let bit = |byte: u8, n: u8| byte >> n & 1 == 1;
    let flags = flags_case >> 4;
    let first = tenths(pods & 0xf, bit(flags, 0));
    let second = tenths(pods >> 4, bit(flags, 1));
    let encrypted = if body.len() == PAIRED_LEN { body.last_chunk().copied() } else { None };

    if model.is_headset() {
        // Bit 1 is "worn", but Max charging from empty on a desk were seen with it set.
        let place = match (bit(status, 1), bit(flags, 0)) {
            (true, false) => PodPlace::InEar,
            (true, true) => PodPlace::Unknown,
            (false, _) => PodPlace::OutOfEar,
        };
        return Some(BleAdvert {
            model,
            batteries: Batteries { headset: first, ..Default::default() },
            wear: Wear { left: place, right: place },
            primary: Side::Headset,
            lid_open: None,
            encrypted,
        });
    }

    let (this_in_case, one_in_case, both_in_case) = (bit(status, 6), bit(status, 4), bit(status, 2));
    // Bits 1 and 3 are "microphone pod" and "other pod" in ear. The microphone moves to the
    // other pod when the broadcasting one is in the case.
    let (first_worn, second_worn) =
        if this_in_case { (bit(status, 3), bit(status, 1)) } else { (bit(status, 1), bit(status, 3)) };
    let place = |worn: bool, in_case: bool, battery: Option<Battery>| {
        if worn {
            PodPlace::InEar
        } else if in_case || both_in_case || battery.is_some_and(|b| b.charging) {
            PodPlace::InCase
        } else {
            PodPlace::OutOfEar
        }
    };
    let first_place = place(first_worn, this_in_case, first);
    let second_place = place(second_worn, one_in_case && !this_in_case, second);

    let case = tenths(flags_case & 0xf, bit(flags, 2));
    let (primary, batteries, wear) = if bit(status, 5) {
        (
            Side::Left,
            Batteries { left: first, right: second, case, headset: None },
            Wear { left: first_place, right: second_place },
        )
    } else {
        (
            Side::Right,
            Batteries { left: second, right: first, case, headset: None },
            Wear { left: second_place, right: first_place },
        )
    };
    // The lid bit only means something while a pod is in the case to read it.
    let lid_open = (this_in_case || both_in_case).then_some(!bit(lid, 3));
    Some(BleAdvert { model, batteries, wear, primary, lid_open, encrypted })
}

fn tenths(nibble: u8, charging: bool) -> Option<Battery> {
    (nibble < 0xf).then_some(Battery { level: nibble.min(10) * 10, charging })
}

/// Does this resolvable private address belong to the device owning `irk`?
///
/// `irk` is least significant byte first, as the accessory sends it.
pub fn rpa_matches(irk: &[u8; 16], address: &str) -> bool {
    let Some([a, b, c, hash @ ..]) = parse_address(address) else { return false };
    // The top bits of a resolvable private address are always 01.
    if a >> 6 != 0b01 {
        return false;
    }
    // ah(): AES of the zero-padded random part, all most significant byte first.
    let mut key = *irk;
    key.reverse();
    let mut block = [0; 16];
    block[13..].copy_from_slice(&[a, b, c]);
    let mut block = block.into();
    Aes128::new(&key.into()).encrypt_block(&mut block);
    block[13..] == hash
}

fn parse_address(address: &str) -> Option<[u8; 6]> {
    let mut parts = address.split(':');
    let mut out = [0; 6];
    for byte in &mut out {
        let part = parts.next().filter(|p| p.len() == 2)?;
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// 1%-accurate levels from the encrypted tail; None if decryption yields nonsense.
///
/// Plaintext bytes 1..=3 are the broadcasting pod, the other pod and the case: bit 7 charging,
/// low bits percent, 0x7F unknown.
pub fn decrypt_batteries(keys: &ProximityKeys, advert: &BleAdvert) -> Option<Batteries> {
    let mut block = advert.encrypted?.into();
    Aes128::new(&keys.enc_key.into()).decrypt_block(&mut block);
    let level = |b: u8| match b & 0x7f {
        0x7f => Some(None),
        level @ 0..=100 => Some(Some(Battery { level, charging: b & 0x80 != 0 })),
        _ => None,
    };
    let (first, second, case) = (level(block[1])?, level(block[2])?, level(block[3])?);
    let precise = match advert.primary {
        Side::Left => Batteries { left: first, right: second, case, headset: None },
        Side::Right => Batteries { left: second, right: first, case, headset: None },
        Side::Headset => Batteries { headset: first.or(second).or(case), ..Default::default() },
    };
    // A wrong key gives random bytes that often look like percentages, so they must also agree
    // with the cleartext levels, which are in steps of 10.
    let rough = &advert.batteries;
    let pairs = [
        (precise.left, rough.left),
        (precise.right, rough.right),
        (precise.case, rough.case),
        (precise.headset, rough.headset),
    ];
    let agrees = pairs.iter().all(|pair| match pair {
        (Some(p), Some(r)) => p.level.abs_diff(r.level) <= 10,
        _ => true,
    });
    (agrees && precise != Batteries::default()).then_some(precise)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Rng, hex, mangle};

    // Received over the air.
    const MAX: &str = "07 19 01 0a 20 02 00 90 07 0f 45 93 69 81 2f f0 ab 81 13 1b f2 a2 d8 b5 36 8d 7b";
    const PRO3: &str = "07 19 01 27 20 0b 89 8f 11 00 08 42 71 87 2a f7 5d b6 79 7e 79 00 e6 cf c7 be 86";

    const KEYS: ProximityKeys = ProximityKeys { irk: [1; 16], enc_key: [7; 16] };

    fn bat(level: u8, charging: bool) -> Option<Battery> {
        Some(Battery { level, charging })
    }

    fn advert(status: u8, pods: u8, flags_case: u8, lid: u8) -> BleAdvert {
        let mut d = hex(PRO3);
        d[5..9].copy_from_slice(&[status, pods, flags_case, lid]);
        parse_advert(&d).unwrap()
    }

    /// Encrypts a plaintext that starts with `plain`.
    fn seal(advert: &mut BleAdvert, plain: [u8; 4]) {
        let mut block = [0xaa; 16];
        block[..4].copy_from_slice(&plain);
        let mut block = block.into();
        Aes128::new(&KEYS.enc_key.into()).encrypt_block(&mut block);
        advert.encrypted = Some(block.into());
    }

    #[test]
    fn real_max_advert() {
        let a = parse_advert(&hex(MAX)).unwrap();
        assert_eq!(a.model, Model::AirPodsMax);
        assert_eq!(a.primary, Side::Headset);
        assert_eq!(a.batteries, Batteries { headset: bat(0, true), ..Default::default() });
        assert_eq!(a.wear, Wear::default());
        assert_eq!(a.encrypted.unwrap()[..], hex(MAX)[11..]);
    }

    #[test]
    fn real_pro3_advert() {
        let a = parse_advert(&hex(PRO3)).unwrap();
        assert_eq!(a.model, Model::AirPodsPro3);
        assert_eq!(a.primary, Side::Right);
        assert_eq!(a.batteries.left, bat(80, false));
        assert_eq!(a.batteries.right, bat(90, false));
        assert_eq!(a.batteries.case, None);
        assert_eq!(a.wear, Wear { left: PodPlace::InEar, right: PodPlace::InEar });
        assert_eq!(a.lid_open, None);
    }

    #[test]
    fn sides_follow_the_primary() {
        // Left broadcasts from the case and charges, right is worn.
        let a = advert(0x20 | 0x40 | 0x10 | 0x02, 0xa5, 0x53, 0x00);
        assert_eq!(a.primary, Side::Left);
        assert_eq!(a.batteries.left, bat(50, true));
        assert_eq!(a.batteries.right, bat(100, false));
        assert_eq!(a.batteries.case, bat(30, true));
        assert_eq!(a.wear, Wear { left: PodPlace::InCase, right: PodPlace::InEar });
        assert_eq!(a.lid_open, Some(true));
        // Right broadcasts and is worn, left is in the case.
        let a = advert(0x10 | 0x02, 0x55, 0x03, 0x08);
        assert_eq!(a.wear, Wear { left: PodPlace::InCase, right: PodPlace::InEar });
        assert_eq!(a.lid_open, None);
        // Both in the case, lid closed.
        assert_eq!(advert(0x40 | 0x04, 0x55, 0x33, 0x08).lid_open, Some(false));
    }

    #[test]
    fn other_adverts_are_rejected() {
        // A real charging case advert, pairing mode, another Apple message, a lying length.
        assert_eq!(parse_advert(&hex("07 11 06 60 6e ef 80 cb e8 18 f0 5a 51 56 3b 53 c4 d5 19")), None);
        let mut d = hex(PRO3);
        d[2] = 0;
        assert_eq!(parse_advert(&d), None);
        assert_eq!(parse_advert(&hex("10 05 01 18 aa bb cc")), None);
        assert_eq!(parse_advert(&hex(PRO3)[..26]), None);
        // Short but honest: cleartext only.
        let mut d = hex(PRO3)[..11].to_vec();
        d[1] = 9;
        assert_eq!(parse_advert(&d).unwrap().encrypted, None);
    }

    #[test]
    fn rpa_spec_vector() {
        // Bluetooth Core, Vol 3 Part H, D.7: prand 708194, hash 0dfbaa. The IRK is printed MSB first.
        let mut irk: [u8; 16] = hex("ec0234a357c8ad05341010a60a397d9b").try_into().unwrap();
        irk.reverse();
        assert!(rpa_matches(&irk, "70:81:94:0D:FB:AA"));
        assert!(rpa_matches(&irk, "70:81:94:0d:fb:aa"));
        assert!(!rpa_matches(&irk, "70:81:94:0D:FB:AB"));
        irk.reverse();
        assert!(!rpa_matches(&irk, "70:81:94:0D:FB:AA"));
        for bad in ["", "70:81:94:0D:FB", "70:81:94:0D:FB:AA:00", "70:81:94:0D:FB:é", "+7:81:94:0D:FB:AA"] {
            assert!(!rpa_matches(&irk, bad), "{bad}");
        }
    }

    #[test]
    fn precise_levels() {
        let mut a = advert(0x0b, 0x89, 0x8f, 0x11);
        seal(&mut a, [0, 93, 0x80 | 86, 0xff]);
        let right_first = Batteries { left: bat(86, true), right: bat(93, false), ..Default::default() };
        assert_eq!(decrypt_batteries(&KEYS, &a), Some(right_first));

        let mut a = advert(0x2b, 0x89, 0x85, 0x11);
        seal(&mut a, [0, 93, 0x7f, 51]);
        let left_first = Batteries { left: bat(93, false), case: bat(51, false), ..Default::default() };
        assert_eq!(decrypt_batteries(&KEYS, &a), Some(left_first));

        let mut a = parse_advert(&hex(MAX)).unwrap();
        for plain in [[0, 0x80 | 4, 0xff, 0xff], [0, 0x7f, 0x80 | 4, 0x7f]] {
            seal(&mut a, plain);
            let headset = Batteries { headset: bat(4, true), ..Default::default() };
            assert_eq!(decrypt_batteries(&KEYS, &a), Some(headset));
        }
    }

    #[test]
    fn nonsense_levels_are_rejected() {
        let mut a = advert(0x0b, 0x89, 0x8f, 0x11);
        // Over 100, all unknown, far from the cleartext.
        for plain in [[0, 101, 86, 0xff], [0, 0xff, 0xff, 0xff], [0, 93, 20, 0xff]] {
            seal(&mut a, plain);
            assert_eq!(decrypt_batteries(&KEYS, &a), None);
        }
        a.encrypted = None;
        assert_eq!(decrypt_batteries(&KEYS, &a), None);
    }

    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng(0xb1e);
        let check = |d: &[u8]| {
            if let Some(a) = parse_advert(d) {
                decrypt_batteries(&KEYS, &a);
            }
        };
        for seed in [hex(MAX), hex(PRO3)] {
            mangle(&seed, &mut rng, check);
        }
        for _ in 0..50_000 {
            check(&rng.bytes(40));
            rpa_matches(&KEYS.irk, &String::from_utf8_lossy(&rng.bytes(20)));
        }
    }
}
