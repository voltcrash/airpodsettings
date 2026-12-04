# AirPods Control for Noctalia

Control AirPods from the Noctalia bar on Linux: battery, listening mode (Off,
Transparency, Adaptive, Noise Cancellation), adaptive strength, Conversation
Awareness, Personalized Volume, press-and-hold cycle, volume swipe, sleep
detection, press speed and more.

No build step, no root, no BlueZ config changes. Needs only `python3` and a
running BlueZ.

## How it works

```
AirPods ──L2CAP PSM 0x1001 (AAP)──> bin/airpodsd ──JSON lines──> service.luau ──noctalia.state──> bar widget / panel / CC tile
                                       ^                                                              │
                                       └──────── unix socket ($XDG_RUNTIME_DIR/noctalia-airpods) <─────┘  (commands)
```

- `airpods-control/bin/airpodsd` (Python stdlib) finds the connected AirPods
  via BlueZ, opens Apple's accessory protocol channel, decodes battery, ear
  detection, metadata and control settings, and sends setting changes.
- The plugin service starts it with `runStream`, restarts it if it goes quiet,
  and relays commands. The helper exits with the shell.
- The panel only shows settings that the connected model actually reports.
- Protocol reference: the LibrePods docs (librepods-org/librepods, `docs/`).
  No LibrePods code is used.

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
```

- The helper is also a CLI while the plugin is running:

```sh
airpods-control/bin/airpodsd status
airpods-control/bin/airpodsd mode transparency
airpods-control/bin/airpodsd set adaptive_strength 70
airpods-control/bin/airpodsd set listening_cycle transparency,adaptive,anc
```

Settings names: `listening_mode`, `adaptive_strength` (0-100),
`conversation_awareness`, `personalized_volume`, `one_bud_anc`, `allow_off`,
`listening_cycle`, `volume_swipe`, `volume_swipe_interval`, `press_speed`,
`press_hold_duration`, `sleep_detection`, `ear_detection`, `in_case_tone`,
`mic_mode`.

## Plugin settings

| Setting | Default | |
| --- | --- | --- |
| Device address | empty | Pick one pair when several are connected |
| Pause when removed | on | Pauses media when an AirPod comes out, resumes when it goes back in |
| Low battery notification | on | Notifies once at 15% |
| Show mode changes on screen | on | OSD when cycling from the bar, tile or a keybind |
| Bar: show battery / show mode / hide when disconnected | on / off / off | |

## Notes

- The press-and-hold cycle and "Allow Off" are not reported back by every
  model. When they aren't, the panel shows the last value set here (stored in
  `~/.local/state/noctalia-airpods/`) and says so.
- Hearing-aid and Loud Sound Reduction features need BlueZ vendor-ID spoofing
  (`DeviceID = bluetooth:004C:0000:0000`), so they are not exposed.
- Tested with AirPods Pro 3 (A3063) on Fedora Asahi, Noctalia 5.6.0.
