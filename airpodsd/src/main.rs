//! airpodsd - talk to AirPods over Apple's accessory protocol (AAP) on Linux.

mod audio;
mod ble;
mod bluez;
mod client;
mod daemon;
mod l2cap;
mod proto;
mod provider;
mod pw;
mod util;

use std::sync::{Arc, Mutex};

const HELP: &str = "\
airpodsd - talk to AirPods over Apple's accessory protocol (AAP) on Linux.

Two modes:

  airpodsd daemon            Find the connected AirPods, open the AAP L2CAP
                             channel (PSM 0x1001) and keep it open. Prints one
                             JSON object per line on stdout whenever the state
                             changes (and a heartbeat every few seconds), and
                             accepts commands on a Unix socket.

  airpodsd <command> ...     Client: send one command to the running daemon.
      status                 print the current state as JSON
      mode off|anc|transparency|adaptive
      cycle                  next listening mode in the press-and-hold cycle
      set <setting> <value>  e.g. set conversation_awareness on
      rename <name>          rename the AirPods (up to 32 bytes)
      settings               list the settings the connected device reported
      reconnect              drop and re-open the AAP connection
      audio                  print the Bluetooth audio link (profile, codec, mic)
      audio keep_quality on|off
                             on: stay in high-quality A2DP when an app uses the
                             mic, and record from the default (built-in) mic
      audio profile a2dp|headset
                             switch now: a2dp = high-quality playback, no
                             AirPods mic; headset = AirPods mic, voice quality

The protocol is documented by the LibrePods project
(https://github.com/librepods-org/librepods, docs/). Only the packet layouts are
used here; no LibrePods code is included.
";

fn run_daemon(argv: &[String]) -> i32 {
    // An empty address means "any pair", as in the Python helper.
    let prefer =
        argv.iter().position(|a| a == "--address").and_then(|i| argv.get(i + 1)).filter(|a| !a.is_empty()).cloned();
    let signals = match daemon::catch_signals() {
        Ok(fd) => Some(fd),
        Err(e) => {
            util::log!("could not catch signals: {e}");
            None
        }
    };
    daemon::die_with_parent();
    let graph = Arc::new(Mutex::new(audio::Graph::default()));
    let scan = ble::Shared::default();
    let battery = provider::Shared::default();
    provider::spawn(battery.clone());
    let wake = match daemon::pipe() {
        Ok((rx, tx)) => {
            match tx.try_clone() {
                Ok(tx) => ble::spawn(scan.clone(), tx),
                Err(e) => util::log!("could not start the broadcast scanner: {e}"),
            }
            pw::spawn(graph.clone(), tx);
            Some(rx)
        }
        Err(e) => {
            util::log!("could not start the PipeWire watcher: {e}");
            None
        }
    };
    match daemon::Daemon::new(prefer, graph, wake, signals) {
        Ok(mut d) => {
            d.scan = scan;
            d.battery = battery;
            d.run();
            0
        }
        Err(e) => {
            util::log!("could not listen on {}: {}", util::socket_path().display(), util::os_error_text(&e));
            1
        }
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let code = match argv.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            0
        }
        Some("daemon") => run_daemon(&argv),
        Some(cmd) => client::client(cmd, &argv[1..]),
    };
    std::process::exit(code);
}
