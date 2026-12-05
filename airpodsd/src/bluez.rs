//! Finding the connected AirPods through BlueZ (via `busctl`).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::proto::{AAP_UUID, APPLE_VENDOR, Device, product, save_alias};
use crate::util::{self, log};

/// Python truthiness of a decoded JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// busctl wraps every property as {"type": ..., "data": ...}.
fn prop<'a>(iface: &'a Value, name: &str) -> &'a Value {
    let v = iface.get(name).unwrap_or(&Value::Null);
    match v {
        Value::Object(o) if o.contains_key("data") => &o["data"],
        _ => v,
    }
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// The product id from a modalias such as `bluetooth:v004Cp2027d...`.
fn modalias_product(modalias: &str) -> u16 {
    match modalias.split_once('p') {
        Some((_, rest)) => {
            let digits: String = rest.chars().take(4).collect();
            u16::from_str_radix(&digits, 16).unwrap_or(0)
        }
        None => 0,
    }
}

/// Pick the AirPods from `GetManagedObjects` output. Returns
/// (device, adapter powered).
pub fn pick(objects: &Value, prefer: Option<&str>) -> (Option<Device>, bool) {
    let Some(objects) = objects.as_object() else { return (None, false) };
    let mut powered = false;
    let mut found = Vec::new();
    for ifaces in objects.values() {
        if let Some(adapter) = ifaces.get("org.bluez.Adapter1") {
            if truthy(prop(adapter, "Powered")) {
                powered = true;
            }
        }
        let Some(dev) = ifaces.get("org.bluez.Device1") else { continue };
        if !truthy(prop(dev, "Connected")) {
            continue;
        }
        let has_aap = prop(dev, "UUIDs")
            .as_array()
            .is_some_and(|l| l.iter().any(|u| u.as_str().is_some_and(|u| u.to_lowercase() == AAP_UUID)));
        let modalias = prop(dev, "Modalias").as_str().unwrap_or("").to_lowercase();
        let product_id = modalias_product(&modalias);
        let is_apple = modalias.contains(&format!("v{APPLE_VENDOR}"));
        if !has_aap && !(is_apple && product(product_id).is_some()) {
            continue;
        }
        let Some(address) = prop(dev, "Address").as_str() else { continue };
        let name = text(prop(dev, "Alias")).or(text(prop(dev, "Name"))).unwrap_or("AirPods");
        found.push(Device { address: address.to_string(), name: name.to_string(), product: product_id });
    }
    let dev = match prefer {
        Some(p) => found.into_iter().find(|d| d.address.to_lowercase() == p.to_lowercase()),
        None => found.into_iter().next(),
    };
    (dev, powered)
}

/// BlueZ's objects, as `GetManagedObjects` returns them.
fn managed_objects() -> Option<Value> {
    let out = util::run(
        "busctl",
        &[
            "--system",
            "--json=short",
            "call",
            "org.bluez",
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
        ],
        Duration::from_secs(5),
    )
    .ok()?;
    if !out.success {
        return None;
    }
    let reply = serde_json::from_str::<Value>(&out.stdout).ok()?;
    reply.get("data").and_then(|d| d.get(0)).cloned()
}

/// Ask BlueZ for the connected AirPods. Returns (device, adapter powered).
pub fn find_airpods(prefer: Option<&str>) -> (Option<Device>, bool) {
    match managed_objects() {
        Some(objects) => pick(&objects, prefer),
        None => (None, false),
    }
}

/// The object paths of the devices with this address (one per adapter).
fn device_paths(objects: &Value, address: &str) -> Vec<String> {
    let Some(objects) = objects.as_object() else { return Vec::new() };
    objects
        .iter()
        .filter(|(_, ifaces)| {
            ifaces
                .get("org.bluez.Device1")
                .and_then(|d| prop(d, "Address").as_str())
                .is_some_and(|a| a.eq_ignore_ascii_case(address))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// Show the AirPods under `name` on this computer now. BlueZ only reads the
/// new name from the AirPods when it next asks for it.
pub fn set_alias(address: &str, name: &str) -> bool {
    let Some(objects) = managed_objects() else { return false };
    let paths = device_paths(&objects, address);
    let mut ok = !paths.is_empty();
    for path in paths {
        let out = util::run(
            "busctl",
            // "--": a name may start with a hyphen.
            &["--system", "set-property", "--", "org.bluez", &path, "org.bluez.Device1", "Alias", "s", name],
            Duration::from_secs(5),
        );
        ok &= out.is_ok_and(|o| o.success);
    }
    ok
}

/// Sets BlueZ aliases on a thread of its own, one at a time, since BlueZ
/// can be slow. For each address the newest name wins over one still
/// waiting. A name BlueZ took is saved, so later connections know BlueZ
/// shows it because of us.
pub struct Aliases {
    pending: Arc<(Mutex<HashMap<String, String>>, Condvar)>,
}

impl Aliases {
    pub fn spawn(set: fn(&str, &str) -> bool) -> Self {
        let pending: Arc<(Mutex<HashMap<String, String>>, Condvar)> = Default::default();
        let p = pending.clone();
        let _ = thread::Builder::new().name("alias".into()).spawn(move || {
            loop {
                let (address, name) = {
                    let (lock, ready) = &*p;
                    let mut jobs = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while jobs.is_empty() {
                        jobs = ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
                    }
                    let address = jobs.keys().next().cloned().unwrap();
                    jobs.remove_entry(&address).unwrap()
                };
                if set(&address, &name) {
                    save_alias(&address, &name);
                } else {
                    log!("renamed the AirPods, but BlueZ still shows the old name until they reconnect");
                }
            }
        });
        Aliases { pending }
    }

    pub fn queue(&self, address: &str, name: &str) {
        let (lock, ready) = &*self.pending;
        lock.lock().unwrap_or_else(|e| e.into_inner()).insert(address.to_string(), name.to_string());
        ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn s(v: &str) -> Value {
        json!({"type": "s", "data": v})
    }

    fn device(addr: &str, connected: bool, uuids: &[&str], modalias: &str, alias: &str) -> Value {
        json!({"org.bluez.Device1": {
            "Address": s(addr), "Alias": s(alias), "Name": s("Name"),
            "Connected": {"type": "b", "data": connected},
            "UUIDs": {"type": "as", "data": uuids},
            "Modalias": s(modalias),
        }})
    }

    fn objects(devs: Vec<(&str, Value)>, powered: bool) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("/org/bluez/hci0".into(), json!({"org.bluez.Adapter1": {"Powered": {"type": "b", "data": powered}}}));
        for (path, v) in devs {
            m.insert(path.into(), v);
        }
        Value::Object(m)
    }

    #[test]
    fn finds_by_aap_uuid_or_apple_modalias() {
        let o = objects(
            vec![
                (
                    "/d/keyboard",
                    device(
                        "11:11:11:11:11:11",
                        true,
                        &["00001124-0000-1000-8000-00805f9b34fb"],
                        "usb:v046dp4023",
                        "Keys",
                    ),
                ),
                ("/d/off", device("22:22:22:22:22:22", false, &[AAP_UUID], "bluetooth:v004cp2027", "Old")),
                ("/d/pods", device("74:77:86:2D:57:28", true, &[], "bluetooth:v004Cp2027d1234", "Pods")),
                ("/d/beats", device("33:33:33:33:33:33", true, &["74EC2172-0BAD-4D01-8F77-997B2BE0722A"], "", "")),
            ],
            true,
        );
        let (dev, powered) = pick(&o, None);
        assert!(powered);
        assert_eq!(dev, Some(Device { address: "74:77:86:2D:57:28".into(), name: "Pods".into(), product: 0x2027 }));
        let (dev, _) = pick(&o, Some("33:33:33:33:33:33"));
        assert_eq!(dev, Some(Device { address: "33:33:33:33:33:33".into(), name: "Name".into(), product: 0 }));
        assert_eq!(pick(&o, Some("99:99:99:99:99:99")), (None, true));
    }

    #[test]
    fn unknown_apple_product_needs_the_uuid() {
        let o =
            objects(vec![("/d/mouse", device("44:44:44:44:44:44", true, &[], "bluetooth:v004cp0269", "Mouse"))], false);
        assert_eq!(pick(&o, None), (None, false));
    }

    #[test]
    fn finds_the_device_paths_for_an_address() {
        let o = objects(
            vec![
                ("/org/bluez/hci0/dev_74_77_86_2D_57_28", device("74:77:86:2D:57:28", true, &[], "", "Pods")),
                ("/org/bluez/hci1/dev_74_77_86_2D_57_28", device("74:77:86:2D:57:28", false, &[], "", "Pods")),
                ("/org/bluez/hci0/dev_11_11_11_11_11_11", device("11:11:11:11:11:11", true, &[], "", "Keys")),
            ],
            true,
        );
        let mut paths = device_paths(&o, "74:77:86:2d:57:28");
        paths.sort();
        assert_eq!(paths, ["/org/bluez/hci0/dev_74_77_86_2D_57_28", "/org/bluez/hci1/dev_74_77_86_2D_57_28"]);
        assert!(device_paths(&o, "99:99:99:99:99:99").is_empty());
    }

    #[test]
    fn modalias_parsing() {
        assert_eq!(modalias_product("bluetooth:v004cp2027d1234"), 0x2027);
        assert_eq!(modalias_product("usb:v1d6bp0246d0558"), 0x0246);
        assert_eq!(modalias_product("bluetooth:v004c"), 0);
        assert_eq!(modalias_product("bluetooth:v004cpzz"), 0);
    }
}
