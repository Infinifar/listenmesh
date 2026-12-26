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
    let room = try WebSocketRoom(server: "wss://rooms.example.org:4433",
                                 origin: "https://player.example.org",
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

## Stream from Navidrome or OpenSubsonic

The development SDK adds `OpenSubsonicAccount` after v0.1.3. Use a build
that includes this adapter. The original v0.1.3 download supports the custom
resolver above.

Configure the music origin locally, including any reverse proxy prefix and
omitting `/rest`. The server must support HTTPS, API keys and form POST.
Map the `home` alias on both devices to the same trusted Navidrome catalog.
Each device uses its own key from private storage. A matching alias alone
cannot identify the server or prove access to the same recording.

```swift
@MainActor
func joinLibrary(player: AVPlayer, localKey: String, invitation: String,
                 onError: @escaping (Error) -> Void) throws -> (WebSocketRoom, AVRoomPlayer) {
    let music = try OpenSubsonicAccount(server: "https://music.example.com/navidrome",
                                        library: "home", apiKey: localKey)
    let roomName = try roomFromInvite(link: invitation, service: "east", library: "home")
    let adapter = AVRoomPlayer(player: player) { music.item(for: $0) }
    let id = try clientIdFromBytes(bytes: Data((0..<16).map { _ in UInt8.random(in: 0...255) }))
    let room = try WebSocketRoom(server: "wss://rooms.example.org:4433",
                                 origin: "https://player.example.org", room: roomName,
                                 clientId: id, player: adapter, onError: onError)
    try room.start()
    return (room, adapter)
}
```

For example, share `try roomInviteLink(room: "demo", service: "east", library: "home")`.
Once connected, the device choosing the song calls
`try room.client.suggest(content: music.reference(songID: "song-42"))` using
its account and a song ID from its own library. The other device follows
the queue automatically. Retain the account in the app if it can add songs.

The resolver rejects foreign aliases and unsupported fingerprints locally.
It verifies the exact song ID via `getSong` before requesting raw audio.
An AVFoundation resource loader issues authenticated byte-range requests
on demand. The room receives the track ID and library alias. Only the configured
music server receives the key in a POST body. It refuses redirects and uses an ephemeral session without
cookies or persistent caching. Leave `protocolClasses` at its default unless
all supplied handlers are trusted to see the key.

Use a codec AVPlayer can decode. A partial response needs a matching
`Content-Range` with the full size. A server returning the entire file must
include its byte count. Such a server may have to send the prefix again
on a seek. An HTTP error, a denied lookup or a malformed audio response
leaves the item unready. To refresh credentials before retrying, have
the resolver read the current account from the app each time it is called.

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

The simulator also checks an authenticated silent WAV through a private
URLProtocol fixture. It denies one account, verifies that no stream was
requested, then retries with another key. The fixture withholds seconds
15–30 of a 60-second track while AVPlayer plays the beginning and seeks
to second 45. The checks run against both source and binary SDKs and
require no live music service.
