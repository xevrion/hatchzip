FROM rust:1.95.0-bookworm@sha256:6258907abe69656e41cd992e0b705cdcfabcbbe3db374f92ed2d47121282d4a1 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock README.md ./
COPY crates/ crates/
COPY vendor/ vendor/
RUN cargo build --locked --release -p hatchzip --features rar

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
LABEL org.opencontainers.image.source="https://github.com/xevrion/hatchzip"
COPY LICENSE-MIT LICENSE-APACHE LICENSE-UNRAR /usr/share/doc/hatchzip/
COPY --from=build /src/target/release/hatchzip /usr/local/bin/
# A numeric --user may have no home. Mount a private directory here for resume.
ENV XDG_STATE_HOME=/tmp/state
USER 65534:65534
WORKDIR /data
RUN hatchzip --version
ENTRYPOINT ["hatchzip"]
