//! The AirPods' Bluetooth audio link, read from a live model of the PipeWire
//! graph (kept up to date by `pw.rs`).
//!
//! While an app records from a Bluetooth headset, WirePlumber switches it from
//! A2DP (stereo playback, no mic) to the HFP headset profile (mic, but mono
//! voice-band audio). That is the "audio quality dies when the mic is on" drop.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use serde_json::{Value, json};

use crate::util;

pub const AUTOSWITCH_KEY: &str = "bluetooth.autoswitch-to-headset-profile";

/// One entry of a device's EnumProfile or Profile param.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub index: i32,
    pub name: String,
    pub priority: i32,
    /// "yes", "no" or "unknown".
    pub available: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeObj {
    pub props: HashMap<String, String>,
    /// "running", "idle", ... once the node reported its state.
    pub state: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceObj {
    pub props: HashMap<String, String>,
    pub enum_profiles: Vec<Profile>,
    pub profile: Vec<Profile>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetadataObj {
    pub name: String,
    /// Subject 0 only. JSON-typed values are parsed, others are strings.
    pub entries: HashMap<String, Value>,
}

/// The parts of the PipeWire graph the audio card needs, keyed by global id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graph {
    /// False until the first full sync with the PipeWire daemon, and again
    /// after it goes away.
    pub connected: bool,
    pub nodes: BTreeMap<u32, NodeObj>,
    pub devices: BTreeMap<u32, DeviceObj>,
    /// link id -> (output node, input node)
    pub links: BTreeMap<u32, (u32, u32)>,
    pub metadata: BTreeMap<u32, MetadataObj>,
}

/// Python truthiness of a property, as pw-dump would have typed it: "",
/// "0", "false" and "null" are falsy.
fn truthy(v: Option<&String>) -> bool {
    match v.map(String::as_str) {
        None | Some("" | "false" | "null") => false,
        Some(s) => !matches!(s.parse::<f64>(), Ok(n) if n == 0.0),
    }
}

/// `a or b or c` over optional properties.
fn first<'a>(props: &'a HashMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| props.get(*k).filter(|v| truthy(Some(v))).map(String::as_str))
}

fn same_address(props: &HashMap<String, String>, address: &str) -> bool {
    props.get("api.bluez5.address").is_some_and(|a| a.to_lowercase() == address.to_lowercase())
}

pub fn profile_kind(name: &str) -> &'static str {
    if name.starts_with("a2dp-sink") {
        "a2dp"
    } else if name.starts_with("headset-head-unit") {
        "headset"
    } else if name == "off" {
        "off"
    } else {
        "other"
    }
}

impl Graph {
    /// Apps capturing from a mic right now: running input streams, minus
    /// filter/loopback internals (node.link-group) and sink monitors.
    pub fn recording_apps(&self) -> Vec<Value> {
        let mut sources: HashMap<u32, u32> = HashMap::new();
        for (output, input) in self.links.values() {
            sources.entry(*input).or_insert(*output);
        }
        let mut out: Vec<Value> = Vec::new();
        for (id, node) in &self.nodes {
            let p = &node.props;
            if p.get("media.class").map(String::as_str) != Some("Stream/Input/Audio")
                || node.state.as_deref() != Some("running")
            {
                continue;
            }
            if truthy(p.get("node.link-group"))
                || p.get("stream.capture.sink").map(String::as_str) == Some("true")
                || p.get("stream.monitor").map(String::as_str) == Some("true")
            {
                continue;
            }
            let src = sources.get(id).and_then(|s| self.nodes.get(s));
            let mic = src.and_then(|s| first(&s.props, &["node.description", "node.nick", "node.name"]));
            let app = first(p, &["application.name", "application.process.binary", "node.name"]).unwrap_or("?");
            let entry = json!({"app": app, "mic": mic});
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
        out
    }

    fn metadata(&self, name: &str) -> Option<&HashMap<String, Value>> {
        // A later object of the same name wins, like a dict built in id order.
        self.metadata.values().rfind(|m| m.name == name).map(|m| &m.entries)
    }

    /// The AirPods' PipeWire profile and codec, and the mic apps record from.
    /// None when PipeWire has no device for this address.
    pub fn audio_link(&self, address: &str) -> Option<Value> {
        if !self.connected {
            return None;
        }
        let device = self.devices.values().rfind(|d| same_address(&d.props, address))?;
        let mut codecs: HashMap<&str, &str> = HashMap::new();
        let mut descriptions: HashMap<&str, &str> = HashMap::new();
        for node in self.nodes.values() {
            let p = &node.props;
            if let Some(name) = p.get("node.name").filter(|n| !n.is_empty()) {
                descriptions.insert(name, first(p, &["node.description", "node.nick"]).unwrap_or(name));
            }
            if same_address(p, address) {
                if let Some(codec) = p.get("api.bluez5.codec").filter(|c| !c.is_empty()) {
                    codecs.insert(p.get("media.class").map_or("", String::as_str), codec);
                }
            }
        }
        let current = device.profile.first().map_or("", |p| p.name.as_str());
        let default_source = self
            .metadata("default")
            .and_then(|m| m.get("default.audio.source"))
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let autoswitch = self.metadata("sm-settings").and_then(|m| m.get(AUTOSWITCH_KEY));
        let profiles: BTreeSet<&str> = device
            .enum_profiles
            .iter()
            .filter(|e| e.available != "no")
            .map(|e| profile_kind(&e.name))
            .filter(|k| matches!(*k, "a2dp" | "headset"))
            .collect();
        let codec = codecs.get("Audio/Sink").or(codecs.get("Audio/Source"));
        Some(json!({
            "profile": if current.is_empty() { Value::Null } else { profile_kind(current).into() },
            "codec": codec,
            "mic": descriptions.get(default_source),
            // WirePlumber's autoswitch off = stay on A2DP when an app records.
            "keep_quality": autoswitch == Some(&Value::Bool(false)),
            "recording": self.recording_apps(),
            "wireplumber": matches!(autoswitch, Some(Value::Bool(_))),
            "profiles": profiles.into_iter().collect::<Vec<_>>(),
        }))
    }

    /// (device id, profile index) of the best profile of a kind. PipeWire
    /// gives the bare name ("a2dp-sink", "headset-head-unit") to the best codec.
    pub fn profile_target(&self, address: &str, kind: &str) -> Result<(u32, i32), String> {
        let bare = if kind == "a2dp" { "a2dp-sink" } else { "headset-head-unit" };
        if let Some((id, dev)) = self.devices.iter().find(|(_, d)| same_address(&d.props, address)) {
            let mut profiles: Vec<&Profile> =
                dev.enum_profiles.iter().filter(|e| profile_kind(&e.name) == kind && e.available != "no").collect();
            profiles.sort_by_key(|e| (e.name != bare, -(e.priority as i64)));
            if let Some(best) = profiles.first() {
                return Ok((*id, best.index));
            }
        }
        Err(format!("The AirPods have no {kind} profile in PipeWire"))
    }
}

// ── WirePlumber commands ──────────────────────────────────────────────────────

fn wpctl(prog: &str, args: &[&str], what: &str) -> Result<(), String> {
    let out = util::run(prog, args, Duration::from_secs(5))
        .map_err(|e| format!("wpctl failed: {}", util::os_error_text(&e)))?;
    if !out.success {
        let msg = if out.stderr.is_empty() { &out.stdout } else { &out.stderr };
        let msg = util::py_strip(msg);
        return Err(if msg.is_empty() { what.to_string() } else { msg.to_string() });
    }
    Ok(())
}

/// Turn WirePlumber's switch to headset mode on recording off (on=true) or
/// back on. Saved, so it survives a restart; applies to every headset.
pub fn set_keep_quality(prog: &str, on: bool) -> Result<(), String> {
    wpctl(prog, &["settings", "--save", AUTOSWITCH_KEY, if on { "false" } else { "true" }], "wpctl failed")
}

pub fn set_profile(prog: &str, device: u32, index: i32) -> Result<(), String> {
    wpctl(prog, &["set-profile", &device.to_string(), &index.to_string()], "wpctl set-profile failed")
}

#[cfg(test)]
impl Graph {
    /// Build a graph from `pw-dump` output (tests and the Python comparison).
    pub fn from_pw_dump(objects: &Value) -> Graph {
        fn props(v: Option<&Value>) -> HashMap<String, String> {
            v.and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_string)))
                        .collect()
                })
                .unwrap_or_default()
        }
        fn profiles(v: Option<&Value>) -> Vec<Profile> {
            v.and_then(Value::as_array)
                .map(|l| {
                    l.iter()
                        .map(|e| Profile {
                            index: e.get("index").and_then(Value::as_i64).unwrap_or(0) as i32,
                            name: e.get("name").and_then(Value::as_str).unwrap_or("").into(),
                            priority: e.get("priority").and_then(Value::as_i64).unwrap_or(0) as i32,
                            available: e.get("available").and_then(Value::as_str).unwrap_or("unknown").into(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        let mut g = Graph { connected: true, ..Graph::default() };
        for o in objects.as_array().into_iter().flatten() {
            let id = o.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
            let info = o.get("info").unwrap_or(&Value::Null);
            match o.get("type").and_then(Value::as_str).unwrap_or("") {
                "PipeWire:Interface:Node" => {
                    let state = info.get("state").and_then(Value::as_str).map(str::to_string);
                    g.nodes.insert(id, NodeObj { props: props(info.get("props")), state });
                }
                "PipeWire:Interface:Device" => {
                    let params = info.get("params").unwrap_or(&Value::Null);
                    g.devices.insert(
                        id,
                        DeviceObj {
                            props: props(info.get("props")),
                            enum_profiles: profiles(params.get("EnumProfile")),
                            profile: profiles(params.get("Profile")),
                        },
                    );
                }
                "PipeWire:Interface:Link" => {
                    let n = |k: &str| info.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
                    g.links.insert(id, (n("output-node-id"), n("input-node-id")));
                }
                "PipeWire:Interface:Metadata" => {
                    let name = o.pointer("/props/metadata.name").and_then(Value::as_str).unwrap_or("").to_string();
                    let entries = o
                        .get("metadata")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|m| m.get("subject").and_then(Value::as_u64) == Some(0))
                        .filter_map(|m| {
                            Some((m.get("key")?.as_str()?.to_string(), m.get("value").cloned().unwrap_or(Value::Null)))
                        })
                        .collect();
                    g.metadata.insert(id, MetadataObj { name, entries });
                }
                _ => {}
            }
        }
        g
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const ADDR: &str = "74:77:86:2D:57:28";
    pub const DEV_ID: u32 = 9001;

    fn p(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn prof(index: i32, name: &str, priority: i32, available: &str) -> Profile {
        Profile { index, name: name.into(), priority, available: available.into() }
    }

    /// The same shape check_audio.py used: an AirPods bluez5 device in A2DP or
    /// headset mode, a built-in mic as the default source, WirePlumber settings.
    pub fn fixture(profile: &str, codec: &str, autoswitch: Option<bool>) -> Graph {
        let mut g = Graph { connected: true, ..Graph::default() };
        g.nodes.insert(
            50,
            NodeObj {
                props: p(&[
                    ("node.name", "alsa_input.j313"),
                    ("node.description", "MacBook Air J313 Microphone"),
                    ("media.class", "Audio/Source"),
                ]),
                state: Some("idle".into()),
            },
        );
        g.nodes.insert(
            51,
            NodeObj {
                props: p(&[
                    ("node.name", "effect_output.j313-mic"),
                    ("node.description", "MacBook Air J313 Microphone"),
                    ("media.class", "Audio/Source"),
                    ("node.link-group", "filter-chain-1"),
                ]),
                state: Some("idle".into()),
            },
        );
        let profiles = vec![
            prof(0, "off", 0, "yes"),
            prof(1, "a2dp-sink", 130, "yes"),
            prof(2, "a2dp-sink-sbc", 129, "yes"),
            prof(3, "headset-head-unit-cvsd", 2, "yes"),
            prof(4, "headset-head-unit", 3, "yes"),
        ];
        let current = if profile == "a2dp" { profiles[1].clone() } else { profiles[4].clone() };
        g.devices.insert(
            DEV_ID,
            DeviceObj {
                props: p(&[
                    ("device.api", "bluez5"),
                    ("api.bluez5.address", ADDR),
                    ("device.name", "bluez_card.74_77_86_2D_57_28"),
                ]),
                enum_profiles: profiles,
                profile: vec![current],
            },
        );
        let mut classes = vec!["Audio/Sink"];
        if profile == "headset" {
            classes.push("Audio/Source");
        }
        for (i, cls) in classes.iter().enumerate() {
            let prefix = if *cls == "Audio/Sink" { "bluez_output." } else { "bluez_input." };
            g.nodes.insert(
                DEV_ID + 1 + i as u32,
                NodeObj {
                    props: p(&[
                        ("media.class", cls),
                        ("api.bluez5.address", ADDR),
                        ("api.bluez5.codec", codec),
                        ("api.bluez5.profile", if profile == "a2dp" { "a2dp-sink" } else { "headset-head-unit" }),
                        ("node.name", &format!("{prefix}74_77_86_2D_57_28")),
                        ("node.description", "Lakshmi's AirPods Pro"),
                    ]),
                    state: Some("running".into()),
                },
            );
        }
        g.metadata.insert(
            70,
            MetadataObj {
                name: "default".into(),
                entries: HashMap::from([(
                    "default.audio.source".to_string(),
                    json!({"name": "effect_output.j313-mic"}),
                )]),
            },
        );
        let mut settings = HashMap::new();
        if let Some(a) = autoswitch {
            settings.insert(AUTOSWITCH_KEY.to_string(), Value::Bool(a));
        }
        g.metadata.insert(79, MetadataObj { name: "sm-settings".into(), entries: settings });
        g
    }

    /// An app recording from the built-in mic through the filter chain.
    pub fn add_recorder(g: &mut Graph, app: &str, state: &str) {
        g.nodes.insert(
            300,
            NodeObj {
                props: p(&[("media.class", "Stream/Input/Audio"), ("application.name", app), ("node.name", "rec")]),
                state: Some(state.into()),
            },
        );
        g.links.insert(400, (51, 300));
    }

    #[test]
    fn a2dp_link_parsed() {
        let a = fixture("a2dp", "aac", Some(true)).audio_link(&ADDR.to_lowercase()).unwrap();
        assert_eq!(
            a,
            json!({"profile": "a2dp", "codec": "aac", "mic": "MacBook Air J313 Microphone", "keep_quality": false,
                   "recording": [], "wireplumber": true, "profiles": ["a2dp", "headset"]})
        );
        let keys: Vec<&String> = a.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["profile", "codec", "mic", "keep_quality", "recording", "wireplumber", "profiles"]);
    }

    #[test]
    fn headset_link_parsed() {
        let g = fixture("headset", "lc3_a127", Some(false));
        let a = g.audio_link(ADDR).unwrap();
        assert_eq!((a["profile"].as_str(), a["codec"].as_str()), (Some("headset"), Some("lc3_a127")));
        assert_eq!(a["keep_quality"], true);
        assert!(g.audio_link("AA:BB:CC:DD:EE:FF").is_none());
    }

    #[test]
    fn no_wireplumber_setting() {
        let a = fixture("a2dp", "sbc", None).audio_link(ADDR).unwrap();
        assert_eq!((a["keep_quality"].as_bool(), a["wireplumber"].as_bool()), (Some(false), Some(false)));
        let mut g = fixture("a2dp", "sbc", None);
        g.metadata.get_mut(&79).unwrap().entries.insert(AUTOSWITCH_KEY.into(), json!("false"));
        assert_eq!(g.audio_link(ADDR).unwrap()["wireplumber"], false, "a string is not WirePlumber's bool");
    }

    #[test]
    fn disconnected_graph_has_no_link() {
        let mut g = fixture("a2dp", "aac", Some(true));
        g.connected = false;
        assert!(g.audio_link(ADDR).is_none());
    }

    #[test]
    fn unavailable_profiles_are_not_offered() {
        let mut g = fixture("headset", "msbc", Some(false));
        for e in &mut g.devices.get_mut(&DEV_ID).unwrap().enum_profiles {
            if e.name.starts_with("headset") {
                e.available = "no".into();
            }
        }
        assert_eq!(g.audio_link(ADDR).unwrap()["profiles"], json!(["a2dp"]));
        assert!(g.profile_target(ADDR, "headset").is_err());
    }

    #[test]
    fn profile_target_picks_bare_best_codec_names() {
        let g = fixture("headset", "lc3_a127", Some(false));
        assert_eq!(g.profile_target(ADDR, "headset"), Ok((DEV_ID, 4)));
        assert_eq!(g.profile_target(ADDR, "a2dp"), Ok((DEV_ID, 1)));
        assert_eq!(
            g.profile_target("AA:BB:CC:DD:EE:FF", "a2dp"),
            Err("The AirPods have no a2dp profile in PipeWire".into())
        );
        let mut g = g;
        g.devices.get_mut(&DEV_ID).unwrap().enum_profiles.retain(|e| e.name != "a2dp-sink");
        assert_eq!(g.profile_target(ADDR, "a2dp"), Ok((DEV_ID, 2)), "falls back to the highest priority");
    }

    #[test]
    fn recording_apps_found_and_internals_skipped() {
        let mut g = fixture("a2dp", "aac", Some(false));
        add_recorder(&mut g, "Helium", "running");
        // A paused recorder, a filter-chain capture and a sink monitor don't count.
        g.nodes.insert(
            301,
            NodeObj {
                props: p(&[("media.class", "Stream/Input/Audio"), ("application.name", "Paused")]),
                state: Some("idle".into()),
            },
        );
        g.nodes.insert(
            302,
            NodeObj {
                props: p(&[("media.class", "Stream/Input/Audio"), ("node.link-group", "filter-chain-1")]),
                state: Some("running".into()),
            },
        );
        g.nodes.insert(
            303,
            NodeObj {
                props: p(&[
                    ("media.class", "Stream/Input/Audio"),
                    ("stream.capture.sink", "true"),
                    ("application.name", "Mon"),
                ]),
                state: Some("running".into()),
            },
        );
        // A recorder with no link and no app name.
        g.nodes.insert(
            304,
            NodeObj {
                props: p(&[("media.class", "Stream/Input/Audio"), ("application.process.binary", "pw-record")]),
                state: Some("running".into()),
            },
        );
        assert_eq!(
            g.audio_link(ADDR).unwrap()["recording"],
            json!([{"app": "Helium", "mic": "MacBook Air J313 Microphone"}, {"app": "pw-record", "mic": null}])
        );
    }

    #[test]
    fn duplicate_recorders_listed_once() {
        let mut g = fixture("a2dp", "aac", Some(false));
        add_recorder(&mut g, "Helium", "running");
        g.nodes.insert(305, g.nodes[&300].clone());
        g.links.insert(401, (51, 305));
        assert_eq!(g.recording_apps().len(), 1);
    }

    #[test]
    fn truthiness_matches_pw_dump_typing() {
        for (v, want) in [
            ("", false),
            ("0", false),
            ("false", false),
            ("null", false),
            ("0.0", false),
            ("1", true),
            ("true", true),
            ("group", true),
        ] {
            assert_eq!(truthy(Some(&v.to_string())), want, "{v:?}");
        }
        assert!(!truthy(None));
    }

    #[test]
    fn from_pw_dump_reads_the_dump_shape() {
        let dump = json!([
            {"id": 70, "type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"},
             "metadata": [{"subject": 0, "key": "default.audio.source", "type": "Spa:String:JSON", "value": {"name": "mic"}}]},
            {"id": 79, "type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "sm-settings"},
             "metadata": [{"subject": 0, "key": AUTOSWITCH_KEY, "type": "Spa:String:JSON", "value": true}]},
            {"id": 5, "type": "PipeWire:Interface:Node", "info": {"state": "idle", "props": {"node.name": "mic", "node.description": "Mic", "object.id": 5}}},
            {"id": 9, "type": "PipeWire:Interface:Device", "info": {"props": {"api.bluez5.address": ADDR},
             "params": {"EnumProfile": [{"index": 1, "name": "a2dp-sink", "priority": 130, "available": "yes"}],
                        "Profile": [{"index": 1, "name": "a2dp-sink"}]}}},
            {"id": 11, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {"api.bluez5.address": ADDR, "api.bluez5.codec": "aac", "media.class": "Audio/Sink", "node.name": "out"}}},
        ]);
        let a = Graph::from_pw_dump(&dump).audio_link(ADDR).unwrap();
        assert_eq!(
            a,
            json!({"profile": "a2dp", "codec": "aac", "mic": "Mic", "keep_quality": false,
                             "recording": [], "wireplumber": true, "profiles": ["a2dp"]})
        );
    }

    /// Compare against the Python helper on real `pw-dump` output:
    /// AIRPODSD_PW_DUMP=<dump.json> AIRPODSD_ADDRESS=<addr> cargo test -- --ignored --nocapture print_audio_link
    #[test]
    #[ignore]
    fn print_audio_link() {
        let path = std::env::var("AIRPODSD_PW_DUMP").expect("AIRPODSD_PW_DUMP");
        let address = std::env::var("AIRPODSD_ADDRESS").unwrap_or_else(|_| ADDR.into());
        let dump: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let g = Graph::from_pw_dump(&dump);
        let target = |k| g.profile_target(&address, k).ok();
        println!("AUDIO {}", serde_json::to_string(&g.audio_link(&address)).unwrap());
        println!("TARGET {}", serde_json::to_string(&json!([target("a2dp"), target("headset")])).unwrap());
    }
}
