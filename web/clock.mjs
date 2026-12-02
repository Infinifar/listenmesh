const NS_PER_MS = 1_000_000;
const MAX_RTT = 2_000_000_000n;
const STREAM_PENALTY = 4_000_000;

export const localNow = () => BigInt(Math.round(performance.now() * NS_PER_MS));

// The same RTT filter and weighted fit as lmp_core::clock::ClockEstimator.
export class RoomClock {
    #window = [];
    estimate = null;

    observe({ t0, t1, t2 }, t3, probe) {
        const rtt = t3 - t0 - (t2 - t1);
        if (t3 < t0 || t2 < t1 || rtt < 0n || rtt > MAX_RTT) return false;
        const delay = Number(rtt);
        this.#window.push({
            local: t0 + (t3 - t0) / 2n,
            offset: Number((t1 - t0 + t2 - t3) >> 1n),
            delay,
            rank: delay + (probe === "stream" ? STREAM_PENALTY : 0),
            weight: probe === "stream" ? 0.25 / (1 + delay / STREAM_PENALTY) : 1,
        });
        if (this.#window.length > 256) this.#window.shift();
        const count = Math.max(3, Math.ceil(this.#window.length / 3));
        const kept = this.#window.slice().sort((a, b) => a.rank - b.rank || Number(a.local - b.local)).slice(0, count);
        const reference = kept.reduce((sum, sample) => sum + sample.local, 0n) / BigInt(kept.length);
        const weight = kept.reduce((sum, sample) => sum + sample.weight, 0);
        const meanX = kept.reduce((sum, s) => sum + s.weight * Number(s.local - reference), 0) / weight;
        const meanY = kept.reduce((sum, s) => sum + s.weight * s.offset, 0) / weight;
        const times = kept.map(s => Number(s.local - reference));
        let slope = 0;
        if (kept.length >= 4 && Math.max(...times) - Math.min(...times) >= 2e9) {
            const xx = kept.reduce((sum, s, i) => sum + s.weight * (times[i] - meanX) ** 2, 0);
            const xy = kept.reduce((sum, s, i) => sum + s.weight * (times[i] - meanX) * (s.offset - meanY), 0);
            slope = Math.max(-0.0005, Math.min(0.0005, xy / xx));
        }
        this.estimate = {
            reference, offset: meanY - slope * meanX, slope,
            count: this.#window.length,
            minRttMs: Math.min(...kept.map(s => s.delay)) / NS_PER_MS,
        };
        return true;
    }

    roomAt(localMs) {
        const fit = this.estimate;
        const local = BigInt(Math.round(localMs * NS_PER_MS));
        const room = local + BigInt(Math.round(fit.offset + fit.slope * Number(local - fit.reference)));
        return room > 0n ? room : 0n;
    }

    localAt(room) {
        const fit = this.estimate;
        return (Number(fit.reference) + (Number(room - fit.reference) - fit.offset) / (1 + fit.slope)) / NS_PER_MS;
    }
}
