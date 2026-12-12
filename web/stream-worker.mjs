// Only serve opaque audio handles created in the requesting tab. The page
// owns the authenticated POST and transfers its response body, never the key.
const prefix = new URL("./.listenmesh-audio/", self.registration.scope).href;

self.addEventListener("activate", event => event.waitUntil(self.clients.claim()));

self.addEventListener("fetch", event => {
    const { request } = event;
    if (request.method !== "GET" || !request.url.startsWith(prefix)) return;
    if (!event.clientId || request.destination !== "audio") {
        event.respondWith(Response.error());
        return;
    }
    event.respondWith(audioResponse(event.clientId, request));
});

async function audioResponse(clientId, request) {
    const page = await self.clients.get(clientId);
    if (!page) return Response.error();
    const { port1, port2 } = new MessageChannel();
    let timer;
    try {
        const result = new Promise(resolve => {
            port1.onmessage = event => resolve(event.data);
            timer = setTimeout(() => resolve(null), 10_000);
        });
        page.postMessage({ type: "lmp-audio", url: request.url, range: request.headers.get("Range") }, [port2]);
        const data = await result;
        return data ? new Response(data.body, { status: data.status, headers: data.headers }) : Response.error();
    } finally {
        clearTimeout(timer);
        port1.close();
    }
}
