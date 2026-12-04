import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import test from "node:test";
import { RoomAudio } from "../web/audio.mjs";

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
