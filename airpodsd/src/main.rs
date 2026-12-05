//! airpodsd - talk to AirPods over Apple's accessory protocol (AAP) on Linux.

mod audio;
mod bluez;
mod daemon;
mod l2cap;
mod proto;
mod pw;
mod util;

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

fn main() {
    println!("{HELP}");
}
