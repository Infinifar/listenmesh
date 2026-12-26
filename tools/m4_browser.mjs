// Run against a built lmp-cli with Chromium and playwright-core. Pass --audio
// or --audio-fallback to check a shared PipeWire capture.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes, X509Certificate } from "node:crypto";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { closeSync, openSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { connect, createServer as createTcpServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { text } from "node:stream/consumers";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const audioFallback = process.argv.includes("--audio-fallback");
const audio = process.argv.includes("--audio") || audioFallback;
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
    const { process, line } = await startServer(args);
    const address = /listening=(\S+)/.exec(line)[1];
    return { process, address, url: "https://" + address };
}

async function startServer(args) {
    const process = spawn(binary, args, { stdio: ["ignore", "pipe", "inherit"] });
    children.add(process);
    process.once("exit", () => children.delete(process));
    const [result] = await Promise.race([
        once(process.stdout, "data"),
        once(process, "exit").then(() => { throw new Error("browser room server exited before binding"); }),
    ]);
    return { process, line: result.toString() };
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

async function createRelay(address, withUdp = false) {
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
    let url, cutUdp;
    for (let attempt = 0; ; attempt++) {
        proxy.listen(0, "127.0.0.1");
        await once(proxy, "listening");
        url = `https://127.0.0.1:${proxy.address().port}`;
        if (!withUdp) break;
        try {
            cutUdp = await relayUdp(address, url);
            break;
        } catch (error) {
            // The kernel only checked TCP availability when it chose this port.
            await new Promise(resolve => proxy.close(resolve));
            if (error.code !== "EADDRINUSE" || attempt >= 15) throw error;
        }
    }
    listeners.push(proxy);
    return {
        url, cutUdp,
        drop: () => active.forEach((_, socket) => socket.destroy()),
        shutdown() {
            proxy.close();
            listeners.splice(listeners.indexOf(proxy), 1);
            this.drop();
        },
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

async function relayUdp(address, url) {
    const targetPort = Number(new URL(`https://${address}`).port);
    const socket = createSocket("udp4");
    let clientPort;
    let forwarding = true;
    socket.on("message", (bytes, remote) => {
        if (!forwarding || remote.address !== "127.0.0.1") return;
        if (remote.port === targetPort) {
            if (clientPort !== undefined) socket.send(bytes, clientPort, "127.0.0.1");
        } else {
            clientPort ??= remote.port;
            if (remote.port === clientPort) socket.send(bytes, targetPort, "127.0.0.1");
        }
    });
    socket.bind(Number(new URL(url).port), "127.0.0.1");
    try {
        await once(socket, "listening");
    } catch (error) {
        socket.close();
        throw error;
    }
    listeners.push(socket);
    return () => { forwarding = false; };
}

async function preparePeer(browser, origin, url, hash, allowedOrigins) {
    const page = await browser.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error));
    await page.goto(origin);
    await page.evaluate(async ({ url, room, token, hash, allowedOrigins }) => {
        const { RoomClient } = await import("/client.mjs");
        window.disconnects = [];
        const options = allowedOrigins ? {
            discovery: {
                serviceId: "test", ownerId: "node", allowedOrigins,
                resolve: async ({ serviceId, ownerId }) => ({
                    serviceId, ownerId, origins: disconnects.length ? allowedOrigins : [allowedOrigins[0]],
                }),
            },
        } : { serverCertificateHashes: [{ algorithm: "sha-256", value: Uint8Array.from(hash) }] };
        window.client = new RoomClient(url, room, { joinToken: Uint8Array.from(token), ...options });
        window.restarts = [];
        window.client.addEventListener("disconnect", event => window.disconnects.push(event.detail.code));
        window.client.addEventListener("restart", event => window.restarts.push(event.detail));
    }, { url, room, token: [...token], hash, allowedOrigins });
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
    const foreign = await createRelay(new URL(origin).host);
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
    const relay = await createRelay(dual.address);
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

function playbackSample(page) {
    return page.evaluate(() => {
        const now = performance.now();
        const { timeline, host, queue } = client.snapshot;
        const roomTime = client.clock.roomAt(now);
        return {
            now,
            position: Number(timeline.position) + Math.max(0, Number(roomTime - timeline.base)) * timeline.rate / 1e12,
            state: { id: client.id, host, track: queue[0]?.id, epoch: client.version.epoch, timeline },
        };
    });
}

async function liveFallback(origin, pin, hash) {
    const server = await serve(origin, "live-fallback");
    const hostRelay = await createRelay(server.address);
    const guestRelay = await createRelay(server.address, true);
    const { cutUdp } = guestRelay;
    const browser = await launch(pin);
    const hostPeer = await preparePeer(browser, origin, hostRelay.url, hash);
    const guestPeer = await preparePeer(browser, origin, guestRelay.url, hash);
    const host = hostPeer.page;
    const guest = guestPeer.page;
    await joinPeer(host, "WebSocket");
    await joinPeer(guest, "WebTransport");
    await host.evaluate(() => client.suggest({ provider: "local", id: "live fallback" }));
    await guest.waitForFunction(() => client.snapshot.queue[0]?.id === "live fallback");
    await host.evaluate(() => client.intent(0));
    await guest.waitForFunction(() => client.snapshot.timeline.rate === 1_000_000 &&
        client.clock.roomAt(performance.now()) > client.snapshot.timeline.base);
    await host.evaluate(() => {
        window.rosters = [];
        client.addEventListener("update", () => rosters.push(client.snapshot.members.map(member => member.id).sort()));
    });
    const before = await playbackSample(guest);
    cutUdp();
    await guest.waitForFunction(() => disconnects.length === 1 && client.transport === "WebSocket" &&
        client.clock.estimate?.count >= 3, null, { timeout: 10_000 });
    const after = await playbackSample(guest);
    assert.deepEqual(after.state, before.state);
    const elapsed = after.now - before.now;
    const positionError = Math.abs(after.position - before.position - elapsed);
    assert.ok(positionError < 50, `playback position diverged by ${positionError.toFixed(1)} ms`);
    const observed = await host.evaluate(() => ({
        rosters, disconnects, transport: client.transport, epoch: client.version.epoch,
    }));
    assert.ok(observed.rosters.length);
    for (const roster of observed.rosters) assert.deepEqual(roster, [before.state.host, before.state.id].sort());
    assert.deepEqual(observed.disconnects, []);
    assert.equal(observed.transport, "WebSocket");
    assert.equal(observed.epoch, before.state.epoch);
    assert.deepEqual([...hostPeer.errors, ...guestPeer.errors], []);
    console.log(`Live UDP loss recovered over WebSocket in ${elapsed.toFixed(0)} ms with the same membership and timeline. Position error ${positionError.toFixed(1)} ms.`);
    await browser.close();
    assert.equal(await stop(server.process), 0);
}

async function trustedWssFallback(origin, pin) {
    const catalog = join(scratch, "wss-catalog");
    const topology = join(scratch, "nodes.txt");
    // WSS uses only the owner ID from the ring. Bind every actual socket on port zero.
    await writeFile(topology, "node 127.0.0.1:7443\n");
    execFileSync(binary, ["rebalance", catalog, topology]);
    const { process, line } = await startServer([
        "serve-node", "127.0.0.1:0", catalog, "node", "localhost", join(scratch, "node.der"),
        "--join-token-file", tokenPath, "--wss-origin", origin, "--wss-cert", cert, "--wss-key", key,
        "--wss-bind", "127.0.0.1:0", "--wss-bind", "127.0.0.1:0",
    ]);
    const addresses = / wss=(\S+)/.exec(line)[1].split(",");
    assert.equal(new Set(addresses).size, 2);
    for (const address of addresses) assert.match(address, /^127\.0\.0\.1:\d+$/);
    const browser = await launch(pin);
    const [hostLink, guestLink] = await Promise.all(addresses.map(value => createRelay(value)));
    const [hostOrigin, guestOrigin] = [hostLink, guestLink].map(link => link.url.replace(/^https:/, "wss:"));
    const [first, second] = addresses.map(address => "wss://" + address);
    const hostPeer = await preparePeer(browser, origin, hostLink.url, null, [hostOrigin, second]);
    const guestPeer = await preparePeer(browser, origin, guestLink.url, null, [guestOrigin, first]);
    const { page: host } = hostPeer;
    const { page: guest } = guestPeer;
    await joinPeer(host, "WebSocket");
    await joinPeer(guest, "WebSocket");
    assert.equal(await host.evaluate(() => client.activeOrigin), hostOrigin);
    assert.equal(await guest.evaluate(() => client.activeOrigin), guestOrigin);
    await guest.evaluate(() => client.suggest({ provider: "local", id: "two WSS listeners" }));
    await host.waitForFunction(() => client.snapshot.queue[0]?.id === "two WSS listeners");
    await host.evaluate(() => client.intent(0));
    await guest.waitForFunction(() => client.snapshot.timeline.rate === 1_000_000);
    async function switchListener(page, link, survivor) {
        const before = await playbackSample(page);
        link.shutdown();
        await page.waitForFunction(target => disconnects.length === 1 && client.activeOrigin === target &&
            client.clock.estimate?.count >= 3, survivor, { timeout: 10_000 });
        assert.deepEqual((await playbackSample(page)).state, before.state);
    }
    // A disconnected guest can receive 4011 and rejoin with the admission token.
    await switchListener(guest, guestLink, first);
    assert.deepEqual(await host.evaluate(() => disconnects), []);
    // The host retains membership during its silence interval. Clearing the
    // token proves that it returns with only the in-memory resume secret.
    await host.evaluate(() => { client.joinToken = null; });
    await switchListener(host, hostLink, second);
    const ids = await Promise.all([host, guest].map(page => page.evaluate(() => client.id)));
    for (const page of [host, guest]) {
        const roster = await page.evaluate(() => client.snapshot.members.map(member => member.id).sort());
        assert.deepEqual(roster, [...ids].sort());
    }
    await host.evaluate(() => client.intent(1));
    await guest.waitForFunction(() => client.snapshot.timeline.rate === 0);
    assert.deepEqual([...hostPeer.errors, ...guestPeer.errors], []);
    await browser.close();
    assert.equal(await stop(process), 0);
    console.log("Both WSS clients switched listeners with the same IDs and timeline, then applied pause.");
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

async function demoPage(browser, origin, serverUrl, hash) {
    const page = await browser.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error));
    if (hash) {
        await page.addInitScript(({ serverUrl, hash }) => {
            const NativeWebTransport = window.WebTransport;
            window.WebTransport = class extends NativeWebTransport {
                constructor(url, options) {
                    if (new URL(url).origin === serverUrl) {
                        options = { ...options, serverCertificateHashes: [
                            { algorithm: "sha-256", value: Uint8Array.from(hash) },
                        ] };
                    }
                    super(url, options);
                }
            };
        }, { serverUrl, hash });
    }
    await page.goto(origin);
    await page.getByLabel("Room server").fill(serverUrl);
    await page.getByLabel("Room", { exact: true }).fill(room);
    await page.getByLabel("Join token file (optional)").setInputFiles(tokenPath);
    return { page, errors };
}

async function joinDemo(page, transport = "WebSocket") {
    await page.getByRole("button", { name: "Join room" }).click();
    const status = page.getByRole("status").filter({ hasText: /WebTransport|WebSocket/ });
    await status.waitFor();
    const actual = await status.textContent();
    assert.ok(actual.startsWith(`${transport} ·`), `expected ${transport}, saw ${actual}`);
}

async function waitForPlayback(pages, song, rate) {
    await Promise.all(pages.map(page => page.waitForFunction(({ song, rate }) => {
        if (document.querySelector("#track").textContent !== song.id) return false;
        const player = [...window.testPlayers].find(audio => !audio.paused && !audio.seeking &&
            Math.abs(audio.duration - song.duration) < 0.05 && Math.abs(audio.playbackRate - rate) < 0.02);
        if (!player) return false;
        const sample = window.testSample;
        if (sample?.player !== player || sample.rate !== rate || sample.id !== song.id) {
            window.testSample = { player, id: song.id, rate, position: player.currentTime };
            return false;
        }
        if (player.currentTime <= sample.position + 0.15) return false;
        window.testSample = null;
        return true;
    }, { song, rate }, { timeout: 10_000 })));
}

async function openSubsonicPlayback(origin, pin, hash) {
    const song = { id: "demo-song", title: "Marker tones", duration: 40, suffix: "wav" };
    const next = { id: "second-song", title: "Short track", duration: 5, suffix: "wav" };
    const shortFixture = join(scratch, "short.wav");
    execFileSync("python3", [helper, "make-fixture", shortFixture, "--seconds", String(next.duration)]);
    const wav = await readFile(fixture);
    const shortWav = await readFile(shortFixture);
    // The PCM fixture starts with a 44-byte header; byte 28 holds bytes per second.
    const firstChunk = 44 + 8 * wav.readUInt32LE(28);
    const stalled = [];
    const prefetched = new Set();
    const calls = [];
    const music = createServer(async (request, response) => {
        response.setHeader("Access-Control-Allow-Origin", origin);
        const params = new URLSearchParams(await text(request));
        const apiKey = params.get("apiKey");
        const track = [song, next].find(track => track.id === params.get("id"));
        if (request.method !== "POST" || !["host-key", "guest-key"].includes(apiKey) || !track) {
            return response.writeHead(400).end();
        }
        calls.push([apiKey, track.id, request.url]);
        if (request.url === "/music/rest/getSong.view") {
            response.writeHead(200, { "Content-Type": "application/json" });
            response.end(JSON.stringify({ "subsonic-response": { status: "ok", version: "1.16.1", song: track } }));
        } else if (request.url === "/music/rest/stream.view" && params.get("format") === "raw") {
            const data = track === song ? wav : shortWav;
            response.writeHead(200, { "Content-Type": "audio/wav", "Content-Length": data.length });
            if (track === song) {
                response.write(wav.subarray(0, firstChunk));
                stalled.push(response);
            } else {
                response.end(shortWav, () => {
                    prefetched.add(apiKey);
                    if (prefetched.size === 2) music.emit("prefetched");
                });
            }
        } else {
            response.writeHead(404).end();
        }
    });
    listeners.push({
        close() {
            music.close();
            music.closeAllConnections();
        },
    });
    music.listen(0, "127.0.0.1");
    await once(music, "listening");
    const server = await serve(origin, "opensubsonic");
    const hostBrowser = await launch(pin);
    const guestBrowser = await launch(pin);
    const host = await demoPage(hostBrowser, origin, server.url, hash);
    const guest = await demoPage(guestBrowser, origin, server.url, hash);
    const pages = [host.page, guest.page];
    for (const [page, apiKey] of [[host.page, "host-key"], [guest.page, "guest-key"]]) {
        page.setDefaultTimeout(12_000);
        await joinDemo(page, "WebTransport");
        // Keep the real media pipeline running and observe even detached audio elements.
        await page.evaluate(() => {
            window.testPlayers = new Set();
            const play = HTMLMediaElement.prototype.play;
            HTMLMediaElement.prototype.play = function () {
                window.testPlayers.add(this);
                return play.call(this);
            };
        });
        await page.locator("#music summary").click();
        await page.locator("#server").fill(`http://127.0.0.1:${music.address().port}/music`);
        await page.locator("#library").fill("friends");
        await page.locator("#api-key").fill(apiKey);
    }
    await host.page.locator("#song-id").fill(song.id);
    await host.page.locator("#load-song").click();
    await host.page.locator("#add").click();
    await guest.page.locator("#track").filter({ hasText: song.id }).filter({ hasText: "Load" }).waitFor();
    assert.equal(await guest.page.locator("#song-id").inputValue(), "");
    await guest.page.locator("#load-song").click();
    for (const { page } of [host, guest]) {
        await page.waitForFunction(id => document.querySelector("#track").textContent === id, song.id);
    }
    await host.page.locator("#status").filter({ hasText: "2 ready" }).waitFor();
    await host.page.locator("#play").click();
    await waitForPlayback(pages, song, 1);
    await host.page.locator("#pause").click();
    await Promise.all(pages.map(page => page.waitForFunction(() =>
        [...window.testPlayers].some(media => media.paused && media.currentTime > 0))));
    await host.page.locator("#position").fill("3");
    await host.page.locator("#seek").click();
    await Promise.all(pages.map(page => page.waitForFunction(() =>
        [...window.testPlayers].some(media => media.paused && !media.seeking && Math.abs(media.currentTime - 3) < 0.05))));
    await host.page.locator("#play").click();
    await waitForPlayback(pages, song, 1);
    await host.page.locator("#rate").selectOption("1.5");
    await host.page.locator("#set-rate").click();
    await waitForPlayback(pages, song, 1.5);
    assert.equal(stalled.length, 2);
    for (const response of stalled) {
        assert.ok(!response.destroyed && !response.writableEnded);
        response.end(wav.subarray(firstChunk));
    }
    console.log("Both browsers played, paused, sought, resumed and changed rate before the last 32 seconds were sent.");

    await host.page.locator("#song-id").fill(next.id);
    await host.page.locator("#queue-song").click();
    if (prefetched.size < 2) await once(music, "prefetched", { signal: AbortSignal.timeout(10_000) });
    await waitForPlayback(pages, song, 1.5);
    await host.page.locator("#skip").click();
    await waitForPlayback(pages, next, 1.5);
    // Drop the first automatic Next before it reaches the transport. Exercise
    // the real UI error path and ensure only one retry reaches the server.
    await host.page.evaluate(async () => {
        const { RoomClient } = await import("/client.mjs");
        const intent = RoomClient.prototype.intent;
        window.endAttempts = 0;
        RoomClient.prototype.intent = function (action, value, options) {
            if (action === 3 && options?.immediate && ++window.endAttempts === 1) {
                throw new Error("Simulated failure to send Next");
            }
            return intent.call(this, action, value, options);
        };
    });
    for (const page of pages) {
        await page.locator("#track").filter({ hasText: "add it to the queue" }).waitFor();
        assert.equal(await page.locator("#error").isVisible(), false);
        await page.locator("#leave").click();
        assert.equal(await page.locator("#api-key").inputValue(), "");
    }
    assert.equal(await host.page.evaluate(() => window.endAttempts), 2);
    for (const apiKey of ["host-key", "guest-key"]) {
        assert.deepEqual(calls.filter(([key]) => key === apiKey), [song, next].flatMap(track => [
            [apiKey, track.id, "/music/rest/getSong.view"], [apiKey, track.id, "/music/rest/stream.view"],
        ]));
    }
    assert.deepEqual([...host.errors, ...guest.errors], []);
    console.log("Both browsers reused the prefetched song. The host retried a failed automatic skip once and cleared the queue.");
    await Promise.all([hostBrowser.close(), guestBrowser.close()]);
    assert.equal(await stop(server.process), 0);
}

function checkAudioContinuity(recording, first, last) {
    return execFileSync("python3", ["-B", "-c", `
from pathlib import Path
import sys
sys.path.insert(0, sys.argv[1])
from m1_audio import read_stereo_markers
from m3_chaos import verify_continuity
samples, rate, left, right = read_stereo_markers(Path(sys.argv[2]), 1800)
first, last = map(int, sys.argv[3:])
view = memoryview(samples)
for lane, markers in enumerate((left, right)):
    track = view[lane::2]
    label = ("host", "guest")[lane]
    gap = verify_continuity(track[markers[first]:markers[last]], rate, label)
    print(f"{label} longest low-level interval across fallback: {gap:.3f} ms")
`, join(root, "tools"), recording, `${first}`, `${last}`], { encoding: "utf8" }).trim();
}

async function playback(origin, pin, hash) {
    const server = await serve(origin, "audio", !audioFallback);
    let hostUrl = server.url;
    let guestUrl = server.url;
    let cutUdp;
    if (audioFallback) {
        hostUrl = (await createRelay(server.address)).url;
        ({ url: guestUrl, cutUdp } = await createRelay(server.address, true));
    }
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
    const hostPeer = await demoPage(await launch(pin, { sink: `${sink}_0` }), origin, hostUrl);
    const guestPeer = await demoPage(await launch(pin, { sink: `${sink}_1` }), origin, guestUrl,
        audioFallback ? hash : undefined);
    const host = hostPeer.page;
    const guest = guestPeer.page;
    await joinDemo(host);
    await host.getByLabel("Local audio file").setInputFiles(fixture);
    await host.getByRole("button", { name: "Add to queue" }).click();
    const play = host.getByRole("button", { name: "Play", exact: true });
    await play.click();
    const playingAt = performance.now();
    const pauseAfter = audioFallback ? 16 : 12;
    let cutAt;
    const lateJoin = delay(1500).then(async () => {
        await joinDemo(guest, audioFallback ? "WebTransport" : "WebSocket");
        await guest.getByLabel("Local audio file").setInputFiles(fixture);
        await guest.getByText("marker.wav", { exact: true }).waitFor();
        if (cutUdp) {
            await delay(2_500);
            cutAt = performance.now();
            cutUdp();
            await guest.getByRole("status").filter({ hasText: "WebSocket" }).waitFor({ timeout: 10_000 });
            const returned = performance.now();
            assert.ok(returned - playingAt < (pauseAfter - 1) * 1000, "fallback outlasted the continuous capture window");
            console.log(`Audio guest returned to WebSocket ${(returned - cutAt).toFixed(0)} ms after UDP loss.`);
        }
    });
    // Attach the rejection handler immediately while the audio runs.
    await Promise.all([lateJoin, delay(pauseAfter * 1000)]);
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
    if (cutAt !== undefined) {
        assert.ok((first + 1) * 1000 < cutAt - playingAt, "guest audio needed to start before UDP loss");
        console.log(checkAudioContinuity(recording, first, pauseAfter - 1));
    }
    assert.deepEqual([...hostPeer.errors, ...guestPeer.errors], []);
    console.log(execFileSync("python3", [helper, "compare", recording,
        "--expect", `${first}:${pauseAfter - 1}`, "--expect", `${pauseAfter}:${pauseAfter + 3}`,
        "--expect", "24:29"], { encoding: "utf8" }).trim());
}

const pages = createServer(async (request, response) => {
    try {
        const html = request.url === "/";
        const path = html ? join(root, "web/index.html") :
            /^\/(?:app|protocol|transport|clock|client|discovery|audio|opensubsonic|stream|stream-worker|remote)\.mjs$/.test(request.url)
                ? join(root, "web", request.url) : null;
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
    await liveFallback(origin, pin, hash);
    await trustedWssFallback(origin, pin);
    const args = [helper, "make-fixture", fixture, "--seconds", "40"];
    if (audioFallback) args.push("--continuous");
    execFileSync("python3", args);
    await openSubsonicPlayback(origin, pin, hash);
    if (audio) await playback(origin, pin, hash);
} finally {
    await Promise.allSettled(browsers.map(browser => browser.close()));
    await Promise.allSettled([...children].map(stop));
    for (const module of modules.reverse()) pulse("unload-module", module);
    for (const listener of listeners) listener.close();
    pages.close();
    await rm(scratch, { recursive: true, force: true });
}
