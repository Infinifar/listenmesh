import { RoomClock, localNow } from "./clock.mjs";
import { maySwitch, RoomDiscovery } from "./discovery.mjs";
import { clientFrame, credential, hex, membershipFrame, name, serverFrame } from "./protocol.mjs";
import { abortable, connectTransport } from "./transport.mjs";

const RESTART = 1012;
const PROBE_LIFETIME = 2_000_000_000n;
const SILENCE_TIMEOUT_MS = 5_000;

const superseded = code => code === 10 || code === 4010;
const rateLimited = code => code === 4012 || code === 4013;
const resumeExpired = code => code === 11 || code === 4011;

function delay(ms, signal) {
    let timer;
    const elapsed = new Promise(resolve => { timer = setTimeout(resolve, ms); });
    return abortable(elapsed, signal).finally(() => clearTimeout(timer));
}

function closedTransport(info) {
    const error = new Error(info.reason || "room connection closed");
    error.code = info.code;
    return error;
}

async function closeInfo(transport) {
    return Promise.race([transport.closed, delay(500, new AbortController().signal).then(() => ({ code: null }))]);
}

// QueueChanged and Timeline can share a revision and arrive in either order.
export function applyPlaybackUpdate(snapshot, { tag, rev, body }) {
    if (body.rev !== rev) throw new Error("state revision differs from envelope");
    if (tag === 3 && rev > snapshot.timeline.rev) {
        return { ...snapshot, timeline: body, state: Number(body.rate !== 0), awaitingTimeline: false };
    }
    if (tag !== 4 || rev <= snapshot.queueRev) return snapshot;
    const old = snapshot.queue[0];
    const head = body.queue[0];
    const removed = old && (!head || old.entry !== head.entry || old.provider !== head.provider || old.id !== head.id);
    const awaitingTimeline = removed ? snapshot.timeline.rev < rev : snapshot.awaitingTimeline;
    return { ...snapshot, queue: body.queue, queueRev: rev, awaitingTimeline };
}

export class RoomClient extends EventTarget {
    #stop = new AbortController();
    #identity = crypto.getRandomValues(new Uint8Array(16));
    #transport = null;
    #activeOrigin = null;
    #discovery;
    #resume = null;
    #resync = false;
    #highestEpoch = 0n;
    #epoch = 0n;
    #rev = 0n;
    #snapshot = null;
    #clock = new RoomClock();
    #retry = 0;
    #started = false;

    constructor(origin, room, { joinToken, serverCertificateHashes, discovery } = {}) {
        super();
        if (discovery != null) {
            if (serverCertificateHashes != null) throw new Error("WSS discovery requires browser-trusted TLS");
            this.#discovery = new RoomDiscovery(origin, discovery);
        }
        this.origin = origin;
        this.room = room;
        this.joinToken = joinToken == null ? null : credential(joinToken).slice();
        this.serverCertificateHashes = serverCertificateHashes;
    }

    get id() { return hex(this.#identity); }
    get version() { return { epoch: this.#epoch, rev: this.#rev }; }
    get snapshot() { return this.#snapshot; }
    get clock() { return this.#clock; }
    get activeOrigin() { return this.#transport ? this.#activeOrigin : null; }
    get transport() { return this.#transport?.kind ?? null; }
    get canControl() { return this.#transport !== null && !this.#resync && this.#snapshot.host === this.id; }

    async join() {
        if (this.#started) throw new Error("client has already joined");
        this.#started = true;
        await this.#open();
        this.#maintain().catch(error => {
            if (!this.#stop.signal.aborted) this.dispatchEvent(new CustomEvent("error", { detail: error }));
        });
    }

    close() {
        this.#stop.abort();
        this.#transport?.close({ leave: true });
        this.#transport = null;
        this.#update();
    }

    suggest(content) { return this.#send(4, { ...content, seq: 0 }); }
    ready(buffered, ready = buffered !== null) { return this.#send(3, { ready, buffered }); }

    intent(action, value, { immediate = false } = {}) {
        if (!this.canControl || !this.#clock.estimate) throw new Error("room clock or host authority unavailable");
        const at = immediate ? null : this.#clock.roomAt(performance.now() + 450);
        const argument = action === 4 ? { rate: value } : { position: value };
        return this.#send(5, { action, at, ...argument });
    }

    async #send(tag, body) {
        if (!this.#transport || this.#resync) throw new Error("room state is not current");
        const frame = clientFrame(tag, this.#epoch, this.#rev, body);
        await abortable(this.#transport.send(frame), AbortSignal.timeout(2_000));
    }

    #update() { this.dispatchEvent(new Event("update")); }

    #adopt({ epoch, rev }, snapshot) {
        if (snapshot.room !== this.room || snapshot.profile !== 0 || snapshot.hostMode !== 0 ||
            !snapshot.members.some(member => member.id === this.id) ||
            snapshot.timeline.rev > rev || snapshot.queueRev > rev) {
            throw new Error("snapshot does not match the room, version or membership");
        }
        this.#epoch = this.#highestEpoch = epoch;
        this.#rev = rev;
        this.#snapshot = snapshot;
        this.#resync = false;
    }

    async #open(previous) {
        if (!this.#discovery) return this.#admit(this.origin);
        await this.#discovery.join(this.room, this.#stop.signal, previous,
            (origin, transport) => this.#admit(origin, transport));
    }

    async #admit(origin, transport) {
        try {
            await this.#joinOnce(origin, transport);
        } catch (error) {
            if (!this.#resume || !resumeExpired(error.code)) throw error;
            // An expired secret permits exactly one fresh attempt at the same listener.
            this.#resume = null;
            await this.#joinOnce(origin);
        }
    }

    async #joinOnce(origin, transport) {
        const signal = this.#stop.signal;
        let handshake;
        try {
            transport ??= this.#discovery
                ? await this.#discovery.open(origin, this.room, signal)
                : await connectTransport(origin, this.room, { signal, serverCertificateHashes: this.serverCertificateHashes });
            handshake = AbortSignal.any([signal, AbortSignal.timeout(this.#discovery?.timeoutMs ?? 4_000)]);
            signal.throwIfAborted();
            const { epoch, rev } = this.version;
            const hello = clientFrame(1, epoch, rev, { id: this.#identity, probe: transport.probe });
            await abortable(transport.send(hello), handshake);
            handshake.throwIfAborted();
            await abortable(transport.send(membershipFrame(epoch, rev, this.#resume, this.joinToken)), handshake);
            const first = await abortable(transport.read(), handshake);
            if (!first) throw closedTransport(await closeInfo(transport));
            const welcome = serverFrame(first);
            if (welcome.tag !== 1 || welcome.body.epoch !== welcome.epoch ||
                welcome.epoch < this.#highestEpoch || welcome.rev < rev) throw new Error("invalid Welcome");
            const second = await abortable(transport.read(), handshake);
            if (!second) throw closedTransport(await closeInfo(transport));
            const membership = serverFrame(second);
            if (membership.tag !== 0 || membership.body.name !== name.webMembership ||
                membership.epoch !== welcome.epoch || membership.rev !== welcome.rev) {
                throw new Error("missing browser membership credential");
            }
            const secret = credential(membership.body.payload);
            signal.throwIfAborted();
            this.#adopt(welcome, welcome.body.snapshot);
            this.#resume = secret;
            this.#clock = new RoomClock();
            this.#transport = transport;
            this.#activeOrigin = origin;
            this.#retry = 0;
            this.#update();
        } catch (error) {
            if (transport && error.code === undefined && !handshake?.aborted) {
                const info = await closeInfo(transport);
                if (info.code !== null) error = closedTransport(info);
            }
            transport?.close();
            // Use only the locally selected listener, never a peer-supplied address.
            if (rateLimited(error.code)) error.retryOrigin = origin;
            throw error;
        }
    }

    async #maintain() {
        const signal = this.#stop.signal;
        while (!signal.aborted) {
            const transport = this.#transport;
            try {
                await this.#receive(transport);
            } catch (error) {
                if (!signal.aborted) this.dispatchEvent(new CustomEvent("connectionerror", { detail: error }));
            }
            if (signal.aborted) return;
            const info = await closeInfo(transport);
            transport.close();
            this.#transport = null;
            this.#update();
            this.dispatchEvent(new CustomEvent("disconnect", { detail: info }));
            if (superseded(info.code)) throw closedTransport(info);
            const previous = this.#activeOrigin;
            let retryOrigin;
            if (this.#discovery) {
                if (resumeExpired(info.code)) this.#resume = null;
                if (resumeExpired(info.code) || rateLimited(info.code)) retryOrigin = previous;
                else if (!maySwitch(info)) throw closedTransport(info);
            }
            let backoff = info.code === RESTART ? (this.#retry || 1_000) : Math.max(this.#retry, 500);
            for (;;) {
                await delay(backoff + Math.floor(Math.random() * 250), signal);
                try {
                    if (retryOrigin) {
                        const origin = retryOrigin;
                        retryOrigin = null;
                        await this.#admit(origin);
                    } else await this.#open(previous);
                    break;
                } catch (error) {
                    if (superseded(error.code) || signal.aborted) throw error;
                    if (this.#discovery) {
                        if (rateLimited(error.code)) retryOrigin = error.retryOrigin;
                        else if (!maySwitch(error)) throw error;
                    }
                }
                backoff = Math.min(backoff * 2, 4_000);
            }
        }
    }

    async #receive(transport) {
        const lifetime = new AbortController();
        const signal = AbortSignal.any([lifetime.signal, this.#stop.signal]);
        const pending = new Map();
        let watchdog;
        let timeOut;
        const silence = new Promise((_, reject) => { timeOut = reject; });
        const alive = () => {
            clearTimeout(watchdog);
            watchdog = setTimeout(() => timeOut(new Error("room clock and control channel timed out")), SILENCE_TIMEOUT_MS);
        };
        alive();
        const sync = async (frame, t3) => {
            const { seq, t0 } = frame.body;
            if (frame.tag !== 2 || frame.epoch < this.#highestEpoch || pending.get(seq) !== t0) return;
            pending.delete(seq);
            if (t3 - t0 > PROBE_LIFETIME || !this.#clock.observe(frame.body, t3, transport.probe)) return;
            alive();
            if (frame.epoch > this.#epoch) await this.#requestSnapshot(frame.epoch);
            this.#update();
        };
        const probes = this.#probe(transport, pending, signal);
        const replies = transport.readProbe && (async () => {
            for (;;) {
                const bytes = await abortable(transport.readProbe(), signal);
                const t3 = localNow();
                if (!bytes) return;
                let frame;
                try { frame = serverFrame(bytes); } catch { continue; }
                await sync(frame, t3);
            }
        })();
        const control = (async () => {
            for (;;) {
                const bytes = await abortable(transport.read(), signal);
                const t3 = localNow();
                if (!bytes) return;
                const frame = serverFrame(bytes);
                if (frame.tag === 2 && transport.probe === "stream") await sync(frame, t3);
                else {
                    if (frame.epoch >= this.#highestEpoch) alive();
                    await this.#control(frame);
                }
            }
        })();
        // A clean datagram EOF can precede the restart notice on the control stream.
        const fault = new Promise((_, reject) => {
            probes.catch(reject);
            replies?.catch(reject);
        });
        try {
            await Promise.race([control, fault, silence]);
        } finally {
            lifetime.abort();
            await Promise.allSettled([control, probes, replies]);
            clearTimeout(watchdog);
        }
    }

    async #probe(transport, pending, signal) {
        for (let seq = 0; ; seq++) {
            signal.throwIfAborted();
            const t0 = localNow();
            for (const [key, sent] of pending) if (t0 - sent >= PROBE_LIFETIME) pending.delete(key);
            const key = seq >>> 0;
            pending.set(key, t0);
            await abortable(transport.sendProbe(clientFrame(2, this.#highestEpoch, this.#rev, { seq: key, t0 })), signal);
            await delay(seq < 9 ? 105 : 1_000, signal);
        }
    }

    async #requestSnapshot(epoch) {
        this.#highestEpoch = epoch;
        if (!this.#resync) {
            this.#resync = true;
            const frame = clientFrame(0, epoch, this.#rev, { name: name.resync, payload: [] });
            await abortable(this.#transport.send(frame), AbortSignal.timeout(2_000));
        }
    }

    async #control(frame) {
        const { epoch, rev, tag, body } = frame;
        if (epoch < this.#highestEpoch) return;
        if (tag === 7 && epoch === this.#highestEpoch) {
            this.#retry = Math.min(body.retryMs, 60_000);
            this.dispatchEvent(new CustomEvent("restart", { detail: this.#retry }));
            return;
        }
        if (rev < this.#rev) return;
        if (tag === 6) {
            this.#adopt(frame, body.snapshot);
        } else if (tag >= 3 && tag <= 5) {
            if (epoch > this.#epoch || rev > this.#rev + 1n) await this.#requestSnapshot(epoch);
            if (!this.#resync && (tag === 3 || tag === 4)) {
                this.#snapshot = applyPlaybackUpdate(this.#snapshot, frame);
                this.#rev = rev;
            }
        } else if (tag === 1 || tag === 2) {
            throw new Error("message on unexpected control channel");
        }
        this.#update();
    }
}
