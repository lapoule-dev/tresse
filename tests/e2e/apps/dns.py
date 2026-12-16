#!/usr/bin/env python3
"""A DNS server for the end-to-end tests: UDP and TCP, port 53.

Every name has one A and one AAAA record (the addresses given on the
command line). A name whose first label is "big" has 60 A records: the
answer does not fit 512 bytes, so the UDP answer is truncated and a
resolver asks again over TCP.

Usage: dns.py <ipv4> <ipv6>
"""
import socket, socketserver, struct, sys, threading

A4 = socket.inet_aton(sys.argv[1])
A6 = socket.inet_pton(socket.AF_INET6, sys.argv[2])


def answer(query: bytes, tcp: bool) -> bytes:
    ident, _flags, qd = struct.unpack("!HHH", query[:6])
    end = 12
    while query[end]:
        end += 1 + query[end]
    question = query[12 : end + 5]
    qtype = struct.unpack("!H", query[end + 1 : end + 3])[0]
    big = query[12] == 3 and query[13:16].lower() == b"big"
    if qtype == 1:
        records = [A4[:3] + bytes([i + 1]) for i in range(60)] if big else [A4]
    elif qtype == 28:
        records = [A6]
    else:
        records = []
    truncated = big and qtype == 1 and not tcp
    if truncated:
        records = []
    flags = 0x8400 | (0x0200 if truncated else 0)  # response, authoritative
    out = struct.pack("!HHHHHH", ident, flags, qd, len(records), 0, 0) + question
    for r in records:
        out += b"\xc0\x0c" + struct.pack("!HHIH", qtype, 1, 60, len(r)) + r
    return out


class Udp(socketserver.BaseRequestHandler):
    def handle(self):
        data, sock = self.request
        sock.sendto(answer(data, False), self.client_address)


class Tcp(socketserver.StreamRequestHandler):
    def handle(self):
        head = self.rfile.read(2)
        if len(head) < 2:
            return
        out = answer(self.rfile.read(struct.unpack("!H", head)[0]), True)
        self.wfile.write(struct.pack("!H", len(out)) + out)


def serve(cls, family):
    class S(socketserver.ThreadingMixIn, cls):
        address_family = family
        allow_reuse_address = True
        daemon_threads = True

    return S


servers = [
    serve(socketserver.UDPServer, socket.AF_INET)(("0.0.0.0", 53), Udp),
    serve(socketserver.TCPServer, socket.AF_INET)(("0.0.0.0", 53), Tcp),
]
if socket.has_ipv6:
    try:
        servers.append(serve(socketserver.UDPServer, socket.AF_INET6)(("::", 53), Udp))
        servers.append(serve(socketserver.TCPServer, socket.AF_INET6)(("::", 53), Tcp))
    except OSError:
        pass
for s in servers[1:]:
    threading.Thread(target=s.serve_forever, daemon=True).start()
servers[0].serve_forever()
