import { createSocket } from "node:dgram";
import { once } from "node:events";

const host = "127.0.0.1";

async function bindUdp(port) {
    const socket = createSocket("udp4");
    socket.bind(port, host);
    try {
        await once(socket, "listening");
        return socket;
    } catch (error) {
        socket.close();
        throw error;
    }
}

// TCP port zero checks only TCP availability. An optional UDP reservation
// forces a real bind collision after TCP has started listening.
export async function listenRelay(proxy, { withUdp = false, occupyUdp = false } = {}) {
    let blocker, conflict;
    try {
        for (let attempt = 0; ; attempt++) {
            proxy.listen(0, host);
            await once(proxy, "listening");
            const port = proxy.address().port;
            const url = "https://" + host + ":" + port;
            if (!withUdp) return { url };
            try {
                if (occupyUdp && !blocker) blocker = await bindUdp(port);
                const socket = await bindUdp(port);
                if (occupyUdp && (!conflict || conflict === port)) {
                    socket.close();
                    throw new Error("expected a real UDP conflict followed by a different port");
                }
                return { url, socket, conflict };
            } catch (error) {
                await new Promise(resolve => proxy.close(resolve));
                if (error.code !== "EADDRINUSE" || attempt >= 15) throw error;
                if (blocker && error.port === blocker.address().port) conflict = error.port;
            }
        }
    } finally {
        blocker?.close();
    }
}
