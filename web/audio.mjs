import { hex, RATE_SCALE } from "./protocol.mjs";

const SCHEDULE_AHEAD_SECONDS = 0.025;
const MAX_SLEW = 0.005;
const SLEW_BOUNDARY_SECONDS = 0.012;
const SEEK_BOUNDARY_SECONDS = 0.220;
const SEEK_STRIKES = 3;

// Schedule the local copy against the predicted device output time.
export class RoomAudio {
    #context;
    #client;
    #file = null;
    #current = null;
    #pending = null;
    #ready = null;
    #readyTimer;
    #loading = null;
    #update = () => this.#synchronize();

    constructor(client, context = new AudioContext({ latencyHint: "interactive" })) {
        this.#client = client;
        this.#context = context;
        client.addEventListener("update", this.#update);
        context.addEventListener("statechange", this.#stateChanged);
    }

    get content() { return this.#file?.content ?? null; }

    get matching() {
        const track = this.#client.snapshot?.queue[0];
        return this.#file !== null && track?.provider === "local" &&
            track.fingerprint?.algorithm === "sha256" && hex(track.fingerprint.value) === this.#file.digest;
    }

    async load(file) {
        this.#loading?.abort();
        const request = this.#loading = new AbortController();
        try {
            await this.#context.resume();
            const input = await file.arrayBuffer();
            const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", input));
            request.signal.throwIfAborted();
            const buffer = await this.#context.decodeAudioData(input);
            request.signal.throwIfAborted();
            this.#stop();
            this.#ready = null;
            this.#file = {
                buffer, digest: hex(digest),
                content: {
                    provider: "local", id: file.name,
                    duration: BigInt(Math.floor(buffer.duration * 1_000)),
                    fingerprint: { algorithm: "sha256", value: digest },
                },
            };
            this.#synchronize();
        } finally {
            if (this.#loading === request) this.#loading = null;
        }
    }

    async close() {
        this.#loading?.abort();
        clearTimeout(this.#readyTimer);
        this.#client.removeEventListener("update", this.#update);
        this.#context.removeEventListener("statechange", this.#stateChanged);
        this.#stop();
        await this.#context.close();
    }

    #stateChanged = () => {
        this.#stop();
        this.#synchronize();
    };

    #stop() {
        for (const slot of [this.#current, this.#pending]) slot?.source?.stop();
        this.#current = this.#pending = null;
    }

    #reportReady(track, ready, anchor) {
        const client = this.#client;
        const seeking = client.snapshot.state === 2;
        clearTimeout(this.#readyTimer);
        if (!client.transport || !track || (ready && seeking && anchor === null)) {
            this.#ready = null;
            return;
        }
        // Schedule the stop ahead of time, but acknowledge the group seek
        // only once its effective time has arrived at the output device.
        const wait = ready && seeking ? anchor - performance.now() : 0;
        if (wait > 0) {
            this.#ready = null;
            this.#readyTimer = setTimeout(this.#update, Math.min(60_000, Math.ceil(wait)));
            return;
        }
        const key = `${client.version.epoch}/${track.entry}/${seeking ? client.snapshot.timeline.rev : "ready"}/${ready}`;
        if (key === this.#ready) return;
        this.#ready = key;
        client.ready(ready ? this.#file.content.duration : null).catch(() => {
            if (this.#ready === key) this.#ready = null;
        });
    }

    #synchronize() {
        const client = this.#client;
        const snapshot = client.snapshot;
        if (!snapshot) return;
        const track = snapshot.queue[0];
        const ready = this.matching && !snapshot.awaitingTimeline && this.#context.state === "running";
        // Repeated tracks share a fingerprint, but each queue entry owns its
        // own sources, even while a new connection is gathering clock probes.
        if (!ready || (this.#current && this.#current.entry !== track.entry) ||
            (this.#pending && this.#pending.entry !== track.entry)) this.#stop();
        const anchor = ready && (client.clock.estimate?.count ?? 0) >= 3
            ? client.clock.localAt(snapshot.timeline.base) : null;
        this.#reportReady(track, ready, anchor);
        if (anchor === null) return;

        const context = this.#context;
        const now = context.currentTime;
        if (this.#pending && now >= this.#pending.when) {
            this.#current = this.#pending;
            this.#pending = null;
        }
        const { timeline } = snapshot;
        const key = `${track.entry}/${timeline.rev}`;
        const output = context.getOutputTimestamp?.();
        const hasOutputTime = output?.performanceTime > 0;
        const renderTime = hasOutputTime ? output.contextTime : now;
        const outputTime = hasOutputTime ? output.performanceTime : performance.now() +
            (context.baseLatency + (context.outputLatency ?? 0)) * 1_000;
        const target = renderTime + (anchor - outputTime) / 1_000;
        const rate = timeline.rate / RATE_SCALE;
        const startPosition = Number(timeline.position) / 1_000;
        const buffer = this.#file.buffer;
        const active = this.#current;
        if (key === active?.key) {
            if (!active.source || key === this.#pending?.key) return;
            const wanted = startPosition + Math.max(0, now - target) * rate;
            const rendered = active.position + (now - active.rateSince) * active.rate;
            const error = rendered - wanted;
            const absoluteError = Math.abs(error);
            if (wanted >= buffer.duration) return;
            active.strikes = absoluteError < SLEW_BOUNDARY_SECONDS ? 0 : active.strikes + 1;
            if (absoluteError < SEEK_BOUNDARY_SECONDS && active.strikes < SEEK_STRIKES && rendered < buffer.duration) {
                const fraction = Math.max(-1, Math.min(1, -error / SLEW_BOUNDARY_SECONDS));
                const slew = absoluteError < 0.002 ? 0 : MAX_SLEW * fraction;
                const adjusted = rate + slew;
                if (Math.abs(adjusted - active.rate) >= 0.00001) {
                    active.source.playbackRate.setValueAtTime(adjusted, now);
                    Object.assign(active, { position: rendered, rateSince: now, rate: adjusted });
                }
                return;
            }
        }
        if (key === this.#pending?.key &&
            (Math.abs(target - this.#pending.target) < 0.002 || this.#pending.when - now < 0.040)) return;

        const when = Math.max(target, now + SCHEDULE_AHEAD_SECONDS);
        this.#current?.source?.stop(when);
        this.#pending?.source?.stop();
        const position = startPosition + Math.max(0, when - target) * rate;
        let source = null;
        if (rate > 0 && position < buffer.duration) {
            source = context.createBufferSource();
            source.buffer = buffer;
            source.playbackRate.value = rate;
            source.connect(context.destination);
            source.start(when, position);
        }
        this.#pending = { key, entry: track.entry, source, target, when, position, rate, rateSince: when, strikes: 0 };
    }
}
