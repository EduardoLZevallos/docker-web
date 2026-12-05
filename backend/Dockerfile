# syntax=docker/dockerfile:1

FROM rust:1.100-alpine@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS builder

WORKDIR /src
RUN apk add --no-cache musl-dev
COPY backend/Cargo.toml backend/Cargo.lock ./
COPY backend/src ./src
RUN target="$(rustc --print host-tuple)" \
    && RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --release --target "$target" --bin docker-web \
    && cp "target/$target/release/docker-web" /usr/local/bin/docker-web

FROM cgr.dev/chainguard/wolfi-base:latest@sha256:cc7d4006ee760d035bbfb8475cabbed324d2ee400bfce8972742a318608d31fd

RUN apk add --no-cache wget

WORKDIR /app
COPY deploy/config/config.yaml /app/config/config.yaml
COPY --from=builder /usr/local/bin/docker-web /usr/local/bin/docker-web
COPY LICENSE /usr/share/licenses/docker-web/LICENSE

USER 10001:10001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/docker-web"]
