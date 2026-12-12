import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import test from "node:test";
import { RoomAudio } from "../web/audio.mjs";
import { OpenSubsonic } from "../web/opensubsonic.mjs";

globalThis.crypto ??= webcrypto;

class OutputContext extends EventTarget {
    currentTime = 1;
    state = "running";
    destination = {};
    sources = [];

    async resume() {}
    async decodeAudioData() { return { duration: 60 }; }

    getOutputTimestamp() {
        return { contextTime: this.currentTime, performanceTime: 1000 + this.currentTime * 1000 };
    }

    createBufferSource() {
        const source = {
            playbackRate: { value: 1, setValueAtTime(value) { this.value = value; } },
            connect() {},
            start(at, offset) { this.started = { at, offset }; },
            stop(at) { this.stopped = at; },
        };
        this.sources.push(source);
        return source;
    }
}

const options = { server: "https://example.org/music", library: "friends", apiKey: "private+key" };
const id = "曲目+1/&id=other";
const song = () => Response.json({ "subsonic-response": { status: "ok", song: { id } } });
const stream = () => new Response("fixture", { headers: { "Content-Type": "audio/wav" } });

test("music requests use only local settings and the exact song ID", async t => {
    const requests = [];
    t.mock.method(globalThis, "fetch", async (url, init) => {
        requests.push(url.toString());
        assert.equal(init.method, "POST");
        assert.equal(init.redirect, "error");
        assert.equal(init.credentials, "omit");
        assert.deepEqual(init.body.getAll("id"), [id]);
        assert.equal(init.body.get("apiKey"), options.apiKey);
        assert.equal(init.body.has("u"), false);
        if (requests.length === 1) return song();
        assert.equal(init.body.get("format"), "raw");
        return stream();
    });
    const music = new OpenSubsonic(options);
    const reference = music.reference(id);
    assert.deepEqual(reference, { provider: "opensubsonic:friends", id, duration: null, fingerprint: null });
    await assert.rejects(music.open({ ...reference, provider: "opensubsonic:elsewhere" }), /library/i);
    assert.equal(requests.length, 0);
    const response = await music.open({ ...reference, server: "https://untrusted.invalid" });
    assert.equal(await response.text(), "fixture");
    assert.deepEqual(requests, ["https://example.org/music/rest/getSong.view", "https://example.org/music/rest/stream.view"]);
});

test("invalid settings, access failures and wrong tracks do not reach the decoder", async t => {
    for (const server of ["http://example.org", "https://u:p@music.test", "https://music.test/?apiKey=a"]) {
        assert.throws(() => new OpenSubsonic({ ...options, server }));
    }
    const music = new OpenSubsonic(options);
    const reference = music.reference(id);
    const responses = [
        Response.json({ "subsonic-response": { status: "failed", error: { code: 44, message: options.apiKey } } }),
        Response.json({ "subsonic-response": { status: "ok", song: { id: "wrong" } } }),
        song(), Response.json({ "subsonic-response": { status: "failed" } }),
        song(), new Response("<error/>", { headers: { "Content-Type": "application/xml" } }),
        song(), new Response(null, { status: 403 }),
    ];
    t.mock.method(globalThis, "fetch", async () => responses.shift());
    for (const pattern of [/44/, /song ID/i, /audio/i, /audio/i, /403/]) {
        await assert.rejects(music.open(reference), error => pattern.test(error.message) && !error.message.includes(options.apiKey));
    }
    assert.equal(responses.length, 0);
});

test("remote audio is ready only for the configured song and a running audio context", async t => {
    const responses = [song(), stream()];
    t.mock.method(globalThis, "fetch", async () => responses.shift());
    const music = new OpenSubsonic(options);
    const ready = [];
    const track = { ...music.reference(id), entry: 1n };
    const client = Object.assign(new EventTarget(), {
        transport: "WebSocket", version: { epoch: 1n }, clock: {},
        snapshot: { queue: [track], queueRev: 1n, state: 0 },
        async ready(duration) { ready.push(duration); },
    });
    const context = new OutputContext();
    const player = new RoomAudio(client, context);
    await player.loadSong(music, track);
    assert.deepEqual(player.content, { ...music.reference(id), duration: 60_000n });
    assert.equal(player.matching, true);
    context.state = "suspended";
    context.dispatchEvent(new Event("statechange"));
    context.state = "running";
    context.dispatchEvent(new Event("statechange"));
    client.snapshot.queue = [{ ...track, provider: "opensubsonic:elsewhere" }];
    client.dispatchEvent(new Event("update"));
    assert.equal(player.matching, false);
    assert.deepEqual(ready, [60_000n, null, 60_000n, null]);
});

async function playing(rate = 1_000_000) {
    const context = new OutputContext();
    let roomAnchorMs = 1000;
    const client = Object.assign(new EventTarget(), {
        transport: "WebSocket",
        version: { epoch: 1n, rev: 1n },
        clock: { estimate: { count: 3 }, localAt: () => roomAnchorMs },
        async ready() {},
    });
    const audio = new RoomAudio(client, context);
    await audio.load({ name: "track.wav", async arrayBuffer() { return new ArrayBuffer(8); } });
    client.snapshot = {
        state: 1,
        queueRev: 1n,
        queue: [{ ...audio.content, entry: "track" }],
        timeline: { base: 0n, position: 0n, rate, rev: 1n },
    };
    const measure = (time, shiftMs = 0) => {
        context.currentTime = time;
        roomAnchorMs = 1000 + shiftMs;
        client.dispatchEvent(new Event("update"));
    };
    measure(1);
    return { measure, sources: context.sources };
}

test("three persistent medium errors schedule one corrective seek", async () => {
    const { measure, sources } = await playing();
    measure(1.1, 80);
    measure(1.2, 80);
    assert.equal(sources.length, 1);
    assert.equal(sources[0].playbackRate.value, 0.995);

    measure(1.3, 80);
    assert.equal(sources.length, 2);
    assert.equal(sources[0].stopped, sources[1].started.at);
    assert.ok(Math.abs(sources[1].started.offset - 1.245) < 1e-9);

    measure(1.31);
    assert.equal(sources.length, 2);
    assert.equal(sources[0].playbackRate.value, 0.995);
});

test("an in-band observation clears the medium-error streak", async () => {
    const { measure, sources } = await playing();
    measure(1.1, 80);
    measure(1.2, 80);
    measure(1.3);
    measure(1.4, 80);
    measure(1.5, 80);
    assert.equal(sources.length, 1);
    measure(1.6, 80);
    assert.equal(sources.length, 2);
});

test("slew adds at most five thousandths to the nominal room rate", async () => {
    const { measure, sources } = await playing(2_000_000);
    measure(1.1, -80);
    assert.equal(sources.length, 1);
    assert.equal(sources[0].playbackRate.value, 2.005);
});
