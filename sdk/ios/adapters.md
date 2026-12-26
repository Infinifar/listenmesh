# Join a room with AVPlayer on iOS 14+

Use Xcode 16.4 and Apple Swift 6.1.2 or later to add the
[binary Swift package](../README.md#ios-swift-package). The package includes
`WebSocketRoom` and `AVRoomPlayer`. Use the main actor for both. Give the
adapter exclusive control of a dedicated AVPlayer during the membership.

```swift
import AVFoundation
import ListenMesh

@MainActor
func joinRoom(player: AVPlayer, localTracks: [String: URL],
              onError: @escaping (Error) -> Void) throws -> WebSocketRoom {
    let adapter = AVRoomPlayer(player: player) { track in
        guard track.provider == "opensubsonic:home", track.fingerprint == nil,
              let url = localTracks[track.id], url.isFileURL else { return nil }
        return AVPlayerItem(url: url)
    }
    let id = try clientIdFromBytes(bytes: Data((0..<16).map { _ in UInt8.random(in: 0...255) }))
    let room = try WebSocketRoom(server: "wss://room.example:4433",
                                 origin: "https://player.example",
                                 room: "demo", clientId: id, player: adapter,
                                 onError: onError)
    try room.start()
    return room
}
```

Use a trusted WSS authority and the exact HTTPS origin configured on the
[room listener](../../web/README.md). Both values omit paths and trailing
slashes. For a protected room, pass the private 32-byte `joinToken` after
`clientId`. The connector uses an ephemeral URLSession, verifies the
negotiated `lmp.v0` subprotocol, rejects redirects and drives the SDK timer.

Retain the returned room. Use `room.client.status()`, `snapshot()` and
`canControl()` for the UI, and send [playback commands](../room-client.md)
through `room.client`. Keep all calls on the main actor, including calls
through a saved client reference. A socket or player callback on another
queue can trigger a runtime precondition failure. Call `try room.leave()`
before releasing the room.
Use a weak capture when an error handler refers to the room's owner.

The example maps trusted, cached tracks by song ID. To stream, return a fresh
AVPlayerItem backed by the signed-in app's media URL or resource loader. Keep
the resolver fast and nonblocking. Check the library alias and permissions
locally. Treat an unavailable track as unready by returning nil. Never open
a URL supplied by a room member.

## Recover a failed track

Keep a reference to the adapter if your app offers a retry action. Assign
`adapter.onFailure` before starting the room. It receives the queue entry
and one of these reasons on the main queue, once per failed attempt.

| Reason | Recovery |
|---|---|
| `.unavailable` | The resolver returned nil. Restore access to the track before retrying. |
| `.itemFailed` | Loading or playback failed. Refresh the source and call `adapter.retry()`. |
| `.playerFailed` | The [player itself failed](https://developer.apple.com/documentation/avfoundation/avplayer/status-swift.property). Give the app a fresh AVPlayer and call `adapter.retry(replacingPlayer: newPlayer)`. |

The adapter keeps the latest room target while it waits. Each retry calls
the resolver again, then seeks to the current room position. A true return
value means a retry started. Wait for readiness before treating it as
successful. Avoid unconditional retries inside the callback. Check the
active entry before retrying after a long account refresh. Leaving the room
or changing entries cancels pending work.

Buffering does not raise a failure. A failed attempt returns no sample
and cannot advance the room queue. Natural completion reports `ended`
until a new timeline or queue entry arrives. RoomClient handles host
advancement. Do not also skip from an AVPlayer notification.

The adapter follows the current queue entry and reports player time, buffer
coverage and completion. The app owns audio focus, AVAudioSession setup,
background execution and any output-latency calibration. The iOS smoke app
plays a local silent WAV through AVPlayer. It checks missing-file recovery,
replacement after an interrupted play, stale events, natural completion,
replay, unavailable media and cleanup.
