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
        if (!track || track.provider !== this.content?.provider) return false;
        if (track.provider !== "local") return track.id === this.content.id && track.fingerprint == null;
        return track.fingerprint?.algorithm === "sha256" && hex(track.fingerprint.value) === this.#file.digest;
    }

    load(file) {
        return this.#load(async () => {
            const input = await file.arrayBuffer();
            const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", input));
            const content = { provider: "local", id: file.name, fingerprint: { algorithm: "sha256", value: digest } };
            return { input, digest: hex(digest), content };
        });
    }

    loadSong(music, track) {
        return this.#load(async signal => {
            const response = await music.open(track, { signal });
            return { input: await response.arrayBuffer(), content: music.reference(track.id) };
        });
    }

    async #load(read) {
        this.#loading?.abort();
        const request = this.#loading = new AbortController();
        try {
            await this.#context.resume();
            const { input, digest, content } = await read(request.signal);
            request.signal.throwIfAborted();
            const buffer = await this.#context.decodeAudioData(input);
            request.signal.throwIfAborted();
            this.#stop();
            this.#ready = null;
            content.duration = BigInt(Math.floor(buffer.duration * 1_000));
            this.#file = { buffer, digest, content };
            this.#synchronize();
        } finally {
            if (this.#loading === request) this.#loading = null;
        }
    }

    async close() {
        this.#loading?.abort();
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

    #synchronize() {
        const client = this.#client;
        const snapshot = client.snapshot;
        if (!snapshot) return;
        const track = snapshot.queue[0];
        const ready = this.matching && this.#context.state === "running";
        if (client.transport && track) {
            const readied = `${client.version.epoch}/${snapshot.queueRev}/${snapshot.state === 2 ? snapshot.timeline.rev : "ready"}/${ready}`;
            if (readied !== this.#ready) {
                this.#ready = readied;
                client.ready(ready ? this.#file.content.duration : null).catch(() => {
                    if (this.#ready === readied) this.#ready = null;
                });
            }
        } else {
            this.#ready = null;
        }
        if (!ready || snapshot.awaitingTimeline) {
            this.#stop();
            return;
        }
        if ((client.clock.estimate?.count ?? 0) < 3) return;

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
        const target = renderTime + (client.clock.localAt(timeline.base) - outputTime) / 1_000;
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
        if (this.#current && this.#current.entry !== track.entry) {
            this.#current.source?.stop();
            this.#current = null;
        }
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
