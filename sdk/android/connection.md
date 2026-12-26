# Connect an Android player over WSS

[Install the AAR and its dependencies](../README.md#android-aar) and add the
INTERNET permission. The AAR includes [RoomConnection](app/src/main/kotlin/RoomConnection.kt)
under `io.github.infinifar.listenmesh.example`.

Construct the connection and your [player adapter](README.md#use-roomclient)
on the same playback looper. Keep a strong reference until you close it.
The configured Origin must match the [serve-web listener](../../web/README.md)
exactly. Use a trusted WSS endpoint consisting of the scheme, host and
optional port. The SDK builds the room path.

```kotlin
import io.github.infinifar.listenmesh.RoomStatus
import io.github.infinifar.listenmesh.example.RoomConnection

val connection = RoomConnection(
    endpoint = "wss://rooms.example.org:4433",
    origin = "https://player.example.org",
    room = "demo",
    player = player,
    onStatus = { status -> showRoomState(status) },
    onError = { message -> showConnectionError(message) },
)
connection.start()

// User adds a track from their own signed-in catalog.
val client = connection.client
if (client.status() == RoomStatus.JOINED) client.suggest(music.reference(songId))

// A later host action, once the queue and clock are ready.
if (client.canControl()) client.play()

// Leave the room before releasing the player or quitting its looper.
connection.close()
player.close()
```

Call the action handlers on the playback looper. Report command failures
to the user and reconcile with `client.snapshot()` before retrying. The
connection drives the 50 ms timer and reconnects automatically. Keep the
same instance through `RECONNECTING`. Use `onStatus` for transient socket
loss. `onError` reports protocol errors and abnormal terminal closes.
On `CLOSED`, release it with
`connection.close()` and create a new instance to join again. The app owns
the player, audio focus and background playback.

For a protected room, pass `joinToken` as 32 bytes loaded from private
storage. Never put it in a URL. Pass a dedicated `http` client if the
room uses a private CA. Keep TLS certificate and hostname checks enabled.
The connector disables redirects, cookies, origin authentication and
interceptors, requires `lmp.v0` and rejects text and binary messages above
256 KiB. OkHttp assembles each message before the callback checks its size.
