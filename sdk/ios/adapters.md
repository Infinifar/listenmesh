# Join a room with AVPlayer on iOS 14+

Build and link the [Swift package](../README.md#swift). The package includes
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

An unready sample alone cannot distinguish buffering from a failed item.
Observe the current item's `status` and `AVPlayerItemFailedToPlayToEndTime`
in the app to surface loading or decoding failures. Ignore callbacks for
replaced items. A failed item does not automatically advance the room queue.

The adapter follows the current queue entry and reports player time, buffer
coverage and completion. The app owns audio focus, AVAudioSession setup,
background execution and any output-latency calibration. The iOS smoke app
checks endpoint validation, item replacement, unavailable media and cleanup.
