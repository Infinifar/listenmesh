"""Loopback OpenSubsonic catalog shared by the Android room consumers via ADB."""

from contextlib import contextmanager, nullcontext
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import math
import re
from pathlib import Path
import sys
import struct
from threading import Event, Lock, Thread
from urllib.parse import parse_qsl, urlencode, urlsplit
import wave


ACCOUNTS = ("test-exo", "test-media")
TAIL = 512 * 1024


def tone(seconds, hz):
    audio = io.BytesIO()
    rate = 44_100
    with wave.open(audio, "wb") as wav:
        wav.setparams((1, 2, rate, 0, "NONE", ""))
        unit = b"".join(struct.pack("<h", int(100 * math.sin(2 * math.pi * hz * i / rate))) for i in range(rate))
        wav.writeframes(unit * seconds)
    return audio.getvalue()


def interval(header, size):
    if header is None:
        return 0, size
    match = re.fullmatch(r"bytes=(\d+)-(\d*)", header)
    if match:
        start = int(match[1])
        end = min(size, int(match[2]) + 1) if match[2] else size
        if start < end:
            return start, end
    raise ValueError("Invalid byte range")


class Catalog:
    def __init__(self, upstream=None):
        self.upstream = upstream
        self.tracks = {} if upstream else {"one": tone(48, 440), "two": tone(2, 660), "private": tone(2, 880)}
        self.lock = Lock()
        self.release = Event()
        self.first_play = Event()
        self.streams = set()
        self.playing = set()
        self.denied = set()
        self.private_range = False
        self.expired = False

    def started(self, key):
        # Neither player can receive the complete file before BOTH have rendered audio.
        with self.lock:
            if key not in self.streams or key in self.playing or self.expired:
                return False
            self.playing.add(key)
            self.first_play.set()
            if self.playing == set(ACCOUNTS):
                self.release.set()
            return True

    def verify(self):
        with self.lock:
            if self.expired or self.playing != set(ACCOUNTS):
                raise ValueError("Both accounts must play while the stream tail is withheld")
            if not self.private_range or self.denied != {("test-media", "private"), ("test-exo", "forbidden")}:
                raise ValueError("Expected the private range and both access denials")


class MusicRequest(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # Do not log any music URL or credential.

    def reply(self, status, data=b"", content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        self.connection.settimeout(15)
        try:
            self.handle_post()
        except (ValueError, UnicodeError):
            self.reply(400)
        except (ConnectionError, TimeoutError):
            pass  # Closing a decoder may interrupt its stream.

    def handle_post(self):
        size = int(self.headers.get("Content-Length", "0"))
        if not 0 < size <= 1024 or self.headers.get_content_type() != "application/x-www-form-urlencoded":
            self.reply(400)
            return
        fields = parse_qsl(self.rfile.read(size).decode("ascii"), strict_parsing=True, keep_blank_values=True)
        params = dict(fields)
        key = params.get("apiKey")
        if len(fields) != len(params) or key not in ACCOUNTS:
            self.reply(403)
            return
        catalog = self.server.catalog
        if self.path == "/music/playing":
            self.reply(204 if len(params) == 1 and catalog.started(key) else 409)
            return

        method = re.fullmatch(r"/music/rest/(getSong|stream)\.view", self.path)
        song = params.get("id")
        expected = dict(c="ListenMesh", v="1.16.1", f="json", apiKey=key, id=song)
        if method and method[1] == "stream":
            expected["format"] = "raw"
        if not method or not song or params != expected:
            self.reply(400)
            return
        if catalog.upstream:
            self.forward(catalog, params, method[1])
            return
        if song not in catalog.tracks or (song == "private" and key != ACCOUNTS[0]):
            self.deny(key, song)
        elif method[1] == "getSong":
            self.metadata(song)
        else:
            data = catalog.tracks[song]
            self.stream(io.BytesIO(data), len(data), key, song)

    def deny(self, key, song):
        with self.server.catalog.lock:
            self.server.catalog.denied.add((key, song))
        self.reply(403)

    def metadata(self, song):
        self.reply(200, json.dumps({"subsonic-response": {"status": "ok", "song": {"id": song}}}).encode())

    def forward(self, catalog, params, method):
        # Only this test relay knows the disposable keys and generated Navidrome
        # IDs. Never put them in the APK, the room, a URL or the ADB command.
        library = catalog.upstream
        key, song = params["apiKey"], params["id"]
        track = library.songs.get(song, "nonexistent")
        params.update(apiKey=library.keys[ACCOUNTS.index(key)], id=track)
        headers = {"Content-Type": "application/x-www-form-urlencoded", "Accept-Encoding": "identity"}
        if "Range" in self.headers:
            headers["Range"] = self.headers["Range"]
        upstream = HTTPConnection("127.0.0.1", urlsplit(library.url).port, timeout=10)
        try:
            upstream.request("POST", f"/rest/{method}.view", urlencode(params), headers)
            with upstream.getresponse() as response:
                if method == "getSong":
                    result = json.load(response)["subsonic-response"]
                    if result.get("status") == "failed" and result.get("error", {}).get("code") == 70:
                        self.deny(key, song)
                    elif result.get("song", {}).get("id") == track:
                        self.metadata(song)
                    else:
                        self.reply(502)
                    return
                if response.status not in (200, 206) or not response.headers.get_content_type().startswith("audio/"):
                    self.reply(502)
                    return
                total = int(response.getheader("Content-Range", response.getheader("Content-Length")).split("/")[-1])
                self.stream(response, total, key, song)
        finally:
            upstream.close()

    def stream(self, source, total, key, song):
        catalog = self.server.catalog
        header = self.headers.get("Range")
        try:
            start, end = interval(header, total)
        except ValueError:
            self.reply(416)
            return
        content_range = f"bytes {start}-{end-1}/{total}"
        if catalog.upstream:
            if source.length != end - start or source.getheader("Content-Range") != (content_range if header else None):
                self.reply(502)
                return
        else:
            source.seek(start)
        self.send_response(206 if header else 200)
        self.send_header("Content-Type", "audio/wav")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(end - start))
        if header:
            self.send_header("Content-Range", content_range)
        self.end_headers()
        cutoff = total - TAIL if song == "one" else total
        with catalog.lock:
            if song == "one" and start == 0 and end > cutoff:
                catalog.streams.add(key)
            if song == "private" and (start, end) == (8, 12):
                catalog.private_range = True
        pos = start
        while pos < end:
            limit = min(cutoff, end) if pos < cutoff else end
            if pos >= cutoff and not catalog.release.wait(14):
                with catalog.lock:
                    catalog.expired = True
                return
            chunk = source.read(min(65536, limit - pos))
            if not chunk:
                return
            self.wfile.write(chunk)
            pos += len(chunk)


@contextmanager
def music_server(binary=None):
    upstream = nullcontext()
    if binary:
        sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
        try:
            from navidrome_fixture import navidrome
        finally:
            sys.path.pop(0)
        upstream = navidrome(binary)
    with upstream as library, ThreadingHTTPServer(("127.0.0.1", 0), MusicRequest) as server:
        server.catalog = Catalog(library)
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            yield server.server_port, server.catalog
        finally:
            server.catalog.release.set()
            server.shutdown()
            thread.join()
