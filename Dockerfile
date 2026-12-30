# syntax=docker/dockerfile:1

FROM rust:1.92-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY plugins ./plugins

RUN cargo build --release --locked -p xrix \
 && cargo build --release --locked -p rix-mod-hello -p rix-mod-autossl

FROM debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/xrix /usr/local/bin/xrix
COPY --from=builder /src/target/release/librix_mod_*.so /usr/local/lib/xrix/modules/

RUN mkdir -p /etc/xrix/conf /var/log/xrix /var/www/html

WORKDIR /etc/xrix

# HTTP / HTTPS / HTTP3(QUIC)
EXPOSE 80 443 443/udp

ENTRYPOINT ["/usr/local/bin/xrix"]
CMD ["-c", "/etc/xrix/nginx.conf"]
