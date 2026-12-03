# Docker image

The `Dockerfile` copies a prebuilt static binary into an empty (`scratch`) image: no shell, no packages, nothing
to patch but z2m-rs itself. The binaries come from `dist/<platform>/z2m-rs`, so ARMv6 needs no emulation. CI
builds them with `cross`, then the image for all three platforms, and pushes it from `main`.

## Building locally

For the machine you are on (amd64):

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release -p bridge --target x86_64-unknown-linux-musl
mkdir -p dist/amd64 && cp target/x86_64-unknown-linux-musl/release/z2m-rs dist/amd64/
docker build -t z2m-rs .
```

For a Pi Zero, from a PC:

```sh
cross build --release -p bridge --target arm-unknown-linux-musleabihf
mkdir -p dist/armv6 && cp target/arm-unknown-linux-musleabihf/release/z2m-rs dist/armv6/
docker buildx build --platform linux/arm/v6 -t z2m-rs:armv6 -o type=docker,dest=z2m-rs-armv6.tar .
scp z2m-rs-armv6.tar pi@raspberrypi.local: && ssh pi@raspberrypi.local docker load -i z2m-rs-armv6.tar
```

## Running

`deploy/docker-compose.yml`. The container runs `z2m-rs --start --listen` with `Z2M_CONFIG=/data/config.toml`;
other arguments replace those, e.g. with the bridge stopped:

```sh
docker compose run --rm z2m-rs --help
```

It runs as user 1000, so `./data` should belong to that user. `docker compose stop` sends SIGTERM: z2m-rs
saves `state.json`, publishes `bridge/state` offline and exits.
