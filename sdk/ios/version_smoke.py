#!/usr/bin/env python3
"""Pin two binary packages by Git tag in a clean consumer, then roll back."""

import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import re
import plistlib
import select
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading
from time import monotonic, sleep
import tomllib
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "sdk"))
sys.path.insert(0, str(ROOT / "tools"))
import smoke
from prepare_mobile_distribution import write_swiftpm

BASELINE = "0.1.3"
PIN = "55275ffd57de42edc6f1f6bb6be5acd934ebe47d572b3f0e9c16f4597eda9e08"
HOST = "127.0.0.1"


def call(*args, cwd=None):
    return subprocess.run(args, cwd=cwd, check=True, timeout=120)


def mirror(work, source, version):
    # Exercise Xcode's Git resolution and binary loading before publishing
    # anything. Mirror the exact verified payload in a private tagged repo.
    dist = work / version
    write_swiftpm(source, dist, version, expected=PIN if version == BASELINE else None)
    remote = (dist / "swiftpm/Package.swift").read_text()
    archive = next((dist / "release").glob("*.xcframework.zip"))
    checksum = subprocess.check_output(["swift", "package", "compute-checksum", archive], text=True).strip()
    if f'checksum: "{checksum}"' not in remote:
        raise ValueError("SwiftPM checksum does not match the generated manifest")
    repo = work / "ListenMesh"
    if not repo.exists():
        call("git", "init", "-q", repo)
    else:
        shutil.rmtree(repo / "ListenMesh.xcframework")
    with ZipFile(archive) as files:
        files.extractall(repo)
    with ZipFile(source) as files:
        (repo / "Package.swift").write_bytes(files.read("Package.swift"))
    call("git", "add", "ListenMesh.xcframework", "Package.swift", cwd=repo)
    call("git", "-c", "user.name=Preview", "-c", "user.email=preview@example.invalid",
         "-c", "commit.gpgsign=false", "commit", "-qm", version, cwd=repo)
    call("git", "-c", "tag.gpgSign=false", "tag", version, cwd=repo)
    print(f"Verified binary Git mirror at {version} ({checksum})", flush=True)
    return repo


def template(work):
    project = work / "consumer"
    shutil.copytree(smoke.IOS_SMOKE, project)
    shutil.copy2(ROOT / "sdk/ios/VersionConsumer.swift", project / "Consumer.swift")
    shutil.copy2(smoke.VECTORS, project)
    app = project / "SmokeApp.swift"
    source = app.read_text().split("@MainActor\nprivate func checkAdapters")[0]
    before, after = source.index("                guard let vectors"), source.index("            } catch {")
    app.write_text(source[:before] + "                result = try await verifyVersion()\n" + source[after:])
    return project / f"{smoke.IOS_SCHEME}.xcodeproj"


def build(work, repo, project, simulator, version):
    pbx = project / "project.pbxproj"
    text = (smoke.IOS_SMOKE / project.name / pbx.name).read_text()
    if text.count("relativePath = ListenMesh;") != 1:
        raise ValueError("Missing SDK dependency")
    pbx.write_text(text.replace("XCLocalSwiftPackageReference", "XCRemoteSwiftPackageReference")
                   .replace("relativePath = ListenMesh;", f'repositoryURL = "{repo.as_uri()}";\n'
                            f'\t\t\trequirement = {{kind = exactVersion; version = {version}; }};'))
    derived = work / "DerivedData"
    smoke.run("xcodebuild", "-project", project, "-scheme", smoke.IOS_SCHEME, "-configuration", "Debug",
              "-derivedDataPath", derived, "-destination", f"platform=iOS Simulator,id={simulator}",
              "-scmProvider", "system", "build", timeout=420)
    pins = json.loads((project / "project.xcworkspace/xcshareddata/swiftpm/Package.resolved").read_text())["pins"]
    if len(pins) != 1 or pins[0]["state"]["version"] != version:
        raise ValueError(f"Expected the Swift package pinned to {version}")
    app = derived / "Build/Products/Debug-iphonesimulator" / f"{smoke.IOS_SCHEME}.app"
    framework = app / "Frameworks/ListenMesh.framework"
    with (framework / "Info.plist").open("rb") as info:
        if plistlib.load(info)["CFBundleShortVersionString"] != version or not (framework / "ListenMesh").is_file():
            raise ValueError("Embedded framework has the wrong version")
    return app


class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        with socket.create_connection((HOST, self.server.destination), timeout=5) as target:
            pair = (self.request, target)
            self.server.active = self.request
            try:
                while True:
                    for source in select.select(pair, [], [], 1)[0]:
                        data = source.recv(65536)
                        if not data:
                            return
                        (target if source is self.request else self.request).sendall(data)
            except OSError:
                return


def certificates(work):
    # The ephemeral simulator alone trusts this temporary CA.
    config = work / "tls.cnf"
    config.write_text("""[req]
distinguished_name=dn
[dn]
[root]
basicConstraints=critical,CA:TRUE
keyUsage=critical,keyCertSign,cRLSign
[leaf]
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1
""")
    for name in ("root", "leaf"):
        call("openssl", "req", "-nodes", "-new", "-newkey", "rsa:2048", "-subj", f"/CN=Test-{name}",
             "-keyout", name + ".key", "-out", name + ".csr", "-config", config, cwd=work)
        signing = ["-signkey", "root.key"] if name == "root" else ["-CA", "root.pem", "-CAkey", "root.key"]
        call("openssl", "x509", "-req", "-in", name + ".csr", "-sha256", "-days", "1", "-set_serial",
             "1" if name == "root" else "2", "-extfile", config, "-extensions", name, *signing,
             "-out", name + ".pem", cwd=work)
    call("openssl", "x509", "-in", "root.pem", "-outform", "der", "-out", "root.der", cwd=work)


@contextmanager
def room_server(work, binary):
    (work / "token").write_bytes(bytes([7]) * 32)
    with (work / "room.log").open("w") as log, subprocess.Popen(
        [binary, "serve-web", f"{HOST}:0", "demo", "https://player.example", "leaf.pem", "leaf.key",
         "--state-dir", "state", "--join-token-file", "token", "--ws-only"],
        cwd=work, stdout=log, stderr=subprocess.STDOUT,
    ) as server:
        try:
            deadline = monotonic() + 20
            while not (match := re.search(r"listening=127\.0\.0\.1:(\d+) ", (work / "room.log").read_text())):
                if server.poll() is not None or monotonic() >= deadline:
                    raise ValueError("Room service failed to start")
                sleep(0.1)
            with socketserver.ThreadingTCPServer((HOST, 0), Relay) as gateway:
                gateway.daemon_threads = True
                gateway.destination = int(match[1])
                gateway.active = None
                thread = threading.Thread(target=gateway.serve_forever, daemon=True)
                thread.start()
                try:
                    yield gateway
                finally:
                    gateway.shutdown()
                    thread.join()
        finally:
            if server.poll() is None:
                server.send_signal(signal.SIGINT)
                try:
                    server.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise


def exercise(sim, app, gateway, step, version):
    with (app / "Info.plist").open("rb") as info:
        bundle = plistlib.load(info)["CFBundleIdentifier"]
    smoke.simctl("install", sim, app)
    result = smoke.simctl("get_app_container", sim, bundle, "data", stdout=subprocess.PIPE, text=True)
    docs = Path(result.stdout.strip()) / "Documents"
    report = docs / smoke.IOS_REPORT
    report.unlink(missing_ok=True)
    smoke.simctl("launch", sim, bundle, "--fixture", str(step), f"wss://{HOST}:{gateway.server_address[1]}")
    dropped = False
    deadline = monotonic() + 100
    while not report.is_file():
        if not dropped and (docs / f"cut-{step}").exists():
            gateway.active.shutdown(socket.SHUT_RDWR)
            dropped = True
        if monotonic() >= deadline:
            raise TimeoutError(f"Missing verification for {version}, link dropped={dropped}")
        sleep(0.05)
    result = report.read_text()
    if not dropped or not re.fullmatch(rf"version step {step} \d+ \d+ \d+ \d+", result):
        raise ValueError(f"iOS {version}: {result}")
    print(f"iOS {version}: {result}", flush=True)
    smoke.simctl("terminate", sim, bundle)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--room-server", type=Path, required=True)
    args = parser.parse_args()
    with (ROOT / "crates/lmp-core/Cargo.toml").open("rb") as manifest:
        current = tomllib.load(manifest)["package"]["version"]
    with TemporaryDirectory(prefix="listenmesh-versions-") as directory:
        work = Path(directory).resolve()
        mirror(work, args.baseline, BASELINE)
        repo = mirror(work, args.candidate, current)
        app = template(work)
        certificates(work)
        runtimes = json.loads(smoke.simctl("list", "runtimes", "available", "--json",
                                           stdout=subprocess.PIPE, text=True).stdout)["runtimes"]
        sdk = subprocess.check_output(["xcrun", "--sdk", "iphonesimulator", "--show-sdk-version"], text=True)
        runtime, device = smoke.simulator_targets(runtimes, sdk.strip(), include_oldest=False)[0]
        sim = smoke.create_simulator(work.name, runtime, device)
        try:
            smoke.simctl("bootstatus", sim, "-b")
            smoke.simctl("keychain", sim, "add-root-cert", work / "root.der")
            with room_server(work, args.room_server.resolve()) as gateway:
                for step, version in enumerate((BASELINE, current, BASELINE)):
                    exercise(sim, build(work, repo, app, sim, version), gateway, step, version)
        finally:
            smoke.simctl("shutdown", sim, check=False, timeout=60)
            smoke.simctl("delete", sim, timeout=60)


if __name__ == "__main__":
    main()
