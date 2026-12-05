//! Apple's accessory protocol (AAP): packet layouts, the settings table and
//! the per-connection session that decodes and encodes them.
//!
//! The protocol is documented by the LibrePods project
//! (https://github.com/librepods-org/librepods, docs/). Only the packet
//! layouts are used here; no LibrePods code is included.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::ble::Keys;
use crate::l2cap::Aap;
use crate::util::{self, log, py_strip};

pub const AAP_PSM: u16 = 0x1001;
pub const AAP_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
pub const APPLE_VENDOR: &str = "004c";

pub const PKT_HANDSHAKE: &[u8] = b"\x00\x00\x04\x00\x01\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00";
pub const PKT_FEATURES: &[u8] = b"\x04\x00\x04\x00\x4d\x00\xd7\x00\x00\x00\x00\x00\x00\x00\x00";
pub const PKT_NOTIFICATIONS: &[u8] = b"\x04\x00\x04\x00\x0f\x00\xff\xff\xff\xff";
/// Ask for the keys of the AirPods' Bluetooth LE broadcasts (see ble.rs).
/// They answer with OP_KEYS, but only on the channel they are serving.
pub const PKT_KEYS_REQUEST: &[u8] = b"\x04\x00\x04\x00\x30\x00\x05\x00";
pub const HDR: &[u8] = b"\x04\x00\x04\x00";

pub const OP_BATTERY: u8 = 0x04;
pub const OP_EAR: u8 = 0x06;
pub const OP_CONTROL: u8 = 0x09;
pub const OP_METADATA: u8 = 0x1D;
pub const OP_CONVERSATION: u8 = 0x4B;
pub const OP_KEYS: u8 = 0x31;
pub const OP_RENAME: u8 = 0x1A;

/// The longest name the AirPods take, in bytes of UTF-8.
pub const NAME_MAX: usize = 32;

/// Listening modes by their wire value.
const MODES: [(u8, &str); 4] = [(1, "off"), (2, "anc"), (3, "transparency"), (4, "adaptive")];

/// Listening mode configs (0x1A) bitmask: which modes press-and-hold cycles.
const CYCLE_BITS: [(&str, u8); 4] = [("off", 0x01), ("anc", 0x02), ("transparency", 0x04), ("adaptive", 0x08)];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Mode,
    /// 0x01 on, 0x02 off.
    Bool,
    /// The wire value is the index into the list.
    Enum(&'static [&'static str]),
    /// Clamped to (min, max).
    Int(i64, i64),
    /// The listening cycle bitmask.
    Mask,
}

pub struct Setting {
    pub name: &'static str,
    pub id: u8,
    pub kind: Kind,
}

pub const SETTINGS: &[Setting] = &[
    Setting { name: "listening_mode", id: 0x0D, kind: Kind::Mode },
    Setting { name: "adaptive_strength", id: 0x2E, kind: Kind::Int(0, 100) },
    Setting { name: "conversation_awareness", id: 0x28, kind: Kind::Bool },
    Setting { name: "personalized_volume", id: 0x26, kind: Kind::Bool },
    Setting { name: "one_bud_anc", id: 0x1B, kind: Kind::Bool },
    Setting { name: "allow_off", id: 0x34, kind: Kind::Bool },
    Setting { name: "listening_cycle", id: 0x1A, kind: Kind::Mask },
    Setting { name: "volume_swipe", id: 0x25, kind: Kind::Bool },
    Setting { name: "volume_swipe_interval", id: 0x23, kind: Kind::Enum(&["default", "longer", "longest"]) },
    Setting { name: "press_speed", id: 0x17, kind: Kind::Enum(&["default", "slower", "slowest"]) },
    Setting { name: "press_hold_duration", id: 0x18, kind: Kind::Enum(&["default", "shorter", "shortest"]) },
    Setting { name: "sleep_detection", id: 0x35, kind: Kind::Bool },
    Setting { name: "ear_detection", id: 0x0A, kind: Kind::Bool },
    Setting { name: "in_case_tone", id: 0x31, kind: Kind::Bool },
    Setting { name: "mic_mode", id: 0x01, kind: Kind::Enum(&["automatic", "right", "left"]) },
    Setting { name: "charge_limit", id: 0x3B, kind: Kind::Bool },
    Setting { name: "heart_rate", id: 0x30, kind: Kind::Bool },
];

/// Settings the device accepts but does not always report back on connect.
/// They are offered anyway, on the AirPods that have them (Session::offers),
/// with the last value we set (or Apple's default) marked as assumed.
pub const ALWAYS_OFFERED: [&str; 5] = ["listening_cycle", "allow_off", "ear_detection", "mic_mode", "in_case_tone"];

/// AirPods whose charging case has a speaker (for its sounds). The standard
/// AirPods 4 case has none.
const CASE_SPEAKER: [u16; 4] = [0x2014, 0x2024, 0x2027, 0x201B];

/// Modalias product ids -> marketing names and traits.
pub const PRODUCTS: &[(u16, &str, &str)] = &[
    (0x2002, "AirPods", "buds"),
    (0x200F, "AirPods (2nd gen)", "buds"),
    (0x2013, "AirPods (3rd gen)", "buds"),
    (0x2019, "AirPods 4", "buds"),
    (0x201B, "AirPods 4 (ANC)", "buds-anc"),
    (0x200E, "AirPods Pro", "pro"),
    (0x2014, "AirPods Pro 2", "pro"),
    (0x2024, "AirPods Pro 2 (USB-C)", "pro"),
    (0x2027, "AirPods Pro 3", "pro"),
    (0x200A, "AirPods Max", "max"),
    (0x201F, "AirPods Max (USB-C)", "max"),
];

pub fn product(id: u16) -> Option<(&'static str, &'static str)> {
    PRODUCTS.iter().find(|p| p.0 == id).map(|p| (p.1, p.2))
}

pub fn setting(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.name == name)
}

fn setting_by_id(id: u8) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.id == id)
}

fn mode_name(v: u8) -> Option<&'static str> {
    MODES.iter().find(|m| m.0 == v).map(|m| m.1)
}

fn mode_value(name: &str) -> Option<u8> {
    MODES.iter().find(|m| m.1 == name).map(|m| m.0)
}

fn cycle_bit(name: &str) -> Option<u8> {
    CYCLE_BITS.iter().find(|m| m.0 == name).map(|m| m.1)
}

fn ear(b: u8) -> Value {
    match b {
        0x00 => json!("in"),
        0x01 => json!("out"),
        0x02 => json!("case"),
        _ => Value::Null,
    }
}

/// A connected AirPods as BlueZ reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub address: String,
    pub name: String,
    pub product: u16,
}

/// Why a command failed. `Usage` covers Python's ValueError and RuntimeError
/// (reported as is); `Io` means the AAP socket failed and the link is gone.
#[derive(Debug)]
pub enum Error {
    Usage(String),
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

fn usage<T>(msg: impl Into<String>) -> Result<T, Error> {
    Err(Error::Usage(msg.into()))
}

// ── Session ───────────────────────────────────────────────────────────────────

pub struct Session {
    pub dev: Device,
    pub sock: Option<Aap>,
    settings: Map<String, Value>,
    reported: BTreeSet<String>,
    battery: Map<String, Value>,
    primary: Option<&'static str>,
    ear: (Value, Value),
    meta: Vec<(&'static str, String)>,
    /// The name given on this connection. It wins over metadata, which may
    /// have been sent before the rename.
    renamed: Option<String>,
    /// Whether we ever gave BlueZ an alias for these AirPods.
    pub alias_ours: bool,
    /// The name BlueZ showed when this connection started.
    pub shown_name: String,
    /// The name last handed to BlueZ on this connection.
    pub alias_asked: Option<String>,
    speaking: bool,
    remembered: Map<String, Value>,
    /// The broadcast keys, from OP_KEYS or saved from an earlier connection.
    pub keys: Option<Keys>,
}

impl Session {
    pub fn new(dev: Device) -> Session {
        let alias_ours = load_alias(&dev.address).is_some();
        let shown_name = dev.name.clone();
        let remembered = load_remembered(&dev.address);
        let keys = load_keys(&dev.address);
        Session {
            dev,
            sock: None,
            settings: Map::new(),
            reported: BTreeSet::new(),
            battery: Map::new(),
            primary: None,
            ear: (Value::Null, Value::Null),
            meta: Vec::new(),
            renamed: None,
            alias_ours,
            shown_name,
            alias_asked: None,
            speaking: false,
            remembered,
            keys,
        }
    }

    /// Open the AAP channel and send the handshake.
    pub fn open(&mut self) -> io::Result<()> {
        let timeout = Duration::from_secs(6);
        let s = Aap::connect(&self.dev.address, AAP_PSM, timeout)?;
        s.send_wait(PKT_HANDSHAKE, timeout)?;
        std::thread::sleep(Duration::from_millis(150));
        s.send_wait(PKT_FEATURES, timeout)?;
        std::thread::sleep(Duration::from_millis(150));
        s.send_wait(PKT_NOTIFICATIONS, timeout)?;
        s.send_wait(PKT_KEYS_REQUEST, timeout)?;
        self.sock = Some(s);
        Ok(())
    }

    /// Ask for the current state. A live channel answers at once with
    /// battery, ear and other packets.
    pub fn ask_state(&self) -> io::Result<()> {
        self.sock.as_ref().map_or(Ok(()), |s| s.send(PKT_NOTIFICATIONS))
    }

    /// Repeat the whole handshake on the open channel. The AirPods stop
    /// answering a channel when another client connects, even after that
    /// client leaves; a new handshake brings the channel back.
    pub fn handshake_again(&self) -> io::Result<()> {
        let Some(s) = &self.sock else { return Ok(()) };
        for pkt in [PKT_HANDSHAKE, PKT_FEATURES, PKT_NOTIFICATIONS] {
            s.send(pkt)?;
        }
        Ok(())
    }

    /// Whether either bud is in the case.
    pub fn bud_in_case(&self) -> bool {
        self.ear.0 == "case" || self.ear.1 == "case"
    }

    /// The lowest level the buds (or the headset) report, as the bar shows.
    pub fn lowest_level(&self) -> Option<u8> {
        ["left", "right", "single"]
            .iter()
            .filter_map(|name| self.battery.get(*name))
            .filter(|b| b["available"] == true)
            .filter_map(|b| b["level"].as_u64())
            .map(|l| l.min(100) as u8)
            .min()
    }

    pub fn close(&mut self) {
        self.sock = None;
    }

    // Incoming ------------------------------------------------------------------

    /// Parse one packet. Returns true when visible state changed.
    pub fn handle(&mut self, data: &[u8]) -> bool {
        if data.len() < 6 || &data[..4] != HDR {
            return false;
        }
        let op = data[4];
        let body = &data[6..];
        match op {
            OP_CONTROL if body.len() >= 2 => self.control(body[0], body[1]),
            OP_BATTERY if !body.is_empty() => self.battery(body),
            OP_EAR if body.len() >= 2 => {
                self.ear = (ear(body[0]), ear(body[1]));
                true
            }
            OP_METADATA => self.metadata(&data[5..]),
            OP_KEYS => {
                // Not part of the visible state; the daemon hands them to the scanner.
                if let Some(keys) = parse_keys(body).filter(|k| self.keys != Some(*k)) {
                    save_keys(&self.dev.address, &keys);
                    self.keys = Some(keys);
                }
                false
            }
            OP_CONVERSATION if body.len() >= 4 => {
                // 4B 00 02 00 01 <level>: 01/02 = speaking starts, 08/09 = stopped.
                let speaking = matches!(body[3], 0x01 | 0x02);
                let changed = speaking != self.speaking;
                self.speaking = speaking;
                changed
            }
            _ => false,
        }
    }

    fn control(&mut self, cid: u8, v: u8) -> bool {
        let Some(s) = setting_by_id(cid) else { return false };
        let value = match s.kind {
            Kind::Mode => mode_name(v).map(Value::from),
            Kind::Bool => match v {
                1 => Some(Value::Bool(true)),
                2 => Some(Value::Bool(false)),
                _ => None,
            },
            Kind::Enum(names) => names.get(v as usize).map(|n| Value::from(*n)),
            Kind::Int(..) => Some(Value::from(v)),
            Kind::Mask => Some(Value::from(
                CYCLE_BITS.iter().filter(|(_, bit)| v & bit != 0).map(|(m, _)| *m).collect::<Vec<_>>(),
            )),
        };
        let Some(value) = value else { return false };
        // A first report changes the snapshot even when it matches the value
        // set here: the setting is now supported and no longer assumed.
        let first = self.reported.insert(s.name.to_string());
        let changed = self.settings.get(s.name) != Some(&value);
        self.settings.insert(s.name.to_string(), value);
        first || changed
    }

    fn battery(&mut self, body: &[u8]) -> bool {
        let count = body[0] as usize;
        let mut first_pod = None;
        let mut out = Map::new();
        for i in 0..count {
            let Some(chunk) = body.get(1 + i * 5..6 + i * 5) else { break };
            let (comp, level, status) = (chunk[0], chunk[2], chunk[3]);
            let name = match comp {
                0x01 => "single",
                0x02 => "right",
                0x04 => "left",
                0x08 => "case",
                _ => continue,
            };
            if first_pod.is_none() && (name == "left" || name == "right") {
                first_pod = Some(name);
            }
            out.insert(
                name.to_string(),
                json!({
                    "level": if status != 0x04 { Value::from(level) } else { Value::Null },
                    "charging": status == 0x01,
                    "available": status != 0x04,
                }),
            );
        }
        let changed = out != self.battery;
        self.battery = out;
        if first_pod.is_some() {
            self.primary = first_pod;
        }
        changed
    }

    fn metadata(&mut self, payload: &[u8]) -> bool {
        // 0x1D: a 6-byte header, then null-terminated UTF-8 strings.
        let mut start = 6;
        if payload.len() <= start || payload[start] < 32 {
            start = 0;
            // Printable ASCII, or a whole UTF-8 character.
            let text_at = |i: usize| match payload[i] {
                32..=126 => true,
                0xC2..=0xF4 => {
                    let len = if payload[i] >= 0xF0 {
                        4
                    } else if payload[i] >= 0xE0 {
                        3
                    } else {
                        2
                    };
                    payload.get(i..i + len).is_some_and(|c| std::str::from_utf8(c).is_ok())
                }
                _ => false,
            };
            while start < payload.len() && !text_at(start) {
                start += 1;
            }
        }
        const KEYS: [&str; 7] = ["name", "model", "manufacturer", "serial", "firmware", "firmware2", "software"];
        self.meta = payload[start..]
            .split(|b| *b == 0)
            .zip(KEYS)
            .filter_map(|(field, key)| {
                let text = py_strip(&String::from_utf8_lossy(field)).to_string();
                (!text.is_empty()).then_some((key, text))
            })
            .collect();
        true
    }

    fn meta(&self, key: &str) -> Option<&str> {
        self.meta.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }

    // Outgoing ------------------------------------------------------------------

    pub fn send_control(&self, cid: u8, data: &[u8]) -> Result<(), Error> {
        let Some(sock) = &self.sock else { return usage("AirPods are not connected") };
        let mut pkt = Vec::with_capacity(11);
        pkt.extend_from_slice(HDR);
        pkt.extend_from_slice(&[OP_CONTROL, 0x00, cid]);
        let mut payload = [0u8; 4];
        let n = data.len().min(4);
        payload[..n].copy_from_slice(&data[..n]);
        pkt.extend_from_slice(&payload);
        sock.send(&pkt)?;
        Ok(())
    }

    /// Rename the AirPods. They keep the name and report it on later
    /// connections; Apple devices show it too.
    pub fn rename(&mut self, name: &str) -> Result<String, Error> {
        let name = py_strip(name);
        if name.is_empty() {
            return usage("the name can't be empty");
        }
        if name.len() > NAME_MAX {
            return usage(format!("the name can be at most {NAME_MAX} bytes"));
        }
        if name.chars().any(char::is_control) {
            return usage("the name can't contain control characters");
        }
        let Some(sock) = &self.sock else { return usage("AirPods are not connected") };
        let mut pkt = Vec::with_capacity(9 + name.len());
        pkt.extend_from_slice(HDR);
        pkt.extend_from_slice(&[OP_RENAME, 0x00, 0x01, name.len() as u8, 0x00]);
        pkt.extend_from_slice(name.as_bytes());
        sock.send(&pkt)?;
        self.renamed = Some(name.to_string());
        Ok(name.to_string())
    }

    fn allow_off_first(&mut self) -> Result<(), Error> {
        if self.settings.get("allow_off") != Some(&Value::Bool(true)) {
            // Off is only accepted once the "allow off" option is on.
            self.send_control(setting("allow_off").unwrap().id, b"\x01")?;
            self.settings.insert("allow_off".into(), Value::Bool(true));
            self.remember("allow_off", Value::Bool(true));
        }
        Ok(())
    }

    pub fn set(&mut self, name: &str, raw: &str) -> Result<(), Error> {
        let Some(s) = setting(name) else { return usage(format!("unknown setting '{name}'")) };
        let raw = py_strip(raw).to_lowercase();
        let value = match s.kind {
            Kind::Mode => {
                let Some(v) = mode_value(&raw) else {
                    return usage("mode must be off, anc, transparency or adaptive");
                };
                if raw == "off" {
                    self.allow_off_first()?;
                }
                self.send_control(s.id, &[v])?;
                Value::from(raw)
            }
            Kind::Bool => {
                let on = match raw.as_str() {
                    "1" | "on" | "true" | "yes" | "enable" | "enabled" => true,
                    "0" | "off" | "false" | "no" | "disable" | "disabled" => false,
                    _ => return usage(format!("{name} takes on/off")),
                };
                self.send_control(s.id, if on { b"\x01" } else { b"\x02" })?;
                Value::Bool(on)
            }
            Kind::Int(lo, hi) => {
                let n = match py_strip(&raw).parse::<f64>() {
                    Ok(f) if f.is_finite() => (f.trunc() as i64).clamp(lo, hi),
                    _ => return usage(format!("{name} takes a number {lo}-{hi}")),
                };
                self.send_control(s.id, &[n as u8])?;
                Value::from(n)
            }
            Kind::Enum(names) => {
                let mut raw = raw;
                if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some(n) = raw.parse::<usize>().ok().and_then(|i| names.get(i)) {
                        raw = n.to_string();
                    }
                }
                let Some(i) = names.iter().position(|n| *n == raw) else {
                    return usage(format!("{name} takes one of: {}", names.join(", ")));
                };
                self.send_control(s.id, &[i as u8])?;
                Value::from(raw)
            }
            Kind::Mask => {
                let replaced = raw.replace(',', " ");
                let mut modes: Vec<&str> = Vec::new();
                for m in replaced.split_whitespace() {
                    if !modes.contains(&m) {
                        modes.push(m);
                    }
                }
                if modes.len() < 2 || modes.iter().any(|m| cycle_bit(m).is_none()) {
                    return usage("listening_cycle takes at least two of: off anc transparency adaptive");
                }
                let mask = modes.iter().fold(0u8, |acc, m| acc | cycle_bit(m).unwrap());
                if modes.contains(&"off") {
                    self.allow_off_first()?;
                }
                self.send_control(s.id, &[mask])?;
                Value::from(CYCLE_BITS.iter().filter(|(m, _)| modes.contains(m)).map(|(m, _)| *m).collect::<Vec<_>>())
            }
        };
        self.settings.insert(name.to_string(), value.clone());
        if ALWAYS_OFFERED.contains(&name) {
            self.remember(name, value);
        }
        Ok(())
    }

    /// Move to the next mode of the press-and-hold cycle. Returns its name.
    pub fn cycle(&mut self) -> Result<String, Error> {
        const ORDER: [&str; 4] = ["off", "transparency", "adaptive", "anc"];
        fn usable(v: Option<&Value>) -> Option<&Vec<Value>> {
            v.and_then(Value::as_array).filter(|l| l.len() >= 2)
        }
        let cycle: Vec<Value> = match usable(self.settings.get("listening_cycle"))
            .or_else(|| usable(self.remembered.get("listening_cycle")))
        {
            Some(l) => l.clone(),
            None => ORDER
                .iter()
                .filter(|m| **m != "off" && (**m != "adaptive" || self.reported.contains("adaptive_strength")))
                .map(|m| Value::from(*m))
                .collect(),
        };
        let modes: Vec<&str> = ORDER.iter().copied().filter(|m| cycle.iter().any(|c| c == m)).collect();
        if modes.is_empty() {
            return usage("the listening cycle has no known modes");
        }
        let current = self.settings.get("listening_mode").and_then(Value::as_str);
        let next = match current.and_then(|c| modes.iter().position(|m| *m == c)) {
            Some(i) => modes[(i + 1) % modes.len()],
            None => modes[0],
        };
        self.set("listening_mode", next)?;
        Ok(next.to_string())
    }

    /// The AirPods' own name: given on this connection, or from their
    /// metadata.
    pub fn reported_name(&self) -> Option<&str> {
        self.renamed.as_deref().or(self.meta("name"))
    }

    fn remember(&mut self, key: &str, value: Value) {
        self.remembered.insert(key.to_string(), value);
        save_remembered(&self.dev.address, &self.remembered);
    }

    // Snapshot ------------------------------------------------------------------

    pub fn settings(&self) -> Map<String, Value> {
        self.snapshot_parts().0
    }

    /// Whether these AirPods have an always-offered setting, as Apple's
    /// settings show it. Nothing is offered until they report their settings.
    fn offers(&self, name: &str) -> bool {
        if self.reported.is_empty() {
            return false;
        }
        let family = product(self.dev.product).map_or("buds", |p| p.1);
        match name {
            "listening_cycle" | "allow_off" => self.reported.contains("listening_mode"),
            "ear_detection" => true,
            "mic_mode" => family != "max",
            "in_case_tone" => CASE_SPEAKER.contains(&self.dev.product),
            _ => false,
        }
    }

    /// Apple's default for an always-offered setting.
    fn default_value(&self, name: &str) -> Value {
        match name {
            "allow_off" => Value::Bool(false),
            "ear_detection" | "in_case_tone" => Value::Bool(true),
            "mic_mode" => Value::from("automatic"),
            _ => Value::from(
                ["transparency", "adaptive", "anc"]
                    .iter()
                    .filter(|m| **m != "adaptive" || self.reported.contains("adaptive_strength"))
                    .copied()
                    .collect::<Vec<_>>(),
            ),
        }
    }

    fn snapshot_parts(&self) -> (Map<String, Value>, Vec<String>, Vec<String>) {
        let mut supported: Vec<String> = self.reported.iter().cloned().collect();
        let mut settings = self.settings.clone();
        let mut assumed = Vec::new();
        for name in ALWAYS_OFFERED {
            if self.reported.contains(name) || !self.offers(name) {
                continue;
            }
            supported.push(name.to_string());
            // Assumed until the AirPods report it, even after we set it here:
            // they may not have applied the write.
            if !settings.contains_key(name) {
                let value = self.remembered.get(name).cloned().unwrap_or_else(|| self.default_value(name));
                settings.insert(name.to_string(), value);
            }
            assumed.push(name.to_string());
        }
        supported.sort();
        assumed.sort();
        (settings, supported, assumed)
    }

    pub fn snapshot(&self) -> Map<String, Value> {
        let (product_name, family) = product(self.dev.product).unwrap_or(("AirPods", "buds"));
        let (settings, supported, assumed) = self.snapshot_parts();
        let mut ear = Map::new();
        if let Some(primary) = self.primary {
            let secondary = if primary == "right" { "left" } else { "right" };
            ear.insert(primary.into(), self.ear.0.clone());
            ear.insert(secondary.into(), self.ear.1.clone());
        }
        let name =
            self.reported_name().or((!self.dev.name.is_empty()).then_some(self.dev.name.as_str())).unwrap_or("AirPods");
        let mut out = Map::new();
        out.insert("connected".into(), self.sock.is_some().into());
        out.insert("address".into(), self.dev.address.clone().into());
        out.insert("name".into(), name.into());
        out.insert("product".into(), product_name.into());
        out.insert("family".into(), family.into());
        out.insert("model".into(), self.meta("model").unwrap_or("").into());
        out.insert("firmware".into(), self.meta("firmware").unwrap_or("").into());
        out.insert("serial".into(), self.meta("serial").unwrap_or("").into());
        out.insert("battery".into(), Value::Object(self.battery.clone()));
        out.insert("ear".into(), Value::Object(ear));
        out.insert("speaking".into(), self.speaking.into());
        out.insert("settings".into(), Value::Object(settings));
        out.insert("supported".into(), supported.into());
        out.insert("assumed".into(), assumed.into());
        out
    }
}

// ── Remembered settings ───────────────────────────────────────────────────────

fn remembered_path(address: &str) -> PathBuf {
    util::state_dir().join(format!("{}.json", address.replace(':', "").to_lowercase()))
}

fn load_remembered(address: &str) -> Map<String, Value> {
    fs::read(remembered_path(address))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn save_remembered(address: &str, data: &Map<String, Value>) {
    let path = remembered_path(address);
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let r = fs::write(&tmp, serde_json::to_vec(data).expect("JSON map")).and_then(|_| fs::rename(&tmp, &path));
    if let Err(e) = r {
        log!("could not save remembered settings: {}", util::os_error_text(&e));
    }
}

/// OP_KEYS body: a count, then per key its type (0x01 IRK, 0x04 encryption
/// key), a zero byte, its length, a zero byte and the key.
fn parse_keys(body: &[u8]) -> Option<Keys> {
    let (mut irk, mut enc) = (None, None);
    let mut rest = body.get(1..)?;
    for _ in 0..*body.first()? {
        let (kind, len) = (*rest.first()?, *rest.get(2)? as usize);
        let key: [u8; 16] = rest.get(4..4 + len)?.try_into().ok()?;
        match kind {
            0x01 => irk = Some(key),
            0x04 => enc = Some(key),
            _ => {}
        }
        rest = &rest[4 + len..];
    }
    Some(Keys { irk: irk?, enc: enc? })
}

fn keys_path(address: &str) -> PathBuf {
    util::state_dir().join(format!("{}.keys", address.replace(':', "").to_lowercase()))
}

fn alias_path(address: &str) -> PathBuf {
    util::state_dir().join(format!("{}.alias", address.replace(':', "").to_lowercase()))
}

/// The name we last asked BlueZ to show for the AirPods.
pub fn load_alias(address: &str) -> Option<String> {
    fs::read_to_string(alias_path(address)).ok().filter(|n| !n.is_empty())
}

pub fn save_alias(address: &str, name: &str) {
    let path = alias_path(address);
    let _ = fs::create_dir_all(path.parent().unwrap_or(&path));
    if let Err(e) = fs::write(&path, name) {
        log!("could not save the AirPods' alias: {}", util::os_error_text(&e));
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 16]> {
    let v: Option<Vec<u8>> =
        (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok())).collect();
    v?.try_into().ok()
}

fn load_keys(address: &str) -> Option<Keys> {
    let v: Value = serde_json::from_slice(&fs::read(keys_path(address)).ok()?).ok()?;
    Some(Keys { irk: unhex(v["irk"].as_str()?)?, enc: unhex(v["enc"].as_str()?)? })
}

/// Save the keys readable only by the user: they identify and decrypt the
/// AirPods' broadcasts.
fn save_keys(address: &str, keys: &Keys) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = keys_path(address);
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let data = json!({"irk": hex(&keys.irk), "enc": hex(&keys.enc)}).to_string();
    // A fresh file, so the mode applies: one left over from a crash could be
    // readable by others.
    let _ = fs::remove_file(&tmp);
    let r = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data.as_bytes()))
        .and_then(|_| fs::rename(&tmp, &path));
    if let Err(e) = r {
        log!("could not save the AirPods' broadcast keys: {}", util::os_error_text(&e));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::l2cap::seqpacket_pair;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::sync::Mutex;

    /// Tests that touch XDG_STATE_HOME run one at a time.
    pub static ENV: Mutex<()> = Mutex::new(());

    pub fn with_state_dir<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "airpodsd-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // SAFETY: the ENV lock keeps every env-touching test serialized.
        unsafe {
            std::env::set_var("XDG_STATE_HOME", &dir);
            std::env::set_var("XDG_RUNTIME_DIR", &dir);
        }
        let r = f(&dir);
        let _ = fs::remove_dir_all(&dir);
        r
    }

    pub fn pods() -> Device {
        Device { address: "74:77:86:2D:57:28".into(), name: "Pods".into(), product: 0x2027 }
    }

    fn pkt(hex: &str) -> Vec<u8> {
        let hex: String = hex.split_whitespace().collect();
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
    }

    pub fn sent(peer: &OwnedFd) -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n =
                unsafe { libc::recv(peer.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, 64, libc::MSG_DONTWAIT) };
            if n <= 0 {
                return out;
            }
            out.push(buf[..n as usize].iter().map(|b| format!("{b:02x}")).collect());
        }
    }

    fn connected() -> (Session, OwnedFd) {
        let mut s = Session::new(pods());
        let (a, b) = seqpacket_pair();
        s.sock = Some(a);
        (s, b)
    }

    #[test]
    fn decodes_control_settings() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            assert!(s.handle(&pkt("04000400 0900 0d 02000000")));
            assert!(!s.handle(&pkt("04000400 0900 0d 02000000")), "same value is no change");
            assert!(s.handle(&pkt("04000400 0900 28 01000000")));
            assert!(s.handle(&pkt("04000400 0900 2e 46000000")));
            assert!(s.handle(&pkt("04000400 0900 1a 0e000000")));
            assert!(s.handle(&pkt("04000400 0900 17 01000000")));
            assert!(!s.handle(&pkt("04000400 0900 17 07000000")), "enum out of range is ignored");
            assert!(!s.handle(&pkt("04000400 0900 28 03000000")), "bool 3 is ignored");
            assert!(!s.handle(&pkt("04000400 0900 99 01000000")), "unknown control");
            assert!(!s.handle(&pkt("05000400 0900 28 02000000")), "bad header");
            assert!(!s.handle(&pkt("0400040009")), "short packet");
            let st = s.settings();
            assert_eq!(st["listening_mode"], "anc");
            assert_eq!(st["conversation_awareness"], true);
            assert_eq!(st["adaptive_strength"], 70);
            assert_eq!(st["listening_cycle"], json!(["anc", "transparency", "adaptive"]));
            assert_eq!(st["press_speed"], "slower");
        });
    }

    #[test]
    fn stores_the_broadcast_keys_privately() {
        use std::os::unix::fs::PermissionsExt;
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            assert_eq!(s.keys, None);
            // A readable temp file left behind by a crash doesn't leak them.
            let mut tmp = keys_path(&s.dev.address).into_os_string();
            tmp.push(".tmp");
            fs::create_dir_all(keys_path(&s.dev.address).parent().unwrap()).unwrap();
            fs::write(&tmp, "old").unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();
            let irk = "00112233445566778899aabbccddeeff";
            let enc = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
            let reply = format!("04000400 3100 02 01001000 {irk} 04001000 {enc}");
            assert!(!s.handle(&pkt(&reply)), "keys aren't visible state");
            let want = Keys { irk: unhex(irk).unwrap(), enc: unhex(enc).unwrap() };
            assert_eq!(s.keys, Some(want));
            let mode = fs::metadata(keys_path(&s.dev.address)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(Session::new(pods()).keys, Some(want), "loaded on the next connection");

            // Short or incomplete replies are ignored.
            let mut t = Session::new(pods());
            t.keys = None;
            t.handle(&pkt(&format!("04000400 3100 02 01001000 {irk}")));
            t.handle(&pkt(&format!("04000400 3100 01 01001000 {irk}")));
            t.handle(&pkt("04000400 3100 02 0100"));
            assert_eq!(t.keys, None);
        });
    }

    #[test]
    fn decodes_battery_ear_and_speaking() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            // right 80% discharging, left 75% charging, case disconnected.
            assert!(s.handle(&pkt("04000400 0400 03 0201500201 0401 4b0101 08014b0401")));
            assert!(!s.handle(&pkt("04000400 0400 03 0201500201 0401 4b0101 08014b0401")));
            assert!(s.handle(&pkt("04000400 0600 00 01")));
            assert!(s.handle(&pkt("04000400 4b00 02 00 01 02")));
            assert!(!s.handle(&pkt("04000400 4b00 02 00 01 01")));
            assert!(s.handle(&pkt("04000400 4b00 02 00 01 08")));
            let snap = s.snapshot();
            assert_eq!(
                snap["battery"],
                json!({
                    "right": {"level": 80, "charging": false, "available": true},
                    "left": {"level": 75, "charging": true, "available": true},
                    "case": {"level": null, "charging": false, "available": false},
                })
            );
            assert_eq!(snap["ear"], json!({"right": "in", "left": "out"}));
            assert_eq!(snap["speaking"], false);
        });
    }

    #[test]
    fn truncated_battery_keeps_whole_entries() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            assert!(s.handle(&pkt("04000400 0400 03 0401640201 0201")));
            assert_eq!(s.snapshot()["battery"], json!({"left": {"level": 100, "charging": false, "available": true}}));
            assert_eq!(s.snapshot()["ear"], json!({"left": null, "right": null}));
        });
    }

    #[test]
    fn lowest_level_skips_missing_buds_and_the_case() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            assert_eq!(s.lowest_level(), None);
            // right 80%, left 75% charging, case 10%: the buds count.
            s.handle(&pkt("04000400 0400 03 0201500201 04014b0101 08010a0201"));
            assert_eq!(s.lowest_level(), Some(75));
            // The left bud is out of reach.
            s.handle(&pkt("04000400 0400 03 0201500201 04014b0401 08010a0201"));
            assert_eq!(s.lowest_level(), Some(80));
        });
    }

    #[test]
    fn decodes_metadata() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            let mut p = pkt("04000400 1d00 000000000000");
            p.extend_from_slice(b"Lakshmi's AirPods Pro\0A3063\0Apple Inc.\0 SERIAL1 \08A356\0\0x");
            assert!(s.handle(&p));
            let snap = s.snapshot();
            assert_eq!(snap["name"], "Lakshmi's AirPods Pro");
            assert_eq!(snap["model"], "A3063");
            assert_eq!(snap["serial"], "SERIAL1");
            assert_eq!(snap["firmware"], "8A356");
            // No text at the usual offset: skip to the first printable byte.
            let mut p = pkt("04000400 1d00 010203040506");
            p.extend_from_slice(b"Pods\0M1");
            s.handle(&p);
            assert_eq!(s.snapshot()["name"], "Pods");
            assert_eq!(s.snapshot()["model"], "M1");
            assert_eq!(s.snapshot()["firmware"], "");
            // A name that isn't ASCII, in either layout.
            for header in ["04000400 1d00 000000000000", "04000400 1d00 010203040506"] {
                let mut p = pkt(header);
                p.extend_from_slice("音楽\0A3063\0".as_bytes());
                s.handle(&p);
                assert_eq!(s.snapshot()["name"], "音楽", "{header}");
            }
            // A stray lead byte in the header isn't text.
            let mut p = pkt("04000400 1d00 c20000000006");
            p.extend_from_slice(b"Pods\0M1");
            s.handle(&p);
            assert_eq!(s.snapshot()["name"], "Pods");
            assert_eq!(s.snapshot()["model"], "M1");
        });
    }

    #[test]
    fn renames_the_airpods() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            assert_eq!(s.rename("  Desk Pods ").unwrap(), "Desk Pods");
            assert_eq!(sent(&peer), ["040004001a000109004465736b20506f6473"]);
            assert_eq!(s.snapshot()["name"], "Desk Pods");
            // Metadata sent before the rename doesn't undo it.
            let mut p = pkt("04000400 1d00 000000000000");
            p.extend_from_slice(b"Old Pods\0A3063\0");
            s.handle(&p);
            assert_eq!(s.reported_name(), Some("Desk Pods"));
            assert_eq!(s.snapshot()["name"], "Desk Pods");
            // Counted in bytes: the curly apostrophe takes three.
            assert_eq!(s.rename("Lakshmi\u{2019}s AirPods Pro").unwrap(), "Lakshmi\u{2019}s AirPods Pro");
            assert_eq!(&sent(&peer)[0][..18], "040004001a00011700");
            assert_eq!(s.snapshot()["name"], "Lakshmi\u{2019}s AirPods Pro");
            assert!(s.rename(&"x".repeat(NAME_MAX)).is_ok());
            sent(&peer);
            for bad in ["", "   ", &"x".repeat(NAME_MAX + 1), "a\nb"] {
                assert!(matches!(s.rename(bad), Err(Error::Usage(_))), "{bad:?}");
            }
            assert!(sent(&peer).is_empty(), "nothing sent for a bad name");
            s.sock = None;
            assert!(matches!(s.rename("Pods"), Err(Error::Usage(_))));
        });
    }

    #[test]
    fn encodes_settings() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            s.set("conversation_awareness", " ON ").unwrap();
            s.set("adaptive_strength", "70.9").unwrap();
            s.set("adaptive_strength", "250").unwrap();
            s.set("press_speed", "2").unwrap();
            s.set("mic_mode", "left").unwrap();
            s.set("listening_mode", "transparency").unwrap();
            assert_eq!(
                sent(&peer),
                [
                    "04000400090028".to_owned() + "01000000",
                    "0400040009002e".to_owned() + "46000000",
                    "0400040009002e".to_owned() + "64000000",
                    "04000400090017".to_owned() + "02000000",
                    "04000400090001".to_owned() + "02000000",
                    "0400040009000d".to_owned() + "03000000",
                ]
            );
            let st = s.settings();
            assert_eq!(st["adaptive_strength"], 100);
            assert_eq!(st["press_speed"], "slowest");
        });
    }

    #[test]
    fn optimized_charge_limit() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            // As AirPods Pro 3 report it on connect.
            assert!(s.handle(&pkt("04000400 0900 3b 01000000")));
            assert_eq!(s.settings()["charge_limit"], true);
            assert!(s.snapshot()["supported"].as_array().unwrap().contains(&json!("charge_limit")));
            s.set("charge_limit", "off").unwrap();
            assert_eq!(sent(&peer), ["0400040009003b".to_owned() + "02000000"]);
            assert_eq!(s.settings()["charge_limit"], false);
        });
    }

    #[test]
    fn heart_rate_sensing() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            // As AirPods Pro 3 report it on connect.
            assert!(s.handle(&pkt("04000400 0900 30 01000000")));
            assert_eq!(s.settings()["heart_rate"], true);
            assert!(s.snapshot()["supported"].as_array().unwrap().contains(&json!("heart_rate")));
            s.set("heart_rate", "off").unwrap();
            assert_eq!(sent(&peer), ["04000400090030".to_owned() + "02000000"]);
            assert_eq!(s.settings()["heart_rate"], false);
        });
    }

    #[test]
    fn off_turns_allow_off_on_first() {
        with_state_dir(|dir| {
            let (mut s, peer) = connected();
            s.set("listening_mode", "off").unwrap();
            assert_eq!(sent(&peer), ["0400040009003401000000", "0400040009000d01000000"]);
            s.set("listening_mode", "off").unwrap();
            assert_eq!(sent(&peer), ["0400040009000d01000000"]);
            let saved: Value =
                serde_json::from_slice(&fs::read(dir.join("noctalia-airpods/7477862d5728.json")).unwrap()).unwrap();
            assert_eq!(saved, json!({"allow_off": true}));
        });
    }

    #[test]
    fn listening_cycle_mask() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            s.set("listening_cycle", "anc, transparency anc").unwrap();
            assert_eq!(sent(&peer), ["0400040009001a06000000"]);
            assert_eq!(s.settings()["listening_cycle"], json!(["anc", "transparency"]));
            s.set("listening_cycle", "off,adaptive").unwrap();
            assert_eq!(sent(&peer), ["0400040009003401000000", "0400040009001a09000000"]);
            for bad in ["anc", "anc,loud", ""] {
                let Err(Error::Usage(msg)) = s.set("listening_cycle", bad) else { panic!("{bad} accepted") };
                assert_eq!(msg, "listening_cycle takes at least two of: off anc transparency adaptive");
            }
            assert!(sent(&peer).is_empty());
        });
    }

    #[test]
    fn rejects_bad_values() {
        with_state_dir(|_| {
            let (mut s, peer) = connected();
            let msg = |r: Result<(), Error>| match r {
                Err(Error::Usage(m)) => m,
                _ => panic!("accepted"),
            };
            assert_eq!(msg(s.set("bogus", "1")), "unknown setting 'bogus'");
            assert_eq!(msg(s.set("listening_mode", "loud")), "mode must be off, anc, transparency or adaptive");
            assert_eq!(msg(s.set("volume_swipe", "maybe")), "volume_swipe takes on/off");
            assert_eq!(msg(s.set("adaptive_strength", "lots")), "adaptive_strength takes a number 0-100");
            assert_eq!(msg(s.set("adaptive_strength", "nan")), "adaptive_strength takes a number 0-100");
            assert_eq!(msg(s.set("press_speed", "9")), "press_speed takes one of: default, slower, slowest");
            assert!(sent(&peer).is_empty());
            let mut offline = Session::new(pods());
            assert_eq!(msg(offline.set("volume_swipe", "on")), "AirPods are not connected");
        });
    }

    #[test]
    fn cycle_uses_reported_then_remembered_then_default() {
        with_state_dir(|_| {
            let (mut s, _peer) = connected();
            // Nothing known: transparency -> anc (no adaptive without adaptive_strength).
            assert_eq!(s.cycle().unwrap(), "transparency");
            assert_eq!(s.cycle().unwrap(), "anc");
            assert_eq!(s.cycle().unwrap(), "transparency");
            s.handle(&pkt("04000400 0900 2e 32000000"));
            assert_eq!(s.cycle().unwrap(), "adaptive");
            s.set("listening_cycle", "off,anc").unwrap();
            assert_eq!(s.cycle().unwrap(), "off");
            assert_eq!(s.cycle().unwrap(), "anc");
            // A new session for the same pair remembers the cycle.
            let (mut again, _p2) = connected();
            again.handle(&pkt("04000400 0900 0d 02000000"));
            assert_eq!(again.cycle().unwrap(), "off");
        });
    }

    #[test]
    fn unreported_settings_follow_the_product_and_remember_our_value() {
        with_state_dir(|_| {
            let max = Device { product: 0x200A, ..pods() };
            let mut s = Session::new(max);
            s.handle(&pkt("04000400 0900 0d 02000000"));
            // AirPods Max: no microphone choice, no case speaker.
            assert_eq!(
                s.snapshot()["supported"],
                json!(["allow_off", "ear_detection", "listening_cycle", "listening_mode"])
            );
            let buds = Device { product: 0x2019, ..pods() };
            let mut s = Session::new(buds);
            s.handle(&pkt("04000400 0900 0d 02000000"));
            assert_eq!(
                s.snapshot()["supported"],
                json!(["allow_off", "ear_detection", "listening_cycle", "listening_mode", "mic_mode"])
            );
            // A value we set survives into the next session, still assumed.
            let (mut s, _peer) = connected();
            s.handle(&pkt("04000400 0900 0d 02000000"));
            s.set("ear_detection", "off").unwrap();
            s.set("mic_mode", "left").unwrap();
            // Set here but not echoed back: still assumed.
            let snap = s.snapshot();
            assert_eq!(snap["settings"]["mic_mode"], "left");
            assert_eq!(
                snap["assumed"],
                json!(["allow_off", "ear_detection", "in_case_tone", "listening_cycle", "mic_mode"])
            );
            // Echoed back: confirmed, which is a change to publish.
            assert!(s.handle(&pkt("04000400 0900 01 02000000")));
            assert!(!s.handle(&pkt("04000400 0900 01 02000000")));
            assert_eq!(
                s.snapshot()["assumed"],
                json!(["allow_off", "ear_detection", "in_case_tone", "listening_cycle"])
            );
            let mut again = Session::new(pods());
            again.handle(&pkt("04000400 0900 0d 02000000"));
            let snap = again.snapshot();
            assert_eq!(snap["settings"]["ear_detection"], false);
            assert_eq!(snap["settings"]["mic_mode"], "left");
            assert_eq!(snap["settings"]["in_case_tone"], true);
            assert_eq!(
                snap["assumed"],
                json!(["allow_off", "ear_detection", "in_case_tone", "listening_cycle", "mic_mode"])
            );
        });
    }

    #[test]
    fn snapshot_offers_unreported_settings() {
        with_state_dir(|_| {
            let mut s = Session::new(pods());
            assert_eq!(s.snapshot()["supported"], json!([]));
            s.handle(&pkt("04000400 0900 0d 03000000"));
            let snap = s.snapshot();
            assert_eq!(
                snap["supported"],
                json!(["allow_off", "ear_detection", "in_case_tone", "listening_cycle", "listening_mode", "mic_mode"])
            );
            assert_eq!(
                snap["assumed"],
                json!(["allow_off", "ear_detection", "in_case_tone", "listening_cycle", "mic_mode"])
            );
            assert_eq!(snap["settings"]["allow_off"], false);
            assert_eq!(snap["settings"]["listening_cycle"], json!(["transparency", "anc"]));
            assert_eq!(snap["settings"]["ear_detection"], true);
            assert_eq!(snap["settings"]["in_case_tone"], true);
            assert_eq!(snap["settings"]["mic_mode"], "automatic");
            assert_eq!(snap["connected"], false);
            assert_eq!(snap["product"], "AirPods Pro 3");
            assert_eq!(snap["family"], "pro");
            assert_eq!(snap["name"], "Pods");
            s.handle(&pkt("04000400 0900 34 02000000"));
            assert_eq!(
                s.snapshot()["assumed"],
                json!(["ear_detection", "in_case_tone", "listening_cycle", "mic_mode"])
            );
            // Reported values win over the assumed ones.
            s.handle(&pkt("04000400 0900 0a 02000000"));
            assert_eq!(s.snapshot()["settings"]["ear_detection"], false);
            assert_eq!(s.snapshot()["assumed"], json!(["in_case_tone", "listening_cycle", "mic_mode"]));
            let keys: Vec<&String> = snap.keys().collect();
            assert_eq!(
                keys,
                [
                    "connected",
                    "address",
                    "name",
                    "product",
                    "family",
                    "model",
                    "firmware",
                    "serial",
                    "battery",
                    "ear",
                    "speaking",
                    "settings",
                    "supported",
                    "assumed"
                ]
            );
        });
    }

    #[test]
    fn unknown_product_falls_back() {
        with_state_dir(|_| {
            let s = Session::new(Device { address: "AA:BB:CC:DD:EE:FF".into(), name: String::new(), product: 0 });
            let snap = s.snapshot();
            assert_eq!(
                (snap["product"].as_str(), snap["family"].as_str(), snap["name"].as_str()),
                (Some("AirPods"), Some("buds"), Some("AirPods"))
            );
        });
    }
}
