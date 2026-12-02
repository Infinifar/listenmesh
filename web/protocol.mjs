// Canonical LMP v0 envelopes carried by the browser bindings.
export const MAX_MESSAGE_SIZE = 256 * 1024;
export const RATE_SCALE = 1_000_000;
export const name = Object.freeze({
    membership: "x.lmp.membership",
    webMembership: "x.lmp.web-membership",
    datagram: "x.lmp.clock.datagram",
    stream: "x.lmp.clock.stream",
    resync: "x.lmp.resync",
});

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const extensionName = /^x(?:\.[a-z0-9_-]+){2,}(?![\s\S])/;

class Encoder {
    bytes = [];
    uint(value, bits = 64) {
        let rest = BigInt(value);
        if (rest < 0n || rest >> BigInt(bits) !== 0n) throw new RangeError("integer out of bounds");
        while (rest >= 128n) {
            this.bytes.push(Number(rest & 127n) | 128);
            rest >>= 7n;
        }
        this.bytes.push(Number(rest));
    }
    raw(bytes) { for (const byte of bytes) this.bytes.push(byte); }
    data(bytes) { this.uint(bytes.length, 32); this.raw(bytes); }
    text(text) { this.data(encoder.encode(text)); }
    option(value, write) {
        this.bytes.push(value == null ? 0 : 1);
        if (value != null) write(value);
    }
}

class Decoder {
    offset = 0;
    constructor(bytes) { this.bytes = bytes; }
    byte() {
        if (this.offset === this.bytes.length) throw new Error("truncated envelope");
        return this.bytes[this.offset++];
    }
    uint(bits = 64) {
        let value = 0n;
        for (let shift = 0; shift < bits; shift += 7) {
            const byte = this.byte();
            value |= BigInt(byte & 127) << BigInt(shift);
            if (byte < 128 && value >> BigInt(bits) === 0n) return value;
        }
        throw new Error("invalid postcard integer");
    }
    number(bits) { return Number(this.uint(bits)); }
    tag(max) {
        const value = this.number(32);
        if (value > max) throw new Error("unknown wire tag");
        return value;
    }
    raw(count) {
        const end = this.offset + count;
        if (end > this.bytes.length) throw new Error("truncated envelope");
        const value = this.bytes.slice(this.offset, end);
        this.offset = end;
        return value;
    }
    data() { return this.raw(this.number(32)); }
    text() { return decoder.decode(this.data()); }
    bool() {
        const byte = this.byte();
        if (byte > 1) throw new Error("invalid postcard boolean or option");
        return byte === 1;
    }
    option(read) { return this.bool() ? read() : null; }
    list(read) {
        const count = this.number(32);
        // Every element of the sequences used by LMP needs at least one byte.
        if (count > this.bytes.length - this.offset) throw new Error("truncated list");
        return Array.from({ length: count }, read);
    }
}

export const hex = bytes => Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");

export function roomPath(room) {
    const bytes = encoder.encode(room);
    if (bytes.length < 1 || bytes.length > 512) throw new Error("room must be 1–512 UTF-8 bytes");
    return `/rooms/${hex(bytes)}`;
}

export function credential(bytes) {
    if (!(bytes instanceof Uint8Array) || bytes.length !== 32) throw new Error("credential must contain 32 bytes");
    return bytes;
}

function validExtension(value) {
    if (value.length > 128 || !extensionName.test(value)) throw new Error("invalid extension name");
    return value;
}

export function clientFrame(tag, epoch, rev, body) {
    const out = new Encoder();
    out.uint(0, 16); out.uint(epoch); out.uint(rev); out.uint(tag, 32);
    switch (tag) {
        case 0:
            out.text(validExtension(body.name)); out.data(body.payload);
            break;
        case 1: {
            if (body.id.length !== 16) throw new Error("invalid client ID");
            out.raw(body.id);
            out.uint(0, 16); out.uint(0, 16); // v0 only
            out.uint(1, 32); out.uint(0, 32); // control-only
            out.uint(1, 32); out.uint(0, 32); // single host
            const extensions = [name.membership, name.webMembership, name.resync, name[body.probe]];
            out.uint(extensions.length, 32);
            for (const extension of extensions) out.text(extension);
            out.uint(body.probe === "datagram" ? 0 : 1, 32);
            out.bytes.push(10);
            break;
        }
        case 2:
            out.uint(body.seq, 32); out.uint(body.t0);
            break;
        case 3:
            out.bytes.push(Number(body.ready));
            out.option(body.buffered, value => out.uint(value));
            break;
        case 4:
            out.text(body.provider); out.text(body.id);
            out.option(body.duration, value => out.uint(value));
            out.option(body.fingerprint, value => { out.text(value.algorithm); out.data(value.value); });
            out.uint(body.seq, 32);
            break;
        case 5:
            out.uint(body.action, 32);
            if (body.action === 2) out.uint(body.position);
            if (body.action === 4) out.uint(body.rate, 32);
            out.option(body.at, value => out.uint(value));
            break;
        default: throw new Error("unsupported client message");
    }
    if (out.bytes.length > MAX_MESSAGE_SIZE) throw new Error("envelope exceeds size limit");
    return Uint8Array.from(out.bytes);
}

export function membershipFrame(epoch, rev, resume, join) {
    const payload = new Uint8Array(1 + 32 * (Number(resume != null) + Number(join != null)));
    payload[0] = Number(resume != null) | (Number(join != null) << 1);
    if (resume != null) payload.set(credential(resume), 1);
    if (join != null) payload.set(credential(join), resume != null ? 33 : 1);
    return clientFrame(0, epoch, rev, { name: name.membership, payload });
}

function timeline(input) {
    const value = { base: input.uint(), position: input.uint(), rate: input.number(32), rev: input.uint() };
    if (value.rate !== 0 && (value.rate < RATE_SCALE / 4 || value.rate > RATE_SCALE * 4)) {
        throw new Error("timeline playback rate out of range");
    }
    return value;
}

function queue(input) {
    return input.list(() => ({
        entry: input.uint(), provider: input.text(), id: input.text(),
        duration: input.option(() => input.uint()),
        fingerprint: input.option(() => ({ algorithm: input.text(), value: input.data() })),
        addedBy: input.option(() => hex(input.raw(16))),
    }));
}

function snapshot(input) {
    const value = {
        room: input.text(), profile: input.tag(1), hostMode: input.tag(2),
        host: input.option(() => hex(input.raw(16))), state: input.tag(2),
        timeline: timeline(input), queue: queue(input), queueRev: input.uint(),
        members: input.list(() => ({ id: hex(input.raw(16)), ready: input.bool(), buffered: input.option(() => input.uint()) })),
    };
    if (value.state === 2 && value.timeline.rate !== 0) throw new Error("invalid suspended snapshot");
    return value;
}

export function serverFrame(bytes) {
    if (bytes.length === 0 || bytes.length > MAX_MESSAGE_SIZE) throw new Error("invalid envelope size");
    const input = new Decoder(bytes);
    if (input.number(16) !== 0) throw new Error("unsupported protocol version");
    const epoch = input.uint();
    const rev = input.uint();
    const tag = input.tag(7);
    let body;
    switch (tag) {
        case 0: body = { name: validExtension(input.text()), payload: input.data() }; break;
        case 1: body = { epoch: input.uint(), snapshot: snapshot(input) }; break;
        case 2: body = { seq: input.number(32), t0: input.uint(), t1: input.uint(), t2: input.uint() }; break;
        case 3: body = timeline(input); break;
        case 4: body = { queue: queue(input), rev: input.uint() }; break;
        case 5: body = { epoch: input.uint(), host: hex(input.raw(16)), reason: input.tag(4) }; break;
        case 6: body = { snapshot: snapshot(input) }; break;
        case 7: body = { retryMs: input.number(32) }; break;
    }
    if (input.offset !== bytes.length) throw new Error("trailing bytes in envelope");
    return { epoch, rev, tag, body };
}

export function probeDatagram(frame) {
    if (frame.length >= 64) throw new Error("probe exceeds datagram budget");
    const data = new Uint8Array(64);
    data[0] = frame.length;
    data.set(frame, 1);
    return data;
}
