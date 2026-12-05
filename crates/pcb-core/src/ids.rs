//! Stable 64-bit item IDs.
//!
//! KiCad items carry a KIID (UUID string). `pcb-live` turns it into an
//! [`ItemId`] with 64-bit FNV-1a, the same hash the KiCad 10 IPC daemon uses
//! (SPEC 9.5), so both sides agree on IDs without a lookup table.

use crate::model::ItemId;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 64-bit FNV-1a hash of `s`.
pub fn fnv1a64(s: &str) -> u64 {
    let mut h = FNV_OFFSET;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Item ID for a KiCad KIID string.
pub fn item_id_from_uuid(uuid: &str) -> ItemId {
    fnv1a64(uuid)
}

/// Prefix of the synthetic `(uuid ...)` written for items that have no KiCad
/// UUID, so their ID survives a write/parse round trip.
pub const SYNTHETIC_UUID_PREFIX: &str = "pcb-live-id:";

/// Synthetic uuid string carrying `id` verbatim.
pub fn synthetic_uuid(id: ItemId) -> String {
    format!("{SYNTHETIC_UUID_PREFIX}{id:016x}")
}

/// Decode a synthetic uuid back to its ID.
pub fn parse_synthetic_uuid(uuid: &str) -> Option<ItemId> {
    uuid.strip_prefix(SYNTHETIC_UUID_PREFIX)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
}

/// Pad ID: pads have no stable identity in the IPC protocol, so derive one
/// from the owning footprint key (its UUID, or its reference when it has
/// none), the pad's index in the footprint, and its number.
pub fn pad_id(footprint_key: &str, index: usize, number: &str) -> ItemId {
    fnv1a64(&format!("pad:{footprint_key}:{index}:{number}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_known_vectors() {
        assert_eq!(fnv1a64(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn synthetic_round_trip() {
        let id = 0x0123_4567_89ab_cdef;
        assert_eq!(parse_synthetic_uuid(&synthetic_uuid(id)), Some(id));
        assert_eq!(parse_synthetic_uuid("003971f5-843a-4e19"), None);
    }
}
