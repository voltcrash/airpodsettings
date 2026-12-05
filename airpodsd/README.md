# airpodsd

The helper behind the AirPods Control plugin, in Rust. It keeps Apple's
accessory protocol (AAP) channel to the AirPods open, prints the state as
JSON lines for the plugin's service, and takes commands on a Unix socket.
Run `airpodsd help` for the commands.

It uses about 2 MB of its own memory (the Python helper it replaces used
about 18 MB). PipeWire is read through libpipewire, so the audio card and
the mic indicator update as soon as PipeWire changes, with no polling.

## Building

Needs Rust 1.85+, the PipeWire and D-Bus headers, and libclang (for the
bindings):

```sh
sudo dnf install pipewire-devel dbus-devel clang-devel           # Fedora
sudo apt install libpipewire-0.3-dev libdbus-1-dev libclang-dev  # Debian, Ubuntu
cargo build --release
cargo test
```

The tests need no AirPods and no PipeWire. Two more run against the live
PipeWire daemon, comparing the mirrored graph with `pw-dump` and timing how
fast a new recording shows up:

```sh
cargo test -- --ignored --nocapture live_
```

CI builds release binaries for x86_64 and aarch64 on Ubuntu 22.04, so they
need glibc 2.34 or newer and PipeWire's `libpipewire-0.3.so.0` at runtime.

## Layout

| File | |
| --- | --- |
| `proto.rs` | AAP packets, the settings table, the session state |
| `l2cap.rs` | The Bluetooth L2CAP socket |
| `bluez.rs` | Finding the AirPods through BlueZ (`busctl`) |
| `ble.rs` | The case battery from the AirPods' Bluetooth LE broadcasts, and the thread that scans for them over D-Bus |
| `provider.rs` | The BlueZ battery provider that shows the AirPods' battery to the rest of the system |
| `pw.rs` | The PipeWire thread that mirrors the graph |
| `audio.rs` | Profile, codec, mic and recording apps from that graph; `wpctl` calls |
| `daemon.rs` | The poll loop, the control socket and every command |
| `client.rs` | `airpodsd <command>` |
