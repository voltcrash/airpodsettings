//! The AirPods' battery for the rest of the system: a BlueZ battery provider
//! (org.bluez.BatteryProvider1), so Bluetooth menus and UPower show it, as
//! Apple's devices do.
//!
//! BlueZ reads our objects with GetManagedObjects and watches their
//! PropertiesChanged signals, then shows the level as the device's
//! org.bluez.Battery1. It drops them when this process leaves the bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use dbus::arg::{PropMap, Variant};
use dbus::blocking::{Connection, Proxy};
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::MatchRule;
use dbus::strings::{ErrorName, Interface, Member};
use dbus::{Message, Path};

use crate::ble::{self, BLUEZ, RETRY, TIMEOUT};
use crate::util::log;

/// What to publish: the AirPods' address and battery level (percent).
pub type Shared = Arc<Mutex<Option<(String, u8)>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set(shared: &Shared, want: Option<(String, u8)>) {
    *lock(shared) = want;
}

const ROOT: &str = "/org/noctalia/airpods";
const PROVIDER: &str = "org.bluez.BatteryProvider1";
const MANAGER: &str = "org.bluez.BatteryProviderManager1";
const SOURCE: &str = "AirPods Control";
/// Register again this often, in case BlueZ restarted and forgot us.
const REFRESH: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
struct Published {
    adapter: Path<'static>,
    device: Path<'static>,
    address: String,
    level: u8,
}

impl Published {
    /// Our object for the device, named after BlueZ's.
    fn object(&self) -> Path<'static> {
        Path::from(format!("{ROOT}/{}", self.device.rsplit('/').next().unwrap_or("dev")))
    }

    fn props(&self) -> PropMap {
        let mut p: PropMap = HashMap::new();
        p.insert("Percentage".into(), Variant(Box::new(self.level)));
        p.insert("Device".into(), Variant(Box::new(self.device.clone())));
        p.insert("Source".into(), Variant(Box::new(SOURCE.to_string())));
        p
    }
}

fn error(msg: &Message, name: &'static str) -> Message {
    msg.error(&ErrorName::from(name), c"not here")
}

fn introspect(children: &[String], provider: bool) -> String {
    let mut xml = String::from(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" \
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n",
    );
    if provider {
        xml.push_str(&format!(
            "  <interface name=\"{PROVIDER}\">\n    <property name=\"Percentage\" type=\"y\" access=\"read\"/>\n    \
             <property name=\"Device\" type=\"o\" access=\"read\"/>\n    \
             <property name=\"Source\" type=\"s\" access=\"read\"/>\n  </interface>\n"
        ));
    }
    for child in children {
        xml.push_str(&format!("  <node name=\"{child}\"/>\n"));
    }
    xml.push_str("</node>\n");
    xml
}

/// The reply to a call on our objects.
fn answer(msg: &Message, current: Option<&Published>) -> Message {
    let path = msg.path().map(|p| p.to_string()).unwrap_or_default();
    let iface = msg.interface().map(|i| i.to_string()).unwrap_or_default();
    let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
    let ours = current.filter(|p| &*p.object() == path.as_str());
    match (iface.as_str(), member.as_str()) {
        ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") if path == ROOT => {
            let mut objects: HashMap<Path<'static>, HashMap<String, PropMap>> = HashMap::new();
            if let Some(p) = current {
                objects.insert(p.object(), HashMap::from([(PROVIDER.to_string(), p.props())]));
            }
            msg.method_return().append1(objects)
        }
        ("org.freedesktop.DBus.Properties", "GetAll") if ours.is_some() => match msg.read1::<&str>() {
            Ok(PROVIDER) => msg.method_return().append1(ours.unwrap().props()),
            _ => msg.method_return().append1(PropMap::new()),
        },
        ("org.freedesktop.DBus.Properties", "Get") if ours.is_some() => match msg.read2::<&str, &str>() {
            Ok((PROVIDER, name)) => match ours.unwrap().props().remove(name) {
                Some(v) => msg.method_return().append1(v),
                None => error(msg, "org.freedesktop.DBus.Error.UnknownProperty"),
            },
            _ => error(msg, "org.freedesktop.DBus.Error.UnknownInterface"),
        },
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            let xml = if path == ROOT {
                let children: Vec<String> = current
                    .map(|p| p.object().rsplit('/').next().unwrap_or_default().to_string())
                    .into_iter()
                    .collect();
                introspect(&children, false)
            } else if path == "/" || ROOT.starts_with(&format!("{path}/")) {
                let rest = ROOT.strip_prefix(path.trim_end_matches('/')).unwrap_or(ROOT);
                introspect(&[rest.trim_start_matches('/').split('/').next().unwrap_or_default().to_string()], false)
            } else if ours.is_some() {
                introspect(&[], true)
            } else {
                return error(msg, "org.freedesktop.DBus.Error.UnknownObject");
            };
            msg.method_return().append1(xml)
        }
        _ => error(msg, "org.freedesktop.DBus.Error.UnknownMethod"),
    }
}

fn manager(conn: &Connection, adapter: &Path<'static>, method: &str) -> Result<(), dbus::Error> {
    let proxy = Proxy::new(BLUEZ, adapter.clone(), TIMEOUT, conn);
    match proxy.method_call::<(), _, _, _>(MANAGER, method, (Path::from(ROOT),)) {
        // Registering again: we're still known.
        Err(e) if e.name() == Some("org.bluez.Error.AlreadyExists") => Ok(()),
        r => r,
    }
}

fn level_changed(p: &Published) -> Message {
    let mut changed: PropMap = HashMap::new();
    changed.insert("Percentage".into(), Variant(Box::new(p.level)));
    Message::signal(
        &p.object(),
        &Interface::from("org.freedesktop.DBus.Properties"),
        &Member::from("PropertiesChanged"),
    )
    .append3(PROVIDER, changed, Vec::<String>::new())
}

fn run(want: &Shared) -> Result<(), dbus::Error> {
    let conn = Connection::new_system()?;
    let current: Arc<Mutex<Option<Published>>> = Default::default();
    let c = current.clone();
    conn.start_receive(
        MatchRule::new_method_call(),
        Box::new(move |msg, conn| {
            let reply = answer(&msg, lock(&c).as_ref());
            let _ = conn.send(reply);
            true
        }),
    );

    let mut next_register = Instant::now();
    let mut last_error = String::new();
    loop {
        let wanted = lock(want).clone();
        let published = lock(&current).clone();
        match (wanted, published) {
            (Some((address, level)), Some(p)) if p.address == address => {
                if p.level != level {
                    let p = Published { level, ..p.clone() };
                    *lock(&current) = Some(p.clone());
                    let _ = conn.send(level_changed(&p));
                }
                if Instant::now() >= next_register {
                    let _ = manager(&conn, &p.adapter, "RegisterBatteryProvider");
                    next_register = Instant::now() + REFRESH;
                }
            }
            (Some((address, level)), published) if Instant::now() >= next_register => {
                if let Some(p) = published {
                    let _ = manager(&conn, &p.adapter, "UnregisterBatteryProvider");
                }
                // Our objects first: BlueZ reads them as soon as we register.
                let r = ble::device_path(&conn, &address).and_then(|device| {
                    let adapter =
                        ble::adapter_of(&device).ok_or_else(|| dbus::Error::new_failed("not a BlueZ device"))?;
                    let p = Published { adapter, device, address, level };
                    *lock(&current) = Some(p.clone());
                    manager(&conn, &p.adapter, "RegisterBatteryProvider")
                });
                match r {
                    Ok(()) => {
                        log!("showing the AirPods' battery to the system");
                        last_error.clear();
                        next_register = Instant::now() + REFRESH;
                    }
                    Err(e) => {
                        *lock(&current) = None;
                        let text = e.message().unwrap_or("unknown error").to_string();
                        if text != last_error {
                            log!("could not show the AirPods' battery to the system: {text}");
                            last_error = text;
                        }
                        next_register = Instant::now() + RETRY;
                    }
                }
            }
            (None, Some(p)) => {
                let _ = manager(&conn, &p.adapter, "UnregisterBatteryProvider");
                *lock(&current) = None;
                next_register = Instant::now();
            }
            _ => {}
        }
        conn.process(Duration::from_millis(500))?;
    }
}

/// Publish whatever `want` holds, on its own thread.
pub fn spawn(want: Shared) {
    let _ = thread::Builder::new().name("battery".into()).spawn(move || {
        loop {
            if let Err(e) = run(&want) {
                log!("battery provider: {}", e.message().unwrap_or("lost the system bus"));
            }
            thread::sleep(RETRY);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pods(level: u8) -> Published {
        Published {
            adapter: Path::from("/org/bluez/hci0"),
            device: Path::from("/org/bluez/hci0/dev_74_77_86_2D_57_28"),
            address: "74:77:86:2D:57:28".into(),
            level,
        }
    }

    /// A call as the bus delivers it (with a serial, which replies need).
    fn call(path: &str, iface: &str, member: &str) -> Message {
        let mut m = Message::new_method_call(":1.1", path, iface, member).unwrap();
        m.set_serial(7);
        m
    }

    #[test]
    fn bluez_reads_the_battery_level() {
        let p = pods(62);
        let reply = answer(&call(ROOT, "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"), Some(&p));
        let objects: HashMap<Path<'static>, HashMap<String, PropMap>> = reply.read1().unwrap();
        let props = &objects[&Path::from("/org/noctalia/airpods/dev_74_77_86_2D_57_28")][PROVIDER];
        assert_eq!(props["Percentage"].0.as_u64(), Some(62));
        assert_eq!(props["Device"].0.as_str(), Some("/org/bluez/hci0/dev_74_77_86_2D_57_28"));
        assert_eq!(props["Source"].0.as_str(), Some(SOURCE));

        let none = answer(&call(ROOT, "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"), None);
        assert!(none.read1::<HashMap<Path<'static>, HashMap<String, PropMap>>>().unwrap().is_empty());

        let object = p.object().to_string();
        let get = call(&object, "org.freedesktop.DBus.Properties", "Get").append2(PROVIDER, "Percentage");
        let v: Variant<u8> = answer(&get, Some(&p)).read1().unwrap();
        assert_eq!(v.0, 62);
        let all = call(&object, "org.freedesktop.DBus.Properties", "GetAll").append1(PROVIDER);
        assert_eq!(answer(&all, Some(&p)).read1::<PropMap>().unwrap().len(), 3);
    }

    #[test]
    fn unknown_calls_get_errors() {
        let p = pods(50);
        let object = p.object().to_string();
        let other = call(&object, "org.example.Nope", "Frob");
        assert_eq!(answer(&other, Some(&p)).msg_type(), dbus::MessageType::Error);
        let get = call(&object, "org.freedesktop.DBus.Properties", "Get").append2(PROVIDER, "Nope");
        assert_eq!(answer(&get, Some(&p)).msg_type(), dbus::MessageType::Error);
        // Nothing published: the device object isn't there.
        let get = call(&object, "org.freedesktop.DBus.Properties", "Get").append2(PROVIDER, "Percentage");
        assert_eq!(answer(&get, None).msg_type(), dbus::MessageType::Error);
    }

    #[test]
    fn introspection_leads_to_the_object() {
        let p = pods(50);
        let read = |path: &str| -> String {
            answer(&call(path, "org.freedesktop.DBus.Introspectable", "Introspect"), Some(&p)).read1().unwrap()
        };
        assert!(read("/").contains("<node name=\"org\"/>"));
        assert!(read("/org/noctalia").contains("<node name=\"airpods\"/>"));
        assert!(read(ROOT).contains("<node name=\"dev_74_77_86_2D_57_28\"/>"));
        assert!(read(&p.object()).contains(PROVIDER));
    }

    #[test]
    fn a_new_level_is_signalled() {
        let sig = level_changed(&pods(41));
        assert_eq!(sig.path().unwrap().to_string(), "/org/noctalia/airpods/dev_74_77_86_2D_57_28");
        let (iface, changed, gone): (String, PropMap, Vec<String>) = sig.read3().unwrap();
        assert_eq!(iface, PROVIDER);
        assert_eq!(changed["Percentage"].0.as_u64(), Some(41));
        assert!(gone.is_empty());
    }
}
