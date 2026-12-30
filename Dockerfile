# syntax=docker/dockerfile:1

FROM rust:1.83-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY plugins ./plugins

RUN cargo build --release --locked -p rix \
 && cargo build --release --locked -p rix-mod-hello -p rix-mod-autossl

FROM debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/rix /usr/local/bin/rix
COPY --from=builder /src/target/release/librix_mod_*.so /usr/local/lib/rix/modules/

RUN mkdir -p /etc/rix/conf /var/log/rix /var/www/html

WORKDIR /etc/rix

# HTTP / HTTPS / HTTP3(QUIC)
EXPOSE 80 443 443/udp

ENTRYPOINT ["/usr/local/bin/rix"]
CMD ["-c", "/etc/rix/nginx.conf"]
