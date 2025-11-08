ARG RUST_VERSION=1.90.0
FROM rust:${RUST_VERSION}-slim-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install --no-install-recommends -y ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir /data && chown 10001:10001 /data
COPY --from=build /app/target/release/loxosceles /usr/local/bin/loxosceles
ENV LOXOSCELES_DATABASE=/data/loxosceles.sqlite3
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/loxosceles"]
