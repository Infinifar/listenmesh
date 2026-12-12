import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import test from "node:test";
import { RoomAudio } from "../web/audio.mjs";
import { OpenSubsonic } from "../web/opensubsonic.mjs";
import { bufferedEnd, RemotePlayer } from "../web/remote.mjs";
import { mediaResponse } from "../web/stream.mjs";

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

test("byte-range replies handle split network chunks, suffixes and out-of-file requests", async () => {
    const reply = range => mediaResponse(new Response(new ReadableStream({
        start(controller) {
            for (const text of ["012", "3456", "789"]) controller.enqueue(new TextEncoder().encode(text));
            controller.close();
        },
    }), { headers: { "Content-Type": "audio/mpeg", "Content-Length": "10" } }), range);
    assert.equal(await reply(null).text(), "0123456789");
    for (const [range, expected, contentRange] of [
        ["bytes=0-", "0123456789", "bytes 0-9/10"],
        ["bytes=0-1", "01", "bytes 0-1/10"],
        ["bytes=2-7", "234567", "bytes 2-7/10"],
        ["bytes=-4", "6789", "bytes 6-9/10"],
        ["bytes=5-99", "56789", "bytes 5-9/10"],
    ]) {
        const result = reply(range);
        assert.equal(result.status, 206);
        assert.equal(result.headers.get("Content-Range"), contentRange);
        assert.equal(result.headers.get("Content-Length"), String(expected.length));
        assert.equal(await result.text(), expected);
    }
    assert.equal(reply("bytes=10-").status, 416);
    const partial = () => new Response("789", { status: 206, headers: {
        "Content-Length": "3", "Content-Type": "audio/mpeg",
    } });
    const remote = mediaResponse(partial(), "bytes=7-", 10);
    assert.equal(remote.headers.get("Content-Range"), "bytes 7-9/10");
    assert.equal(await remote.text(), "789");
    assert.throws(() => mediaResponse(partial(), "bytes=6-", 10), /different audio range/);
});

const ranges = (...intervals) => ({
    length: intervals.length, start: i => intervals[i][0], end: i => intervals[i][1],
});

test("a seek inside a hole cannot use a later range as proof of readiness", () => {
    const buffered = ranges([0, 3], [5, 9]);
    assert.equal(bufferedEnd(buffered, 2), 3);
    assert.equal(bufferedEnd(buffered, 3), null);
    assert.equal(bufferedEnd(buffered, 4), null);
    assert.equal(bufferedEnd(buffered, 5), 9);
});

function remoteFixture(t, error = assert.fail) {
    const players = [];
    const previous = globalThis.Audio;
    t.after(() => { if (previous) globalThis.Audio = previous; else delete globalThis.Audio; });
    globalThis.Audio = class extends EventTarget {
        currentTime = 0;
        duration = 30;
        readyState = 3;
        buffered = ranges([0, 6]);
        seekable = ranges([0, 30]);
        paused = true;
        ended = false;
        constructor() { super(); players.push(this); }
        pause() { this.paused = true; }
        async play() { this.paused = false; }
        load() {}
        removeAttribute() {}
    };
    const music = new OpenSubsonic(options);
    const requests = [];
    t.mock.method(music, "open", async (track, { signal }) => {
        requests.push({ track, signal });
        return stream();
    });
    const track = (entry, id) => ({ entry, ...music.reference(id) });
    const first = track(1n, "song");
    const ready = [];
    const client = Object.assign(new EventTarget(), {
        transport: "WebSocket", version: { epoch: 1n }, canControl: true,
        clock: { estimate: { count: 3 }, localAt: () => performance.now() - 1 },
        snapshot: { queue: [first, track(2n, "old")], state: 0, timeline: { rev: 1n, position: 0n, rate: 0 } },
        async ready(end, value) { ready.push([end, value]); },
    });
    const ended = t.mock.fn();
    const player = new RemotePlayer(client, music, first, {
        changed() {}, error, ended,
    });
    t.after(() => player.close());
    const update = () => client.dispatchEvent(new Event("update"));
    players[0].dispatchEvent(new Event("canplay"));
    return { players, requests, client, player, update, ready, ended, first, track };
}

test("a stale prefetch is cancelled and only the new queue head can report or advance", async t => {
    const { players, requests, client, player, update, ready, ended, first, track } = remoteFixture(t);
    const again = track(3n, "song");
    assert.deepEqual(ready.at(-1), [6000n, true]);
    client.snapshot.queue = [first, again];
    update();
    assert.equal(requests[1].signal.aborted, true);
    players[1].dispatchEvent(new Event("ended"));
    players[2].dispatchEvent(new Event("canplay"));
    assert.equal(players[2].paused, true);
    client.snapshot.state = 2;
    client.snapshot.timeline = { rev: 2n, position: 9000n, rate: 0 };
    update();
    assert.deepEqual(ready.at(-1), [null, false]);
    assert.equal(players[0].currentTime, 9);
    players[0].buffered = ranges([0, 15]);
    players[0].dispatchEvent(new Event("progress"));
    assert.deepEqual(ready.at(-1), [15000n, true]);
    client.snapshot.state = 1;
    client.snapshot.timeline = { rev: 3n, position: 0n, rate: 1_000_000 };
    client.snapshot.queue = [again, { ...track(4n, "other"), provider: "opensubsonic:unknown" }];
    update();
    assert.equal(requests[0].signal.aborted, true);
    assert.equal(requests.length, 3);
    assert.equal(players[2].paused, false);
    client.canControl = false;
    players[2].ended = true;
    players[2].dispatchEvent(new Event("ended"));
    assert.equal(ended.mock.callCount(), 0);
    client.canControl = true;
    update();
    update();
    assert.equal(ended.mock.callCount(), 1);
    await new Promise(resolve => setImmediate(resolve));
    player.close();
    assert.equal(requests[2].signal.aborted, true);
});

test("an end during a scheduled speed change advances once when the anchor arrives", t => {
    const { players: [media], client, update, ended } = remoteFixture(t);
    client.snapshot.state = 1;
    client.snapshot.timeline = { rev: 2n, position: 0n, rate: 1_000_000 };
    update();
    client.clock.localAt = () => performance.now() + 450;
    client.snapshot.timeline = { rev: 3n, position: 30_100n, rate: 1_500_000 };
    Object.assign(media, { ended: true, paused: true, currentTime: 30 });
    media.dispatchEvent(new Event("ended"));
    assert.equal(ended.mock.callCount(), 0);
    client.clock.localAt = () => performance.now() - 1;
    update();
    update();
    assert.equal(ended.mock.callCount(), 1);
});

test("a speed change past the projected end lets the decoder finish the tail", t => {
    const { players: [media], client, update, ended } = remoteFixture(t);
    client.snapshot.state = 1;
    client.snapshot.timeline = { rev: 2n, position: 0n, rate: 1_000_000 };
    update();
    media.currentTime = 29.98;
    client.snapshot.timeline = { rev: 3n, position: 30_000n, rate: 1_500_000 };
    update();
    assert.equal(media.paused, false);
    assert.equal(media.currentTime, 29.98);
    assert.equal(ended.mock.callCount(), 0);
    Object.assign(media, { ended: true, paused: true, currentTime: 30 });
    media.dispatchEvent(new Event("ended"));
    assert.equal(ended.mock.callCount(), 1);
});

test("a group seek to the exact end acknowledges the decoder and advances only on resume", t => {
    const { players: [media], client, update, ended, ready } = remoteFixture(t);
    client.snapshot.state = 2;
    client.snapshot.timeline = { rev: 2n, position: 30_000n, rate: 0 };
    update();
    assert.equal(media.currentTime, 30);
    assert.equal(ready.at(-1)[1], false);
    media.ended = true;
    media.dispatchEvent(new Event("seeked"));
    assert.deepEqual(ready.at(-1), [30_000n, true]);
    client.snapshot.state = 0;
    client.snapshot.timeline = { rev: 3n, position: 30_000n, rate: 0 };
    update();
    assert.equal(ended.mock.callCount(), 0);
    client.snapshot.state = 1;
    client.snapshot.timeline = { rev: 4n, position: 30_000n, rate: 1_000_000 };
    update();
    update();
    assert.equal(ended.mock.callCount(), 1);
});

test("a late join can reach EOF while still buffering an earlier seek on the same timeline", t => {
    const { players: [media], client, update, ended } = remoteFixture(t);
    client.snapshot.state = 1;
    client.snapshot.timeline = { rev: 2n, position: 29_000n, rate: 1_000_000 };
    update();
    assert.ok(media.currentTime >= 29 && media.currentTime < 30);
    client.clock.localAt = () => performance.now() - 1_500;
    update();
    assert.equal(media.currentTime, 30);
    assert.equal(ended.mock.callCount(), 0);
    media.ended = true;
    media.dispatchEvent(new Event("seeked"));
    assert.equal(ended.mock.callCount(), 1);
});

test("a failed prefetch retries only when promoted, once per entry", t => {
    const error = t.mock.fn();
    const { players, requests, client, player, update } = remoteFixture(t, error);
    players[1].dispatchEvent(new Event("error"));
    update();
    assert.equal(requests.length, 2);
    assert.match(player.status, /Unavailable next/);
    client.snapshot.queue.shift();
    update();
    update();
    assert.deepEqual(requests.map(r => r.track.entry), [1n, 2n, 2n]);
    assert.equal(requests[1].signal.aborted, true);
    players[2].dispatchEvent(new Event("error"));
    update();
    assert.equal(requests.length, 3);
    assert.equal(error.mock.callCount(), 1);
    assert.match(player.status, /retry/);
});

test("an in-flight prefetch failing just after promotion can recover", t => {
    const { players, requests, client, player, update } = remoteFixture(t);
    client.snapshot.queue.shift();
    update();
    assert.equal(requests.length, 2);
    players[1].dispatchEvent(new Event("error"));
    assert.equal(requests.length, 3);
    players[2].dispatchEvent(new Event("canplay"));
    assert.equal(player.matching, true);
    assert.equal(requests[2].signal.aborted, false);
});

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

test("only the audio request carries a range and metadata can supply the raw byte count", async t => {
    const music = new OpenSubsonic(options);
    const requests = [];
    t.mock.method(globalThis, "fetch", async (url, init) => {
        requests.push([url.pathname, init.headers.Range]);
        if (url.pathname.endsWith("/getSong.view")) {
            return Response.json({ "subsonic-response": { status: "ok", song: { id, size: 7 } } });
        }
        if (!init.headers.Range) return stream();
        return new Response("ure", {
            status: 206, headers: { "Content-Type": "audio/wav", "Content-Length": 3 },
        });
    });
    const full = await music.open(music.reference(id));
    assert.equal(full.headers.get("content-length"), "7");
    const partial = await music.open(music.reference(id), { range: "bytes=4-" });
    assert.equal(partial.status, 206);
    assert.equal(partial.headers.get("content-length"), "3");
    assert.deepEqual(requests, [
        ["/music/rest/getSong.view", undefined], ["/music/rest/stream.view", undefined],
        ["/music/rest/getSong.view", undefined], ["/music/rest/stream.view", "bytes=4-"],
    ]);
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

test("local audio is ready only for a matching fingerprint and a running audio context", async () => {
    const ready = [];
    const client = Object.assign(new EventTarget(), {
        transport: "WebSocket", version: { epoch: 1n }, clock: {},
        async ready(duration) { ready.push(duration); },
    });
    const context = new OutputContext();
    const player = new RoomAudio(client, context);
    await player.load({ name: "track.wav", async arrayBuffer() { return new ArrayBuffer(8); } });
    const track = { ...player.content, entry: 1n };
    client.snapshot = { queue: [track], queueRev: 1n, state: 0 };
    client.dispatchEvent(new Event("update"));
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
