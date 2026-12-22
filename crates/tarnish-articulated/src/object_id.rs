//! Pure-Rust 12-byte MongoDB-compatible ObjectId generation and validation.
//!
//! Format: 4-byte big-endian Unix timestamp (seconds) + 5-byte process-unique random
//! value + 3-byte wrapping atomic counter, formatted as 24 lowercase hex characters.

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const HEX_LENGTH: usize = 24;
const COUNTER_MASK: u32 = 0x00ff_ffff;

struct GeneratorState {
    process_random: [u8; 5],
    counter: AtomicU32,
}

fn state() -> &'static GeneratorState {
    static STATE: OnceLock<GeneratorState> = OnceLock::new();
    STATE.get_or_init(|| {
        let mut h1 = RandomState::new().build_hasher();
        h1.write_u32(std::process::id());
        let seed_a = h1.finish();
        let mut h2 = RandomState::new().build_hasher();
        h2.write_u64(seed_a);
        let seed_b = h2.finish();
        let bytes = seed_a.to_be_bytes();
        GeneratorState {
            process_random: [bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]],
            counter: AtomicU32::new((seed_b as u32) & COUNTER_MASK),
        }
    })
}

/// Generate a fresh 24-character lowercase hexadecimal ObjectId string.
#[must_use]
pub fn generate_object_id() -> String {
    let generator = state();
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as u32);
    let count = generator.counter.fetch_add(1, Ordering::Relaxed) & COUNTER_MASK;

    let mut raw = [0u8; 12];
    raw[0..4].copy_from_slice(&seconds.to_be_bytes());
    raw[4..9].copy_from_slice(&generator.process_random);
    let count_bytes = count.to_be_bytes();
    raw[9..12].copy_from_slice(&count_bytes[1..4]);

    let mut hex = String::with_capacity(HEX_LENGTH);
    for byte in raw {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Whether `value` is a valid 24-character lowercase hexadecimal ObjectId string.
#[must_use]
pub fn is_object_id(value: &str) -> bool {
    value.len() == HEX_LENGTH
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{generate_object_id, is_object_id};

    #[test]
    fn generates_unique_valid_object_ids() {
        let mut seen = HashSet::with_capacity(128);
        for _ in 0..128 {
            let id = generate_object_id();
            assert!(is_object_id(&id), "invalid object id: {id}");
            assert!(seen.insert(id), "duplicate object id generated");
        }
    }

    #[test]
    fn rejects_invalid_object_ids() {
        assert!(!is_object_id(""));
        assert!(!is_object_id("short"));
        assert!(!is_object_id("zzzzzzzzzzzzzzzzzzzzzzzz"));
        assert!(!is_object_id("507f1f77bcf86cd79943901"));
        assert!(!is_object_id("507f1f77bcf86cd799439011a"));
        assert!(is_object_id("507f1f77bcf86cd799439011"));
        assert!(!is_object_id("507F1F77BCF86CD799439011"));
    }
}
