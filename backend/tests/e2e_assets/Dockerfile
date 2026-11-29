FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY backend/Cargo.toml ./Cargo.toml
COPY backend/Cargo.lock ./Cargo.lock
COPY backend/src ./src
ARG E2E_COVERAGE=0
RUN if [ "$E2E_COVERAGE" = "1" ]; then \
        RUSTFLAGS="-Cinstrument-coverage" LLVM_PROFILE_FILE="/tmp/docker-web-%p-%m.profraw" cargo build --locked --release --bin docker-web; \
    else \
        cargo build --locked --release --bin docker-web; \
    fi

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/docker-web /usr/local/bin/docker-web
ENTRYPOINT ["/usr/local/bin/docker-web"]
