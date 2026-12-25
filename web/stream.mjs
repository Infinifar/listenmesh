const worker = new URL("./stream-worker.mjs", import.meta.url);
const scope = new URL("./", worker);
const sources = new Map();
let installing;

function rejectAudio(response, message) {
    response.body?.cancel().catch(() => {});
    throw new Error(message);
}

// A browser may request just the header, or reopen at another offset after
// evicting a buffered region. Slice the raw POST without putting a key in src.
export function mediaResponse(response, range, size = Number(response.headers.get("content-length"))) {
    const headers = new Headers({
        "Content-Type": response.headers.get("content-type"),
        "Cache-Control": "no-store",
    });
    const partial = response.status === 206;
    const length = response.headers.get("content-length");
    if (!partial && length && size && Number(length) !== size) {
        rejectAudio(response, "The size of the audio changed during playback.");
    }
    if (!Number.isSafeInteger(size) || size <= 0) {
        if (partial) rejectAudio(response, "Unexpected partial audio response.");
        return new Response(response.body, { headers });
    }
    headers.set("Accept-Ranges", "bytes");
    const match = /^bytes=(\d*)-(\d*)$/.exec(range);
    if (!match || (!match[1] && !match[2])) {
        if (partial) rejectAudio(response, "Unexpected partial audio response.");
        headers.set("Content-Length", size);
        return new Response(response.body, { headers });
    }
    const start = match[1] ? Number(match[1]) : Math.max(0, size - Number(match[2]));
    const end = match[1] && match[2] ? Math.min(size, Number(match[2]) + 1) : size;
    if (start >= end) {
        response.body?.cancel().catch(() => {});
        return new Response(null, { status: 416, headers: { "Content-Range": "bytes */" + size } });
    }
    headers.set("Content-Range", "bytes " + start + "-" + (end - 1) + "/" + size);
    headers.set("Content-Length", end - start);
    let body = response.body;
    if (partial) {
        // A CORS response can hide Content-Range, but exposes Content-Length.
        const returned = response.headers.get("content-range");
        if ((length && Number(length) !== end - start) || (returned && returned !== headers.get("Content-Range"))) {
            rejectAudio(response, "The server returned a different audio range.");
        }
    } else if (start > 0 || end < size) {
        let offset = 0;
        body = body.pipeThrough(new TransformStream({
            transform(chunk, output) {
                const from = Math.max(0, start - offset);
                const to = Math.min(chunk.length, end - offset);
                if (from < to) output.enqueue(chunk.subarray(from, to));
                offset += chunk.length;
                if (offset >= end) output.terminate();
            },
        }));
    }
    return new Response(body, { status: 206, headers });
}

async function respond(event) {
    const port = event.ports[0];
    if (!port || event.data?.type !== "lmp-audio" || event.source !== navigator.serviceWorker.controller) return;
    const source = sources.get(event.data.url);
    if (!source) {
        port.postMessage(null);
        return;
    }
    try {
        const range = event.data.range;
        const response = source.first ?? await source.reopen(/^bytes=\d+-\d*$/.test(range) ? range : undefined);
        source.first = null;
        const { status, headers, body } = mediaResponse(response, range, source.size);
        port.postMessage({ status, headers: [...headers], body }, body ? [body] : []);
    } catch {
        port.postMessage(null);
    }
}

async function connectWorker() {
    const service = navigator.serviceWorker;
    if (!service) return false;
    const probe = new ReadableStream({ start(controller) { controller.close(); } });
    structuredClone(probe, { transfer: [probe] });
    const previous = await service.getRegistration(scope);
    // Leave existing applications' workers alone if the demo is embedded.
    if ([previous?.active, previous?.waiting, previous?.installing, service.controller]
        .some(other => other && other.scriptURL !== worker.href)) return false;
    service.addEventListener("message", respond);
    await service.register(worker, { scope: scope.href });
    if (!service.controller) {
        await new Promise(resolve => {
            const done = () => {
                clearTimeout(timer);
                service.removeEventListener("controllerchange", done);
                resolve();
            };
            const timer = setTimeout(done, 4_000);
            service.addEventListener("controllerchange", done);
        });
    }
    return service.controller?.scriptURL === worker.href;
}

// Expose a private response to the browser's streaming decoder. Browsers
// without transferable streams can still use a short-lived local object URL.
export async function attachStream(media, response, signal, reopen) {
    installing ??= connectWorker().catch(() => false);
    const controlled = await installing;
    signal.throwIfAborted();
    let url;
    const size = Number(response.headers.get("content-length"));
    const streaming = controlled && response.body && Number.isSafeInteger(size) && size > 0;
    if (streaming) {
        url = new URL(".listenmesh-audio/" + crypto.randomUUID(), scope).href;
        sources.set(url, { first: response, reopen, size });
        signal.addEventListener("abort", () => sources.delete(url), { once: true });
    } else {
        const blob = await response.blob();
        signal.throwIfAborted();
        url = URL.createObjectURL(blob);
        signal.addEventListener("abort", () => URL.revokeObjectURL(url), { once: true });
    }
    media.preload = "auto";
    media.src = url;
    return streaming ? "streaming" : "downloaded";
}
