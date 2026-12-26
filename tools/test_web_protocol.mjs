import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer } from "node:net";
import test from "node:test";
import { listenRelay } from "./browser-tests/relay.mjs";
import "./web_discovery_cases.mjs";
import { applyPlaybackUpdate } from "../web/client.mjs";
import { clientFrame, probeDatagram, serverFrame } from "../web/protocol.mjs";

test("real UDP conflict closes the old TCP relay and retries both sockets", async t => {
    const proxy = createServer();
    t.after(() => { if (proxy.listening) proxy.close(); });
    const closed = [];
    proxy.on("listening", () => {
        const port = proxy.address().port;
        proxy.once("close", () => closed.push(port));
    });
    const { url, socket, conflict } = await listenRelay(proxy, { withUdp: true, occupyUdp: true });
    t.after(() => socket.close());
    assert.ok(conflict > 0 && closed.includes(conflict));
    assert.notEqual(socket.address().port, conflict);
    assert.equal(socket.address().port, proxy.address().port);
    assert.equal(url, "https://127.0.0.1:" + socket.address().port);
});

test("a new head waits for its timeline even after the queue is emptied and refilled", () => {
    const first = { entry: 1n, provider: "opensubsonic:friends", id: "one" };
    const second = { ...first, entry: 2n, id: "two" };
    const initial = { queue: [first], queueRev: 1n, timeline: { rev: 1n, rate: 1_000_000 } };
    const queue = (rev, ...tracks) => ({ tag: 4, rev, body: { rev, queue: tracks } });
    const next = queue(3n, second);
    const timeline = { tag: 3, rev: 3n, body: { rev: 3n, rate: 0 } };
    const appended = applyPlaybackUpdate(initial, queue(2n, { ...first, duration: 5000n }, second));
    assert.ok(!appended.awaitingTimeline);
    const removed = applyPlaybackUpdate(initial, queue(2n));
    for (const previous of [appended, removed]) {
        const pending = applyPlaybackUpdate(previous, next);
        assert.equal(pending.awaitingTimeline, true);
        const updated = applyPlaybackUpdate(pending, timeline);
        assert.equal(updated.awaitingTimeline, false);
        assert.deepEqual(updated, applyPlaybackUpdate(applyPlaybackUpdate(previous, timeline), next));
    }
});

const vectors = new URL("../crates/lmp-conformance/vectors/", import.meta.url);
const { accepted, rejected } = JSON.parse(readFileSync(new URL("v0.json", vectors), "utf8"));
const wire = new Map(readFileSync(new URL("v0.hex", vectors), "utf8")
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(line => line && !line.startsWith("#"))
    .map(line => line.split(/\s+/)));

function bytes(name) {
    const value = wire.get(name);
    assert.ok(value, `missing wire vector ${name}`);
    return Uint8Array.from(Buffer.from(value, "hex"));
}

const optionalU64 = value => value == null ? null : BigInt(value);
const optionalId = value => value == null ? null : Buffer.from(value).toString("hex");

function content({ provider, id, duration_hint, fingerprint }) {
    return {
        provider, id, duration: optionalU64(duration_hint),
        fingerprint: fingerprint == null ? null : {
            algorithm: fingerprint.algorithm, value: Uint8Array.from(fingerprint.value),
        },
    };
}

function clientBody(body) {
    const [[variant, value]] = Object.entries(body);
    switch (variant) {
        case "Extension": return [0, { name: value.name, payload: Uint8Array.from(value.payload) }];
        case "Hello": return [1, {
            id: Uint8Array.from(value.client_id), probe: value.clock_req.transport.toLowerCase(),
        }];
        case "Probe": return [2, { seq: value.seq, t0: BigInt(value.t0) }];
        case "SetReady": return [3, { ready: value.ready, buffered: optionalU64(value.buffered_until) }];
        case "Suggest": return [4, { ...content(value.track), seq: value.client_seq }];
        case "Intent": {
            const [action, fields] = typeof value.action === "string"
                ? [value.action, {}] : Object.entries(value.action)[0];
            return [5, {
                action: ["Play", "Pause", "Seek", "SkipNext", "SetRate"].indexOf(action),
                at: optionalU64(value.at_host_time), position: optionalU64(fields.pos_ms), rate: fields.rate,
            }];
        }
        default: throw new Error(`unknown browser client fixture ${variant}`);
    }
}

function timeline({ base_host_time, base_pos_ms, rate, rev }) {
    return { base: BigInt(base_host_time), position: BigInt(base_pos_ms), rate, rev: BigInt(rev) };
}

function queue(tracks) {
    return tracks.map(({ entry_id, content: track, added_by }) => ({
        ...content(track), entry: BigInt(entry_id), addedBy: optionalId(added_by),
    }));
}

function snapshot(value) {
    return {
        room: value.room,
        profile: ["ControlOnly", "ControlRelay"].indexOf(value.profile),
        hostMode: ["SingleHost", "CoHost", "Hostless"].indexOf(value.host_mode),
        host: optionalId(value.host), state: ["Paused", "Playing", "Suspending"].indexOf(value.state),
        timeline: timeline(value.timeline), queue: queue(value.queue), queueRev: BigInt(value.queue_rev),
        members: value.members.map(member => ({
            id: optionalId(member.client_id), ready: member.ready, buffered: optionalU64(member.buffered_until),
        })),
    };
}

function serverBody(body) {
    const [[variant, value]] = Object.entries(body);
    switch (variant) {
        case "Extension": return [0, { name: value.name, payload: Uint8Array.from(value.payload) }];
        case "Welcome": return [1, { epoch: BigInt(value.epoch), snapshot: snapshot(value.snapshot) }];
        case "ProbeReply": return [2, {
            seq: value.seq, t0: BigInt(value.t0), t1: BigInt(value.t1), t2: BigInt(value.t2),
        }];
        case "Timeline": return [3, timeline(value)];
        case "QueueChanged": return [4, { queue: queue(value.tracks), rev: BigInt(value.rev) }];
        case "HostChanged": return [5, {
            epoch: BigInt(value.epoch), host: optionalId(value.new_host),
            reason: ["HostSilent", "HostLeft", "Handoff", "Reclaimed", "ServerDecision"].indexOf(value.reason),
        }];
        case "Resync": return [6, { snapshot: snapshot(value.snapshot) }];
        case "ServerRestarting": return [7, { retryMs: value.retry_after_ms }];
        default: throw new Error(`unknown server fixture ${variant}`);
    }
}

// Select the browser's two Hello offers alongside its other encoded messages.
const clientCases = Object.keys(accepted).filter(name =>
    name.startsWith("client.") && !name.startsWith("client.hello") && name !== "client.report_drift");
clientCases.push("client.hello.webtransport", "client.hello.websocket");
for (const name of clientCases) {
    test(`browser encodes ${name}`, () => {
        const fixture = accepted[name];
        assert.ok(fixture, `missing accepted fixture ${name}`);
        assert.equal(fixture.ver, 0);
        const [tag, body] = clientBody(fixture.body);
        assert.deepEqual(clientFrame(tag, BigInt(fixture.epoch), BigInt(fixture.rev), body), bytes(name));
    });
}

for (const [name, fixture] of Object.entries(accepted)) {
    if (!name.startsWith("server.")) continue;
    test(`browser decodes ${name}`, () => {
        assert.equal(fixture.ver, 0);
        const [tag, body] = serverBody(fixture.body);
        assert.deepEqual(serverFrame(bytes(name)), {
            epoch: BigInt(fixture.epoch), rev: BigInt(fixture.rev), tag, body,
        });
    });
}

const decodeErrors = {
    invalid_extension_name: /invalid extension name/,
    malformed: /unknown wire tag/,
    trailing_bytes: /trailing bytes/,
    unsupported_version: /unsupported protocol version/,
};
for (const [name, reason] of Object.entries(rejected)) {
    if (!name.startsWith("server.")) continue;
    test(`browser rejects ${name}`, () => {
        assert.ok(decodeErrors[reason], `unknown rejection reason ${reason}`);
        assert.throws(() => serverFrame(bytes(name)), decodeErrors[reason]);
    });
}

test("browser pads a WebTransport probe to the canonical datagram", () => {
    const fixture = new URL("../crates/lmp-quic/tests/golden/probe-v0.1.hex", import.meta.url);
    const expected = Uint8Array.from(Buffer.from(readFileSync(fixture, "utf8").trim(), "hex"));
    const probe = accepted["client.probe"];
    const [tag, body] = clientBody(probe.body);
    const encoded = clientFrame(tag, BigInt(probe.epoch), BigInt(probe.rev), body);
    assert.deepEqual(probeDatagram(encoded), expected);
});
