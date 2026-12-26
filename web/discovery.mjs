import { abortable, connectWss } from "./transport.mjs";

// These are alternative listeners for one owner, not independent rooms.
// A directory response can select local entries but can never create one.
const MAX_ORIGINS = 4;

function originOf(value, protocol) {
    if (typeof value !== "string" || value.length > 512) return null;
    let url;
    try { url = new URL(value); } catch { return null; }
    if (url.protocol !== protocol || (value !== url.origin && value !== url.origin + "/")) return null;
    return url.origin;
}

function validId(value) {
    return typeof value === "string" && value.length > 0 && value.length <= 128 && !/[^A-Za-z0-9._:-]/.test(value);
}

// Transport loss, restart, wrong placement (4014) or unavailable storage (4015).
// Never follow a redirect in a close reason, or rotate on an admission denial.
export function maySwitch({ code, name }) {
    return name === "TimeoutError" || [null, 1000, 1001, 1006, 1011, 1012, 1013, 4014, 4015].includes(code);
}

export class RoomDiscovery {
    #manual;
    #allowed;
    #lookup;
    #timeout;

    constructor(manual, { serviceId, ownerId, allowedOrigins, resolve, timeoutMs = 1_500 }) {
        const base = originOf(manual, "https:");
        if (!base || !validId(serviceId) || !validId(ownerId) || typeof resolve !== "function" ||
            !Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 5_000 ||
            !Array.isArray(allowedOrigins) || !allowedOrigins.length || allowedOrigins.length > MAX_ORIGINS) {
            throw new Error("invalid local room discovery policy");
        }
        this.#manual = base.replace(/^https:/, "wss:");
        this.#allowed = new Set(Array.from(allowedOrigins, value => originOf(value, "wss:")));
        if (this.#allowed.has(null) || !this.#allowed.has(this.#manual)) {
            throw new Error("exact local WSS origins must include the manual listener");
        }
        this.#timeout = timeoutMs;
        this.#lookup = async signal => {
            const result = await resolve({ serviceId, ownerId, signal });
            if (result?.serviceId !== serviceId || result.ownerId !== ownerId ||
                !Array.isArray(result.origins) || result.origins.length > 32) return [];
            return result.origins.map(value => originOf(value, "wss:")).filter(value => this.#allowed.has(value));
        };
    }

    get timeoutMs() { return this.#timeout; }

    async #candidates(signal) {
        const deadline = AbortSignal.any([signal, AbortSignal.timeout(this.#timeout)]);
        try {
            return new Set(await abortable(this.#lookup(deadline), deadline));
        } catch {
            signal.throwIfAborted();
            return new Set();
        }
    }

    async open(origin, room, signal) {
        if (!this.#allowed.has(origin)) throw new Error("untrusted room origin");
        const deadline = AbortSignal.any([signal, AbortSignal.timeout(this.#timeout)]);
        return connectWss(origin, room, deadline);
    }

    // Measure actual reachability by racing TLS and subprotocol negotiation.
    // Retain one socket. No contestant receives a Hello or a proof here.
    async #fastest(origins, room, signal) {
        const stop = new AbortController();
        const race = AbortSignal.any([signal, stop.signal]);
        const opened = [];
        let winner;
        try {
            winner = await Promise.any(Array.from(origins, async origin => {
                const transport = await this.open(origin, room, race);
                if (race.aborted) {
                    transport.close();
                    race.throwIfAborted();
                }
                const candidate = { origin, transport };
                opened.push(candidate);
                return candidate;
            }));
            return winner;
        } catch {
            signal.throwIfAborted();
            return null;
        } finally {
            stop.abort();
            for (const entry of opened) if (entry !== winner) entry.transport.close();
        }
    }

    async join(room, signal, previous, admit) {
        signal.throwIfAborted();
        const known = await this.#candidates(signal);
        known.add(this.#manual);
        known.delete(previous);
        // A missing directory entry does not revoke local trust. Keep the
        // last connected listener as a fallback even during a lookup outage.
        const retryPrevious = this.#allowed.has(previous);
        let failure = Object.assign(new Error("no trusted room listener available"), { code: null });
        // On a dropped transport try a different listener before the old one.
        for (const group of [known, new Set(retryPrevious ? [previous] : [])]) {
            while (group.size) {
                const selected = await this.#fastest(group, room, signal);
                if (!selected) break;
                group.delete(selected.origin);
                try {
                    await admit(selected.origin, selected.transport);
                    return;
                } catch (error) {
                    signal.throwIfAborted();
                    if (!maySwitch(error)) throw error;
                    failure = error;
                }
            }
        }
        throw failure;
    }
}
