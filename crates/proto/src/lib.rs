//! Apple Accessory Protocol packets and proximity-pairing adverts. Pure functions.
mod aap;
mod ble;
mod sensor;

pub use aap::{Encoder, HANDSHAKE, SessionStep, decode, request_notifications, session_step, set_features};
pub use ble::{decrypt_batteries, parse_advert, rpa_matches};

#[cfg(test)]
mod testutil {
    /// Hex with optional spaces.
    pub fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s.chars().filter_map(|c| c.to_digit(16)).map(|d| d as u8).collect();
        digits.chunks(2).map(|c| c[0] << 4 | c[1]).collect()
    }

    /// Small deterministic generator (xorshift64), so failures reproduce.
    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        pub fn bytes(&mut self, max: usize) -> Vec<u8> {
            let len = self.next() as usize % (max + 1);
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    /// Runs `f` on every truncation of `seed` and on many corrupted copies.
    pub fn mangle(seed: &[u8], rng: &mut Rng, mut f: impl FnMut(&[u8])) {
        for end in 0..=seed.len() {
            f(&seed[..end]);
        }
        for _ in 0..5_000 {
            let mut m = seed.to_vec();
            for _ in 0..1 + rng.next() % 4 {
                let i = rng.next() as usize % m.len();
                m[i] = rng.next() as u8;
            }
            m.truncate(1 + rng.next() as usize % m.len());
            f(&m);
        }
    }
}
