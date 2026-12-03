# z2m-rs image: one static (musl) binary on an empty base, nothing else.
#
# The binaries are built outside, so ARMv6 needs no emulation:
#   dist/amd64/z2m-rs   x86_64-unknown-linux-musl
#   dist/arm64/z2m-rs   aarch64-unknown-linux-musl
#   dist/armv6/z2m-rs   arm-unknown-linux-musleabihf (Raspberry Pi Zero)
# CI fills dist/ and builds all three; for a local one see docs/docker.md.
FROM scratch
ARG TARGETARCH
ARG TARGETVARIANT
COPY dist/${TARGETARCH}${TARGETVARIANT}/z2m-rs /z2m-rs
# config.toml, database.db and state.json.
VOLUME /data
ENV Z2M_CONFIG=/data/config.toml RUST_LOG=info
EXPOSE 8080
ENTRYPOINT ["/z2m-rs"]
CMD ["--start", "--listen"]
