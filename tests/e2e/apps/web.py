#!/usr/bin/env python3
"""An HTTP or HTTPS server for the end-to-end tests.

GET /blob/<n> returns n bytes of a fixed pattern; POST returns the length
and the SHA-256 of the body.

Usage: web.py <port> [cert.pem key.pem]
"""
import hashlib, http.server, socket, socketserver, ssl, sys

PATTERN = bytes(i % 251 for i in range(251 * 64))


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        n = int(self.path.rsplit("/", 1)[1])
        self.send_response(200)
        self.send_header("Content-Length", str(n))
        self.end_headers()
        while n > 0:
            chunk = PATTERN[: min(n, len(PATTERN))]
            self.wfile.write(chunk)
            n -= len(chunk)

    def do_POST(self):
        n = int(self.headers["Content-Length"])
        h = hashlib.sha256()
        left = n
        while left > 0:
            chunk = self.rfile.read(min(left, 65536))
            if not chunk:
                break
            h.update(chunk)
            left -= len(chunk)
        body = f"{n - left} {h.hexdigest()}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def server_bind(self):
        if self.address_family == socket.AF_INET6:
            self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        # Not HTTPServer.server_bind: it looks up the host's name between
        # bind and listen. In this namespace the resolver's address is
        # answered by dns.py from another address, so the lookup waits 10 s
        # for nothing, and only when dns.py happened to start first.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "tresse.test", self.server_address[1]


try:
    Server.address_family = socket.AF_INET6
    srv = Server(("::", int(sys.argv[1])), Handler)
except OSError:  # a kernel without IPv6
    Server.address_family = socket.AF_INET
    srv = Server(("0.0.0.0", int(sys.argv[1])), Handler)
if len(sys.argv) > 2:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(sys.argv[2], sys.argv[3])
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()
