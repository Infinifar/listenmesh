// Run against a built lmp-cli with Chromium and playwright-core. Pass --audio
// for a shared PipeWire capture of two WebSocket clients.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes, X509Certificate } from "node:crypto";
import { once } from "node:events";
import { closeSync, openSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { connect, createServer as createTcpServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const audio = process.argv.includes("--audio");
const root = fileURLToPath(new URL("../", import.meta.url));
const binary = process.env.LMP_BIN ?? join(root, "target/debug/lmp");
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE ?? "playwright-core");
const scratch = await mkdtemp(join(tmpdir(), "listenmesh-browser-"));
const room = "β/room";
const cert = join(scratch, "cert.pem");
const key = join(scratch, "key.pem");
const token = randomBytes(32);
const tokenPath = join(scratch, "token");
const modules = [];
const browsers = [];
const children = new Set();
const listeners = [];
const fixture = join(scratch, "marker.wav");
const helper = join(root, "tools/m1_audio.py");

async function stop(process) {
    if (process.exitCode === null && process.signalCode === null) {
        const exited = once(process, "exit");
        process.kill("SIGTERM");
        return (await exited)[0];
    }
    return process.exitCode;
}

async function serve(origin, label, wsOnly = false, addr = "127.0.0.1:0") {
    const args = ["serve-web", addr, room, origin, cert, key, "--state-dir", join(scratch, label), "--join-token-file", tokenPath];
    if (wsOnly) args.push("--ws-only");
    const process = spawn(binary, args, { stdio: ["ignore", "pipe", "inherit"] });
    children.add(process);
    process.once("exit", () => children.delete(process));
    const [result] = await Promise.race([
        once(process.stdout, "data"),
        once(process, "exit").then(() => { throw new Error("browser room server exited before binding"); }),
    ]);
    const address = /listening=(\S+)/.exec(result.toString())[1];
    return { process, address, url: `https://${address}` };
}

async function launch(pin, { sink } = {}) {
    const args = [`--ignore-certificate-errors-spki-list=${pin}`];
    if (sink) args.push("--autoplay-policy=no-user-gesture-required");
    const browser = await chromium.launch({
        executablePath: process.env.CHROME_BIN ?? "/usr/bin/google-chrome-stable",
        args,
        ignoreDefaultArgs: sink ? ["--mute-audio"] : [],
        env: sink ? { ...process.env, PULSE_SINK: sink } : process.env,
    });
    browsers.push(browser);
    return browser;
}

async function tcpOnly(address) {
    const active = new Map();
    const proxy = createTcpServer(socket => {
        const target = connect(Number(address.split(":")[1]), "127.0.0.1");
        active.set(socket, target);
        socket.on("error", () => target.destroy());
        target.on("error", () => socket.destroy());
        socket.on("close", () => {
            active.delete(socket);
            target.destroy();
        });
        target.on("close", () => socket.destroy());
        socket.pipe(target).pipe(socket);
    });
    listeners.push(proxy);
    proxy.listen(0, "127.0.0.1");
    await once(proxy, "listening");
    return {
        url: `https://127.0.0.1:${proxy.address().port}`,
        drop: () => active.forEach((_, socket) => socket.destroy()),
        block() {
            const blocked = [...active];
            for (const [socket, target] of blocked) {
                socket.unpipe(target);
                target.unpipe(socket);
            }
            return () => blocked.forEach(([socket]) => socket.destroy());
        },
    };
}

async function preparePeer(browser, origin, url, hash) {
    const page = await browser.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error));
    await page.goto(origin);
    await page.evaluate(async ({ url, room, token, hash }) => {
        const { RoomClient } = await import("/client.mjs");
        window.client = new RoomClient(url, room, {
            joinToken: Uint8Array.from(token),
            serverCertificateHashes: [{ algorithm: "sha-256", value: Uint8Array.from(hash) }],
        });
        window.disconnects = [];
        window.restarts = [];
        window.client.addEventListener("disconnect", event => window.disconnects.push(event.detail.code));
        window.client.addEventListener("restart", event => window.restarts.push(event.detail));
    }, { url, room, token: [...token], hash });
    return { page, errors };
}

async function joinPeer(page, expected) {
    const actual = await page.evaluate(async () => {
        await client.join();
        return client.transport;
    });
    assert.equal(actual, expected);
    await page.waitForFunction(() => client.clock.estimate?.count >= 3);
}

async function rejectForeignOrigin(browser, origin, serverUrl, hash) {
    const foreign = await tcpOnly(new URL(origin).host);
    const page = await browser.newPage();
    try {
        await page.goto(foreign.url.replace(/^https:/, "http:"));
        const accepted = await page.evaluate(async ({ serverUrl, room, hash }) => {
            const { roomPath } = await import("/protocol.mjs");
            const url = serverUrl + roomPath(room);
            const webTransport = new WebTransport(url, {
                requireUnreliable: true,
                serverCertificateHashes: [{ algorithm: "sha-256", value: Uint8Array.from(hash) }],
            });
            webTransport.closed.catch(() => {});
            const socket = new WebSocket(url.replace(/^https:/, "wss:"), "lmp.v0");
            try {
                return await Promise.all([
                    webTransport.ready.then(() => true, () => false),
                    new Promise(resolve => {
                        socket.addEventListener("open", () => resolve(true), { once: true });
                        socket.addEventListener("error", () => resolve(false), { once: true });
                    }),
                ]);
            } finally {
                socket.close();
                webTransport.close();
            }
        }, { serverUrl, room, hash });
        assert.deepEqual(accepted, [false, false]);
    } finally {
        await page.close();
    }
}

async function negotiation(origin, pin, hash) {
    const dual = await serve(origin, "dual");
    const relay = await tcpOnly(dual.address);
    const transportBrowser = await launch(pin);
    const socketBrowser = await launch(pin);
    const hostPeer = await preparePeer(transportBrowser, origin, dual.url, hash);
    const guestPeer = await preparePeer(socketBrowser, origin, relay.url, hash);
    const host = hostPeer.page;
    const guest = guestPeer.page;
    await joinPeer(host, "WebTransport");
    await joinPeer(guest, "WebSocket");
    await rejectForeignOrigin(transportBrowser, origin, dual.url, hash);
    const memberIds = await Promise.all([host, guest].map(page => page.evaluate(() => client.id)));
    await host.evaluate(() => client.suggest({ provider: "local", id: "mixed transports" }));
    await guest.waitForFunction(() => client.snapshot.queue[0]?.id === "mixed transports");
    await host.evaluate(() => client.intent(0));
    await guest.waitForFunction(() => client.snapshot.timeline.rate === 1_000_000);
    const epoch = await guest.evaluate(() => `${client.version.epoch}`);
    console.log("Mixed room reached one timeline over WebTransport datagrams and WebSocket probes.");

    const guestRev = await guest.evaluate(() => `${client.version.rev}`);
    relay.drop();
    await guest.waitForFunction(rev => disconnects.length === 1 && client.transport === "WebSocket" &&
        client.version.rev > BigInt(rev) && client.clock.estimate?.count >= 3, guestRev, { timeout: 10_000 });
    const clearBlocked = relay.block();
    try {
        await guest.waitForFunction(() => disconnects.length === 2 && client.transport === "WebSocket" &&
            client.clock.estimate?.count >= 3, null, { timeout: 10_000 });
    } finally {
        clearBlocked();
    }
    assert.equal(await guest.evaluate(() => client.id), memberIds[1]);
    console.log("WebSocket guest recovered after a dropped link and a silent link.");

    assert.equal(await stop(dual.process), 0);
    for (const [page, count] of [[host, 1], [guest, 3]]) {
        await page.waitForFunction(count => disconnects.length === count, count);
        assert.deepEqual(await page.evaluate(() => ({ code: disconnects.at(-1), hints: restarts })),
            { code: 1012, hints: [1_000] });
    }
    assert.deepEqual([...hostPeer.errors, ...guestPeer.errors], []);
    await serve(origin, "dual", true, dual.address);
    for (const [index, page] of [host, guest].entries()) {
        await page.waitForFunction(epoch => client.transport === "WebSocket" &&
            client.version.epoch > BigInt(epoch) && client.clock.estimate?.count >= 3, epoch);
        const resumed = await page.evaluate(() => ({
            id: client.id, track: client.snapshot.queue[0]?.id, host: client.snapshot.host,
        }));
        assert.deepEqual(resumed, { id: memberIds[index], track: "mixed transports", host: memberIds[0] });
    }
    console.log("Both browser bindings delivered close 1012 and resumed the same memberships over WebSocket.");
    await host.waitForFunction(() => client.snapshot.members.length === 2);
    const beforeLeave = await host.evaluate(() => ({ epoch: `${client.version.epoch}`, rev: `${client.version.rev}` }));
    await guest.evaluate(() => client.close());
    await host.waitForFunction(({ epoch, rev }) => client.version.epoch === BigInt(epoch) &&
        client.version.rev === BigInt(rev) + 1n && client.snapshot.members.length === 1, beforeLeave);
    assert.deepEqual(await host.evaluate(() => ({
        id: client.snapshot.members[0].id, host: client.snapshot.host, track: client.snapshot.queue[0]?.id,
    })), { id: memberIds[0], host: memberIds[0], track: "mixed transports" });
    console.log("The browser host received the complete snapshot after the guest left.");
    await Promise.all([transportBrowser.close(), socketBrowser.close()]);
}

function pulse(...args) {
    return execFileSync("pactl", args, { encoding: "utf8" }).trim();
}

async function wavFromCapture(raw, destination) {
    const pcm = await readFile(raw);
    const header = Buffer.alloc(44);
    header.write("RIFF", 0); header.writeUInt32LE(36 + pcm.length, 4);
    header.write("WAVEfmt ", 8); header.writeUInt32LE(16, 16);
    header.writeUInt16LE(1, 20); header.writeUInt16LE(2, 22);
    header.writeUInt32LE(48_000, 24); header.writeUInt32LE(192_000, 28);
    header.writeUInt16LE(4, 32); header.writeUInt16LE(16, 34);
    header.write("data", 36); header.writeUInt32LE(pcm.length, 40);
    await writeFile(destination, Buffer.concat([header, pcm]));
}

async function demoPage(browser, origin, serverUrl) {
    const page = await browser.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error));
    await page.goto(origin);
    await page.getByLabel("Room server").fill(serverUrl);
    await page.getByLabel("Room", { exact: true }).fill(room);
    await page.getByLabel("Join token file (optional)").setInputFiles(tokenPath);
    return { page, errors };
}

async function joinDemo(page) {
    await page.getByRole("button", { name: "Join room" }).click();
    await page.getByRole("status").filter({ hasText: "WebSocket" }).waitFor();
    await page.getByLabel("Local audio file").setInputFiles(fixture);
}

async function playback(origin, pin) {
    const server = await serve(origin, "audio", true);
    const sink = `listenmesh_browser_${process.pid}`;
    modules.push(pulse("load-module", "module-null-sink", `sink_name=${sink}`, "rate=48000", "channels=2",
        "channel_map=front-left,front-right"));
    for (const [i, channel] of ["front-left", "front-right"].entries()) {
        modules.push(pulse("load-module", "module-remap-sink", `sink_name=${sink}_${i}`, `master=${sink}`,
            "rate=48000", "channels=1", "channel_map=mono", `master_channel_map=${channel}`, "remix=no"));
    }
    const raw = join(scratch, "capture.pcm");
    const descriptor = openSync(raw, "w");
    const recorder = spawn("parec", ["--raw", "--rate=48000", "--format=s16le", "--channels=2",
        `--device=${sink}.monitor`, "--latency-msec=20"], { stdio: ["ignore", descriptor, "inherit"] });
    children.add(recorder);
    closeSync(descriptor);
    const hostPeer = await demoPage(await launch(pin, { sink: `${sink}_0` }), origin, server.url);
    const guestPeer = await demoPage(await launch(pin, { sink: `${sink}_1` }), origin, server.url);
    const host = hostPeer.page;
    const guest = guestPeer.page;
    await joinDemo(host);
    await host.getByRole("button", { name: "Add to queue" }).click();
    const play = host.getByRole("button", { name: "Play", exact: true });
    await play.click();
    const lateJoin = delay(1500).then(async () => {
        await joinDemo(guest);
        await guest.getByText("marker.wav", { exact: true }).waitFor();
    });
    // Attach the rejection handler immediately while the audio runs.
    await Promise.all([lateJoin, delay(12_000)]);
    await host.getByRole("button", { name: "Pause", exact: true }).click();
    await delay(1800);
    await play.click();
    await delay(3800);
    await host.getByLabel("Position (s)").fill("24");
    await host.getByRole("button", { name: "Seek", exact: true }).click();
    await delay(7200);
    await stop(recorder);
    children.delete(recorder);
    const recording = join(scratch, "capture.wav");
    await wavFromCapture(raw, recording);
    const first = Number(execFileSync("python3", ["-B", "-c", `
from pathlib import Path
import sys
sys.path.insert(0, sys.argv[1])
from m1_audio import detect_markers, read_stereo
samples, rate = read_stereo(Path(sys.argv[2]))
print(min(detect_markers(samples[1::2], rate, 1800)))
`, join(root, "tools"), recording], { encoding: "utf8" }));
    assert.ok(first >= 1 && first <= 5, `late guest must start by marker 5, observed ${first}`);
    assert.deepEqual([...hostPeer.errors, ...guestPeer.errors], []);
    console.log(execFileSync("python3", [helper, "compare", recording,
        "--expect", `${first}:11`, "--expect", "12:15", "--expect", "24:29"], { encoding: "utf8" }).trim());
}

const pages = createServer(async (request, response) => {
    try {
        const html = request.url === "/";
        const path = html ? join(root, "web/index.html") :
            /^\/(?:app|protocol|transport|clock|client|audio)\.mjs$/.test(request.url) ? join(root, "web", request.url) : null;
        if (!path) return response.writeHead(404).end();
        response.setHeader("Content-Type", html ? "text/html; charset=utf-8" : "text/javascript");
        response.end(await readFile(path));
    } catch (error) {
        response.writeHead(500).end(error.message);
    }
});

try {
    await writeFile(tokenPath, token, { mode: 0o600 });
    execFileSync("openssl", ["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
        "-nodes", "-days", "7", "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        "-out", cert, "-keyout", key]);
    const certificate = new X509Certificate(await readFile(cert));
    const hash = [...createHash("sha256").update(certificate.raw).digest()];
    const pin = createHash("sha256").update(certificate.publicKey.export({ type: "spki", format: "der" })).digest("base64");
    pages.listen(0, "127.0.0.1");
    await once(pages, "listening");
    const origin = `http://127.0.0.1:${pages.address().port}`;
    await negotiation(origin, pin, hash);
    if (audio) {
        execFileSync("python3", [helper, "make-fixture", fixture, "--seconds", "40"]);
        await playback(origin, pin);
    }
} finally {
    await Promise.allSettled(browsers.map(browser => browser.close()));
    await Promise.allSettled([...children].map(stop));
    for (const module of modules.reverse()) pulse("unload-module", module);
    for (const listener of listeners) listener.close();
    pages.close();
    await rm(scratch, { recursive: true, force: true });
}
