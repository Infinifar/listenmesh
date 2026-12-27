import { MAX_MESSAGE_SIZE, probeDatagram, roomPath } from "./protocol.mjs";

const SOCKET_PROTOCOL = "lmp.v0";
const OPEN_TIMEOUT_MS = 2_000;

export function abortable(operation, signal) {
    if (signal.aborted) {
        operation.catch(() => {});
        return Promise.reject(signal.reason);
    }
    let cancel;
    const aborted = new Promise((_, reject) => {
        cancel = () => reject(signal.reason);
        signal.addEventListener("abort", cancel, { once: true });
    });
    return Promise.race([operation, aborted]).finally(() => signal.removeEventListener("abort", cancel));
}

function endpoint(origin, room) {
    const url = new URL(origin);
    if (url.protocol !== "https:" || url.username || url.password || url.href !== `${url.origin}/`) {
        throw new Error("server must be an HTTPS origin");
    }
    url.pathname = roomPath(room);
    return url;
}

function framed(bytes) {
    if (!bytes.length || bytes.length > MAX_MESSAGE_SIZE) throw new Error("invalid control frame length");
    const width = bytes.length < 64 ? 1 : bytes.length < 16_384 ? 2 : 4;
    const encoded = new Uint8Array(width + bytes.length);
    const view = new DataView(encoded.buffer);
    if (width === 1) view.setUint8(0, bytes.length);
    if (width === 2) view.setUint16(0, 0x4000 + bytes.length);
    if (width === 4) view.setUint32(0, 0x80000000 + bytes.length);
    encoded.set(bytes, width);
    return encoded;
}

class FrameReader {
    #chunk = new Uint8Array();
    #position = 0;
    constructor(reader) { this.reader = reader; }

    async #more() {
        while (this.#position === this.#chunk.length) {
            const { done, value } = await this.reader.read();
            if (done) return false;
            this.#chunk = value;
            this.#position = 0;
        }
        return true;
    }

    async read() {
        if (!await this.#more()) return null;
        const first = this.#chunk[this.#position++];
        const width = 1 << (first >> 6);
        let length = first & 63;
        for (let i = 1; i < width; i++) {
            if (!await this.#more()) throw new Error("truncated control frame length");
            length = length * 256 + this.#chunk[this.#position++];
            if (length > MAX_MESSAGE_SIZE) throw new Error("oversized control frame");
        }
        if (length === 0) throw new Error("empty control frame");
        const frame = new Uint8Array(length);
        let offset = 0;
        while (offset < length) {
            if (!await this.#more()) throw new Error("truncated control frame");
            const count = Math.min(length - offset, this.#chunk.length - this.#position);
            frame.set(this.#chunk.subarray(this.#position, this.#position + count), offset);
            offset += count;
            this.#position += count;
        }
        return frame;
    }
}

async function webTransport(url, signal, serverCertificateHashes) {
    const transport = new WebTransport(url, { requireUnreliable: true, serverCertificateHashes });
    const closed = transport.closed.then(
        event => ({ code: event.closeCode, reason: event.reason }),
        error => ({ code: null, reason: error.message }),
    );
    try {
        await abortable(transport.ready, signal);
        if (transport.datagrams.maxDatagramSize < 64) throw new Error("clock datagrams unavailable");
        const stream = await abortable(transport.createBidirectionalStream(), signal);
        const reader = new FrameReader(stream.readable.getReader());
        const writer = stream.writable.getWriter();
        const datagrams = transport.datagrams;
        const datagramReader = datagrams.readable.getReader();
        const datagramWriter = (datagrams.createWritable?.() ?? datagrams.writable).getWriter();
        return {
            kind: "WebTransport", probe: "datagram", closed,
            read: () => reader.read(),
            send: bytes => writer.write(framed(bytes)),
            async readProbe() {
                const { done, value } = await datagramReader.read();
                return done ? null : value;
            },
            sendProbe: bytes => datagramWriter.write(probeDatagram(bytes)),
            close: ({ leave = false } = {}) => transport.close({ closeCode: leave ? 0 : 1 }),
        };
    } catch (error) {
        transport.close();
        throw error;
    }
}

async function webSocket(url, signal) {
    const socket = new WebSocket(url, SOCKET_PROTOCOL);
    socket.binaryType = "arraybuffer";
    const closed = new Promise(resolve => socket.addEventListener("close", event => {
        resolve({ code: event.code, reason: event.reason });
    }, { once: true }));
    const incoming = new ReadableStream({
        start(controller) {
            socket.addEventListener("message", ({ data }) => {
                if (!(data instanceof ArrayBuffer) || data.byteLength === 0 ||
                    data.byteLength > MAX_MESSAGE_SIZE || controller.desiredSize <= 0) {
                    socket.close(4002, "invalid or excessive LMP messages");
                    return;
                }
                controller.enqueue(new Uint8Array(data));
            });
            socket.addEventListener("close", () => controller.close(), { once: true });
        },
    }, { highWaterMark: 32 });
    try {
        await abortable(new Promise((resolve, reject) => {
            socket.addEventListener("open", resolve, { once: true });
            // An expired membership gets one direct fresh connection. Preserve
            // its close code so discovery can distinguish an outage from denial.
            closed.then(({ code }) => reject(Object.assign(new Error("WebSocket handshake failed"), { code })));
        }), signal);
        if (socket.protocol !== SOCKET_PROTOCOL) throw new Error("server did not select lmp.v0");
        if (socket.url !== url.href) throw new Error("unexpected WebSocket destination");
    } catch (error) {
        socket.close();
        throw error;
    }
    const reader = incoming.getReader();
    const send = async bytes => {
        if (socket.readyState !== WebSocket.OPEN || socket.bufferedAmount + bytes.length > MAX_MESSAGE_SIZE) {
            throw new Error("WebSocket control channel unavailable");
        }
        socket.send(bytes);
    };
    return {
        kind: "WebSocket", probe: "stream", closed, send, sendProbe: send,
        async read() {
            const { done, value } = await reader.read();
            return done ? null : value;
        },
        close: ({ leave = false } = {}) => socket.close(leave ? 1000 : 4002),
    };
}

// A discovered endpoint offers only WSS. Never try WebTransport against it.
export async function connectWss(origin, room, signal) {
    const url = new URL(origin);
    if (url.protocol !== "wss:" || url.origin !== origin) throw new Error("expected a WSS origin");
    signal.throwIfAborted();
    url.pathname = roomPath(room);
    return webSocket(url, signal);
}

export async function connectTransport(origin, room, { signal, serverCertificateHashes } = {}) {
    const url = endpoint(origin, room);
    signal ??= new AbortController().signal;
    const attempt = () => AbortSignal.any([signal, AbortSignal.timeout(OPEN_TIMEOUT_MS)]);
    signal.throwIfAborted();
    if (typeof WebTransport === "function") {
        try {
            return await webTransport(url, attempt(), serverCertificateHashes);
        } catch {
            signal.throwIfAborted();
        }
    }
    url.protocol = "wss:";
    return webSocket(url, attempt());
}
