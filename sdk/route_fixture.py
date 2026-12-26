"""Loopback WSS route errors for the Android and iOS SDK consumers."""

import base64
from contextlib import contextmanager
import hashlib
from http.client import HTTPException, parse_headers
from pathlib import Path
import socketserver
import ssl
import threading

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def read_opcode(stream):
    # The SDK's initial masked messages are small. Discard their bodies.
    header = stream.read(2)
    if len(header) != 2 or not header[1] & 0x80:
        return None
    size = header[1] & 0x7f
    if size == 127:
        return None
    if size == 126:
        size = int.from_bytes(stream.read(2), "big")
    if len(stream.read(size + 4)) != size + 4:
        return None
    return header[0] & 0x0f


class RouteHandler(socketserver.BaseRequestHandler):
    def handle(self):
        # Handshake in the connection thread so a slow client cannot block accept().
        self.request.settimeout(5)
        try:
            with self.server.tls.wrap_socket(self.request, server_side=True) as peer, peer.makefile("rb") as stream:
                if not stream.readline(4096).startswith(b"GET /rooms/"):
                    return
                headers = parse_headers(stream)
                key = headers.get("Sec-WebSocket-Key")
                if (not key or headers.get("Upgrade", "").lower() != "websocket"
                        or headers.get("Sec-WebSocket-Protocol") != "lmp.v0"):
                    return
                accept = hashlib.sha1((key + GUID).encode("ascii"), usedforsecurity=False).digest()
                peer.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                             b"Sec-WebSocket-Protocol: lmp.v0\r\nSec-WebSocket-Accept: " + base64.b64encode(accept)
                             + b"\r\n\r\n")
                # Wait for the SDK to open the socket and start its binary handshake.
                # Do not decode, log or echo any client payload.
                if read_opcode(stream) != 2:
                    return
                payload = self.server.code.to_bytes(2, "big") + b"wss://127.0.0.1:0/untrusted"
                peer.sendall(bytes([0x88, len(payload)]) + payload)
                # Drain in-flight frames and let the peer finish its close handshake.
                for _ in range(4):
                    if read_opcode(stream) in (None, 8):
                        return
        except (OSError, HTTPException, UnicodeError):
            return


@contextmanager
def route_fixture(cert: Path, key: Path, code: int):
    """Yield the loopback port of a TLS endpoint rejecting connections with this route code."""
    if code not in (4014, 4015):
        raise ValueError("Expected a routing close code")
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), RouteHandler) as server:
        server.daemon_threads = True
        server.tls = tls
        server.code = code
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            yield server.server_address[1]
        finally:
            server.shutdown()
            thread.join()
