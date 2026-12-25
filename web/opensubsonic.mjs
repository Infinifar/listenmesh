// This adapter targets the apiKeyAuthentication and formPost extensions.
// Only the opaque library alias and song ID cross the room boundary.
export class OpenSubsonic {
    #base;
    #provider;
    #apiKey;

    constructor({ server, library, apiKey }) {
        let url;
        try { url = new URL(server); } catch { throw new Error("Enter a valid music server URL."); }
        const local = url.protocol === "http:" && ["127.0.0.1", "[::1]", "localhost"].includes(url.hostname);
        if ((!local && url.protocol !== "https:") || url.username || url.password || url.search || url.hash) {
            throw new Error("Enter a music server base URL using HTTPS or loopback HTTP, without credentials or a query.");
        }
        if (!/^[a-zA-Z0-9_.-]{1,64}$/.test(library ?? "")) {
            throw new Error("Use 1–64 letters, digits, dots, dashes or underscores for the shared library alias.");
        }
        if (!apiKey) throw new Error("Enter your own music server API key.");
        url.pathname = url.pathname.replace(/\/*$/, "/rest/");
        this.#base = url;
        this.#provider = `opensubsonic:${library}`;
        this.#apiKey = apiKey;
    }

    reference(id) {
        if (typeof id !== "string" || !id.length) throw new Error("Enter a song ID or choose a queued song.");
        return { provider: this.#provider, id, duration: null, fingerprint: null };
    }

    accepts(track) {
        return track?.provider === this.#provider && track.fingerprint == null &&
            typeof track.id === "string" && track.id.length > 0;
    }

    async #request(endpoint, params, signal, range) {
        const response = await fetch(new URL(`${endpoint}.view`, this.#base), {
            method: "POST", credentials: "omit", redirect: "error", cache: "no-store",
            referrerPolicy: "no-referrer", signal,
            headers: range ? { Range: range } : {},
            body: new URLSearchParams({
                c: "ListenMesh", v: "1.16.1", f: "json", apiKey: this.#apiKey, ...params,
            }),
        });
        if (!response.ok || (response.status === 206 && !range)) {
            response.body?.cancel().catch(() => {});
            if (response.status === 206) throw new Error("Unexpected partial response from the music server.");
            throw new Error(`Music server returned HTTP ${response.status}.`);
        }
        return response;
    }

    // Return the stream untouched so a native or incremental player can consume its body.
    async open(track, { signal, range } = {}) {
        if (track?.provider !== this.#provider) throw new Error("This track belongs to a different music library.");
        if (track.fingerprint != null) throw new Error("This adapter cannot verify a fingerprinted stream.");
        const { id } = this.reference(track.id);
        const metadata = await this.#request("getSong", { id }, signal);
        const data = await metadata.json().catch(() => null);
        const result = data?.["subsonic-response"];
        if (result?.status !== "ok") {
            const code = result?.error?.code;
            throw new Error(`Music server rejected getSong${Number.isInteger(code) ? " (" + code + ")" : ""}.`);
        }
        if (result.song?.id !== id) throw new Error("Music server returned a different song ID.");
        const response = await this.#request("stream", { id, format: "raw" }, signal, range);
        const type = response.headers.get("content-type")?.split(";")[0].trim().toLowerCase();
        if (!response.body || (!type?.startsWith("audio/") && type !== "application/octet-stream" && type !== "application/ogg")) {
            response.body?.cancel().catch(() => {});
            throw new Error("Music server did not return audio. Check access to this song.");
        }
        // The provider's original byte count can restore seekability behind
        // a proxy that strips Content-Length from a raw (untranscoded) stream.
        const size = result.song.size;
        if (response.status === 200 && !response.headers.has("content-length") &&
            Number.isSafeInteger(size) && size > 0) {
            const headers = new Headers(response.headers);
            headers.set("Content-Length", size);
            return new Response(response.body, { headers });
        }
        return response;
    }
}
