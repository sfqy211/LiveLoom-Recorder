FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -r /var/lib/apt/lists/*
COPY --from=build /src/target/release/liveloom-recorder /usr/local/bin/
ENTRYPOINT ["liveloom-recorder", "--state", "/data"]
