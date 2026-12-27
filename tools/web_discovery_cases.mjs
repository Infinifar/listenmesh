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
                if (this.plan.offline) return this.close();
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
    function client(discovery, origin = manual) {
        const instance = new RoomClient(origin, "r", { discovery, joinToken });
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

test("replacing the local manual origin removes the old listener even if advertised", async t => {
    const { client, sockets } = fixture(t);
    const first = client(policy({ allowedOrigins: [primary] }));
    await first.join();
    first.close();
    const replacement = client(policy({ allowedOrigins: [backup] }), "https://b.example:8443");
    await replacement.join();
    assert.equal(replacement.activeOrigin, backup);
    assert.deepEqual(sockets.map(socket => socket.origin), [primary, backup]);
});

async function reconnect(room, socket, code, timeoutMs = 2_000) {
    let disconnected = false;
    room.addEventListener("disconnect", () => { disconnected = true; }, { once: true });
    socket.close(code);
    for (let i = 0; i < timeoutMs; i += 20) {
        if (disconnected && room.activeOrigin) return;
        await sleep(20);
    }
    assert.fail("expected a new active room connection");
}

test("a dropped backup stays eligible when the directory fails or omits it and manual is down", async t => {
    const { sockets, client } = fixture(t, origin => ({ offline: origin === primary }));
    for (const refresh of [
        async () => { throw new Error("directory down"); },
        () => new Promise(() => {}),
        async () => ({ ...owner, origins: [] }),
        async () => ({ ...owner, origins: [primary] }),
    ]) {
        let lookups = 0;
        const room = client(policy({
            timeoutMs: 100,
            resolve: () => ++lookups === 1 ? { ...owner, origins: [backup] } : refresh(),
        }));
        const start = sockets.length;
        await room.join();
        assert.equal(room.activeOrigin, backup);
        const joined = sockets.slice(start).find(socket => socket.sent.length);
        const next = sockets.length;
        await reconnect(room, joined, 1006);
        assert.equal(room.activeOrigin, backup);
        assert.equal(lookups, 2);
        const attempts = sockets.slice(next);
        assert.deepEqual(attempts.map(socket => socket.origin), [primary, backup]);
        assert.equal(attempts[0].sent.length, 0);
        assert.deepEqual(attempts[1].sent[0].slice(4, 20), joined.sent[0].slice(4, 20));
        assert.deepEqual(attempts[1].sent[1], membershipFrame(1n, 1n, secret, joinToken));
        room.close();
    }
});

test("an established connection switches trusted listeners on 4014 and 4015 with the same proof", async t => {
    const { client, sockets } = fixture(t, origin => ({ delay: origin === primary ? 0 : 10 }));
    for (const code of [4014, 4015]) {
        const room = client(policy());
        const start = sockets.length;
        await room.join();
        assert.equal(room.activeOrigin, primary);
        const next = sockets.length;
        await reconnect(room, sockets[start], code);
        assert.equal(room.activeOrigin, backup);
        assert.deepEqual(sockets.slice(next).map(socket => socket.origin), [backup]);
        assert.deepEqual(sockets[next].sent[1], membershipFrame(1n, 1n, secret, joinToken));
        room.close();
    }
});

test("control limits back off at the active listener without rotating or losing membership", async t => {
    const { client, sockets } = fixture(t, origin => ({ delay: origin === primary ? 0 : 10 }));
    const room = client(policy());
    await room.join();
    const start = sockets.length;
    const before = performance.now();
    await reconnect(room, sockets[0], 4013);
    assert.ok(performance.now() - before >= 450);
    assert.deepEqual(sockets.slice(start).map(socket => socket.origin), [primary]);
    assert.deepEqual(sockets[start].sent[1], membershipFrame(1n, 1n, secret, joinToken));
});

test("admission limits during reconnect retry the selected listener after backoff", async t => {
    const attempts = [];
    const { client, sockets } = fixture(t, (origin, all) => {
        if (origin === primary) return {};
        if (!all.some(socket => socket.sent.length)) return { delay: 10 };
        attempts.push(performance.now());
        return attempts.length === 1 ? { reject: 4012 } : {};
    });
    const room = client(policy());
    await room.join();
    const start = sockets.length;
    await reconnect(room, sockets[0], 1006, 4_000);
    assert.deepEqual(sockets.slice(start).map(socket => socket.origin), [backup, backup]);
    assert.ok(attempts[1] - attempts[0] >= 950);
    for (const socket of sockets.slice(start)) {
        assert.deepEqual(socket.sent[1], membershipFrame(1n, 1n, secret, joinToken));
    }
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

test("expiry on the live connection retries it once before discovering a fallback", async t => {
    const { client, sockets } = fixture(t, (origin, all) => {
        if (origin === backup) return { delay: 10 };
        return { offline: all.some(socket => socket.sent.length) };
    });
    const room = client(policy());
    await room.join();
    const start = sockets.length;
    await reconnect(room, sockets[0], 4011, 4_000);
    const attempts = sockets.slice(start);
    assert.deepEqual(attempts.map(socket => socket.origin), [primary, backup]);
    assert.equal(attempts[0].sent.length, 0);
    assert.deepEqual(attempts[1].sent[0].slice(4, 20), sockets[0].sent[0].slice(4, 20));
    assert.deepEqual(attempts[1].sent[1], membershipFrame(1n, 1n, null, joinToken));
});

test("an offline fresh retry after 4011 falls back without the expired proof", async t => {
    const { client, sockets } = fixture(t, (origin, all) => {
        if (origin === primary) return {};
        const failedResume = all.some(item => item.origin === backup && item.sent.length);
        return failedResume ? { offline: true } : { delay: 10, reject: 4011 };
    });
    const room = client(policy());
    await room.join();
    const start = sockets.length;
    await reconnect(room, sockets[0], 1006);
    const attempts = sockets.slice(start);
    assert.deepEqual(attempts.map(item => item.origin), [backup, backup, primary]);
    assert.deepEqual(attempts[0].sent[1], membershipFrame(1n, 1n, secret, joinToken));
    assert.equal(attempts[1].sent.length, 0);
    assert.deepEqual(attempts[2].sent[0].slice(4, 20), sockets[0].sent[0].slice(4, 20));
    assert.deepEqual(attempts[2].sent[1], membershipFrame(1n, 1n, null, joinToken));
    assert.equal(room.activeOrigin, primary);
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
