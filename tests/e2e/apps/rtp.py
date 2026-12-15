#!/usr/bin/env python3
"""RTP measurement for the end-to-end tests: both ends of a media stream.

  rtp.py reflect <port> <clock-rate> <idle-seconds>
      The far end. Counts what arrives, per RTP sequence number, and sends
      every packet back to where it came from. Stops after <idle-seconds>
      without a packet and prints one JSON line.

  rtp.py forward <listen-port> <host> <port> <clock-rate> <idle-seconds>
      The near end. Takes the RTP an encoder sends to 127.0.0.1:<listen-port>,
      forwards it to <host>:<port>, and measures what the reflector returns:
      round-trip time per packet, the longest silence, and the jitter the
      encoder itself puts in (to tell it from the network's). Prints one JSON
      line.

Loss is counted on the 16-bit sequence number, jitter as in RFC 3550
section 6.4.1 (in milliseconds).
"""
import json, select, socket, struct, sys, time


def family(host):
    return socket.AF_INET6 if ":" in host else socket.AF_INET


class Stream:
    """The receiver statistics of RFC 3550 for one stream."""

    def __init__(self, rate):
        self.rate = rate
        self.received = 0
        self.base = None
        self.highest = 0  # extended sequence number
        self.late = 0
        self.jitter = 0.0
        self.transit = None
        self.last_at = None
        self.max_gap = 0.0
        self.bytes = 0

    def on(self, packet, now):
        seq, ts = struct.unpack("!HI", packet[2:8])
        self.received += 1
        self.bytes += len(packet)
        if self.base is None:
            self.base = self.highest = seq
        else:
            delta = (seq - self.highest) & 0xFFFF
            if delta < 0x8000:
                self.highest += delta
            else:
                self.late += 1
        if self.rate:
            transit = now - ts / self.rate
            if self.transit is not None:
                self.jitter += (abs(transit - self.transit) - self.jitter) / 16
            self.transit = transit
        if self.last_at is not None:
            self.max_gap = max(self.max_gap, now - self.last_at)
        self.last_at = now

    def report(self):
        expected = self.highest - self.base + 1 if self.base is not None else 0
        return {
            "expected": expected,
            "received": self.received,
            "lost": max(0, expected - self.received),
            "late": self.late,
            "jitter_ms": round(self.jitter * 1000, 2),
            "max_gap_ms": round(self.max_gap * 1000, 1),
            "kbit": self.bytes * 8 // 1000,
        }


def reflect(port, rate, idle):
    try:
        s = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
        s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        s.bind(("::", port))
    except OSError:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("0.0.0.0", port))
    s.settimeout(30)
    stream = Stream(rate)
    try:
        while True:
            packet, src = s.recvfrom(65536)
            s.settimeout(idle)
            if len(packet) >= 12:
                stream.on(packet, time.monotonic())
                s.sendto(packet, src)
    except socket.timeout:
        pass
    print(json.dumps(stream.report()))


def forward(listen, host, port, rate, idle):
    local = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    local.bind(("127.0.0.1", listen))
    far = socket.socket(family(host), socket.SOCK_DGRAM)
    far.connect((host, port))
    source, back = Stream(rate), Stream(rate)
    sent_at, rtts = {}, []
    wait = 30
    while True:
        ready, _, _ = select.select([local, far], [], [], wait)
        if not ready:
            break
        now = time.monotonic()
        for sock in ready:
            try:
                packet = sock.recv(65536)
            except ConnectionRefusedError:
                continue
            if len(packet) < 12:
                continue
            seq = struct.unpack("!H", packet[2:4])[0]
            if sock is local:
                wait = idle
                source.on(packet, now)
                sent_at[seq] = now
                far.send(packet)
            else:
                back.on(packet, now)
                t = sent_at.pop(seq, None)
                if t is not None:
                    rtts.append(now - t)
    rtts.sort()
    pick = lambda q: round(rtts[min(len(rtts) - 1, int(len(rtts) * q))] * 1000, 2) if rtts else None
    out = back.report()
    out.update(
        sent=source.received,
        returned=back.received,
        source_jitter_ms=round(source.jitter * 1000, 2),
        rtt_p50_ms=pick(0.5),
        rtt_p99_ms=pick(0.99),
        rtt_max_ms=pick(1.0),
    )
    print(json.dumps(out))


if sys.argv[1] == "reflect":
    reflect(int(sys.argv[2]), int(sys.argv[3]), float(sys.argv[4]))
else:
    forward(int(sys.argv[2]), sys.argv[3], int(sys.argv[4]), int(sys.argv[5]), float(sys.argv[6]))
