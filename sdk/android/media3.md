# Use Media3 ExoPlayer with ListenMesh

Give [Media3RoomPlayer](app/src/main/kotlin/Media3RoomPlayer.kt) exclusive
control of one local ExoPlayer. Use the [Android AAR](../README.md#android-aar)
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
val adapter = Media3RoomPlayer(engine, resolve = streams::mediaItem)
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
streams.close()
adapter.close()
engine.release()
```

The factory resolves a local MediaItem without network I/O. On each open
the loader checks the provider and `getSong` result, then POSTs `stream`
with `format=raw`. It keeps credentials out of media URIs, disables redirects
and rejects non-audio error responses. A seek can request a byte range.
If the server returns the complete track instead, the loader reads and
discards the prefix, which can delay distant seeks. Closing the factory
cancels outstanding calls, including requests waiting for headers. Recreate
the factory and player after signing in with a different account.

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

Pass the adapter as the client's `player`. The adapter replaces the playlist
with a single item and disables repeat. The room decides when to advance,
including when the next entry is another copy of the same song. Route media
controls through the room client and post listener events to its looper
to avoid reentrant calls. This adapter reads ExoPlayer's content position
and buffered position. It does not preload the next entry or measure speaker
latency.

When leaving, stop room events, call `client.leave()`, close the client,
then call `adapter.close()`. The app can reuse or release the empty player.
The [instrumentation test](app/src/main/kotlin/Media3Smoke.kt) uses a local
synthetic WAV to check preparation, speed, overlapping seeks, completion,
repeated entries, unsupported tracks and cleanup. Its HTTP fixture exercises
range fallback, cancellation, malformed ranges and permission errors. The
[paired test](app/src/main/kotlin/RoomPairSmoke.kt) plays from the same
two-account catalog on MediaPlayer and ExoPlayer.
