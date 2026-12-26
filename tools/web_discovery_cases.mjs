import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import test from "node:test";
import { RoomClient } from "../web/client.mjs";
import { clientFrame, membershipFrame, name } from "../web/protocol.mjs";

const manual = "https://a.example";
const primary = "wss://a.example";
const backup = "wss://b.example:8443";
const owner = { serviceId: "friends", ownerId: "node-a" };
const joinToken = new Uint8Array(32).fill(7);
const secret = new Uint8Array(32).fill(9);

function policy(options = {}) {
    return {
        ...owner, allowedOrigins: [primary, backup],
        resolve: async () => ({ ...owner, origins: [primary, backup] }),
        ...options,
    };
}

// Run RoomClient's real wire handshake, clock loop and reconnect code against
// scripted browser sockets. Only the fixtures below can produce server frames.
function fixture(t, behavior = () => ({})) {
    const sockets = [];
    function replace(key, value) {
        const saved = Object.getOwnPropertyDescriptor(globalThis, key);
        Object.defineProperty(globalThis, key, { value, configurable: true });
        t.after(() => {
            if (saved) Object.defineProperty(globalThis, key, saved);
            else delete globalThis[key];
        });
    }
    if (!globalThis.crypto) replace("crypto", webcrypto);
    if (!globalThis.CustomEvent) replace("CustomEvent", class extends Event {
        constructor(type, { detail }) { super(type); this.detail = detail; }
    });
    replace("WebTransport", undefined);
    replace("WebSocket", class extends EventTarget {
        static OPEN = 1;
        readyState = 0;
        bufferedAmount = 0;
        sent = [];
        constructor(url, protocol) {
            super();
            this.origin = url.origin;
            this.url = url.href;
            this.protocol = protocol;
            this.plan = behavior(this.origin, sockets);
            sockets.push(this);
            this.timer = setTimeout(() => {
                this.readyState = 1;
                this.dispatchEvent(new Event("open"));
            }, this.plan.delay ?? 0);
        }
        close(code = 1006) {
            if (this.readyState === 3) return;
            this.readyState = 3;
            clearTimeout(this.timer);
            this.dispatchEvent(Object.assign(new Event("close"), { code, reason: "wss://untrusted.example" }));
        }
        send(bytes) {
            this.sent.push(bytes.slice());
            if (this.sent.length !== 2) return;
            if (this.plan.reject) return this.close(this.plan.reject);
            if (this.plan.silent) {
                this.timer = setTimeout(() => this.close(), 1_000);
                return;
            }
            const id = this.sent[0].slice(4, 20);
            // Epoch and revision 1, room "r", one host, empty paused queue.
            this.emit(Uint8Array.of(0, 1, 1, 1, 1, 1, 114, 0, 0, 1, ...id, 0, 0, 0, 0, 1,
                0, 1, 1, ...id, 0, 0));
            this.emit(clientFrame(0, 1n, 1n, { name: name.webMembership, payload: secret }));
        }
        emit(bytes) {
            this.dispatchEvent(Object.assign(new Event("message"), { data: bytes.buffer }));
        }
    });
    function client(discovery) {
        const instance = new RoomClient(manual, "r", { discovery, joinToken });
        t.after(() => instance.close());
        return instance;
    }
    return { client, sockets };
}

test("manual configuration remains independent and local policies reject ambiguous trust", async t => {
    const { sockets, client } = fixture(t);
    const direct = client();
    await direct.join();
    assert.equal(sockets[0].url, primary + "/rooms/72");
    assert.equal(direct.transport, "WebSocket");
    for (const allowedOrigins of [[backup], [primary, "ws://other.example"], [primary + "/?token=secret"],
        [primary, "wss://user@a.example"], [primary, backup + "/rooms/72"]]) {
        assert.throws(() => client(policy({ allowedOrigins })), /origins/);
    }
    assert.throws(() => new RoomClient(manual, "r", {
        discovery: policy(), serverCertificateHashes: [],
    }), /browser-trusted TLS/);
});

test("directory mismatch, invalid candidates and lookup timeout use only the manual listener", async t => {
    const { sockets, client } = fixture(t);
    for (const resolve of [
        async () => ({ ...owner, serviceId: "other", origins: [backup] }),
        async () => ({ ...owner, ownerId: "other", origins: [backup] }),
        async () => ({ ...owner, origins: ["wss://unknown.example", backup + "/x/..", backup + "/?token=fake"] }),
        async () => { throw new Error("directory down"); },
        async () => { await sleep(80); return { ...owner, origins: [backup] }; },
    ]) {
        const room = client(policy({ resolve, timeoutMs: 30 }));
        await room.join();
        room.close();
    }
    assert.deepEqual(sockets.map(item => item.origin), Array(5).fill(primary));
});

test("only the fastest trusted WSS upgrade receives membership, even with duplicate candidates", async t => {
    const { sockets, client } = fixture(t, origin => ({ delay: origin === primary ? 30 : 0 }));
    const local = policy({ resolve: async request => {
        assert.deepEqual(Object.keys(request).sort(), ["ownerId", "serviceId", "signal"]);
        return { ...owner, origins: [primary, backup, backup + "/", "wss://unknown.example"] };
    } });
    const room = client(local);
    local.allowedOrigins.push("wss://unknown.example");
    await room.join();
    assert.equal(room.activeOrigin, backup);
    assert.equal(sockets.length, 2);
    assert.equal(sockets[0].readyState, 3);
    assert.equal(sockets[0].sent.length, 0);
    assert.deepEqual(sockets[1].sent[1], membershipFrame(0n, 0n, null, joinToken));
});

test("wrong placement and unavailable storage switch origins, denials never rotate", async t => {
    let reject;
    const { sockets, client } = fixture(t, origin => origin === primary ? { reject } : { delay: 10 });
    for (const code of [4014, 4015, 1002, 4010, 4012, 4013]) {
        reject = code;
        const start = sockets.length;
        const room = client(policy());
        if (code === 4014 || code === 4015) {
            await room.join();
            assert.equal(room.activeOrigin, backup);
            assert.equal(sockets.slice(start).filter(item => item.sent.length).length, 2);
        } else {
            await assert.rejects(room.join(), { code });
            assert.deepEqual(sockets.slice(start).filter(item => item.sent.length).map(item => item.origin), [primary]);
        }
        room.close();
    }
    assert.ok(sockets.every(item => [primary, backup].includes(item.origin)));
});

test("an upgraded but silent listener cannot hold the join open", async t => {
    const { sockets, client } = fixture(t, origin => origin === primary ? { silent: true } : { delay: 10 });
    const room = client(policy({ timeoutMs: 100 }));
    await room.join();
    assert.equal(room.activeOrigin, backup);
    assert.equal(sockets[0].readyState, 3);
    assert.equal(sockets.filter(item => item.sent.length > 0).length, 2);
});

test("resume expiry makes one fresh attempt on the same selected listener", async t => {
    const { sockets, client } = fixture(t, (origin, all) => origin === primary ? {} : {
        delay: 10, reject: all.some(item => item.origin === backup && item.sent.length) ? null : 4011,
    });
    const room = client(policy());
    await room.join();
    sockets[0].close();
    for (let i = 0; i < 100 && room.activeOrigin !== backup; i++) await sleep(20);
    assert.equal(room.activeOrigin, backup);
    const attempts = sockets.filter(item => item.sent.length > 0);
    assert.deepEqual(attempts.map(item => item.origin), [primary, backup, backup]);
    assert.deepEqual(attempts[1].sent[1], membershipFrame(1n, 1n, secret, joinToken));
    assert.deepEqual(attempts[2].sent[1], membershipFrame(1n, 1n, null, joinToken));
});

test("disconnect resumes the same identity elsewhere without replaying an intent", async t => {
    const { client, sockets } = fixture(t, origin => ({ delay: origin === primary ? 0 : 20 }));
    const room = client(policy());
    await room.join();
    room.clock.observe({ t0: 1n, t1: 2n, t2: 2n }, 3n, "stream");
    await room.intent(0);
    const first = sockets[0];
    assert.equal(first.sent.filter(frame => frame[3] === 5).length, 1);
    first.close();
    for (let i = 0; i < 100 && room.activeOrigin !== backup; i++) await sleep(20);
    assert.equal(room.activeOrigin, backup);
    const resumed = sockets.at(-1);
    assert.deepEqual(resumed.sent[0].slice(4, 20), first.sent[0].slice(4, 20));
    assert.deepEqual(resumed.sent[1], membershipFrame(1n, 1n, secret, joinToken));
    assert.ok(!resumed.sent.some(frame => frame[3] === 5));
});

test("closing during directory lookup cannot start any socket", async t => {
    const { sockets, client } = fixture(t);
    const room = client(policy({ resolve: () => new Promise(() => {}) }));
    const pending = room.join();
    room.close();
    await assert.rejects(pending, { name: "AbortError" });
    assert.equal(sockets.length, 0);
});
