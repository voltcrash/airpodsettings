//! The AirPods' Bluetooth LE broadcasts ("proximity pairing" messages).
//!
//! AirPods advertise their state a few times a second, from a rotating
//! random address. The case battery is only in these broadcasts: the AAP
//! battery report leaves it out. The useful part of each broadcast is
//! encrypted, and the AirPods hand out the keys over AAP (see
//! `proto::PKT_KEYS_REQUEST`): an identity resolving key (IRK) that tells
//! their rotating addresses apart from other Apple devices', and an
//! encryption key for the payload.

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};

/// The keys the AirPods hand out over AAP.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Keys {
    /// Identity resolving key, as the AirPods send it (least significant
    /// byte first).
    pub irk: [u8; 16],
    /// Encryption key for the last 16 bytes of each broadcast.
    pub enc: [u8; 16],
}

/// The case battery from one broadcast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaseReading {
    pub level: u8,
    pub charging: bool,
}

/// Apple's company ID in the manufacturer data.
pub const APPLE: u16 = 0x004C;
/// Manufacturer-data type of a proximity pairing message, and its length.
const PROXIMITY: u8 = 0x07;
const PROXIMITY_LEN: u8 = 25;

fn aes_encrypt(key: &[u8; 16], block: &[u8; 16]) -> [u8; 16] {
    let mut b = GenericArray::clone_from_slice(block);
    Aes128::new(GenericArray::from_slice(key)).encrypt_block(&mut b);
    b.into()
}

fn aes_decrypt(key: &[u8; 16], block: &[u8; 16]) -> [u8; 16] {
    let mut b = GenericArray::clone_from_slice(block);
    Aes128::new(GenericArray::from_slice(key)).decrypt_block(&mut b);
    b.into()
}

/// "6C:EF:A2:9B:B4:95" -> the six octets, most significant first.
fn octets(address: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = address.split(':');
    for o in &mut out {
        let p = parts.next()?;
        if p.len() != 2 {
            return None;
        }
        *o = u8::from_str_radix(p, 16).ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// The Bluetooth `ah` hash of a resolvable private address's random part
/// (Core spec, Vol 3, Part H, 2.2.2): AES-128 of the zero-padded random part
/// under the IRK, keeping the lowest 24 bits.
fn ah(irk: &[u8; 16], prand: [u8; 3]) -> [u8; 3] {
    let mut key = *irk;
    key.reverse(); // the spec's e() takes the key most significant byte first
    let mut block = [0u8; 16];
    block[13..].copy_from_slice(&prand);
    let out = aes_encrypt(&key, &block);
    [out[13], out[14], out[15]]
}

/// Whether `address` is a resolvable private address made from `irk`, that
/// is, whether these AirPods sent the broadcast.
pub fn resolves(irk: &[u8; 16], address: &str) -> bool {
    let Some(o) = octets(address) else { return false };
    // The top two bits of a resolvable private address are 0b01.
    o[0] >> 6 == 0b01 && ah(irk, [o[0], o[1], o[2]]) == [o[3], o[4], o[5]]
}

/// Find the proximity pairing message in Apple's manufacturer data, which
/// can hold several type-length-value records.
fn proximity(data: &[u8]) -> Option<&[u8; 27]> {
    let mut i = 0;
    while i + 2 <= data.len() {
        let (kind, len) = (data[i], data[i + 1] as usize);
        let end = i + 2 + len;
        if kind == PROXIMITY && len == PROXIMITY_LEN as usize {
            return data.get(i..end)?.try_into().ok();
        }
        i = end;
    }
    None
}

/// The case battery from Apple manufacturer data sent from `address`, if
/// it's a broadcast from these AirPods that knows the case. Only a bud in
/// the case reports it; the others send 0xFF.
pub fn case_battery(keys: &Keys, address: &str, data: &[u8]) -> Option<CaseReading> {
    let msg = proximity(data)?;
    if !resolves(&keys.irk, address) {
        return None;
    }
    let payload: &[u8; 16] = msg[11..].try_into().ok()?;
    let plain = aes_decrypt(&keys.enc, payload);
    let raw = plain[3];
    let (charging, level) = (raw & 0x80 != 0, raw & 0x7F);
    // 0xFF: this bud doesn't know; levels above 100 never come from a real case.
    (raw != 0xFF && level <= 100).then_some(CaseReading { level, charging })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const KEYS: Keys = Keys {
        irk: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xF0, 0x0F],
        enc: [0xA0, 0xB1, 0xC2, 0xD3, 0xE4, 0xF5, 0x06, 0x17, 0x28, 0x39, 0x4A, 0x5B, 0x6C, 0x7D, 0x8E, 0x9F],
    };

    /// A resolvable private address for `irk` with the given random part.
    pub fn rpa(irk: &[u8; 16], prand: [u8; 3]) -> String {
        let prand = [(prand[0] & 0x3F) | 0x40, prand[1], prand[2]];
        let h = ah(irk, prand);
        [prand[0], prand[1], prand[2], h[0], h[1], h[2]]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// Apple manufacturer data with a proximity message whose encrypted
    /// part decrypts to `plain`, after another record.
    pub fn broadcast(keys: &Keys, plain: [u8; 16]) -> Vec<u8> {
        let mut d = vec![0x10, 0x02, 0x0B, 0x1C]; // a "nearby" record first
        d.extend_from_slice(&[PROXIMITY, PROXIMITY_LEN, 0x01, 0x27, 0x20, 0x53, 0x79, 0xD5, 0x56, 0x00, 0x05]);
        d.extend_from_slice(&aes_encrypt(&keys.enc, &plain));
        d
    }

    #[test]
    fn ah_matches_the_core_spec_sample() {
        // Core spec Vol 3, Part H, D.7: IRK ec0234a3 57c8ad05 341010a6 0a397d9b,
        // prand 708194 -> hash 0dfbaa (keys and values most significant first).
        let mut irk: [u8; 16] =
            [0xec, 0x02, 0x34, 0xa3, 0x57, 0xc8, 0xad, 0x05, 0x34, 0x10, 0x10, 0xa6, 0x0a, 0x39, 0x7d, 0x9b];
        irk.reverse(); // AirPods send it least significant byte first
        assert_eq!(ah(&irk, [0x70, 0x81, 0x94]), [0x0d, 0xfb, 0xaa]);
        assert!(resolves(&irk, "70:81:94:0D:FB:AA"));
    }

    #[test]
    fn only_these_airpods_addresses_resolve() {
        let a = rpa(&KEYS.irk, [0x12, 0x34, 0x56]);
        assert!(resolves(&KEYS.irk, &a));
        let mut other = KEYS.irk;
        other[0] ^= 1;
        assert!(!resolves(&other, &a), "another device's IRK");
        assert!(!resolves(&KEYS.irk, "74:77:86:2D:57:28"), "a public address");
        assert!(!resolves(&KEYS.irk, "not an address"));
    }

    #[test]
    fn reads_the_case_battery() {
        let a = rpa(&KEYS.irk, [0x01, 0x02, 0x03]);
        let mut plain = [0u8; 16];
        plain[1..4].copy_from_slice(&[0xDA, 0x4E, 0xB6]); // 90% charging, 78%, case 54% charging
        let got = case_battery(&KEYS, &a, &broadcast(&KEYS, plain));
        assert_eq!(got, Some(CaseReading { level: 54, charging: true }));

        plain[3] = 0x21;
        assert_eq!(case_battery(&KEYS, &a, &broadcast(&KEYS, plain)), Some(CaseReading { level: 33, charging: false }));
    }

    #[test]
    fn ignores_what_isnt_a_case_reading() {
        let a = rpa(&KEYS.irk, [0x01, 0x02, 0x03]);
        let mut plain = [0u8; 16];
        plain[3] = 0xFF; // a bud outside the case doesn't know
        assert_eq!(case_battery(&KEYS, &a, &broadcast(&KEYS, plain)), None);
        plain[3] = 0xFE; // "charging, 126%"
        assert_eq!(case_battery(&KEYS, &a, &broadcast(&KEYS, plain)), None);

        plain[3] = 0x32;
        let data = broadcast(&KEYS, plain);
        assert_eq!(case_battery(&KEYS, "74:77:86:2D:57:28", &data), None, "not from these AirPods");
        assert_eq!(case_battery(&KEYS, &a, &data[..20]), None, "cut short");
        assert_eq!(case_battery(&KEYS, &a, &[0x10, 0x05, 0x01]), None, "no proximity record");
    }
}
