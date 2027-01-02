# syntax=docker/dockerfile:1

FROM rust:1.101-alpine@sha256:8d4d01b8a90fa378730b35ca7a07c6dae02c95a3b4ca5e4905807206f26ae997 AS builder

WORKDIR /src
RUN apk add --no-cache musl-dev
COPY backend/Cargo.toml backend/Cargo.lock ./
COPY backend/src ./src
RUN target="$(rustc --print host-tuple)" \
    && RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --release --target "$target" --bin docker-web \
    && cp "target/$target/release/docker-web" /usr/local/bin/docker-web

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:08fde33c72c0d405d41a7176291e445d12572ce9adc8fe494aa0be6e92f826a5

RUN apk add --no-cache wget

WORKDIR /app
COPY deploy/config/config.yaml /app/config/config.yaml
COPY --from=builder /usr/local/bin/docker-web /usr/local/bin/docker-web
COPY LICENSE /usr/share/licenses/docker-web/LICENSE

USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/docker-web"]
