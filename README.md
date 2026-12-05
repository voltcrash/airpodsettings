# AirPods Control for Noctalia

Control AirPods from the Noctalia bar on Linux: battery, listening mode (Off,
Transparency, Adaptive, Noise Cancellation), adaptive strength, Conversation
Awareness, Personalized Volume, press-and-hold cycle, volume swipe, sleep
detection, press speed, renaming and more. It also keeps the AirPods in high-quality
audio while an app uses the mic (see [Audio quality and the mic](#audio-quality-and-the-mic)).

No build step, no root, no BlueZ config changes. Needs a running BlueZ and
PipeWire (with WirePlumber for the audio quality card). The helper ships
prebuilt for x86_64 and aarch64 Linux (glibc 2.34 or newer).

## How it works

```
AirPods ──L2CAP PSM 0x1001 (AAP)──> bin/airpodsd ──JSON lines──> service.luau ──noctalia.state──> bar widget / panel / CC tile
                                       ^                                                              │
                                       └──────── unix socket ($XDG_RUNTIME_DIR/noctalia-airpods) <─────┘  (commands)
```

- `airpods-control/bin/airpodsd` runs the prebuilt helper for your CPU
  (`airpodsd-x86_64` or `airpodsd-aarch64`). It finds the connected AirPods
  via BlueZ, opens Apple's accessory protocol channel, decodes battery, ear
  detection, metadata and control settings, and sends setting changes. It
  also watches PipeWire for the audio card and, while a bud is in the case,
  the AirPods' Bluetooth LE broadcasts for the case battery. It hands the
  battery level to BlueZ as a battery provider, so the rest of the system
  (Bluetooth menus, UPower) shows it too. It's written in
  Rust and uses about 2 MB of memory of its own; the source is in
  [`airpodsd/`](airpodsd/).
- The plugin service starts it with `runStream`, restarts it if it goes quiet,
  and relays commands. The helper exits with the shell.
- The panel only shows settings that the connected model actually reports.
- Protocol reference: the LibrePods project (librepods-org/librepods), its
  docs and, for the broadcast format, its sources. No LibrePods code is used.

## Install (local source)

```sh
noctalia msg plugins source add local path ~/Developer/projects/airpodsettings
noctalia msg plugins enable oltt/airpods-control
# put it in the bar, e.g. before bluetooth:
noctalia msg config-set widget.airpods.type '"oltt/airpods-control:airpods"'
```

Then add `airpods` to a bar list (Settings → Bar works too). The **AirPods**
tile for the control center is under Settings → Control Center shortcuts.

## Using it

- Bar icon: left click opens the panel, right click cycles the listening mode.
- Control-center tile: click cycles the mode, right click opens the panel.
- Keybinds / scripts:

```sh
noctalia msg plugin oltt/airpods-control:service all cycle
noctalia msg plugin oltt/airpods-control:service all mode anc        # off|transparency|adaptive|anc
noctalia msg plugin oltt/airpods-control:service all set conversation_awareness on
noctalia msg plugin oltt/airpods-control:service all toggle-panel
noctalia msg plugin oltt/airpods-control:service all audio keep_quality on
noctalia msg plugin oltt/airpods-control:service all audio profile headset   # a2dp|headset
noctalia msg plugin oltt/airpods-control:service all rename Desk Pods          # up to 32 bytes
```

- The helper is also a CLI while the plugin is running:

```sh
airpods-control/bin/airpodsd status
airpods-control/bin/airpodsd mode transparency
airpods-control/bin/airpodsd set adaptive_strength 70
airpods-control/bin/airpodsd set listening_cycle transparency,adaptive,anc
airpods-control/bin/airpodsd audio                      # profile, codec, mic
airpods-control/bin/airpodsd audio keep_quality on
airpods-control/bin/airpodsd audio profile a2dp
```

Settings names: `listening_mode`, `adaptive_strength` (0-100),
`conversation_awareness`, `personalized_volume`, `one_bud_anc`, `allow_off`,
`listening_cycle`, `volume_swipe`, `volume_swipe_interval`, `press_speed`,
`press_hold_duration`, `sleep_detection`, `ear_detection`, `in_case_tone`,
`mic_mode`, `charge_limit` (optimized charge limit), `heart_rate` (heart rate
sensing).

## Audio quality and the mic

Bluetooth headsets on Linux have two modes. A2DP plays high-quality stereo
but has no mic. Headset mode (HFP) has the mic, but playback drops to mono
voice quality. By default WirePlumber switches to headset mode as soon as any
app records, so music and calls sound muffled.

The panel's **Audio quality** card shows the current mode and codec, e.g.
`High quality · AAC` or `Headset mode · LC3 · 24 kHz`, plus the default mic.

While any app records, the bar shows a red mic next to the AirPods icon, and
the card names the app and mic, e.g. "Helium is using MacBook Air J313
Microphone". With high quality kept on, the music doesn't change when an app
starts recording, so this is how you can tell the mic is live. It updates
as soon as an app starts or stops recording.

The card has one switch, **Keep high quality with the mic on**:

- **On:** the AirPods stay in high quality while an app records, and apps
  record from your default mic, such as the laptop's built-in one. This
  turns off WirePlumber's `bluetooth.autoswitch-to-headset-profile` (saved
  with `wpctl settings --save`), so it applies to every Bluetooth headset,
  not only the AirPods.
- **Off:** WirePlumber's default. Recording switches the AirPods to headset
  mode so apps can use the AirPods mic, and playback drops to voice
  quality until the recording stops. PipeWire picks the best codec both
  sides support; PipeWire 1.6+ includes Apple's 24 kHz LC3 headset codec
  and uses it when the AirPods offer it, instead of 16 kHz mSBC. The two
  modes keep separate volumes, so the volume can change with the switch.

macOS 26 can keep AirPods in 48 kHz stereo *with* the AirPods mic. It does
that with an Apple-only extension of headset mode, which BlueZ and PipeWire
don't implement. On Linux you choose between high-quality playback with
another mic, and the AirPods mic at voice quality.

## Plugin settings

| Setting | Default | |
| --- | --- | --- |
| Device address | empty | Pick one pair when several are connected |
| Pause when removed | on | Pauses media when an AirPod comes out, resumes when it goes back in |
| Low battery notification | on | Notifies once at 15% |
| Show mode changes on screen | on | OSD when cycling from the bar, tile or a keybind |
| Bar: show battery / show mode / hide when disconnected | on / off / off | |

## Notes

- Some settings are not reported back by every model: the press-and-hold
  cycle, "Allow Off", automatic ear detection, the microphone choice and the
  case sounds. When they aren't, the panel still offers them on the models
  Apple's settings show them for, with the last value set here (stored in
  `~/.local/state/noctalia-airpods/`) or Apple's default, and says so.
- The case battery isn't in the AirPods' accessory-protocol battery report on
  every model, so the helper also reads it from their Bluetooth LE
  broadcasts, as Apple's devices do. The broadcasts are encrypted: the helper
  asks the AirPods for the keys and keeps them in
  `~/.local/state/noctalia-airpods/<address>.keys`, readable only by you. It
  scans only while a bud is in the case. After 30 s without a broadcast (the
  lid closed), the panel keeps the last known level.
- Hearing-aid and Loud Sound Reduction features need BlueZ vendor-ID spoofing
  (`DeviceID = bluetooth:004C:0000:0000`), so they are not exposed.
- Tested with AirPods Pro 3 (A3063) on Fedora Asahi, Noctalia 5.6.0.

## Developing the helper

The helper's source is in [`airpodsd/`](airpodsd/README.md). CI builds both
binaries on every push. After changing the source, push, wait for the
`helper` workflow, then commit the new binaries:

```sh
airpodsd/update-binaries.sh
git add airpods-control/bin && git commit -m "Update the prebuilt helpers"
```

CI fails while the committed binaries were built from older source.
