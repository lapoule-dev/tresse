#!/usr/bin/env python3
"""A QUIC transfer for the end-to-end tests (needs the aioquic package).

  quic.py serve <port> <cert.pem> <key.pem>
  quic.py get <host> <port> <ca.pem> <server-name> <bytes-up> <bytes-down>

One bidirectional stream: the client sends the number of bytes it wants,
then <bytes-up> bytes; the server answers with the SHA-256 of what it got,
then <bytes-down> bytes of a fixed pattern. The client checks both and
prints one JSON line.
"""
import asyncio, hashlib, json, sys, time

from aioquic.asyncio import connect, serve
from aioquic.quic.configuration import QuicConfiguration

PATTERN = bytes(i % 251 for i in range(251 * 64))
WINDOW = 8 * 1024 * 1024


def pattern(n):
    return (PATTERN * (n // len(PATTERN) + 1))[:n]


async def handle(reader, writer):
    want = int((await reader.readline()).decode())
    h = hashlib.sha256()
    while chunk := await reader.read(65536):
        h.update(chunk)
    writer.write(h.hexdigest().encode() + b"\n")
    writer.write(pattern(want))
    writer.write_eof()


async def server(port, cert, key):
    cfg = QuicConfiguration(is_client=False, alpn_protocols=["tresse-test"], max_data=WINDOW, max_stream_data=WINDOW)
    cfg.load_cert_chain(cert, key)
    handler = lambda r, w: asyncio.ensure_future(handle(r, w))
    try:
        await serve("::", port, configuration=cfg, stream_handler=handler)
    except OSError:  # a kernel without IPv6
        await serve("0.0.0.0", port, configuration=cfg, stream_handler=handler)
    await asyncio.Future()


async def client(host, port, ca, name, up, down):
    cfg = QuicConfiguration(is_client=True, alpn_protocols=["tresse-test"], max_data=WINDOW, max_stream_data=WINDOW)
    cfg.load_verify_locations(ca)
    cfg.server_name = name
    t0 = time.monotonic()
    async with connect(host, port, configuration=cfg) as conn:
        t1 = time.monotonic()
        reader, writer = await conn.create_stream()
        data = pattern(up)
        writer.write(f"{down}\n".encode())
        writer.write(data)
        writer.write_eof()
        digest = (await reader.readline()).decode().strip()
        t2 = time.monotonic()
        got = hashlib.sha256()
        n = 0
        while chunk := await reader.read(65536):
            got.update(chunk)
            n += len(chunk)
        t3 = time.monotonic()
    ok = digest == hashlib.sha256(data).hexdigest() and n == down and got.digest() == hashlib.sha256(pattern(down)).digest()
    print(json.dumps({
        "ok": ok,
        "handshake_ms": round((t1 - t0) * 1000, 1),
        "up_mbit": round(up * 8 / 1e6 / (t2 - t1), 1),
        "down_mbit": round(down * 8 / 1e6 / (t3 - t2), 1),
    }))
    sys.exit(0 if ok else 1)


if sys.argv[1] == "serve":
    asyncio.run(server(int(sys.argv[2]), sys.argv[3], sys.argv[4]))
else:
    asyncio.run(client(sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5], int(sys.argv[6]), int(sys.argv[7])))
