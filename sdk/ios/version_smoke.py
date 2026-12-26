#!/usr/bin/env python3
"""Pin two binary packages by Git tag in a clean consumer, then roll back."""

import argparse
from contextlib import ExitStack, contextmanager, suppress
import json
import os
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
from route_fixture import route_fixture
from prepare_mobile_distribution import PROJECT, write_swiftpm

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
    url = f"{PROJECT}/releases/download/v{version}/{archive.name}"
    target = f'url: "{url}", checksum: "{checksum}"'
    if remote.count(target) != 1:
        raise ValueError("SwiftPM URL or checksum does not match the generated manifest")
    # Derive the Xcode mirror from the distribution manifest. The Linux
    # resolver independently exercises HTTPS, bad checksums and TLS failure.
    local = remote.replace(target, 'path: "ListenMesh.xcframework"')
    repo = work / "ListenMesh"
    if not repo.exists():
        call("git", "init", "-q", repo)
    else:
        shutil.rmtree(repo / "ListenMesh.xcframework")
    with ZipFile(archive) as files:
        files.extractall(repo)
    (repo / "Package.swift").write_text(local)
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


def build(work, repo, project, simulator, version, *, step):
    pbx = project / "project.pbxproj"
    text = (smoke.IOS_SMOKE / project.name / pbx.name).read_text()
    if text.count("relativePath = ListenMesh;") != 1:
        raise ValueError("Missing SDK dependency")
    pbx.write_text(text.replace("XCLocalSwiftPackageReference", "XCRemoteSwiftPackageReference")
                   .replace("relativePath = ListenMesh;", f'repositoryURL = "{repo.as_uri()}";\n'
                            f'\t\t\trequirement = {{kind = exactVersion; version = {version}; }};'))
    derived = work / "DerivedData"
    flags = []
    if step == 1:
        flags.append("SWIFT_ACTIVE_COMPILATION_CONDITIONS=$(inherited) LISTENMESH_ROUTE_ISSUES")
    smoke.run("xcodebuild", "-project", project, "-scheme", smoke.IOS_SCHEME, "-configuration", "Debug",
              "-derivedDataPath", derived, "-destination", f"platform=iOS Simulator,id={simulator}",
              "-scmProvider", "system", *flags, "build", timeout=420)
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
        destination = next(self.server.overrides, self.server.destination)
        with socket.create_connection((HOST, destination), timeout=5) as target:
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
        cwd=work, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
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
                gateway.overrides = iter(())
                gateway.tls = work / "leaf.pem", work / "leaf.key"
                gateway.active = None
                thread = threading.Thread(target=gateway.serve_forever, daemon=True)
                thread.start()
                try:
                    yield gateway
                finally:
                    gateway.shutdown()
                    thread.join()
        finally:
            stop_server(server)


def stop_server(server):
    if server.poll() is not None:
        return
    try:
        with suppress(ProcessLookupError):
            os.killpg(server.pid, signal.SIGINT)
        server.wait(timeout=20)
    finally:
        # Popen's context manager waits for the child, including on timeout.
        if server.poll() is None:
            with suppress(ProcessLookupError):
                os.killpg(server.pid, signal.SIGKILL)


def validate(report, version, step, previous):
    match = re.fullmatch(rf"version {re.escape(version)} step {step} ([0-9]+) ([0-9]+) ([0-9]+) ([0-9]+)", report)
    if not match:
        raise ValueError(f"iOS SDK {version}, step {step} failed: {report}")
    start, cut, resumed, paused = map(int, match.groups())
    # Match the consumer's live checks and independently link the three installs.
    if start != previous or not start + 400 < cut < resumed <= paused:
        raise ValueError(f"Unexpected playback progress after {previous} ms: {report}")
    return paused


def exercise(sim, app, gateway, step, version, previous):
    with (app / "Info.plist").open("rb") as info:
        bundle = plistlib.load(info)["CFBundleIdentifier"]
    smoke.simctl("install", sim, app)
    result = smoke.simctl("get_app_container", sim, bundle, "data", stdout=subprocess.PIPE, text=True)
    docs = Path(result.stdout.strip()) / "Documents"
    report = docs / smoke.IOS_REPORT
    report.unlink(missing_ok=True)
    cut = docs / f"cut-{step}"
    cut.unlink(missing_ok=True)
    with ExitStack() as fixtures:
        server = f"wss://{HOST}:{gateway.server_address[1]}"
        extra = []
        if step == 1:
            wrong = fixtures.enter_context(route_fixture(*gateway.tls, 4014))
            unavailable = fixtures.enter_context(route_fixture(*gateway.tls, 4015))
            extra.append(f"wss://{HOST}:{unavailable}")
        smoke.simctl("launch", sim, bundle, "--fixture", str(step), server, *extra)
        dropped = False
        deadline = monotonic() + 100
        while not report.is_file():
            if not dropped and cut.exists():
                if step == 1:
                    # Only the first automatic reconnect goes to the wrong node.
                    gateway.overrides = iter((wrong,))
                gateway.active.shutdown(socket.SHUT_RDWR)
                dropped = True
            if monotonic() >= deadline:
                raise TimeoutError(f"Missing verification for {version}, link dropped={dropped}")
            sleep(0.05)
    result = report.read_text()
    if not dropped:
        raise ValueError(f"iOS {version} step {step} finished without a link cut: {result}")
    if step == 1:
        prefix = "routes 4014 4015 "
        if not result.startswith(prefix):
            raise ValueError(f"Missing iOS route recovery: {result}")
        result = result.removeprefix(prefix)
        print("iOS candidate recovered from WSS 4014 and 4015", flush=True)
    paused = validate(result, version, step, previous)
    print(f"iOS {result}", flush=True)
    smoke.simctl("terminate", sim, bundle)
    return paused


def replacements(work, repo, app, sim, gateway, current):
    previous = 0
    for step, version in enumerate((BASELINE, current, BASELINE)):
        package = build(work, repo, app, sim, version, step=step)
        previous = exercise(sim, package, gateway, step, version, previous)


@contextmanager
def simulator_session(name, runtime, device):
    sim = smoke.create_simulator(name, runtime, device)
    try:
        yield sim
    finally:
        try:
            smoke.simctl("shutdown", sim, check=False, timeout=60)
        finally:
            smoke.simctl("delete", sim, timeout=60)


def terminate(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--room-server", type=Path, required=True)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, terminate)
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
        with simulator_session(work.name, runtime, device) as sim:
            smoke.simctl("bootstatus", sim, "-b")
            smoke.simctl("keychain", sim, "add-root-cert", work / "root.der")
            with room_server(work, args.room_server.resolve()) as gateway:
                replacements(work, repo, app, sim, gateway, current)


if __name__ == "__main__":
    main()
