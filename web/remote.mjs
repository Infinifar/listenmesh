import { RATE_SCALE } from "./protocol.mjs";
import { attachStream } from "./stream.mjs";

// A seek can leave holes. Only the range containing the required position counts.
export function bufferedEnd(ranges, position) {
    for (let index = 0; index < ranges.length; index++) {
        if (ranges.start(index) <= position && position < ranges.end(index)) return ranges.end(index);
    }
    return null;
}

function sameEntry(slot, track) {
    return slot && track && slot.track.entry === track.entry &&
        slot.track.provider === track.provider && slot.track.id === track.id &&
        track.fingerprint == null;
}

function release(slot) {
    if (!slot) return;
    slot.request.abort();
    slot.media.pause();
    slot.media.removeAttribute("src");
    slot.media.load();
}

// Each slot owns one fetch and one decoder. The next slot never plays or
// reports readiness until the room makes its exact entry the current one.
export class RemotePlayer {
    #client;
    #music;
    #events;
    #head;
    #next;
    #timer;
    #report;
    #closed = false;
    #update = () => this.#sync();

    constructor(client, music, track, events) {
        this.#client = client;
        this.#music = music;
        this.#events = events;
        this.#head = this.#prepare(track);
        client.addEventListener("update", this.#update);
        this.#sync();
    }

    get content() {
        const slot = this.#head;
        if (!slot?.loaded || slot.failed) return null;
        const content = this.#music.reference(slot.track.id);
        if (Number.isFinite(slot.media.duration)) content.duration = BigInt(Math.floor(slot.media.duration * 1000));
        return content;
    }

    get matching() {
        return !!this.content && sameEntry(this.#head, this.#client.snapshot?.queue[0]);
    }

    get status() {
        const head = this.#head;
        if (!head) return "";
        if (head.failed) return "Load the room track again to retry.";
        const mode = !head.loaded ? "Buffering" : head.mode === "streaming" ? "Streaming" : "Downloaded";
        const next = this.#next;
        const state = next?.failed ? "Unavailable" : next?.loaded ? "Buffered" : "Preparing";
        return mode + " · " + head.track.id + (next ? " · " + state + " next · " + next.track.id : "");
    }

    reference(id) { return this.#music.reference(id); }

    close() {
        this.#closed = true;
        this.#client.removeEventListener("update", this.#update);
        clearTimeout(this.#timer);
        release(this.#head);
        release(this.#next);
        this.#head = this.#next = null;
    }

    #prepare(track, prefetch = false) {
        const media = new Audio();
        const slot = { track, media, request: new AbortController(), strikes: 0, measured: 0, soughtAt: -Infinity };
        const { signal } = slot.request;
        const failed = error => {
            if (signal.aborted || slot.failed) return;
            slot.failed = true;
            release(slot);
            if (slot === this.#head) {
                // An in-flight preload can fail just after promotion. Retry it
                // as a regular head load, whose failures require user action.
                if (prefetch && !slot.loaded) this.#head = null;
                else this.#events.error(error);
            }
            this.#sync();
        };
        media.addEventListener("error", () => failed(new Error("Cannot decode this song in this browser.")), { signal });
        for (const name of ["canplay", "progress", "waiting", "seeked", "ended"]) {
            media.addEventListener(name, () => {
                if (name === "canplay") slot.loaded = true;
                this.#sync();
            }, { signal });
        }
        const open = range => this.#music.open(track, { signal, range });
        open()
            .then(response => attachStream(media, response, signal, open))
            .then(mode => { slot.mode = mode; })
            .catch(failed);
        return slot;
    }

    #queue([head, next]) {
        // The host may prepare one candidate before the first Suggest.
        if (this.#head && this.#head.track.entry == null) {
            if (!head) return;
            if (this.#head.track.id === head.id && this.#music.accepts(head)) this.#head.track = head;
        }
        if (!sameEntry(this.#head, head)) {
            release(this.#head);
            this.#head = null;
            if (sameEntry(this.#next, head) && !this.#next.failed) {
                this.#head = this.#next;
                this.#next = null;
            } else if (this.#music.accepts(head)) {
                this.#head = this.#prepare(head);
            }
        }
        if (!sameEntry(this.#next, next)) {
            release(this.#next);
            this.#next = this.#music.accepts(next) ? this.#prepare(next, true) : null;
        }
    }

    #ready(ready, buffered = null) {
        const client = this.#client;
        const { queue, timeline, state } = client.snapshot;
        if (!client.transport || !queue.length) {
            this.#report = null;
            return;
        }
        // Avoid publishing every network chunk to every room member.
        const key = [client.version.epoch, queue[0].entry, state === 2 ? timeline.rev : "", ready,
            buffered == null ? "" : Math.floor(buffered / 5)].join("/");
        if (key === this.#report) return;
        this.#report = key;
        const end = Number.isFinite(buffered) ? BigInt(Math.floor(buffered * 1000)) : null;
        client.ready(end, ready).catch(() => {
            if (this.#report === key) this.#report = null;
        });
    }

    async #advance(slot) {
        // Only a successful send suppresses future attempts on this connection.
        // A completion from a previous connection or seek may arrive late.
        const attempt = {};
        slot.advance = attempt;
        try {
            if ((await this.#events.ended()) !== false) return;
        } catch (error) {
            if (slot === this.#head && slot.advance === attempt && error.name !== "AbortError") {
                this.#events.error(error);
            }
        }
        if (slot.advance === attempt) {
            slot.advance = null;
            slot.retryAt = performance.now() + 1_000;
        }
    }

    #sync() {
        if (this.#closed) return;
        clearTimeout(this.#timer);
        const client = this.#client;
        const snapshot = client.snapshot;
        if (!snapshot) return;
        this.#queue(snapshot.queue);
        this.#events.changed();
        const slot = this.#head;
        if (!slot || slot.failed || !snapshot.queue.length || snapshot.awaitingTimeline) {
            slot?.media.pause();
            this.#ready(false);
            return;
        }
        const { timeline, state } = snapshot;
        if (!client.transport) this.#report = null;
        // A seek cancels any scheduled skip on the server, including when
        // the decoder stays at EOF and never enters the buffered path below.
        if (!client.transport || state === 2) {
            slot.advance = null;
            slot.retryAt = 0;
        }
        if ((client.clock.estimate?.count ?? 0) < 3) return;
        const now = performance.now();
        const anchor = client.clock.localAt(timeline.base);
        if (anchor > now) {
            // Keep the previous timeline playing until this transition is due.
            this.#timer = setTimeout(this.#update, Math.min(60_000, Math.ceil(anchor - now)));
            return;
        }
        const rate = timeline.rate / RATE_SCALE;
        const target = Number(timeline.position) / 1000 + (now - anchor) * rate / 1000;
        const media = slot.media;
        const playing = state === 1 && rate > 0;
        if (!playing) media.pause();
        const atEnd = media.duration > 0 && target >= media.duration;
        // A rate change may become effective after the decoder has ended.
        // A seek back into the track must instead clear that old end state.
        if (playing && media.ended && !media.seeking && (slot.revision === timeline.rev || atEnd)) {
            this.#ready(false);
            if (client.canControl && !slot.advance && now >= (slot.retryAt ?? 0)) this.#advance(slot);
            return;
        }

        if (atEnd) {
            // Let active playback drain. A paused seek to EOF falls outside
            // the half-open buffered ranges, so ask the decoder explicitly.
            if (!media.paused) return;
            if (!media.ended && !media.seeking && slot.endSeekRev !== timeline.rev) {
                slot.endSeekRev = timeline.rev;
                media.currentTime = media.duration;
            }
            this.#ready(media.ended && !media.seeking && target === media.duration, media.ended ? media.duration : null);
            return;
        }
        const end = bufferedEnd(media.buffered, target);
        const available = end != null && (end - target >= 0.35 || end >= media.duration - 0.05);
        const changed = slot.revision !== timeline.rev;
        const error = media.currentTime - target;
        const absolute = Math.abs(error);
        if (!available || media.seeking || media.readyState < 2) {
            if (!available && !media.ended) media.pause();
            // A late join or distant group seek may require a byte range the
            // browser will never fetch if we wait for it at the old position.
            if (end == null && !media.seeking && (media.ended || absolute >= 0.25) &&
                (slot.soughtRev !== timeline.rev || now - slot.soughtAt > 2000) &&
                bufferedEnd(media.seekable, target) != null) {
                slot.soughtRev = timeline.rev;
                slot.soughtAt = now;
                media.currentTime = target;
            }
            this.#ready(false, end);
            return;
        }

        const sample = now - slot.measured >= 250;
        if (changed) {
            slot.revision = timeline.rev;
            slot.advance = null;
            slot.retryAt = 0;
            slot.strikes = 0;
        }
        if (sample) {
            slot.measured = now;
            slot.strikes = absolute >= 0.012 ? slot.strikes + 1 : 0;
        }
        // play() on an ended element can restart from zero. A seek back
        // into the last few milliseconds must bypass the drift tolerance.
        const align = (changed || media.paused) && (media.ended || absolute >= 0.010);
        const correct = playing && sample && (absolute >= 0.220 || slot.strikes >= 3);
        if (correct || (align && (slot.soughtRev !== timeline.rev || now - slot.soughtAt > 250))) {
            slot.strikes = 0;
            slot.soughtRev = timeline.rev;
            slot.soughtAt = now;
            media.currentTime = target;
            if (media.seeking) {
                this.#ready(false, end);
                return;
            }
        }
        this.#ready(true, end);
        if (!playing) return;
        const adjust = changed || media.paused || absolute < 0.002 ? 0 : Math.max(-0.005, Math.min(0.005, -error / 0.012 * 0.005));
        if (media.playbackRate !== rate + adjust) media.playbackRate = rate + adjust;
        if (media.paused) {
            media.play().catch(error => {
                if (slot !== this.#head || error.name === "AbortError") return;
                slot.failed = true;
                this.#ready(false);
                this.#events.error(error);
            });
        }
    }
}
