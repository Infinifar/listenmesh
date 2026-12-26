# Use Media3 ExoPlayer with ListenMesh

Give [Media3RoomPlayer](app/src/main/kotlin/Media3RoomPlayer.kt) exclusive
control of one local ExoPlayer. Use the [Android AAR](../README.md#android-aar)
and the `androidx.media3:media3-exoplayer` dependency shown in the
[smoke app](app/build.gradle.kts). The app owns the player, audio focus,
background service and media credentials.

Construct the adapter and drive the [room client](../room-client.md) on
`player.applicationLooper`. With a local map of song IDs to prepared
`MediaItem` references, a resolver can be as small as the following.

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
`onError` callback reports a failure once per failed entry.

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
repeated entries, unsupported tracks and cleanup.
