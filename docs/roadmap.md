# Roadmap

z2m-rs replaces Zigbee2MQTT for one SLZB-06 network on a Raspberry Pi Zero. Phases 0 and 1 are done; this file
details phases 2 and 3, which together make the MVP: the Tuya two-channel dimmer controlled from Home Assistant.

| Phase | Goal | Status |
| --- | --- | --- |
| 0 | Workspace, ZNP codec, ARMv6 CI, reference Z2M stack | done (#1) |
| 1 | Talk to the SLZB-06: probe, resume network, register endpoint 1 | done (#2), verified on hardware (Z-Stack 2.7.1) |
| 2 | Zigbee traffic: ZCL/ZDO, device database, permit join, interview, first converter | next |
| 3 | Zigbee2MQTT-compatible MQTT API and Home Assistant discovery | after 2 |
| 4 | Network formation, coordinator backup and restore | later |
| 5 | More devices, groups, OTA, network map, optional frontend | later |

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
| Mgmt LQI | 0x31 | (phase 5, network map) |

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

On a trust-center indication or device announce for an unknown IEEE address:

1. Node descriptor: device type (router, end device), manufacturer code, power source.
2. Active endpoints.
3. Simple descriptor for each endpoint: profile, device id, input and output clusters.
4. Read Basic attributes from the first endpoint that has the Basic cluster: `modelId`, `manufacturerName`,
   `powerSource`, `zclVersion`, `appVersion`. Tuya devices need this read (the "magic packet") before they report.
5. Match `(modelId, manufacturerName)` against device definitions. Unknown devices are saved as
   `supported: false` so they can still be listed.
6. Configure: run the definition's binds and reporting setup (for TS110E: bind On/Off and Level Control to the
   coordinator, configure On/Off reporting).
7. Save to the database and mark the interview successful; on failure retry up to 3 times, then keep the
   partial data and mark it failed, as Z2M does.

Sleepy end devices may only answer within seconds of joining, so the interview starts immediately and keeps
each step's timeout short.

### 2.7 Device definitions (`devices`)

Done for the MVP device, with these decisions:

- Definitions are Rust data (`crates/devices/src/definitions.rs`) instead of TOML: one device does not justify a
  parser in the binary. Converters are an enum per upstream converter, ported line by line from
  zigbee-herdsman-converters (MIT), quirks included (brightness reported on 0–255 but set on 0–254;
  `min_brightness`/`max_brightness` reports without endpoint name).
- `TS110E_2gang_2` only. `TS0601_dimmer_2` (EF00 datapoints) is dropped: `database.db` confirms the device is a
  TS110E. `tz.light_brightness_move` is not ported (not exposed); `configure` comes with the interview (2.6).
- `plan_set`/`plan_get` follow Zigbee2MQTT's `publish.ts`: endpoint from the key suffix, one call per converter
  and endpoint, endpoint name stripped from the message the converter sees, optimistic state with the suffix
  added back. When `/set` carries both `state: ON` and `brightness`, only the level is sent.
- One deliberate difference from upstream, verified on the real `_TZ3210_pagajpog`: it acknowledges
  `moveToLevelTuya` on a channel that is off and stays off, so z2m-rs sends On first in that case (upstream does
  the same for other TS110E variants).
- The device sends no report after a command, only after a wall button press. CLI: `--device <addr> --set <json>`
  and `--get <json>`; `--set` reads the attributes behind the keys first, since the CLI keeps no state between runs.

## Phase 3: Zigbee2MQTT-compatible MQTT API

Gate: Home Assistant controls both dimmer channels through MQTT discovery exactly as it did with Z2M, the
comparison script shows identical payloads for the same actions on both implementations, and z2m-rs memory use on
the Pi Zero is measured and recorded here.

### 3.1 Configuration

Read the subset of Z2M's `configuration.yaml` that matters: `mqtt` (server, user, password, `base_topic`,
client id), `serial.port`, `devices` (friendly names, retain), `homeassistant`, `availability`, `permit_join`.
Unknown keys are ignored with a warning, so the same file serves both implementations.

### 3.2 MQTT client and bridge state

- `rumqttc` with QoS 1, reconnect with backoff, and a Last Will of `offline` on `<base_topic>/bridge/state`
  (JSON `{"state":"online"}`, retained, as current Z2M publishes it).
- Long-running main loop: z2m-rs becomes a daemon with a systemd unit (`Restart=always`).

### 3.3 Device topics

| Topic | Behaviour |
| --- | --- |
| `<base>/<friendly_name>` | state JSON after every change, retained if configured |
| `<base>/<friendly_name>/set` | JSON fields routed through `to_zigbee` converters, state echoed on success |
| `<base>/<friendly_name>/get` | reads the attributes behind the requested fields |
| `<base>/<friendly_name>/availability` | `{"state":"online"}` / `offline` |

### 3.4 Bridge topics

- `bridge/info`, `bridge/devices` (with `definition.exposes`, which HA and the Z2M frontend read), `bridge/event`
  (`device_joined`, `device_announce`, `device_interview`, `device_leave`).
- Requests with responses on `bridge/response/...`: `permit_join`, `device/rename`, `device/remove`,
  `health_check`.

### 3.5 Home Assistant discovery

Publish `homeassistant/light/<ieee>/light_l1/config` and `light_l2` (and `select` entities for power-on behaviour)
with the same `unique_id`, `object_id`, `brightness_scale: 254` and templates as Z2M, so existing HA entities and
automations keep their identity after the switch.

### 3.6 Availability

Passive timeout for battery devices; active checks (read Basic `zclVersion`) for routers like the dimmer, with
Z2M's default intervals.

### 3.7 Comparison and cut-over

- Script subscribing to `zigbee2mqtt/#` and `zigbee2mqtt-rs/#` that diffs payloads for the same action.
- Cut-over checklist: back up Z2M's `data/`, stop Z2M, point z2m-rs at the same `configuration.yaml` and
  `database.db`, verify HA, keep Z2M installed for rollback.

## Phase 4: formation, backup and restore

- Write `coordinator_backup.json` in Z2M's format (NIB, keys, frame counters, device table) before any NV write.
- Form a network from configuration: NV writes (SYS 0x09), channel selection (`APP_CNF` 0x08), BDB
  commissioning (`APP_CNF` 0x05), wait for the coordinator state.
- Restore a backup onto a new or reflashed adapter.
- Guarded behind an explicit flag; refuses to run when the adapter already holds a different network.
