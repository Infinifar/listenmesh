# Trusted room listeners in the browser

The browser SDK can choose between multiple WSS entrances to **one owner of a
room**. These listeners use the same room actor, membership and timeline. A
second independent server or a different music library does not provide that
guarantee. Audio still comes from each player's own source.

For a single manual endpoint, keep using `new RoomClient(httpsOrigin, room,
{ joinToken })`. It tries WebTransport and then WebSocket. The demo page still
uses this path. An application can opt into WSS discovery with the following
JavaScript configuration.

```js
import { RoomClient } from "./client.mjs";

// This policy belongs to the application. Provision it independently of the
// directory response, invitations, media server metadata and socket messages.
const roomClient = new RoomClient("https://east.rooms.example", roomId, {
    joinToken, // optional 32-byte Uint8Array, obtained separately
    discovery: {
        serviceId: "listening-group",
        ownerId: "node-a",
        allowedOrigins: [
            "wss://east.rooms.example",
            "wss://west.rooms.example:8443",
        ],
        timeoutMs: 1500,
        async resolve({ serviceId, ownerId, signal }) {
            // This example uses an application-owned, same-origin directory.
            const url = new URL("/room-listeners", location.origin);
            url.searchParams.set("service", serviceId);
            url.searchParams.set("owner", ownerId);
            const response = await fetch(url, {
                signal, redirect: "error", mode: "same-origin", credentials: "omit",
                referrerPolicy: "no-referrer",
            });
            if (!response.ok) throw new Error("room directory unavailable");
            return response.json();
        },
    },
});
roomClient.addEventListener("update", () => console.log(roomClient.activeOrigin));
await roomClient.join();
```

An example response from the application directory follows.

```json
{
  "serviceId": "listening-group",
  "ownerId": "node-a",
  "origins": ["wss://east.rooms.example", "wss://west.rooms.example:8443"]
}
```

The directory is an application hook. ListenMesh adds no requirement to an
OpenSubsonic server and assumes no public discovery endpoint. A local
configuration or an application's authenticated lookup can supply this
object. The resolver receives the two identifiers and an abort signal only.
Keep invitations, admission tokens, resume secrets and music credentials out
of the directory and all URLs.

## Trust and selection

- Set both IDs locally using 1 to 128 ASCII letters, digits or `._:-`.
  Trust one to four exact canonical WSS origins for that service and owner,
  including the WSS equivalent of the manual HTTPS origin. An optional
  trailing slash is allowed. Omit user information, paths, query strings,
  fragments and explicit default ports. The browser must trust each TLS
  certificate. WebTransport certificate hashes cannot authenticate WSS.
- The directory suggests candidates. The local policy decides trust. On
  initial join, mismatched IDs, a failed lookup or an invalid list (more than
  32 entries) leave only the manual WSS listener. Entries outside the local
  list are discarded before a socket opens.
- Eligible listeners race a TLS and `lmp.v0` WebSocket handshake for the
  room path. The first successful upgrade wins. Each attempted listener
  sees the normal room path and browser origin. The client closes losing
  sockets before sending `Hello` and the membership proof to the winner.
  This measures connection setup time. It cannot predict sustained latency.
  `timeoutMs` (1–5000, default 1500) bounds each lookup, connection and
  membership handshake separately.
- After loss, the client repeats discovery and tries the other eligible
  listeners, including the manual one if different. If those cannot connect,
  it retries the last connected listener even when the lookup failed, timed
  out or omitted that listener. Only this previous connection gets that
  fallback. A wrong-owner close (4014) or unavailable storage (4015) can
  select another approved listener. Close reasons cannot add addresses.
- Reconnection retains the client ID, resume secret and version floor.
  After resume expiry (4011), the client retries once on the same listener
  without the expired proof. If that listener goes offline before the
  upgrade, discovery can continue on trusted alternatives using the same
  client ID and admission token. Admission rejection and supersession (4010)
  stop recovery. Rate limits (4012/4013) stop the current discovery attempt
  without rotating listeners. Initial joins report the error to the caller.
  Previously connected clients back off and retry the limited listener,
  retaining any valid resume proof. A reconnect does
  not replay intents or queued suggestions. Keep the admission token available
  for guests. The current server can remove a disconnected guest immediately
  while retaining the host during its silence interval. Read the new snapshot
  before issuing another command. `activeOrigin` is null while disconnected.

## Replacing or revoking a listener

Each client snapshots its local allowlist at construction. Removing an entry
from a directory response or editing the original array cannot revoke it.
Close the old client with `roomClient.close()` to stop retries. Construct a
new client with the revoked origin removed from `allowedOrigins`.

The manual origin is a required trusted fallback. To retire the example's
east listener, replace the first constructor argument with
`https://west.rooms.example:8443` and set `allowedOrigins` to
`["wss://west.rooms.example:8443"]`. Leaving the old manual origin in place
while removing it from the allowlist fails at construction. If no trusted
listener remains, keep the client closed. Changing owners also requires a
new policy. A new client has a new identity and cannot resume the old
membership. Rotate exposed credentials separately.

## Verification

Run `node --test tools/test_web_protocol.mjs tools/test_web_audio.mjs` for
the deterministic discovery tests. For Chromium, build `lmp-cli` and run
`bash tools/test_web_browser.sh` with `CHROME_BIN` set. The loopback scenario
uses two WSS listeners on one leased owner. The guest suggests a track and
the host starts playback. The test cuts the guest's TCP relay to exercise
guest re-entry with its token. It then clears the host admission token and
cuts the host's relay to verify secret-only resume. Both clients must switch
to the other WSS listener with unchanged IDs, host and timeline. The guest
must also receive the next pause.
