#!/bin/sh
# Generate a self-signed certificate for the HTTPS / HTTP2 / HTTP3 example.
#
#   ./scripts/gen-cert.sh [CN]
#
# Writes examples/certs/server.crt and examples/certs/server.key.
set -eu

CN="${1:-localhost}"
DIR="$(cd "$(dirname "$0")/.." && pwd)/examples/certs"
mkdir -p "$DIR"

openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout "$DIR/server.key" -out "$DIR/server.crt" \
    -subj "/CN=$CN" \
    -addext "subjectAltName=DNS:$CN,DNS:localhost,IP:127.0.0.1"

echo "wrote $DIR/server.crt and $DIR/server.key"
