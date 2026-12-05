//! A live model of the PipeWire graph, kept on its own thread.
//!
//! The thread connects to PipeWire, binds the objects the audio card needs
//! (every node, Bluetooth devices, links from their registry properties, and
//! the `default` and `sm-settings` metadata) and mirrors their state into the
//! shared `Graph`. After every change it writes a byte to the wake pipe, so
//! the daemon's poll loop re-reads the audio link at once instead of polling
//! pw-dump. If PipeWire goes away the graph is cleared and the thread
//! reconnects every few seconds.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::device::{Device, DeviceChangeMask, DeviceInfoRef, DeviceListener};
use pw::main_loop::MainLoopRc;
use pw::metadata::{Metadata, MetadataListener};
use pw::node::{Node, NodeChangeMask, NodeInfoRef, NodeListener, NodeState};
use pw::registry::GlobalObject;
use pw::spa;
use pw::spa::param::{ParamInfoFlags, ParamType};
use pw::spa::pod::Value as PodValue;
use pw::spa::pod::deserialize::PodDeserializer;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;
use serde_json::Value;

use crate::audio::{Graph, MetadataObj, Profile};
use crate::util::log;

pub type Shared = Arc<Mutex<Graph>>;

const RETRY: Duration = Duration::from_secs(3);
const PW_ID_CORE: u32 = 0;
const METADATA_NAMES: [&str; 2] = ["default", "sm-settings"];

pub fn lock(graph: &Shared) -> MutexGuard<'_, Graph> {
    graph.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wake the daemon's poll loop. A full pipe already means "changed".
fn poke(wake: &OwnedFd) {
    let _ = unsafe { libc::write(wake.as_raw_fd(), b"x".as_ptr() as *const libc::c_void, 1) };
}

fn dict(props: &DictRef) -> HashMap<String, String> {
    props.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn node_state(state: &NodeState) -> &'static str {
    match state {
        NodeState::Error(_) => "error",
        NodeState::Creating => "creating",
        NodeState::Suspended => "suspended",
        NodeState::Idle => "idle",
        NodeState::Running => "running",
    }
}

fn availability(id: u32) -> &'static str {
    match id {
        spa::sys::SPA_PARAM_AVAILABILITY_no => "no",
        spa::sys::SPA_PARAM_AVAILABILITY_yes => "yes",
        _ => "unknown",
    }
}

/// Decode one `SPA_TYPE_OBJECT_ParamProfile` pod.
pub fn parse_profile(bytes: &[u8]) -> Option<Profile> {
    let (_, PodValue::Object(obj)) = PodDeserializer::deserialize_any_from(bytes).ok()? else { return None };
    let mut p = Profile { available: "unknown".into(), ..Profile::default() };
    for prop in obj.properties {
        match (prop.key, prop.value) {
            (spa::sys::SPA_PARAM_PROFILE_index, PodValue::Int(i)) => p.index = i,
            (spa::sys::SPA_PARAM_PROFILE_name, PodValue::String(s)) => p.name = s,
            (spa::sys::SPA_PARAM_PROFILE_priority, PodValue::Int(i)) => p.priority = i,
            (spa::sys::SPA_PARAM_PROFILE_available, PodValue::Id(id)) => p.available = availability(id.0).into(),
            _ => {}
        }
    }
    Some(p)
}

/// A param enumeration in flight: results collect here until the core
/// answers the sync sent after it, then replace the device's list at once.
struct Pending {
    device: u32,
    param: ParamType,
    sync: i32,
    items: Vec<Profile>,
    /// The param changed again while this enumeration ran.
    again: bool,
}

// Listeners come before their proxy in every entry: fields drop in order,
// and a listener must unhook itself while the proxy's hook list still exists.
struct DeviceEntry {
    _listener: DeviceListener,
    proxy: Device,
    /// Last seen flags per param id; a flip of the SERIAL bit means "changed".
    flags: HashMap<u32, u32>,
}

#[derive(Default)]
struct Local {
    nodes: HashMap<u32, (NodeListener, Node)>,
    devices: HashMap<u32, DeviceEntry>,
    metadata: HashMap<u32, (MetadataListener, Metadata)>,
    pending: Vec<Pending>,
    initial_sync: Option<i32>,
}

struct Ctx {
    graph: Shared,
    wake: OwnedFd,
    core: pw::core::CoreWeak,
    local: RefCell<Local>,
}

impl Ctx {
    fn changed(&self) {
        poke(&self.wake);
    }

    fn sync(&self) -> Option<i32> {
        self.core.upgrade()?.sync(0).ok().map(|s| s.seq())
    }

    /// Ask a device for one param list, unless that list is already coming.
    fn enumerate(&self, device: u32, param: ParamType) {
        let mut local = self.local.borrow_mut();
        if let Some(p) = local.pending.iter_mut().find(|p| p.device == device && p.param == param) {
            p.again = true;
            return;
        }
        let Some(entry) = local.devices.get(&device) else { return };
        entry.proxy.enum_params(0, Some(param), 0, u32::MAX);
        drop(local);
        if let Some(sync) = self.sync() {
            self.local.borrow_mut().pending.push(Pending { device, param, sync, items: Vec::new(), again: false });
        }
    }

    fn device_info(&self, id: u32, info: &DeviceInfoRef) {
        let mask = info.change_mask();
        if mask.contains(DeviceChangeMask::PROPS) {
            if let Some(props) = info.props() {
                lock(&self.graph).devices.entry(id).or_default().props = dict(props);
                self.changed();
            }
        }
        if !mask.contains(DeviceChangeMask::PARAMS) {
            return;
        }
        let mut wanted = Vec::new();
        {
            let mut local = self.local.borrow_mut();
            let Some(entry) = local.devices.get_mut(&id) else { return };
            for p in info.params() {
                let param = p.id();
                if param != ParamType::EnumProfile && param != ParamType::Profile {
                    continue;
                }
                let flags = p.flags().bits();
                // The Profile flags flip when a switch starts, and a read then
                // can still return the old profile; no flip follows when it
                // completes. So re-read the profile on every device update.
                if entry.flags.insert(param.as_raw(), flags) == Some(flags) && param != ParamType::Profile {
                    continue;
                }
                if p.flags().contains(ParamInfoFlags::READ) {
                    wanted.push(param);
                }
            }
        }
        for param in wanted {
            self.enumerate(id, param);
        }
    }

    fn device_param(&self, id: u32, param: ParamType, pod: Option<&spa::pod::Pod>) {
        let Some(profile) = pod.and_then(|p| parse_profile(p.as_bytes())) else { return };
        let mut local = self.local.borrow_mut();
        if let Some(p) = local.pending.iter_mut().find(|p| p.device == id && p.param == param) {
            p.items.push(profile);
        }
    }

    fn done(&self, seq: i32) {
        let mut local = self.local.borrow_mut();
        let mut changed = false;
        if local.initial_sync == Some(seq) {
            local.initial_sync = None;
            lock(&self.graph).connected = true;
            changed = true;
        }
        let (finished, rest): (Vec<Pending>, Vec<Pending>) = local.pending.drain(..).partition(|p| p.sync == seq);
        local.pending = rest;
        drop(local);
        let mut again = Vec::new();
        {
            let mut graph = lock(&self.graph);
            for p in finished {
                if let Some(dev) = graph.devices.get_mut(&p.device) {
                    if p.param == ParamType::EnumProfile {
                        dev.enum_profiles = p.items;
                    } else {
                        dev.profile = p.items;
                    }
                    changed = true;
                }
                if p.again {
                    again.push((p.device, p.param));
                }
            }
        }
        for (device, param) in again {
            self.enumerate(device, param);
        }
        if changed {
            self.changed();
        }
    }

    fn node_info(&self, id: u32, info: &NodeInfoRef) {
        let mask = info.change_mask();
        let mut device = None;
        {
            let mut graph = lock(&self.graph);
            let node = graph.nodes.entry(id).or_default();
            if mask.contains(NodeChangeMask::PROPS) {
                if let Some(props) = info.props() {
                    node.props = dict(props);
                    device = node.props.get("device.id").and_then(|d| d.parse::<u32>().ok());
                }
            }
            if mask.contains(NodeChangeMask::STATE) || node.state.is_none() {
                node.state = Some(node_state(&info.state()).to_string());
            }
        }
        // A Bluetooth device's nodes appear once a profile switch completes:
        // read its profile again then (see device_info).
        if let Some(device) = device.filter(|d| self.local.borrow().devices.contains_key(d)) {
            self.enumerate(device, ParamType::Profile);
        }
        self.changed();
    }

    fn metadata_property(&self, id: u32, subject: u32, key: Option<&str>, type_: Option<&str>, value: Option<&str>) {
        if subject != 0 {
            return;
        }
        {
            let mut graph = lock(&self.graph);
            let Some(meta) = graph.metadata.get_mut(&id) else { return };
            match (key, value) {
                (None, _) => meta.entries.clear(),
                (Some(k), None) => {
                    meta.entries.remove(k);
                }
                (Some(k), Some(v)) => {
                    // Like pw-dump: JSON-typed values are parsed, the rest are strings.
                    let parsed = if type_ == Some("Spa:String:JSON") {
                        serde_json::from_str(v).unwrap_or_else(|_| Value::from(v))
                    } else {
                        Value::from(v)
                    };
                    meta.entries.insert(k.to_string(), parsed);
                }
            }
        }
        self.changed();
    }

    fn global(self: &Rc<Self>, registry: &pw::registry::RegistryRc, obj: &GlobalObject<&DictRef>) {
        let id = obj.id;
        let prop = |k: &str| obj.props.and_then(|p| p.get(k));
        match obj.type_ {
            ObjectType::Node => {
                let Ok(proxy) = registry.bind::<Node, _>(obj) else { return };
                let ctx = Rc::downgrade(self);
                let listener = proxy
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(ctx) = ctx.upgrade() {
                            ctx.node_info(id, info);
                        }
                    })
                    .register();
                self.local.borrow_mut().nodes.insert(id, (listener, proxy));
            }
            ObjectType::Device if prop("device.api") == Some("bluez5") => {
                let Ok(proxy) = registry.bind::<Device, _>(obj) else { return };
                let (info_ctx, param_ctx) = (Rc::downgrade(self), Rc::downgrade(self));
                let listener = proxy
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(ctx) = info_ctx.upgrade() {
                            ctx.device_info(id, info);
                        }
                    })
                    .param(move |_seq, param, _index, _next, pod| {
                        if let Some(ctx) = param_ctx.upgrade() {
                            ctx.device_param(id, param, pod);
                        }
                    })
                    .register();
                self.local
                    .borrow_mut()
                    .devices
                    .insert(id, DeviceEntry { _listener: listener, proxy, flags: HashMap::new() });
            }
            ObjectType::Link => {
                let node = |k| prop(k).and_then(|v| v.parse::<u32>().ok());
                if let (Some(output), Some(input)) = (node("link.output.node"), node("link.input.node")) {
                    lock(&self.graph).links.insert(id, (output, input));
                    self.changed();
                }
            }
            ObjectType::Metadata => {
                let Some(name) = prop("metadata.name").filter(|n| METADATA_NAMES.contains(n)) else { return };
                let Ok(proxy) = registry.bind::<Metadata, _>(obj) else { return };
                lock(&self.graph).metadata.insert(id, MetadataObj { name: name.to_string(), ..MetadataObj::default() });
                let ctx = Rc::downgrade(self);
                let listener = proxy
                    .add_listener_local()
                    .property(move |subject, key, type_, value| {
                        if let Some(ctx) = ctx.upgrade() {
                            ctx.metadata_property(id, subject, key, type_, value);
                        }
                        0
                    })
                    .register();
                self.local.borrow_mut().metadata.insert(id, (listener, proxy));
            }
            _ => {}
        }
    }

    fn global_remove(&self, id: u32) {
        {
            let mut local = self.local.borrow_mut();
            local.nodes.remove(&id);
            local.devices.remove(&id);
            local.metadata.remove(&id);
            local.pending.retain(|p| p.device != id);
        }
        let mut graph = lock(&self.graph);
        let removed = graph.nodes.remove(&id).is_some()
            | graph.devices.remove(&id).is_some()
            | graph.links.remove(&id).is_some()
            | graph.metadata.remove(&id).is_some();
        drop(graph);
        if removed {
            self.changed();
        }
    }
}

/// Connect once and mirror the graph until the connection drops.
fn run(graph: &Shared, wake: &OwnedFd) -> Result<(), pw::Error> {
    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core: CoreRc = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let ctx = Rc::new(Ctx {
        graph: graph.clone(),
        wake: wake.try_clone().map_err(|_| pw::Error::CreationFailed)?,
        core: core.downgrade(),
        local: RefCell::new(Local::default()),
    });

    let quit = mainloop.downgrade();
    let done_ctx = Rc::downgrade(&ctx);
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == PW_ID_CORE {
                if let Some(ctx) = done_ctx.upgrade() {
                    ctx.done(seq.seq());
                }
            }
        })
        .error(move |id, _seq, res, message| {
            // Errors about single objects (one vanished mid-request) are
            // harmless; a broken connection ends this session.
            if id == PW_ID_CORE && res == -libc::EPIPE {
                log!("PipeWire connection lost: {message}");
                if let Some(mainloop) = quit.upgrade() {
                    mainloop.quit();
                }
            }
        })
        .register();

    let (global_ctx, remove_ctx) = (Rc::downgrade(&ctx), Rc::downgrade(&ctx));
    let weak_registry = registry.downgrade();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |obj| {
            if let (Some(ctx), Some(registry)) = (global_ctx.upgrade(), weak_registry.upgrade()) {
                ctx.global(&registry, obj);
            }
        })
        .global_remove(move |id| {
            if let Some(ctx) = remove_ctx.upgrade() {
                ctx.global_remove(id);
            }
        })
        .register();

    // The graph counts as connected once the first round of globals and
    // their info has arrived, so the card doesn't flash "no device".
    ctx.local.borrow_mut().initial_sync = ctx.sync();
    mainloop.run();
    Ok(())
}

/// Start the PipeWire thread. It runs for the life of the process.
pub fn spawn(graph: Shared, wake: OwnedFd) {
    thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || {
            pw::init();
            let mut reported = false;
            loop {
                match run(&graph, &wake) {
                    Ok(()) => reported = false,
                    Err(e) if !reported => {
                        log!("could not connect to PipeWire: {e}");
                        reported = true;
                    }
                    Err(_) => {}
                }
                *lock(&graph) = Graph::default();
                poke(&wake);
                thread::sleep(RETRY);
            }
        })
        .expect("spawn the PipeWire thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::pod::serialize::PodSerializer;
    use spa::pod::{Object, Property, PropertyFlags};
    use spa::utils::{Id, SpaTypes};
    use std::io::Cursor;

    fn profile_pod(index: i32, name: &str, priority: i32, available: u32) -> Vec<u8> {
        let prop = |key, value| Property { key, flags: PropertyFlags::empty(), value };
        let obj = PodValue::Object(Object {
            type_: SpaTypes::ObjectParamProfile.as_raw(),
            id: ParamType::EnumProfile.as_raw(),
            properties: vec![
                prop(spa::sys::SPA_PARAM_PROFILE_index, PodValue::Int(index)),
                prop(spa::sys::SPA_PARAM_PROFILE_name, PodValue::String(name.into())),
                prop(spa::sys::SPA_PARAM_PROFILE_description, PodValue::String("High Fidelity".into())),
                prop(spa::sys::SPA_PARAM_PROFILE_priority, PodValue::Int(priority)),
                prop(spa::sys::SPA_PARAM_PROFILE_available, PodValue::Id(Id(available))),
            ],
        });
        PodSerializer::serialize(Cursor::new(Vec::new()), &obj).unwrap().0.into_inner()
    }

    /// The fields the audio card reads, for comparing two graphs.
    fn projection(g: &Graph) -> Value {
        const KEYS: [&str; 13] = [
            "media.class",
            "node.name",
            "node.description",
            "node.nick",
            "application.name",
            "application.process.binary",
            "node.link-group",
            "stream.capture.sink",
            "stream.monitor",
            "api.bluez5.address",
            "api.bluez5.codec",
            "api.bluez5.profile",
            "device.api",
        ];
        let pick = |props: &HashMap<String, String>| -> Value {
            KEYS.iter().filter_map(|k| props.get(*k).map(|v| (k.to_string(), Value::from(v.as_str())))).collect()
        };
        serde_json::json!({
            "nodes": g.nodes.iter().map(|(id, n)| (id.to_string(), serde_json::json!([pick(&n.props), n.state]))).collect::<serde_json::Map<_, _>>(),
            "devices": g.devices.iter().filter(|(_, d)| d.props.get("device.api").map(String::as_str) == Some("bluez5"))
                .map(|(id, d)| (id.to_string(), serde_json::json!([pick(&d.props), format!("{:?}", d.enum_profiles), format!("{:?}", d.profile)])))
                .collect::<serde_json::Map<_, _>>(),
            "links": g.links.values().collect::<std::collections::BTreeSet<_>>(),
            "metadata": g.metadata.values().filter(|m| METADATA_NAMES.contains(&m.name.as_str()))
                .map(|m| (m.name.clone(), serde_json::json!(m.entries
                            .iter()
                            .filter(|(k, _)| matches!(k.as_str(), crate::audio::AUTOSWITCH_KEY | "default.audio.source"))
                            .collect::<std::collections::BTreeMap<_, _>>())))
                .collect::<serde_json::Map<_, _>>(),
        })
    }

    fn live_graph() -> (Shared, OwnedFd) {
        let graph: Shared = Arc::new(Mutex::new(Graph::default()));
        let (rx, tx) = crate::daemon::pipe().unwrap();
        spawn(graph.clone(), tx);
        let start = std::time::Instant::now();
        while !lock(&graph).connected {
            assert!(start.elapsed() < Duration::from_secs(5), "PipeWire did not sync");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(300));
        (graph, rx)
    }

    /// Against the running PipeWire: the live graph matches pw-dump, and a
    /// new recording shows up without polling.
    /// cargo test -- --ignored --nocapture live_
    #[test]
    #[ignore]
    fn live_graph_matches_pw_dump() {
        let (graph, _rx) = live_graph();
        let out = crate::util::run("pw-dump", &[], Duration::from_secs(5)).unwrap();
        let dumped = Graph::from_pw_dump(&serde_json::from_str(&out.stdout).unwrap());
        let (live, want) = (projection(&lock(&graph)), projection(&dumped));
        println!(
            "nodes {} devices {} links {} metadata {}",
            live["nodes"].as_object().unwrap().len(),
            live["devices"].as_object().unwrap().len(),
            live["links"].as_array().unwrap().len(),
            live["metadata"].as_object().unwrap().len()
        );
        assert_eq!(live, want);
    }

    /// Needs connected Bluetooth headphones: switches their profile back and
    /// forth with wpctl and checks the mirrored current profile follows.
    /// The switch flips the Profile flags once, before the device reports the
    /// new profile, so a read on the flag change alone went stale.
    #[test]
    #[ignore]
    fn live_profile_follows_switches() {
        let (graph, _rx) = live_graph();
        let pick = |kind: &str| {
            let g = lock(&graph);
            let (id, dev) = g.devices.iter().next().expect("no Bluetooth audio device connected");
            let index = dev.enum_profiles.iter().find(|p| p.name == kind).expect("profile").index;
            (*id, index, dev.profile.first().map(|p| p.name.clone()))
        };
        let (_, _, start) = pick("a2dp-sink");
        let start = start.expect("current profile");
        let other = if start == "a2dp-sink" { "headset-head-unit" } else { "a2dp-sink" };
        for want in [other, start.as_str(), other, start.as_str()] {
            let (dev, index, _) = pick(want);
            crate::util::run("wpctl", &["set-profile", &dev.to_string(), &index.to_string()], Duration::from_secs(5))
                .unwrap();
            let t = std::time::Instant::now();
            while pick(want).2.as_deref() != Some(want) {
                assert!(t.elapsed() < Duration::from_secs(5), "profile stuck at {:?}, want {want}", pick(want).2);
                thread::sleep(Duration::from_millis(20));
            }
            println!("{want} after {:?}", t.elapsed());
            thread::sleep(Duration::from_millis(1500));
            assert_eq!(pick(want).2.as_deref(), Some(want), "profile changed back on its own");
        }
    }

    #[test]
    #[ignore]
    fn live_recording_is_seen_within_a_second() {
        let (graph, rx) = live_graph();
        assert!(lock(&graph).recording_apps().is_empty(), "something is already recording");
        let wav = std::env::temp_dir().join(format!("airpodsd-live-{}.wav", std::process::id()));
        let start = std::time::Instant::now();
        let mut rec = std::process::Command::new("pw-record").arg(&wav).spawn().unwrap();
        let seen = loop {
            let apps = lock(&graph).recording_apps();
            if !apps.is_empty() {
                break apps;
            }
            assert!(start.elapsed() < Duration::from_secs(3), "recording not seen");
            let mut pfd = libc::pollfd { fd: rx.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, 100) };
            let mut buf = [0u8; 64];
            unsafe { libc::read(rx.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, 64) };
        };
        let started = start.elapsed();
        rec.kill().unwrap();
        rec.wait().unwrap();
        let stop = std::time::Instant::now();
        while !lock(&graph).recording_apps().is_empty() {
            assert!(stop.elapsed() < Duration::from_secs(3), "recording end not seen");
            thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&wav);
        println!("seen {seen:?} after {started:?}; cleared after {:?}", stop.elapsed());
    }

    #[test]
    fn parses_profile_pods() {
        let bytes = profile_pod(1, "a2dp-sink", 130, spa::sys::SPA_PARAM_AVAILABILITY_yes);
        assert_eq!(
            parse_profile(&bytes),
            Some(Profile { index: 1, name: "a2dp-sink".into(), priority: 130, available: "yes".into() })
        );
        let bytes = profile_pod(4, "headset-head-unit", 3, spa::sys::SPA_PARAM_AVAILABILITY_no);
        assert_eq!(parse_profile(&bytes).unwrap().available, "no");
        let bytes = profile_pod(0, "off", 0, spa::sys::SPA_PARAM_AVAILABILITY_unknown);
        assert_eq!(parse_profile(&bytes).unwrap().available, "unknown");
        assert_eq!(parse_profile(b"junk"), None);
    }
}
