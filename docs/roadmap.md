# Roadmap

z2m-rs replaces Zigbee2MQTT for one SLZB-06 network on a Raspberry Pi Zero. Phases 0 and 1 are done; this file
details phases 2 and 3, which together make the MVP: the Tuya two-channel dimmer controlled over MQTT and from
z2m-rs's own web interface.

**Compatibility with Zigbee2MQTT** is kept only where it pays: `database.db` (take over the network without
re-pairing, and roll back), and device knowledge from zigbee-herdsman-converters (attribute ids, Tuya commands
and scales, configure steps). State fields, MQTT topics and behaviour are z2m-rs's own and leave out upstream
quirks. Home Assistant discovery is not planned: the old installation ran with `homeassistant` disabled.

| Phase | Goal | Status |
| --- | --- | --- |
| 0 | Workspace, ZNP codec, ARMv6 CI, reference Z2M stack | done (#1) |
| 1 | Talk to the SLZB-06: probe, resume network, register endpoint 1 | done (#2), verified on hardware (Z-Stack 2.7.1) |
| 2 | Zigbee traffic: ZCL/ZDO, device database, permit join, interview, first converter | done (#2–#5) |
| 3 | MQTT API, daemon, web interface (htmx) | done (#6–#11), running on the Pi Zero W; a day unattended left |
| 4 | Network formation, coordinator backup and restore | backup (4.1) verified on hardware; formation (4.2) and restore (4.3) in code, hardware tests left |
| 5 | Network map, the mock-up's other views, more devices, groups, OTA, automations | network map (5.1) and scenes (5.2) in code, hardware checks left |

**Scope answers.** Permit join and device interview are in phase 2 (CLI first) and are exposed over MQTT in phase 3.
Network formation is not in phases 2 or 3: the existing network, formed by Zigbee2MQTT, already resumes with
`--start`, and forming a new one would force every device to re-pair. It moves to phase 4, together with
backup and restore, so it never runs without a backup.

## Phase 2: Zigbee traffic and the first device

Gate: with Z2M stopped, z2m-rs knows the dimmer from Z2M's `database.db` without re-pairing, logs
`{"state_l1":"ON","brightness_l1":128}`-style state when a channel changes (from the wall button or the Tuya app),
and a CLI command sets brightness per channel. A newly paired test device is interviewed and saved.

### 2.1 APS data path (`znp`)

- `AF_INCOMING_MSG` (AF 0x81): parse group, cluster, source short address, source and destination endpoints,
  LQI, sequence and payload. `AF_INCOMING_MSG_EXT` (AF 0x82) for large frames.
- `AF_DATA_REQUEST` (AF 0x01): send with a rolling transaction id, then wait for `AF_DATA_CONFIRM` (AF 0x80)
  with the same id. Map MAC/NWK failure statuses to errors; retry once on route failures, as zigbee-herdsman does.
- A per-device send queue so one sleepy end device cannot block others.
- Tests: frames recorded with `znp-tap` while Z2M toggles the dimmer become fixtures.

### 2.2 ZCL codec (`zcl`)

- Frame header: frame control, optional manufacturer code, sequence number, command id.
- Data types used by the MVP clusters: bool, uint8–uint48, int8–int32, enum8/16, bitmap8/16, octet and
  character strings, arrays of those.
- Global commands: Read Attributes (+response), Write Attributes (+response), Configure Reporting (+response),
  Report Attributes, Default Response.
- Clusters: Basic (0x0000), On/Off (0x0006), Level Control (0x0008, including Tuya command 0xF0 and attribute
  0xF000), Tuya private cluster 0xEF00 (data request/response/report, datapoint encoding).
- Round-trip tests for every type and command; decoding tests from captured frames.

### 2.3 ZDO (`znp` + `zcl`)

Requests are ZNP SREQs whose real answers arrive later as AREQs; correlate them by source address.

| Request | SREQ (ZDO) | Response AREQ (ZDO) |
| --- | --- | --- |
| Node descriptor | 0x02 | 0x82 |
| Simple descriptor | 0x04 | 0x84 |
| Active endpoints | 0x05 | 0x85 |
| Bind | 0x21 | 0xA1 |
| Mgmt leave | 0x34 | (status via SRSP + leave indication) |
| Mgmt LQI | 0x31 | 0xB1 (phase 5.1, network map) |

Indications to handle: end device announce (0xC1), trust-center device indication (0xCA), leave (0xC9),
permit-join state (0xCB), source route (0xC4).

### 2.4 Device database (`bridge`)

- Read and write Zigbee2MQTT's `database.db` (one JSON object per line: IEEE, network address, model id,
  manufacturer, power source, endpoints with input/output clusters, interview state). Reading it is what lets
  z2m-rs take over Emil's network without re-pairing.
- Write atomically (temp file + rename) and only after a change. Never touch Z2M's copy in place during
  development: work on a copy until phase 3 is verified.
- Track network address changes from device announces.
- `lastSeen` is not updated yet: writing it on every frame would rewrite the file constantly. It comes with
  availability (3.6), saved periodically.

### 2.5 Permit join

- `ZDO_MGMT_PERMIT_JOIN_REQ` (ZDO 0x36) broadcast to 0xFFFC with a duration of 1–254 s; 0 closes it.
- z2m-rs keeps its own timer and sends the close when the time is up. Z-Stack 3.x sends no permit-join indication
  (0xCB) when joining opens or closes (checked on firmware 20221226), so the coordinator's timer cannot be watched.
- Phase 2 exposes it as `z2m-rs --permit-join <seconds>`; phase 3 maps it to `bridge/request/permit_join`.
- Joining is never left open: the duration is always bounded.

### 2.6 Interview and configure

Done. With `--listen --database`, a trust-center indication or announce from a device that is not in the database
(or whose interview never completed) starts an interview in the background:

1. Node descriptor (device type, manufacturer code), active endpoints (endpoint 0 dropped, sorted), simple
   descriptor of each endpoint. Each step is tried 3 times, 2 s apart.
2. Basic from the first endpoint that has it: `modelId` and `manufacturerName` in one read (required, retried),
   then `powerSource`, `zclVersion`, `appVersion`, `stackVersion`, `hwVersion`, `dateCode`, `swBuildId` in a
   second one (optional).
3. Definition match; then its configure steps. TS110E: Tuya magic packet (Basic read), bind On/Off and Level
   Control of endpoint 1 to the coordinator, On/Off reporting 0–3600 s. Binds and reporting are recorded in the
   endpoint as Zigbee2MQTT records them, and `meta.configured` once all steps succeeded.
4. The record goes into `database.db` (next free id). A failed interview is logged and not stored; the next
   announce retries it. A failed configure is logged and the device stored without `meta.configured`.

`--interview <addr>` repeats steps 1–2 for a device in the database and logs what differs from its record,
changing nothing. On the real dimmer the result matches the record Zigbee2MQTT wrote.

Not done: unknown devices are stored but nothing marks them unsupported (phase 3 lists them as such); the
configure of already known devices is not re-run when a definition's `configure_key` changes.

### 2.7 Device definitions (`devices`)

Done for the MVP device, with these decisions:

- Definitions are Rust data (`crates/devices/src/definitions.rs`) instead of TOML: one device does not justify a
  parser in the binary. A definition lists features (`TuyaDimmer`, `TuyaBrightnessLimits`,
  `TuyaPowerOnBehavior`) with the endpoints that have them; each owns its state fields, decodes reports and plans
  set/get requests. On the `_TZ3210_pagajpog`, power-on behaviour exists on endpoint 1 only (it applies to the
  whole device) and upstream's switch type (0xFC02) on neither, so it is not offered.
- State model: every field of a multi-endpoint device carries its channel (`state_l1`, `min_brightness_l2`);
  keys without a channel go to the first endpoint and come back suffixed. Brightness is 0–254 in both
  directions. Invalid values are refused, never coerced.
- `TS110E_2gang_2` only. `TS0601_dimmer_2` (EF00 datapoints) is dropped: `database.db` confirms the device is a
  TS110E.
- Verified on the real `_TZ3210_pagajpog`: it acknowledges `moveToLevelTuya` on a channel that is off and stays
  off, so a brightness is sent after On unless the channel is known to be on.
- The device sends no report after a command, only after a wall button press, so the planned state is applied
  once the device acknowledged. Wall buttons report On/Off at once and, while held, the Tuya level every ~410 ms
  on both channels without any Level Control reporting configured (checked with `--listen`): reports alone keep
  the state current. The dimming range seen is `min_brightness` to 253 (the device tops out at level ~997/1000).
  Phase 3 should coalesce these bursts before publishing. CLI: `--device <addr> --set <json>` and `--get <json>`; `--set` reads the on/off
  state of the touched channels first, since the CLI keeps no state between runs.

## Phase 3: MQTT API, daemon and web interface

Gate: both dimmer channels are controlled over MQTT and from the web interface on a phone, a wall button press
shows up in both within a second, z2m-rs runs as a systemd service on the Pi Zero, and its memory use is
measured and recorded here.

### 3.1 Configuration

Done. `--config <file>` (TOML, `deploy/config.example.toml`): coordinator, database, state file, `[mqtt]`,
`[web]`, and device names under `[devices."<ieee>"]`. Flags override the file. Unknown keys and invalid names
(empty, with `/`, `#` or `+`, or duplicated) are refused. Names are not imported from Z2M's `configuration.yaml`:
with one device, writing it by hand is simpler than a YAML parser in the binary.

### 3.2 Daemon and state

Done for what exists so far:

- `--start --listen` is the long-running mode; `deploy/z2m-rs.service` runs it under systemd (`Restart=always`,
  own user, `StateDirectory=/var/lib/z2m-rs`). Losing the coordinator connection ends the process and systemd
  restarts it.
- Device state from reports and reads goes to `state.json` (next to the database by default): written at most
  once a minute and on Ctrl-C/SIGTERM, never for a link quality change alone, to spare the SD card.
- At start every field of every supported device is read, since the kept state may be stale after a power cut.
  Checked on hardware: state restored, re-read, saved on SIGTERM, database untouched.
- With 3.3, acknowledged `/set` commands update the kept state too, and every change marks the device for
  publishing; the web interface will read the same state.

### 3.3 MQTT

Done (availability moves to 3.5). With `[mqtt]` in the configuration, `--listen` connects with `rumqttc` (QoS 1,
reconnect every 5 s, Last Will `{"state":"offline"}` on `<base>/bridge/state`, `online` on every connect,
`offline` on stop). Topics are documented in `crates/bridge/src/mqtt.rs`:

- `<base>/<name>`: the device's state, retained, coalesced to at most one message per 250 ms per device.
- `<base>/<name>/set` and `/get`: the same messages as `--set`/`--get`, run in the background against the kept
  state; failures go to `<base>/<name>/error` as `{"errors":[...]}`.
- `<base>/bridge/devices` (retained: IEEE, name, model, supported, fields), `<base>/bridge/event`
  (`device_joined`, `device_interview`, `device_leave`), `<base>/bridge/request/permit_join` (`{"time":0-254}`)
  and `bridge/request/devices`, answered on `<base>/bridge/response/<name>`.

Checked against the real dimmer through a local Mosquitto: set, get, refused values, unknown fields per
channel, permit join, offline on SIGTERM. The device keeps a level slightly below the one sent: brightness 253
reads back as 252 and 254 as 253.

The broker on the Pi Zero listens on localhost only, which is enough once z2m-rs runs there.

### 3.4 Web interface

Done. With `[web] listen = "0.0.0.0:8080"`, `--listen` serves the interface from the Claude Design mock-up's home
screen and device panel (colours, tiles, bottom sheet, Polish labels):

- `axum` on the bridge's tokio runtime, HTML from `askama` templates (`crates/bridge/templates`), htmx 2.0.4
  and a 40-line `static/app.js` embedded in the binary: no Node toolchain, no external fonts or CDN, so it works
  on a network without internet.
- Home: devices grouped by `room` from the configuration, one tile per channel (labels from `channels`), a tap on
  the icon toggles, "Zgaś" turns off a room, "Dodaj urządzenie" opens joining for 2 minutes.
- Channel panel: on/off, brightness slider (sent 300 ms after the last move) and presets, the channel's settings
  (limits, power-on behaviour where the endpoint has it), link quality, model and IEEE. `/#<ieee>/<channel>` opens
  it directly, e.g. as a phone bookmark.
- Commands go through the same requests as MQTT. Changes reach open pages over Server-Sent Events as HTML
  fragments replacing elements by id; a control being moved is not replaced under the finger, and a page that
  lost the connection reloads when it is back. Errors show as a toast.
- Checked on the real dimmer: tiles and panel rendered (screenshots at phone size), on at 39 %, refused value
  shown, room off, restored afterwards.

Not done: scenes, floor plan, sensors and the phone tab bar of the mock-up (phase 5); renaming devices and
assigning rooms from the page (configuration file only); authentication (the interface trusts the local
network).

### 3.5 Availability

Done (`crates/bridge/src/availability.rs`). Any frame from a device marks it online. Routers silent for 10 minutes
get a read of Basic `zclVersion`, tried twice; no answer marks them offline. End devices go offline after 25 hours
without a frame, since they sleep and cannot be asked. Both times are set in `[availability]`
(`active_timeout` in minutes, `passive_timeout` in hours). Checked on the dimmer with a 1-minute timeout: it
answered the read and stayed online; the TS110E also reports Basic attributes every few minutes on its own, so
with the default timeout it is rarely asked. Changes are published retained on
`<base>/<name>/availability` (and again on every MQTT connect); the web interface greys out offline tiles and
shows availability with the time since the last frame in the device panel. Not stored in `database.db`
(`lastSeen` stays as Zigbee2MQTT left it), to spare the SD card.

### 3.6 Cut-over

Packaging done: a Docker image (`Dockerfile`, published by CI to `ghcr.io/redefn/zigbee2mqttrust` for ARMv6, arm64
and amd64) and `deploy/docker-compose.yml`. The image is the static binary on `scratch`, 3.8 MB; logs have no
colour codes; `docker compose stop` saves state and marks the bridge offline. Checked on the real network with
compose on a PC: web interface, MQTT state and availability, 2.5 MB resident memory (x86_64).

Running on the Pi Zero W since 2026-12-03 (`~/z2m-rs`, ARMv6 image from this PR's CI, compose as in
`deploy/`): coordinator, MQTT and the web interface work; the dimmer was switched from the page with live updates.
Memory, resident:

| Process | RSS |
| --- | --- |
| z2m-rs | 2.3 MB (peak 2.4 MB) |
| dockerd | 65 MB |
| containerd | 35 MB |
| containerd-shim | 12.6 MB |
| mosquitto | 6.5 MB |

301 MB of 427 MB available. Docker costs about 50 times the bridge itself; `deploy/z2m-rs.service` runs the same
binary without it if memory gets short. Zigbee2MQTT ran out of memory on this Pi in Docker.

Left: a day of running without attention.

Rollback: `docker compose down`, start Z2M again; z2m-rs writes `database.db` in Z2M's format.

## Phase 4: formation, backup and restore

Nothing here runs without a backup, and every NV write is behind an explicit flag.

### 4.1 Backup

Done. `z2m-rs --backup <path>` reads the adapter (only reads) and writes Zigbee2MQTT's `coordinator_backup.json`
(`zigpy/open-coordinator-backup` v1), so the file restores with Zigbee2MQTT as well as z2m-rs. Ported from
zigbee-herdsman's `adapter-backup.ts` for Z-Stack 3.x.0 (CC2652/CC1352), the only firmware family supported:

- Network: coordinator IEEE (`SYS_GET_EXT_ADDR`), NIB (PAN ID, extended PAN ID, channel and mask, update id,
  security level), active network key and sequence number, network key frame counter from the security material
  table (1250 when the adapter has none, as herdsman assumes), whether the key is distributed, TCLK seed.
- Devices: the address manager table entries of associated or secured devices, with their APS link key from the
  security manager and key data tables, or derived from the TCLK seed (seed rotated by the entry's shift, XOR the
  address).
- NV structures are parsed in both layouts herdsman knows (16- and 32-bit fields packed or 2-byte aligned),
  chosen by length. Items are read in pages with `SYS_OSAL_NV_READ_EXT`, extended tables entry by entry with
  `SYS_NV_LENGTH`/`SYS_NV_READ`.
- Devices with a link key that an older backup at the same path has, the database still knows and the adapter
  has lost are kept, like herdsman's workaround for the Z-Stack bug that drops them.
- The file is written atomically and readable by its owner only (0600): it holds the network key.

Tests: NIB fixtures from herdsman in both layouts, a fake adapter answering the NV commands (paged items, aligned
and packed table entries), the link key derivation, JSON field formats.

Checked on the real SLZB-06 (Z-Stack 2.7.1, 2026-12-08): the backup took 13 s with the daemon stopped, and
`tools/backup-diff.py` found it equal to the one Zigbee2MQTT wrote for the same adapter in July: network
parameters, network key, TCLK seed, the dimmer's address and link key. Only frame counters were higher, as
expected after five months. Field names, types and hex formats match too, so Zigbee2MQTT can read it.

### 4.2 Formation

Done in code, not yet run on hardware. `z2m-rs --form-network [--channel N] [--pan-id 0x....]` ports
zigbee-herdsman's `beginCommissioning` for Z-Stack 3.x.0:

1. Delete the NIB, set `STARTUP_OPTION` to clear state and configuration, soft reset (`SYS_RESET_REQ`, wait for
   `SYS_RESET_IND`), set `STARTUP_OPTION` back to 0.
2. Write the commissioning items, each only when it differs: logical type coordinator, ZDO direct callback,
   channel mask, PAN ID, extended PAN ID (also as APS extended PAN ID), key distribution off, network key.
   Legacy items are created with `SYS_OSAL_NV_ITEM_INIT` when missing and written with `SYS_OSAL_NV_WRITE_EXT`.
3. `APP_CNF_BDB_SET_CHANNEL` (primary mask, empty secondary), `APP_CNF_BDB_START_COMMISSIONING` mode formation,
   wait up to 100 s for `ZDO_STATE_CHANGE_IND` coordinator.
4. Wait for the NIB to hold a PAN ID and channel, check `ZDO_EXT_NWK_INFO` reports the PAN ID asked for (a
   different one means a collision), then write the `hasConfigured` flag (0x55 at 0x60).

Defaults follow Zigbee2MQTT: channel 11, extended PAN ID = coordinator IEEE address, random PAN ID and network
key. Safety: an adapter that already has a network needs `--backup` in the same command, which is written before
anything is erased; `--start` does not resume a network that is about to be erased. A later `--backup` to the
same file no longer carries over lost devices from a backup of another network.

Tests: a fake adapter with an in-memory NV checks the exact order of NV writes, resets and APP_CNF requests,
a PAN ID collision (no `hasConfigured` flag written) and invalid options (nothing sent).

### 4.3 Restore

Done in code, not yet run on hardware. `z2m-rs --restore <path>` puts a `coordinator_backup.json` (from z2m-rs or
Zigbee2MQTT) onto the adapter and starts the network, so a new or reflashed adapter takes over without re-pairing.
Ported from zigbee-herdsman's `beginRestore` and `restoreBackup` for Z-Stack 3.x.0:

1. Form a provisional network (random PAN ID, extended PAN ID and channel), so Z-Stack allocates its NV tables.
   No PAN ID check, no `hasConfigured` flag yet.
2. Read the provisional NIB (its length tells packed from aligned structures) and the table sizes.
3. Write: coordinator IEEE (`EXTADDR`), the NIB with the backed-up PAN ID, extended PAN ID, channel and mask,
   security level and update id; active and alternate key info; TCLK seed; the security material table (frame
   counter + 2500 for this network and the generic entry); the address manager table (children and devices with a
   link key); seed-derived link keys into the TCLK table (seed shift recovered from the key) and other keys into the
   APS key data and security manager tables, outgoing counters + 2500. Unused entries are written empty, so
   nothing of the provisional network survives.
4. Commissioning items of the backed-up network, reset, `ZDO_STARTUP_FROM_APP`, wait for the coordinator state,
   `hasConfigured`.

Safety: the backup file is read before anything is written. An adapter that already has a network needs
`--backup` to another file in the same command; if it already holds the network being restored, z2m-rs stops and
suggests `--start`. `--restore` and `--form-network` exclude each other.

Tests: table serialisation against hand-checked bytes (aligned and packed), seed shift recovery, NIB patching, a
backup larger than the tables, Zigbee2MQTT's JSON, and a round trip on the fake adapter: restore, back up again,
compare (equal except the counters, which are 2500 higher).

## Phase 5: network map and more devices

Order, decided 2026-12-08: the network map first, since it is useful with the one dimmer already; then the
mock-up's other views; then more devices, starting with plugs and relays (On/Off with Electrical Measurement
0x0B04 and Metering 0x0702). Groups and OTA come after those.

The mock-up's views, in the order they are built:

1. Navigation and scenes (5.2): useful with the dimmer's two channels.
2. Floor plan ("Plan domu"): rooms drawn on a plan, devices placed in them, edited on a computer or tablet.
3. Automations and sensor definitions ("Automatyzacje", "Czujniki"): a rule engine (event, conditions, actions,
   switching off later) and the sensors that feed it. They need sensor devices to be worth more than a
   mock-up, so they come with the first sensors. The mock-up's sensor definitions map raw MQTT values to
   states by hand; z2m-rs knows its devices' fields from their definitions, so that screen becomes naming
   states and thresholds rather than parsing payloads. Scene triggers at a time or on a sensor event come
   with the same engine.

### 5.1 Network map

Done in code, not yet run on hardware. The map is read from neighbour tables (ZDO Mgmt LQI), as Zigbee2MQTT's
`networkmap` does, without the routing tables (Mgmt Rtg), which add little on a network this size:

- `znp`: `Zdo::mgmt_lqi(addr, start)` sends `ZDO_MGMT_LQI_REQ` (0x31) and parses `ZDO_MGMT_LQI_RSP` (0xB1): 22-byte
  entries with extended PAN ID, IEEE and network address, device type, receiver-on-when-idle, relationship,
  depth and LQI. `Zdo::neighbors(addr)` reads the whole table page by page and stops on an empty page.
- Scan (`crates/bridge/src/network_map.rs`): the coordinator's table first, then each router found, breadth
  first; each table is asked for twice before the router is marked failed. End devices are not asked: sleepy
  ones would not answer, and they appear in their parents' and neighbours' tables. An entry becomes a link from
  the neighbour to the device whose table lists it, with the LQI that device measured. Entries for previous
  children (devices that moved to another parent) are dropped; an entry without an IEEE address is matched to a
  known device by network address. Known devices in no table are listed without links, so a missing one shows.
- MQTT: `bridge/request/networkmap` starts a scan in the background (one at a time) and answers on
  `bridge/response/networkmap` with `{"nodes":[{ieee_address, network_address, type, name, model, failed}],
  "links":[{source, target, lqi, depth, relationship}]}` when it is done. No Graphviz or PlantUML output.
- Web interface: `/network` ("Sieć" on the home page) draws the last map as SVG on the server, a radial tree
  with the coordinator in the middle and each device around its parent; one line per pair of devices, labelled
  with both sides' LQI (`170/180`) and coloured by the weaker one (≥ 120, 60–119, below 60, the last dashed).
  Below it the same as a list, with failed tables and devices missing from the tables. "Skanuj sieć" starts a
  scan; the result reaches open pages over Server-Sent Events. The map is kept in memory only.

Tests: Mgmt LQI parsing (types, unknown receiver state, truncated and failed answers), paging against the fake
coordinator, the scan on fake tables (routers asked once, end devices never, retry then failure, stale entries,
unknown IEEE addresses resolved), JSON, the page before, during and after a scan, and the layout.

Left: a scan on the real network, its time and the dimmer's LQI recorded here.

### 5.2 Navigation and scenes

Done in code, not yet run on hardware.

- Tabs Dom, Sceny and Sieć: in the header on wide screens, a bottom bar on phones, as in the mock-up's phone
  screens.
- A scene is a name and, per device, the message `<device>/set` takes (`{"state_l1":"ON","brightness_l1":152}`);
  running it sends each one, so devices left out stay as they are. Scenes live in `scenes.json` next to
  `state.json`, written after every change (atomically, as the database).
- `/scenes`: the list and an editor per scene (`/scenes/<id>`; on phones the editor replaces the list). Every
  channel of every supported device has a row: in the scene or not, on or off, brightness. The form is saved on
  every change, with no save button; the list, the message preview and the home page's buttons update over
  Server-Sent Events. Names are unique (case ignored). "Uruchom teraz" runs it, "Usuń" deletes it.
- Home: a button per scene under the header runs it.
- MQTT: `bridge/request/scene_run` with `{"scene": "Wieczór"}` (name or id), answered on
  `bridge/response/scene_run`; `bridge/scenes` (retained) lists the scenes with what they send.
- Server-Sent Events take `?page=<path>` so fragments can depend on the page listening (the scene marked in the
  list).
- Only manual scenes so far: the mock-up's "at a time" and "on an event" triggers come with automations.

Tests: the scene store (ids, unique names, file round trip), the form (on/off, brightness only when on, rows
left out, devices not shown kept), the pages and handlers (new, save, refused duplicate name, run, delete,
fragments), the home page's buttons.
