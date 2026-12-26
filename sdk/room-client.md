# Connect a player to a ListenMesh room

`RoomClient` is available from **ListenMesh 0.1.3**. Start with the
[Android AAR](README.md#android-aar) or [iOS Swift package](README.md#ios-swift-package).
For custom builds, generate the [native library and bindings](README.md#generate-bindings)
from the same source revision.

Use one client per membership. Choose a built-in connector or supply a
binary WebSocket and a player. The SDK joins the room, estimates room time, follows the queue,
coordinates seeks, reports readiness and corrects drift. The room receives
track references, playback state and timing. Each player obtains audio with
its own local account or file access.

## Choose a player

| App | Connection and timer | Player adapter |
|---|---|---|
| Android | [RoomConnection with OkHttp](android/connection.md) | [Media3 ExoPlayer](android/media3.md) or [MediaPlayer with OpenSubsonic](android/README.md) |
| iOS | [WebSocketRoom with URLSession](ios/adapters.md) | [AVRoomPlayer](ios/adapters.md) |
| Custom engine | [RoomTransport](#connect-the-socket) | [PlayerAdapter](#adapt-a-player) |

The managed connectors drive the client timer and dispatch events to the
player's looper or main actor. Use their `client` for room operations. Call
`connection.close()` on Android or `try room.leave()` on iOS when leaving.

## Share a room

Use a shared public alias for the room service and another for the music
library. Map each alias to a trusted local configuration. For example, two
accounts can both use `home` for the same Navidrome catalog while reaching
it through different URLs. Both accounts must have access to the selected
track. Aliases are case-sensitive, 1–64 ASCII letters, digits, dots, dashes
or underscores. The single segments `.` and `..` are reserved.

```kotlin
val link = roomInviteLink("demo", "east", "home")
// On the other device, supply the locally selected aliases.
val roomName = roomFromInvite(link, "east", "home")
```

```swift
let link = try roomInviteLink(room: "demo", service: "east", library: "home")
let roomName = try roomFromInvite(link: link, service: "east", library: "home")
```

Both produce `listenmesh://join/v1/east/home/64656d6f`. The final component
is the room name encoded as lowercase hex of its UTF-8 bytes. The link is
public and reversible. Share it through the app's share sheet or as a QR
payload. The app handles paste or deep link registration. On receipt, check
the link against the local aliases before passing `roomName` to the connector.
Supply any 32-byte admission token separately from private storage.

The check catches mismatched aliases. It cannot prove that two installations
map an alias to the same server or recording. Keep verifying the provider,
track ID and local authorization in the player resolver. The link never
configures a server URL or grants access to a library.

## Start a custom client

Use a fresh random 16-byte ID for each independent listener. Keep the same
client through network changes. Pass the private 32-byte admission token
for a protected room. The examples assume an open room and app-provided
`transport` and `player` objects implementing the two interfaces below.

**Kotlin**

```kotlin
import io.github.infinifar.listenmesh.*
import java.security.SecureRandom

val id = clientIdFromBytes(ByteArray(16).also { SecureRandom().nextBytes(it) })
val client = RoomClient("demo", id, null, transport, player)
client.start()

// In the user's "add to room" action after joining
client.suggest(Content("opensubsonic:home", "song-42", null, null))

// In the play action after the server has accepted the queue entry
if (client.canControl()) client.play()
```

**Swift**

```swift
import Foundation
import ListenMesh

let id = try clientIdFromBytes(bytes: Data((0..<16).map { _ in UInt8.random(in: 0...255) }))
let client = try RoomClient(room: "demo", clientId: id, joinToken: nil,
                            transport: transport, player: player)
try client.start()

// In the user's "add to room" action after joining
try client.suggest(content: Content(provider: "opensubsonic:home", id: "song-42",
                                    durationHint: nil, fingerprint: nil))

// In the play action after the server has accepted the queue entry
if try client.canControl() { try client.play() }
```

Run all client calls on one serial executor, including the UI actions above.
Schedule `tick()` about every 50 ms, including while connecting or retrying.
Handle errors on that executor. Callbacks run inside a client call. They must
return promptly, never throw, and post any socket or UI events for later.
Concurrent or reentrant client calls fail with `Busy`.

## Connect the socket

Use the [serve-web listener](../web/README.md) with a trusted WSS authority.
A browser and a mobile player can join the same room on this listener. The
native QUIC listener is a separate endpoint.

| RoomTransport callback | App responsibility |
|---|---|
| `connect(connection, path)` | Open `wss://<trusted-authority><path>`. Set the configured `Origin` exactly and request subprotocol `lmp.v0`. Check the TLS certificate, hostname and negotiated subprotocol before posting `opened(connection)`. |
| `send(connection, frame)` | Enqueue one complete binary message for that socket, in order. Return false if it cannot be queued. Report later I/O failures via `disconnected`. |
| `close(connection, leave)` | Close that socket normally with code 1000 on leave. Otherwise abort it so the membership can be resumed. |

Pass each incoming binary message to `receive(connection, frame)`. Reject
text and messages larger than 256 KiB. For a closed or failed socket, post
`disconnected(connection, code)` with the peer's code or 1006 for a dropped
connection. Capture the original connection number in each event. The SDK
ignores late events from earlier sockets. Keep admission and resume frames
private. Never log the frames or send credentials to a redirect target.

Use `status()` for connection progress and `snapshot()` for queue and member
display. Joining completes after both the welcome and the membership proof.
During reconnect, the player follows its last known schedule while the SDK
retries and re-estimates the clock. If the same entry is still current
and the new timeline starts in the future, playback continues up to the
new deadline. A different queue entry invalidates the previous schedule,
even when it references the same song. A superseded membership or rejected
admission closes the client. A failed write can leave the outcome of an
action unknown. Reconcile with the next snapshot before asking to retry.

### Recover from a routing error (0.1.4 preview)

A WSS close with code 4014 means the node does not own the room. Code
4015 means the owner could not open the room state. The client keeps its
membership proof and pauses automatic socket retries in `Reconnecting`.
Continue calling `tick()`. Inspect `routeIssue()` for `WrongNode` or
`RoomUnavailable`. Ordinary transport failures still retry automatically.

Use the app's own trusted configuration to select an entry for the same
room service and owner. A storage failure may require waiting for repair
before retrying the same entry. Never use a URL from a close reason.
On the managed connectors set `onRouteIssue` before starting the client.
It fires once per rejection on the playback looper or main actor. Choose
a locally trusted authority and call `connection.retryRoute(endpoint)`
on Android or `try room.retryRoute(server: endpoint)` on iOS. Invalid
addresses leave the error pending.

For a custom transport, update its destination and call `retryRoute()` on
the client. This clears the issue once. The next eligible tick reconnects
after the existing backoff, without replaying commands. Leave the room
instead if no trusted route is available.

## Adapt a player

Implement two methods on the same executor. See the working
[Android adapter](android/README.md#use-roomclient) for asynchronous preparation.

| PlayerAdapter callback | App responsibility |
|---|---|
| `apply(target)` | Follow the latest target. A null target cancels pending work and stops audio. |
| `sample()` | Return the latest `PlayerSample` or null if no decoder is attached. Use the output position in milliseconds, corrected for output latency when available. |

1. Resolve `target.current.content` through a locally trusted provider. For
   `opensubsonic:home`, both accounts must map `home` to the same catalog and
   have access to the supplied song ID. Keep API keys and stream URLs local.
   Treat `entryId` as the queue identity. A repeated song is a new entry.
2. Preload `target.next` if practical. Disable local automatic advancement.
   Start the preloaded entry only when it becomes current.
3. Apply `target.seek` once, retaining it through asynchronous preparation.
   Keep paused and suspending targets silent. For playing targets set speed
   to `target.rate / 1_000_000.0`. The rate includes drift correction.
   Engines that cannot safely change speed continuously can use
   `target.nominalRate` for the host-selected speed and still follow seeks.
   Repeated targets update the same decoder. Avoid seeking on every tick.
4. Capture `generation` when starting decoder work. Return it with the
   position, readiness, optional continuous buffer end in milliseconds and
   end-of-track flag. Discard stale completions. Keep `ready` false during a
   seek, unavailable media or buffering. Set `ended` on actual completion.
   The host SDK requests the next entry once for a completed playhead.

Let any joined member suggest tracks. Enable `play()`, `pause()`, `seek`
(milliseconds), `skipNext()` and `setRate` (millionths) when `canControl()`
is true. This requires a synchronized host with a current, nonempty queue.
Render the target delivered by the SDK at the scheduled time. Applying the
announced snapshot immediately can start a track early.

## Shut down and verify

Stop the timer, call `leave()`, detach transport events, then release the
player and client. Close the Kotlin native handle with `close()` or `use`.
Avoid strong reference cycles between the client and the transport.

- [Kotlin](smoke/Consumer.kt) and [Swift](smoke/Consumer.swift) exercise both
  callback interfaces with deterministic fixtures.
- [Two-client WSS test](../crates/lmp-ffi/tests/web_interop.rs) exercises the
  TLS listener, admission, queue, group seek and membership recovery with
  simulated players. Run `cargo test --locked -p lmp-ffi --test web_interop`.
- For acoustic validation, measure actual output on both devices. See
  [media clock and output latency](../docs/media-clock.md).
