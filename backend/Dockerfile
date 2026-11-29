# syntax=docker/dockerfile:1

FROM rust:1.90-alpine@sha256:b4b54b176a74db7e5c68fdfe6029be39a02ccbcfe72b6e5a3e18e2c61b57ae26 AS builder

WORKDIR /src
RUN apk add --no-cache musl-dev
COPY backend/Cargo.toml backend/Cargo.lock ./
COPY backend/src ./src
RUN target="$(rustc --print host-tuple)" \
    && RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --release --target "$target" --bin docker-web \
    && cp "target/$target/release/docker-web" /usr/local/bin/docker-web

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:f451ed0bb366a673c00f8c785c525714aee443096c7e2376b7b98aa0b74c88d7

RUN apk add --no-cache wget

WORKDIR /app
COPY deploy/config/config.yaml /app/config/config.yaml
COPY --from=builder /usr/local/bin/docker-web /usr/local/bin/docker-web

USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/docker-web"]
