//! Finding the connected AirPods through BlueZ (via `busctl`).

use std::time::Duration;

use serde_json::Value;

use crate::proto::{AAP_UUID, APPLE_VENDOR, Device, product};
use crate::util;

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

/// Ask BlueZ for the connected AirPods. Returns (device, adapter powered).
pub fn find_airpods(prefer: Option<&str>) -> (Option<Device>, bool) {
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
    );
    let Ok(out) = out else { return (None, false) };
    if !out.success {
        return (None, false);
    }
    let Ok(reply) = serde_json::from_str::<Value>(&out.stdout) else { return (None, false) };
    match reply.get("data").and_then(|d| d.get(0)) {
        Some(objects) => pick(objects, prefer),
        None => (None, false),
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
    fn modalias_parsing() {
        assert_eq!(modalias_product("bluetooth:v004cp2027d1234"), 0x2027);
        assert_eq!(modalias_product("usb:v1d6bp0246d0558"), 0x0246);
        assert_eq!(modalias_product("bluetooth:v004c"), 0);
        assert_eq!(modalias_product("bluetooth:v004cpzz"), 0);
    }
}
