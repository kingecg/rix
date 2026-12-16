#!/bin/sh
# Static-file throughput comparison helper.
#
#   ./scripts/bench.sh [url] [duration_seconds] [connections]
#
# Defaults to http://127.0.0.1:8080/assets/app.js, 5s, 32 connections.
# Uses `wrk` when installed, otherwise falls back to a small Python asyncio
# client. Point the URL at nginx and RIX in turn to compare both servers on the
# same machine.
set -eu

URL="${1:-http://127.0.0.1:8080/assets/app.js}"
DURATION="${2:-5}"
CONNECTIONS="${3:-32}"

echo "target : $URL"
echo "time   : ${DURATION}s"
echo "conns  : $CONNECTIONS"

if command -v wrk >/dev/null 2>&1; then
    wrk -t"$CONNECTIONS" -c"$CONNECTIONS" -d"${DURATION}s" "$URL"
    exit 0
fi

echo "(wrk not found, using python asyncio client)"
python3 - "$URL" "$DURATION" "$CONNECTIONS" <<'PY'
import asyncio
import sys
import time
from urllib.parse import urlparse

url = sys.argv[1]
duration = float(sys.argv[2])
connections = int(sys.argv[3])
parsed = urlparse(url)
host = parsed.hostname or "127.0.0.1"
port = parsed.port or (443 if parsed.scheme == "https" else 80)
path = parsed.path or "/"
if parsed.query:
    path += "?" + parsed.query

request = (
    f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
).encode()

counts = {"ok": 0, "err": 0}


async def worker(deadline):
    while time.monotonic() < deadline:
        try:
            reader, writer = await asyncio.open_connection(host, port)
            writer.write(request)
            await writer.drain()
            head = await reader.readuntil(b"\r\n\r\n")
            if head.startswith(b"HTTP/1.1 200") or head.startswith(b"HTTP/1.0 200"):
                counts["ok"] += 1
            else:
                counts["err"] += 1
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass
        except Exception:
            counts["err"] += 1


async def main():
    deadline = time.monotonic() + duration
    await asyncio.gather(*(worker(deadline) for _ in range(connections)))
    total = counts["ok"] + counts["err"]
    print(f"requests: {total}  ok: {counts['ok']}  err: {counts['err']}")
    print(f"rps     : {total / duration:.1f}")


asyncio.run(main())
PY
