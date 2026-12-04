# Zigbee2MQTTRust

A lightweight [Zigbee2MQTT](https://www.zigbee2mqtt.io/) replacement written in Rust, built for the Raspberry Pi Zero
(ARMv6, 512 MB RAM) and the SMLIGHT SLZB-06 coordinator (CC2652P, Z-Stack ZNP, TCP port 6638 or USB). It takes
over a network formed by Zigbee2MQTT through its `database.db`, and offers its own MQTT API and web interface.

Status: phase 1 done (talks to the coordinator). Phases 2 and 3 are planned in [docs/roadmap.md](docs/roadmap.md). The first target device is a Tuya two-channel dimmer.

## Layout

| Path | Contents |
| --- | --- |
| `crates/znp` | Z-Stack MT frames, TCP/serial transport, SREQ/SRSP client, typed startup commands |
| `crates/zcl` | ZCL frames and clusters, ZDO (phase 2) |
| `crates/devices` | device definitions and converters (phase 2) |
| `crates/bridge` | the `z2m-rs` binary: coordinator probe and startup now, MQTT API and web interface in phase 3 |
| `tools/znp-tap` | TCP proxy that records ZNP frames between Z2M and the coordinator |
| `docker/` | reference Zigbee2MQTT + Mosquitto for debugging and comparison |

## Building for the Pi Zero

```sh
cargo install cross --locked
cross build --release --target arm-unknown-linux-musleabihf --workspace
scp target/arm-unknown-linux-musleabihf/release/z2m-rs pi@raspberrypi.local:
```

The Pi Zero and Zero W are ARMv6: an `armv7-*` target fails with "Illegal instruction". For a Pi Zero 2 W running a
64-bit OS use `aarch64-unknown-linux-musl`. CI builds static binaries for ARMv6, arm64 and amd64 on every PR
(artifacts `z2m-rs-armv6`, `z2m-rs-arm64`, `z2m-rs-amd64`).

## Talking to the coordinator

Stop Zigbee2MQTT first: the SLZB-06 serves one TCP client at a time.

```sh
# Read-only: prints firmware, IEEE address, PAN ID, extended PAN ID and channel. Changes nothing.
z2m-rs --coordinator tcp://slzb-06.local:6638

# Writes a coordinator backup in Zigbee2MQTT's coordinator_backup.json format. Only reads the adapter.
# The file holds the network key and is created readable by its owner only.
z2m-rs --coordinator tcp://slzb-06.local:6638 --backup coordinator_backup.json

# Erases the adapter and forms a new network: channel 11, random PAN ID and network key unless given.
# Every paired device is lost. An adapter that has a network needs --backup too, which is written first.
z2m-rs --coordinator tcp://slzb-06.local:6638 --backup old_network.json --form-network --channel 15

# Erases the adapter and restores a backup (from z2m-rs or Zigbee2MQTT) onto it, then starts the network.
# Devices keep working without re-pairing. An adapter that has a network needs --backup to another file too.
z2m-rs --coordinator tcp://slzb-06.local:6638 --restore coordinator_backup.json

# Resumes the network stored in the adapter and registers endpoint 1.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start

# Logs device frames and network events (joins, announces, leaves) until Ctrl-C, answering Default Responses.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --listen

# Asks one device for its node descriptor, endpoints and clusters. Changes nothing on the device.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --describe 0x1a2b

# Lets new devices join for 60 seconds (1-254), logging them; Ctrl-C closes joining early.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --permit-join 60

# Set or read state fields of a device in the database (IEEE or network address).
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --database ./database.db \
  --device 0x1a2b --set '{"state_l1":"ON","brightness_l1":128}'
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --database ./database.db \
  --device 0x1a2b --get '{"state_l2":"","brightness_l2":""}'

# Reads Zigbee2MQTT's device database; --listen logs the state of supported devices as they report it
# ({"state_l1":"ON","brightness_l1":128,...}), saves address changes, and interviews, configures and adds
# devices that join. Add --permit-join 60 to let new devices in.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --listen --database ./database.db

# Interviews a known device again and logs what differs from its database record. Changes nothing.
z2m-rs --coordinator tcp://slzb-06.local:6638 --start --database ./database.db --interview 0x1a2b
```

`--database` takes Zigbee2MQTT's `database.db` and writes it back in the same format (unchanged records stay byte
for byte identical), so the network can go back to Zigbee2MQTT. Point it at a copy while z2m-rs is in development.

`--start` refuses to run on an adapter without a commissioned network: z2m-rs cannot form a network yet, so form it
with Zigbee2MQTT first.

`slzb-06.local` is the adapter's mDNS name. It survives DHCP handing the adapter a new address, which an IP in the
config does not. The name is resolved by the system resolver, so the host needs mDNS support: Raspberry Pi OS ships
it (avahi with `libnss-mdns`); elsewhere install `libnss-mdns`. In Docker, `.local` names resolve only with
`--network host` and `libnss-mdns` in the image, so use the IP there. A DHCP reservation for the adapter on the
router is a good fallback either way.

## MQTT

With an `[mqtt]` section in the configuration file, `--listen` publishes each device's state on
`<base_topic>/<name>` (retained) and takes commands on `<name>/set` and `<name>/get`:

```sh
mosquitto_sub -t 'z2m-rs/#' -v
mosquitto_pub -t 'z2m-rs/Living room dimmer/set' -m '{"state_l1":"ON","brightness_l1":128}'
mosquitto_pub -t 'z2m-rs/bridge/request/permit_join' -m '{"time":60}'
```

Availability is on `<name>/availability`; errors come back on `<name>/error`; `bridge/devices`, `bridge/event` and `bridge/state` describe the bridge. All
topics are listed in `crates/bridge/src/mqtt.rs`.

## Web interface

With `[web] listen = "0.0.0.0:8080"`, `--listen` serves a phone-friendly page with every device's channels grouped
by room, live state, on/off, brightness and settings. It needs no internet access (htmx is built in) and has no
login, so keep it on the local network.

## Running in Docker

Every merge to `main` publishes `ghcr.io/redefn/zigbee2mqttrust:latest` for `linux/arm/v6` (Pi Zero), `linux/arm64`
and `linux/amd64`: the static binary on an empty base, about 4 MB. `deploy/docker-compose.yml` runs it with
`./data` (`config.toml`, `database.db`, `state.json`) mounted at `/data`; its header lists the steps. It uses the
host's network, so a Mosquitto listening on localhost only is reachable at `mqtt://127.0.0.1:1883`. Give the
coordinator's IP address: `.local` names do not resolve in the container. Building the image locally:
`docs/docker.md`.

## Running as a service

Without Docker:

`deploy/config.example.toml` documents the configuration file (`--config`; flags override it) and
`deploy/z2m-rs.service` runs `z2m-rs --config /etc/z2m-rs/config.toml --start --listen` under systemd, with install
steps in its header. Device state is kept in `state.json` next to the database and read again from the devices at
start.

Set `RUST_LOG=znp=trace` to see every frame. USB adapters take a device path instead,
e.g. `--coordinator /dev/ttyUSB0`.

## Reference Zigbee2MQTT and frame capture

The SLZB-06 usually accepts only one TCP client at a time, so run Z2M and `z2m-rs` alternately.
Back up `database.db` and the coordinator before every switch.

```sh
cargo run -p znp-tap -- --upstream slzb-06.local:6638 --out capture.log
mkdir -p docker/z2m/data && cp docker/z2m/configuration.example.yaml docker/z2m/data/configuration.yaml
docker compose -f docker/docker-compose.yml up
```

Z2M frontend: http://localhost:8080. Every ZNP frame lands in `capture.log` with its direction and timestamp.
Captures will become tests replayed through a fake transport.

## Tests

```sh
cargo test --workspace
```
