# Android playback with OpenSubsonic and Navidrome

Use [RoomConnection](connection.md) to handle the WebSocket and timer with
this MediaPlayer adapter. For ExoPlayer, see [Media3 streaming](media3.md#stream-from-opensubsonic).
The examples below also cover custom connections.
ListenMesh carries the queue, playback state and room time. Each phone gets
the audio directly from the music server using its own account.

## Connect a library

1. [Install the AAR](../README.md#android-aar) and grant the app
   `android.permission.INTERNET`. The AAR includes `OpenSubsonicAccount`,
   `StreamingSource` and `RoomPlayer`. Remove any copies of those source
   files from the app. The adapter uses Android `MediaPlayer` and
   `MediaDataSource` on API 23 or higher.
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
val track = music.reference(songId)
```

The content reference contains `opensubsonic:home` and the opaque song ID.
The adapter checks the alias and `getSong.view` response before requesting
`stream.view` with `format=raw`. It sends the key only in POST bodies and
rejects redirects, unsupported fingerprints and non-audio responses. The
loopback HTTP exception in the smoke app is for the fixture server.

## Use RoomClient

With the 0.1.3 SDK, construct the adapter on a playback looper
such as a dedicated `HandlerThread`. Supply an app-owned `RoomTransport`
and follow the [socket contract](../room-client.md#connect-the-socket).
Post the socket events, timer and user actions to the same looper.

```kotlin
val id = clientIdFromBytes(ByteArray(16).also { java.security.SecureRandom().nextBytes(it) })
val player = RoomPlayer(context.cacheDir, music) { message -> showPlaybackError(message) }
val client = RoomClient("demo", id, null, transport, player)
client.start()

// From a recurring timer, about every 50 ms
client.tick()

// When a joined user selects a track
client.suggest(track)

// On a host play request, after the server confirms the queue
if (client.canControl()) client.play()

// On exit, after stopping the timer
client.leave()
client.close()
player.close()
```

Handle client errors and disconnects as described in the [SDK guide](../room-client.md).
Retain the same player and client across retries. The adapter supplies
position and readiness samples and accepts playback targets. The SDK sends
readiness and host advancement requests. Use this constructor without
calling `update`. The app manages audio focus and background playback.

## Drive playback manually

For an existing connection that already reduces room snapshots, use the
other constructor on one playback looper. Supply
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

## Buffering and playback

Two workers fetch the first two entries into separate app-private files.
The file names are unlinked after opening. Each decoder can read the
downloaded prefix or wait for a requested range. Seeking far ahead may wait
for the forward download. A decoder that needs the file trailer may wait
until the whole track arrives. Each source is limited to 128 MiB and the
device must support the original format.

In manual mode the player uses `positionAt` and `PlaybackDriftController`.
In SDK mode `RoomClient` supplies the projected position and corrected rate. Group seek readiness waits for the local seek to complete.
On API 23, repeated calls to `MediaPlayer.setPlaybackParams` can stall the
playback looper during correction. The adapter follows the host's nominal
speed and still applies corrective seeks on this version. Later versions
also apply the SDK's short-term speed corrections.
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

When a prepared stream starts less than 220 ms from its target and the
download is still in progress, the adapter starts playback before applying
drift corrections. Seeking first can block on decoder read-ahead.

When driving snapshots manually, a scheduled start within the first 220 ms
of a track also uses this behavior if the first tick is less than 500 ms
late and the decoder is still at zero. While the downloaded prefix stays
unchanged, playback can advance with a temporary offset. Correction resumes
when more bytes arrive or the download finishes. A new timeline takes
priority. Larger initial offsets and suspended group seeks still require
positioning before playback.

## Run the checks

Follow the [SDK test prerequisites](../README.md#run-the-language-tests) and run
these commands from the checkout root.

```sh
python3 -B sdk/build.py --android
cargo build --locked -p lmp-cli
python3 -B sdk/android/smoke.py --room-server target/debug/lmp
```

The paired check runs MediaPlayer and ExoPlayer on separate emulators.
Each uses a different test account on the [same fixture catalog](room_music.py)
over an ADB loopback connection. A private song and a forbidden song check
account permissions. A range read checks the WAV signature. The server
withholds the final 512 KiB until both players advance beyond 1.2 seconds.
Run the same check with `--aar` to verify the minified app.
The guest suggests a queue entry after starting playback and another
after the shared seek. The host waits for each confirmation before
advancing the test. After comparing paused positions, the host seeks near
the end. Both players must render two successive entries of the same song
in the correct order. They then switch roles in a fresh room. The previous
host now joins after the new host has started playback.

Set `NAVIDROME_BIN` to run these same checks against an
[isolated Navidrome instance](../../docs/navidrome-fixture.md). Omit
`--room-server` for single-device checks only.

[PlayerSmoke.kt](app/src/main/kotlin/PlayerSmoke.kt) starts a loopback HTTP
fixture with synthetic WAV tracks. It exercises both control paths, checks the form fields, verifies
that playback advances while the server holds back 512 KiB, and tests
scheduled start, group seek, readiness, 1.25× playback of the prepared second
track, natural and stale completion events, recovery from a failed preload
and rejection of an unrelated library. The second stream omits Content-Length. The checks
observe player position and state. They do not measure speaker-to-speaker
latency.
