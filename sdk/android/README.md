# Android playback with OpenSubsonic and Navidrome

Use this example inside a player that already connects to a ListenMesh room.
ListenMesh carries the queue, playback state and room time. Each phone gets
the audio directly from the music server using its own account.

## Connect a library

1. Build the [Kotlin SDK for Android](../README.md#kotlin). Copy
   [OpenSubsonicAccount.kt](app/src/main/kotlin/OpenSubsonicAccount.kt),
   [StreamingSource.kt](app/src/main/kotlin/StreamingSource.kt) and
   [RoomPlayer.kt](app/src/main/kotlin/RoomPlayer.kt) into the app. Add
   `android.permission.INTERNET` to the manifest. The player uses Android
   `MediaPlayer` and `MediaDataSource` on API 23 or higher.
2. Choose a trusted HTTPS server with OpenSubsonic `apiKeyAuthentication`
   and `formPost`. For Navidrome 0.65.0, create a player under the signed-in
   account and generate its API key. Keep the key in local protected storage.
   Each listener needs access to the song.
3. Map the same library alias on both phones to the same server and catalog.
   For example, both use `home` for the same Navidrome instance. The alias
   is an agreement between users. Two unrelated servers may reuse song IDs.
   A room message cannot set the local server address or provide credentials.

```kotlin
import io.github.infinifar.listenmesh.*
import io.github.infinifar.listenmesh.example.*

val music = OpenSubsonicAccount("https://music.example.com/navidrome", "home", myApiKey)
val suggestion = ClientMessage.Suggest(Suggest(music.reference(songId), 1u))
// Send the suggestion in a ClientEnvelope for the current epoch and revision.
```

The content reference contains `opensubsonic:home` and the opaque song ID.
The adapter checks the alias and `getSong.view` response before requesting
`stream.view` with `format=raw`. It sends the key only in POST bodies and
rejects redirects, unsupported fingerprints and non-audio responses. The
loopback HTTP exception in the smoke app is for the fixture server.

## Drive playback

Use one playback looper, preferably a dedicated `HandlerThread`. Supply
the same local clock and estimator used by your connection's probes. The
transport callback should enqueue the encoded envelope without blocking.

```kotlin
val player = RoomPlayer(
    context.cacheDir, music, localClock, roomClock,
    send = { envelope -> transport.enqueue(encodeClientEnvelope(envelope)) },
    onError = { message -> showPlaybackError(message) },
    onEnded = { entryId ->
        val current = currentRoom()
        if (current.host == myId && current.queue.firstOrNull()?.entryId == entryId) {
            sendIntent(Intent(PlayAction.SkipNext, null))
        }
    }
)
player.update(epoch, revision, snapshot)
// On disconnect, before releasing the clock objects
player.close()
roomClock.clear()
```

Feed each accepted Welcome or Resync and subsequent reduced state into
`update`. Pass the envelope epoch and revision. For timeline changes, retain
the current queue. If a queue delta changes the head, wait for its matching
timeline or request a Resync before playing the replacement. Recreate the
player on reconnect. The application owns the transport, membership, clock
probes, audio focus and background playback lifecycle. The snippet's
`currentRoom` and `sendIntent` are app callbacks. Only the host should send
one SkipNext for an ended queue entry, using the current epoch and revision.

Two workers fetch the first two entries into separate app-private files.
The file names are unlinked after opening. Each decoder can read the
downloaded prefix or wait for a requested range. Seeking far ahead may wait
for the forward download. A decoder that needs the file trailer may wait
until the whole track arrives. Each source is limited to 128 MiB and the
device must support the original format.

At the timeline anchor the player projects the expected position with
`positionAt`, applies playback speed, and uses `PlaybackDriftController` for
correction. Group seek readiness waits for the local seek to complete.
The example uses `MediaPlayer.currentPosition` for feedback. For a calibrated
output clock, use a renderer that exposes device timestamps and output delay
as described in [Media clock](../../docs/media-clock.md).
`bufferedUntil` stays unknown until the full stream and its duration are
available. The next decoder can be promoted only when the room advances to
its queue entry. If preloading fails, the player retries once when that entry
becomes the head. Natural completion comes from the decoder, even when the
projected position reaches the nominal duration first. Delayed completion
events during a pause or seek and those from replaced decoders are ignored.
When a stopped player joins or resumes at or beyond a known end time, it
reports completion once without replaying the track.

## Run the checks

Follow the [SDK test prerequisites](../README.md#run-the-language-tests) and run
these commands from the checkout root.

```sh
python3 -B sdk/build.py --android
python3 -B sdk/android/smoke.py
```

[PlayerSmoke.kt](app/src/main/kotlin/PlayerSmoke.kt) starts a loopback HTTP
fixture with synthetic WAV tracks. It checks the form fields, verifies
that playback advances while the server holds back 512 KiB, and tests
scheduled start, group seek, readiness, 1.25× playback of the prepared second
track, natural and stale completion events, recovery from a failed preload
and rejection of an unrelated library. The second stream omits Content-Length. The checks
observe player position and state. They do not measure speaker-to-speaker
latency.
