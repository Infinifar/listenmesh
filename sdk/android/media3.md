# Use Media3 ExoPlayer with ListenMesh

Give [Media3RoomPlayer](app/src/main/kotlin/Media3RoomPlayer.kt) exclusive
control of the local ExoPlayer engines you supply. Use the
[Android AAR](../README.md#android-aar)
and the `androidx.media3:media3-exoplayer` dependency shown in the
[smoke app](app/build.gradle.kts). The app owns the player, audio focus,
background service and media credentials.

Construct the adapter and drive the [room client](../room-client.md) on
`player.applicationLooper`.

## Stream from OpenSubsonic

Use the [OpenSubsonicMedia3 factory](app/src/main/kotlin/OpenSubsonicMedia3.kt)
from the development SDK. The published v0.1.3 AAR supports the custom
resolver below. To use this factory before the next release, build the
Android SDK and AAR together from the same checkout.

Map `home` to the [trusted library](README.md#connect-a-library) on each
device, then use that device's own account. Supply the song ID from the
signed-in catalog. For example, set up the following objects on Android's
main looper and keep them for the membership.

```kotlin
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import io.github.infinifar.listenmesh.RoomStatus
import io.github.infinifar.listenmesh.roomInviteLink
import io.github.infinifar.listenmesh.example.*

val music = OpenSubsonicAccount("https://music.example.com/navidrome", "home", myApiKey)
val streams = OpenSubsonicMedia3(music)
val engine = ExoPlayer.Builder(context)
    .setMediaSourceFactory(DefaultMediaSourceFactory(streams))
    .build()
val adapter = Media3RoomPlayer(engine, streams)
val connection = RoomConnection("wss://rooms.example.org:4433", "https://player.example.org",
    "demo", adapter)
connection.start()
val invitation = roomInviteLink("demo", "east", "home")

// In the user's add-to-room action after joining.
if (connection.client.status() == RoomStatus.JOINED) {
    connection.client.suggest(music.reference("song-42"))
}

// In a later host action, after the song is ready.
if (connection.client.canControl()) connection.client.play()

// On leave.
connection.close()
adapter.close()
streams.close()
engine.release()
```

The factory resolves a local MediaItem without network I/O. On each open
the loader checks the provider and `getSong` result, then POSTs `stream`
with `format=raw`. It keeps credentials out of media URIs, disables redirects
and rejects non-audio error responses. A seek can request a byte range.
If the server returns the complete track instead, the loader reads and
discards the prefix, which can delay distant seeks.

With Media3's default retry policy, denied access, missing tracks and
invalid byte ranges end the current load. After restoring access, call
`adapter.retry()` to request the track again. Temporary HTTP failures
such as 503 remain eligible for automatic retry.

Pass the same factory to the player and the adapter. The single-engine
constructor above cancels pending metadata and stream requests when the
room replaces or clears the current entry, including requests waiting for
response headers. `cancelPending()` leaves the factory reusable for
subsequent opens. Closing it cancels all transfers, rejects new opens and
stops resolving media items. Recreate the factory and player after signing
in with a different account.

## Preload one upcoming entry

With the development SDK you can opt into a second decoder when the device
has enough memory and decoder capacity. The original constructor still
uses one player and starts loading when the room advances.

For OpenSubsonic, replace the engine and adapter setup above with the
following code. Keep one stream factory per engine so cancelling a speculative
load cannot interrupt the current song. Both must use the same account.

```kotlin
val backupStreams = OpenSubsonicMedia3(music)
fun newPlayer(factory: OpenSubsonicMedia3) = ExoPlayer.Builder(context)
    .setMediaSourceFactory(DefaultMediaSourceFactory(factory))
    .build()
val first = newPlayer(streams)
val second = newPlayer(backupStreams)
val adapter = Media3RoomPlayer.withPreloading(
    player = first,
    standby = second,
    cancelLoad = { engine ->
        (if (engine === first) streams else backupStreams).cancelPending()
    },
    resolve = streams::mediaItem,
)
```

Both players must use the same application looper. The resolver builds
account-local media references. Either engine can open them. The standby
stays paused with one item. A changed or removed next entry cancels that
load. The room must make the exact entry current to promote it, including
two occurrences of the same song. A failed preload gets a foreground
attempt on promotion, including when the request was still buffering
during the swap. Send controls through the room client.

Bind your UI and media session to the current engine on its application
looper, then register for later swaps. For example, an app with a
`PlayerView` and a Media3 session on the main looper can use the following.

```kotlin
fun bind(engine: ExoPlayer) {
    playerView.player = engine
    mediaSession.setPlayer(engine)
}
bind(adapter.activePlayer)
adapter.onActivePlayerChanged = ::bind

// When detaching this UI.
adapter.onActivePlayerChanged = null
```

Notifications run on the application looper after the SDK returns from
its player callback. Multiple swaps in the same turn coalesce to the
current engine. Replacing or removing the listener cancels any queued
notification. Closing the adapter also detaches the listener.

On leave, close the connection and adapter, close both stream factories,
then release both players. Keep a single owner for the original player
references even after their roles swap.

## Recover audio focus

The application owns audio focus and routes focus callbacks onto the
playback looper. Call `adapter.setInterrupted(true)` on focus loss or
another playback interruption. The adapter pauses playback, discards the
standby and suppresses readiness and completion while the room continues
advancing. Keep the room and timer alive. If the app has permission to
resume, call `adapter.setInterrupted(false)`. The next room update
repositions the decoder using the latest target and respects any pause,
seek or track change that occurred during the interruption. Let the SDK
reconnect the same membership on network changes. A socket disconnect
alone does not mean the player lost focus.

## Supply an existing resolver

With a local map of song IDs to prepared `MediaItem` references, a resolver
can be as small as the following.

```kotlin
import androidx.media3.common.MediaItem
import androidx.media3.exoplayer.ExoPlayer
import io.github.infinifar.listenmesh.example.Media3RoomPlayer

fun bindPlayer(player: ExoPlayer, home: Map<String, MediaItem>): Media3RoomPlayer =
    Media3RoomPlayer(player) { track ->
        if (track.provider == "opensubsonic:home" && track.fingerprint == null)
            home[track.id]
        else null
    }
```

Build the map from the signed-in account's trusted catalog, with the same
`home` alias on both devices. Resolve synchronously from memory. Use a
Media3 data source to fetch protected streams with the listener's own
credentials. Never treat a room-provided ID as a URL or file path. Return
null for inaccessible tracks or unsupported fingerprints. The optional
`onError` callback reports each failed attempt once. With the development
SDK, call `adapter.retry()` on the player's looper after restoring access
to a failed track. It resolves that entry at the latest room position.
A true return means the player started a new attempt. Check the room's
readiness before starting playback.

Pass the adapter as the client's `player`. The adapter gives each engine a
single item and disables repeat. The room decides when to advance,
including when the next entry is another copy of the same song. Route media
controls through the room client and post listener events to its looper
to avoid reentrant calls. This adapter reads ExoPlayer's content position
and buffered position. Speaker latency needs independent measurement.

When leaving, stop room events, call `client.leave()`, close the client,
then call `adapter.close()`. The app can reuse or release the empty player.
The [instrumentation test](app/src/main/kotlin/Media3Smoke.kt) uses a local
synthetic WAV to check preparation, speed, overlapping seeks, completion,
repeated entries, unsupported tracks and cleanup. Its HTTP fixture exercises
range fallback, short final ranges, exact EOF, cancellation before
registration and while waiting for headers, and permission errors.
Two decoders exercise blocked preload replacement, repeated entries,
promotion during buffering, engine notifications, track changes during
focus loss, resynchronization and cleanup. The
[paired test](app/src/main/kotlin/RoomPairSmoke.kt) plays from the same
two-account catalog on MediaPlayer and ExoPlayer.
