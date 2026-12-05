//! The AirPods' Bluetooth LE broadcasts ("proximity pairing" messages).
//!
//! AirPods advertise their state a few times a second, from a rotating
//! random address. The case battery is only in these broadcasts: the AAP
//! battery report leaves it out. The useful part of each broadcast is
//! encrypted, and the AirPods hand out the keys over AAP (see
//! `proto::PKT_KEYS_REQUEST`): an identity resolving key (IRK) that tells
//! their rotating addresses apart from other Apple devices', and an
//! encryption key for the payload.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use aes::Aes128;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use dbus::Path;
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::stdintf::org_freedesktop_dbus::{
    ObjectManager, ObjectManagerInterfacesAdded, PropertiesPropertiesChanged,
};
use dbus::blocking::{Connection, Proxy};
use dbus::message::MatchRule;

use crate::util::log;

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

// ── Scanner ──────────────────────────────────────────────────────────────────

/// What the daemon wants scanned, and what the scanner last saw.
#[derive(Default)]
pub struct Scan {
    /// Scan for these AirPods (their keys and public address), or not at all.
    pub want: Option<(Keys, String)>,
    /// The last case reading and when it arrived.
    pub case: Option<(CaseReading, Instant)>,
}

pub type Shared = Arc<Mutex<Scan>>;

pub fn lock(scan: &Shared) -> MutexGuard<'_, Scan> {
    scan.lock().unwrap_or_else(|e| e.into_inner())
}

pub const BLUEZ: &str = "org.bluez";
pub const TIMEOUT: Duration = Duration::from_secs(5);
pub const RETRY: Duration = Duration::from_secs(5);
/// Ask BlueZ to scan again this often, in case it restarted and forgot.
const RESCAN: Duration = Duration::from_secs(30);
/// Stops to try, RETRY apart, before leaving the bus instead: BlueZ ends the
/// discovery of a client that goes away.
const STOP_TRIES: u32 = 3;

/// Apple's manufacturer data out of a Device1 `ManufacturerData` value
/// (a{qv}, the v holding ay).
fn apple_data(v: &dyn RefArg) -> Option<Vec<u8>> {
    let mut items = v.as_iter()?;
    while let (Some(key), Some(value)) = (items.next(), items.next()) {
        if key.as_u64() == Some(APPLE as u64) {
            let bytes = value.as_iter()?.next()?; // unwrap the variant
            return bytes.as_iter()?.map(|b| b.as_u64().map(|n| n as u8)).collect();
        }
    }
    None
}

/// "/org/bluez/hci0/dev_6C_EF_A2_9B_B4_95" -> "6C:EF:A2:9B:B4:95".
fn address_of(path: &str) -> Option<String> {
    Some(path.rsplit_once("/dev_")?.1.replace('_', ":"))
}

/// Feed one device's changed properties to the scan state. Returns true
/// when the case reading changed.
fn on_device(scan: &Shared, path: &str, props: &PropMap) -> bool {
    let Some(data) = props.get("ManufacturerData").and_then(|v| apple_data(&*v.0)) else { return false };
    let Some(address) = address_of(path) else { return false };
    let mut s = lock(scan);
    let Some((keys, _)) = &s.want else { return false };
    let Some(reading) = case_battery(keys, &address, &data) else { return false };
    let changed = s.case.map(|(c, _)| c) != Some(reading);
    s.case = Some((reading, Instant::now()));
    changed
}

/// Wake the daemon's poll loop. A full pipe already means "changed".
fn poke(wake: &OwnedFd) {
    let _ = unsafe { libc::write(wake.as_raw_fd(), b"x".as_ptr() as *const libc::c_void, 1) };
}

/// The AirPods' BlueZ object. Pairs known to several adapters use the one
/// they're connected on.
pub fn device_path(conn: &Connection, address: &str) -> Result<Path<'static>, dbus::Error> {
    let root = Proxy::new(BLUEZ, "/", TIMEOUT, conn);
    let mut known = None;
    for (path, ifaces) in root.get_managed_objects()? {
        let Some(dev) = ifaces.get("org.bluez.Device1") else { continue };
        if !dev.get("Address").and_then(|a| a.0.as_str()).is_some_and(|a| a.eq_ignore_ascii_case(address)) {
            continue;
        }
        if dev.get("Connected").and_then(|c| c.0.as_u64()) == Some(1) {
            return Ok(path);
        }
        known.get_or_insert(path);
    }
    known.ok_or_else(|| dbus::Error::new_failed("the AirPods are not known to BlueZ"))
}

/// The adapter a device object belongs to.
pub fn adapter_of(device: &Path<'static>) -> Option<Path<'static>> {
    device.rsplit_once("/dev_").map(|(adapter, _)| Path::from(adapter.to_string()))
}

/// The adapter the AirPods are connected through.
fn adapter_for(conn: &Connection, address: &str) -> Result<Path<'static>, dbus::Error> {
    adapter_of(&device_path(conn, address)?).ok_or_else(|| dbus::Error::new_failed("not a BlueZ device"))
}

fn start_scan(conn: &Connection, adapter: &Path<'static>) -> Result<(), dbus::Error> {
    let proxy = Proxy::new(BLUEZ, adapter.clone(), TIMEOUT, conn);
    let mut filter: PropMap = HashMap::new();
    filter.insert("Transport".into(), Variant(Box::new("le".to_string())));
    filter.insert("DuplicateData".into(), Variant(Box::new(true)));
    proxy.method_call::<(), _, _, _>("org.bluez.Adapter1", "SetDiscoveryFilter", (filter,))?;
    match proxy.method_call::<(), _, _, _>("org.bluez.Adapter1", "StartDiscovery", ()) {
        Err(e) if e.name() == Some("org.bluez.Error.InProgress") => Ok(()),
        r => r,
    }
}

fn stop_scan(conn: &Connection, adapter: &Path<'static>) -> Result<(), dbus::Error> {
    let proxy = Proxy::new(BLUEZ, adapter.clone(), TIMEOUT, conn);
    proxy.method_call::<(), _, _, _>("org.bluez.Adapter1", "StopDiscovery", ())
}

/// Whether a failed stop is worth repeating: it got no answer in time, or
/// BlueZ refused it while our start was still pending (that start can
/// still succeed).
fn stop_again(e: &dbus::Error) -> bool {
    matches!(
        e.name(),
        Some(
            "org.freedesktop.DBus.Error.NoReply"
                | "org.freedesktop.DBus.Error.Timeout"
                | "org.bluez.Error.InProgress"
                | "org.bluez.Error.Busy"
        )
    )
}

/// Stop discovery on the adapters in `started`, except `keep`. One whose
/// stop should be repeated stays listed.
fn stop_others(conn: &Connection, started: &mut Vec<Path<'static>>, keep: Option<&Path<'static>>) {
    started.retain(|a| Some(a) == keep || stop_scan(conn, a).is_err_and(|e| stop_again(&e)));
}

fn run(scan: &Shared, wake: &Arc<OwnedFd>) -> Result<(), dbus::Error> {
    let conn = Connection::new_system()?;
    let (s, w) = (scan.clone(), wake.clone());
    let changed = MatchRule::new_signal("org.freedesktop.DBus.Properties", "PropertiesChanged").with_sender(BLUEZ);
    conn.add_match(changed, move |sig: PropertiesPropertiesChanged, _, msg| {
        let path = msg.path().map(|p| p.to_string()).unwrap_or_default();
        if sig.interface_name == "org.bluez.Device1" && on_device(&s, &path, &sig.changed_properties) {
            poke(&w);
        }
        true
    })?;
    let (s, w) = (scan.clone(), wake.clone());
    let added = MatchRule::new_signal("org.freedesktop.DBus.ObjectManager", "InterfacesAdded").with_sender(BLUEZ);
    conn.add_match(added, move |sig: ObjectManagerInterfacesAdded, _, _| {
        if let Some(props) = sig.interfaces.get("org.bluez.Device1") {
            if on_device(&s, &sig.object, props) {
                poke(&w);
            }
        }
        true
    })?;

    // Adapters we asked to scan: a start that timed out may still have
    // worked, so it counts too. And when to ask BlueZ again.
    let mut started: Vec<Path<'static>> = Vec::new();
    let mut announced = false;
    let mut next_start = Instant::now();
    // When to try stopping again, after a stop that has to be repeated.
    let mut next_stop = Instant::now();
    let mut stop_tries = 0;
    loop {
        let want = lock(scan).want.as_ref().map(|(_, address)| address.clone());
        match want {
            Some(address) if Instant::now() >= next_start => {
                next_start = Instant::now() + RETRY;
                // Stopping starts over once a scan is wanted again; the
                // starts pace any stops of other adapters.
                stop_tries = 0;
                next_stop = Instant::now();
                match adapter_for(&conn, &address) {
                    Ok(adapter) => {
                        stop_others(&conn, &mut started, Some(&adapter));
                        if !started.contains(&adapter) {
                            started.push(adapter.clone());
                        }
                        match start_scan(&conn, &adapter) {
                            Ok(()) => {
                                if !announced {
                                    log!("scanning for the AirPods' broadcasts");
                                    announced = true;
                                }
                                next_start = Instant::now() + RESCAN;
                            }
                            Err(e) => log!(
                                "could not scan for the AirPods' broadcasts: {}",
                                e.message().unwrap_or("unknown error")
                            ),
                        }
                    }
                    Err(e) => {
                        log!("could not scan for the AirPods' broadcasts: {}", e.message().unwrap_or("unknown error"))
                    }
                }
            }
            None if !started.is_empty() && Instant::now() >= next_stop => {
                stop_others(&conn, &mut started, None);
                announced = false;
                next_start = Instant::now();
                if started.is_empty() {
                    stop_tries = 0;
                } else {
                    stop_tries += 1;
                    if stop_tries >= STOP_TRIES {
                        return Err(dbus::Error::new_failed("BlueZ would not stop scanning; leaving the bus stops it"));
                    }
                    next_stop = Instant::now() + RETRY;
                }
            }
            _ => {}
        }
        conn.process(Duration::from_millis(500))?;
    }
}

/// Run the scanner on its own thread. It scans while `Scan::want` is set,
/// stores case readings in `Scan::case` and pokes `wake` when they change.
pub fn spawn(scan: Shared, wake: OwnedFd) {
    let wake = Arc::new(wake);
    let _ = thread::Builder::new().name("ble".into()).spawn(move || {
        loop {
            if let Err(e) = run(&scan, &wake) {
                log!("broadcast scanner: {}", e.message().unwrap_or("lost the system bus"));
            }
            thread::sleep(RETRY);
        }
    });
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

    /// ManufacturerData as BlueZ sends it: a{qv} holding ay.
    fn manufacturer_data(entries: &[(u16, Vec<u8>)]) -> PropMap {
        let map: HashMap<u16, Variant<Box<dyn RefArg>>> =
            entries.iter().map(|(k, v)| (*k, Variant(Box::new(v.clone()) as Box<dyn RefArg>))).collect();
        let mut props: PropMap = HashMap::new();
        props.insert("ManufacturerData".into(), Variant(Box::new(map)));
        props
    }

    #[test]
    fn repeats_stops_that_may_not_have_happened() {
        let err = |name: &str| dbus::Error::new_custom(name, "x");
        assert!(stop_again(&err("org.freedesktop.DBus.Error.NoReply")));
        assert!(stop_again(&err("org.bluez.Error.InProgress")));
        assert!(!stop_again(&err("org.bluez.Error.Failed")), "no discovery started");
        assert!(!stop_again(&err("org.bluez.Error.NotReady")), "adapter off");
    }

    #[test]
    fn scanner_keeps_the_latest_case_reading() {
        let scan: Shared = Default::default();
        let a = rpa(&KEYS.irk, [0x0A, 0x0B, 0x0C]);
        let path = format!("/org/bluez/hci0/dev_{}", a.replace(':', "_"));
        let mut plain = [0u8; 16];
        plain[3] = 0xB6;
        let props = manufacturer_data(&[(0x0006, vec![1, 2]), (APPLE, broadcast(&KEYS, plain))]);

        assert!(!on_device(&scan, &path, &props), "nothing wanted, nothing read");
        lock(&scan).want = Some((KEYS, "74:77:86:2D:57:28".into()));
        assert!(on_device(&scan, &path, &props));
        assert_eq!(lock(&scan).case.map(|(c, _)| c), Some(CaseReading { level: 54, charging: true }));
        assert!(!on_device(&scan, &path, &props), "same reading");
        assert!(!on_device(&scan, "/org/bluez/hci0/dev_74_77_86_2D_57_28", &props), "someone else's address");
        assert!(!on_device(&scan, &path, &HashMap::new()), "no manufacturer data");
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
