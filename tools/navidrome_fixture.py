"""Provision a loopback-only Navidrome instance with synthetic tracks for SDK tests."""

from contextlib import contextmanager
from dataclasses import dataclass, field
from http.client import HTTPConnection
import json
from math import pi, sin
import os
from pathlib import Path
import secrets
import socket
import string
import struct
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
import wave


@dataclass(frozen=True)
class Navidrome:
    url: str
    keys: tuple[str, str] = field(repr=False)
    songs: dict[str, str]


def _tone(path, duration, frequency):
    rate = 44_100
    second = b"".join(struct.pack("<h", round(100 * sin(i * 2 * pi * frequency / rate)))
                      for i in range(rate))
    with wave.open(str(path), "wb") as audio:
        audio.setparams((1, 2, rate, 0, "NONE", ""))
        for _ in range(duration):
            audio.writeframesraw(second)


def _api(port, path, body=None, token=None, method=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["X-ND-Authorization"] = "Bearer " + token
    client = HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        client.request(method or ("GET" if body is None else "POST"), path,
                       None if body is None else json.dumps(body), headers)
        response = client.getresponse()
        if response.status not in (200, 201, 204):
            raise RuntimeError(f"Navidrome {path} returned HTTP {response.status}")
        data = response.read()
        return json.loads(data) if data else None
    finally:
        client.close()


def _account(port, token, name, libraries):
    # Keep the setup admin private. The two player accounts have no admin rights.
    password = secrets.token_urlsafe(24)
    user = _api(port, "/api/user", {"userName": name, "name": name,
                                    "password": password, "isAdmin": False}, token)
    _api(port, f"/api/user/{user['id']}/library", {"libraryIds": list(map(int, libraries))}, token, "PUT")
    login = _api(port, "/auth/login", {"username": name, "password": password})
    alphabet = string.ascii_letters + string.digits
    key = "nds_" + "".join(secrets.choice(alphabet) for _ in range(22))
    _api(port, "/api/player", {"name": "ListenMesh", "apiKey": key}, login["token"])
    return key


def _catalog(port, process, private):
    admin = {"username": "conductor", "password": secrets.token_urlsafe(24)}
    deadline = monotonic() + 30
    while process.poll() is None and monotonic() < deadline:
        try:
            _api(port, "/auth/createAdmin", admin)
            break
        except ConnectionRefusedError:
            sleep(0.1)
    else:
        raise RuntimeError("Temporary Navidrome did not start")
    token = _api(port, "/auth/login", admin)["token"]
    shared, = _api(port, "/api/library", token=token)
    restricted = _api(port, "/api/library", {"name": "Private", "path": str(private),
                                             "defaultNewUsers": False}, token)
    keys = (_account(port, token, "first", [shared["id"], restricted["id"]]),
            _account(port, token, "second", [shared["id"]]))
    deadline = monotonic() + 30
    while monotonic() < deadline:
        songs = {s["title"]: s["id"] for s in _api(port, "/api/song", token=token)}
        if set(songs) == {"one", "two", "private"}:
            return Navidrome(f"http://127.0.0.1:{port}", keys, songs)
        sleep(0.25)
    raise RuntimeError("Navidrome did not index the three fixture songs")


@contextmanager
def navidrome(binary):
    """Run an isolated server. Both accounts can play one and two, only the first can play private."""
    with TemporaryDirectory(prefix="listenmesh-nav-") as temp:
        root = Path(temp)
        shared, private, data = root / "shared", root / "private", root / "data"
        for directory in (shared, private, data):
            directory.mkdir()
        _tone(shared / "one.wav", 48, 440)
        _tone(shared / "two.wav", 2, 660)
        _tone(private / "private.wav", 2, 880)
        # Select an explicit config so the host's server configuration is never used.
        config = root / "navidrome.toml"
        config.write_text("EnableInsightsCollector = false\nEnableExternalServices = false\n"
                          "[Scanner]\nScanOnStartup = true\n", encoding="utf-8")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        env = {"PATH": os.environ["PATH"], "HOME": temp, "TMPDIR": temp}
        proc = subprocess.Popen(
            [Path(binary).resolve(), "--configfile", config, "--address", "127.0.0.1", "--port", str(port),
             "--musicfolder", shared, "--datafolder", data, "--cachefolder", data / "cache"],
            env=env, cwd=temp, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            yield _catalog(port, proc, private)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
