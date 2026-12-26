#!/usr/bin/env python3
"""Resolve a temporary tagged Swift package and verify its binary over loopback HTTPS.

Needs Linux with unprivileged bubblewrap, OpenSSL 3, Git and a Swift toolchain.
Run with the local iOS SDK ZIP and its X.Y.Z version. No publishing or signing
credentials are used. Resolution stops before any iOS linking or execution.
"""

import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
from tempfile import TemporaryDirectory
import threading

from prepare_mobile_distribution import PROJECT, prepare
from prepare_release import digest


HOST = "127.0.0.1"


def run(cwd, *args, env=None, check=True):
    result = subprocess.run(args, cwd=cwd, env=env, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, timeout=90)
    if check and result.returncode:
        raise ValueError(f"{args[0]} failed\n{result.stdout[-1800:]}")
    return result


def certificate(work):
    # The temporary signing key, server key and trust anchor are local to this run.
    new = ["openssl", "req", "-new", "-newkey", "rsa:2048", "-noenc"]
    run(work, *new, "-x509", "-days", "1", "-subj", "/CN=ListenMesh Test CA",
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign",
        "-keyout", "root.key", "-out", "root.pem")
    run(work, *new, "-subj", "/CN=localhost", "-keyout", "server.key", "-out", "server.csr")
    (work / "leaf.conf").write_text(f"subjectAltName=IP:{HOST}\nbasicConstraints=CA:FALSE\n"
                                    "extendedKeyUsage=serverAuth\n")
    run(work, "openssl", "x509", "-req", "-days", "1", "-in", "server.csr", "-CA", "root.pem",
        "-CAkey", "root.key", "-CAcreateserial", "-extfile", "leaf.conf", "-out", "server.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(work / "server.pem", work / "server.key")
    return context


@contextmanager
def serve(work, archive, path):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != path:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/zip")
            self.send_header("Content-Length", str(archive.stat().st_size))
            self.end_headers()
            requests.append(self.connection.version())
            with archive.open("rb") as source:
                shutil.copyfileobj(source, self.wfile)

    with ThreadingHTTPServer((HOST, 0), Handler) as server:
        server.socket = certificate(work).wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"https://{HOST}:{server.server_port}{path}", requests
        finally:
            server.shutdown()
            thread.join()


def sandbox(work, trusted):
    # FoundationNetworking loads the distro CA file directly on some Linux
    # builds. Overlay it in a private read-only mount namespace for this child.
    command = ["bwrap", "--unshare-user", "--unshare-pid", "--die-with-parent"]
    for path in ["/usr", "/etc", "/bin", "/lib", "/lib64"]:
        if Path(path).exists():
            command.extend(["--ro-bind", path, path])
    swift_usr = Path(shutil.which("swift")).resolve().parents[1]
    if not swift_usr.is_relative_to("/usr"):
        command.extend(["--ro-bind", swift_usr, swift_usr])
    command.extend(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--bind", work, work])
    if trusted:
        for path in {Path(p).resolve() for p in ["/etc/ssl/certs/ca-certificates.crt",
                                                 "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"]}:
            if path.is_file():
                command.extend(["--ro-bind", work.parent / "root.pem", path])
        command.extend(["--ro-bind", work.parent / "root.pem", work.parent / "root.pem"])
    return [*command, "--chdir", work / "App", "--"]


def resolve(work, version, manifest, *, trusted):
    package = work / "ListenMesh"
    consumer = work / "App"
    package.mkdir(parents=True)
    consumer.mkdir()
    env = dict(PATH=os.environ["PATH"], HOME=str(work), TMPDIR=str(work),
               XDG_CACHE_HOME=str(work / "cache"), XDG_CONFIG_HOME=str(work / "config"),
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file",
               GIT_TERMINAL_PROMPT="0", NO_PROXY=HOST, LANG="C.UTF-8")

    def git(*args):
        return run(package, "git", *args, env=env).stdout.strip()

    (package / "Package.swift").write_text(manifest)
    git("init", "-q")
    git("add", "Package.swift")
    git("-c", "user.name=SDK", "-c", "user.email=preview@example.invalid", "commit", "-qm", version)
    git("tag", version)
    revision = git("rev-parse", "HEAD")
    (consumer / "Package.swift").write_text(f"""// swift-tools-version: 5.9
import PackageDescription
let package = Package(name: "App", platforms: [.iOS(.v14)],
    dependencies: [.package(url: "{package.as_uri()}", exact: "{version}")],
    targets: [.target(name: "App", dependencies: [.product(name: "ListenMesh", package: "ListenMesh")])])
""")
    sources = consumer / "Sources/App"
    sources.mkdir(parents=True)
    (sources / "App.swift").write_text("import ListenMesh\n")
    if trusted:
        ca = str(work.parent / "root.pem")
        env.update(SSL_CERT_FILE=ca, CURL_CA_BUNDLE=ca)
    result = run(consumer, *sandbox(work, trusted), "swift", "package", "--disable-netrc", "--disable-dependency-cache",
                 "--security-path", work / "security", "--config-path", work / "swift-config",
                 "--cache-path", work / "swift-cache", "resolve", env=env, check=False)
    if result.returncode == 0:
        pins = json.loads((consumer / "Package.resolved").read_text())["pins"]
        if (len(pins) != 1 or pins[0]["state"].get("version") != version
                or pins[0]["state"].get("revision") != revision):
            raise ValueError("Wrong Git package revision")
        frameworks = list((consumer / ".build/artifacts").rglob("ListenMesh.xcframework"))
        binaries = [f"{platform}/ListenMesh.framework/ListenMesh" for platform in ("ios-arm64", "ios-arm64-simulator")]
        if len(frameworks) != 1 or not all((frameworks[0] / path).is_file() for path in ["Info.plist", *binaries]):
            raise ValueError("No extracted XCFramework")
    return result


def check(work, sdk, version):
    preview = work / "preview"
    prepare(sdk, preview, version, preview="ios")
    archive = preview / "release" / f"listenmesh-sdk-ios-{version}.xcframework.zip"
    checksum = digest(archive)
    path = f"/releases/download/v{version}/{archive.name}"
    manifest = (preview / "swiftpm/Package.swift").read_text()
    if manifest.count(f'url: "{PROJECT}{path}", checksum: "{checksum}"') != 1:
        raise ValueError("Unexpected binary URL or SHA-256")
    with serve(work, archive, path) as (url, requests):
        local = manifest.replace(PROJECT + path, url)
        result = resolve(work / "good", version, local, trusted=True)
        if result.returncode or not requests:
            raise ValueError(f"SwiftPM failed to resolve the HTTPS binary\n{result.stdout[-1800:]}")
        print(f"Verified {version} {checksum} via {requests[-1]}", flush=True)
        before = len(requests)
        wrong = ("0" if checksum[0] != "0" else "1") + checksum[1:]
        result = resolve(work / "bad", version, local.replace(checksum, wrong), trusted=True)
        if (not result.returncode or len(requests) <= before or checksum not in result.stdout
                or wrong not in result.stdout or "checksum" not in result.stdout):
            raise ValueError(f"Expected SwiftPM to reject a checksum mismatch\n{result.stdout[-1800:]}")
        print(f"SwiftPM fetched the same archive and rejected the wrong checksum {wrong}", flush=True)
        before = len(requests)
        result = resolve(work / "untrusted", version, local, trusted=False)
        if not result.returncode or len(requests) != before or "certificate" not in result.stdout.lower():
            raise ValueError(f"Expected TLS rejection without the temporary CA\n{result.stdout[-1800:]}")
        print("SwiftPM rejected the untrusted server before sending an HTTP request", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sdk", type=Path)
    parser.add_argument("version")
    args = parser.parse_args()
    for program in ("swift", "git", "openssl", "bwrap"):
        if not shutil.which(program):
            parser.error(f"{program} is required")
    with TemporaryDirectory(prefix="swiftpm-https-") as directory:
        check(Path(directory).resolve(), args.sdk, args.version)
