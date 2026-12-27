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
send HTTP 200 with a known Content-Length. An unknown-length response
is unsupported. The server may have to send the prefix again
on a seek. A read starting at or beyond a nonempty track's end finishes
without data when HTTP 416 reports `Content-Range: bytes */N` or HTTP 200
confirms the full length. A 416 for an in-bounds read, an inconsistent
size, a denied lookup or a malformed audio response
leaves the item unready. To refresh credentials before retrying, have
the resolver read the current account from the app each time it is called.
On sign-out or account changes, close the room and release the current
and preloaded AVPlayerItems, including any cached copies owned by the app.
Each item retains its resource loader and the account used to create it.
Create new items with the new account.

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

## Prepare the next item

The development SDK lets the app opt into speculative loading on the main
actor. Set `adapter.preloadsNextItem = true` if the listener permits additional
media requests. The default is off. A resolver must return a fresh item with
its own asset for every request, even for two copies of the same song.

The adapter probes one next asset for playability, tracks and duration.
AVFoundation controls how many bytes it needs. The item stays off the player
and never reports readiness. The adapter reuses it only when the room promotes
that exact queue entry. A failed or unavailable probe gets another resolution
attempt on promotion. Replacing the hint, leaving, interrupting playback or
setting `adapter.preloadsNextItem = false` cancels speculative work. Disable
preloading before switching accounts or revoking access. Recreate the
membership with the new account before playing more content.

## Resume after an interruption

The host app owns `AVAudioSession` and decides if background playback is
permitted. Keep one interruption token per adapter. Forward session events
to the main actor. The following example assumes the app already mapped
the notification type and `.shouldResume` option.

```swift
@MainActor
final class PlaybackInterruption {
    private var token: UUID?

    func began(_ adapter: AVRoomPlayer) {
        token = adapter.suspendPlayback()
    }

    func ended(_ adapter: AVRoomPlayer, mayResume: Bool) throws {
        guard mayResume, let current = token else { return }
        try AVAudioSession.sharedInstance().setActive(true)
        if adapter.resumePlayback(after: current) { token = nil }
    }
}
```

Call `began` on an incoming call or before suspending playback by local
policy. Locking the screen alone does not require suspension if the app has
permission to keep playing. When an interruption ends, check both the
system's recommendation and the listener's intent. If either disallows a
restart, retain the token until the user explicitly chooses to resume.
For asynchronous audio-session activation, capture the token at the start
of the attempt. A newer interruption invalidates it.

When switching items, suspending or leaving, the adapter cancels any
`OpenSubsonicAccount` transfers for the detached item, even if the app
retains that item. Return a fresh item on each resolution. The app owns
the lifecycle of its own custom network loaders.

Suspension detaches the decoder, returns no sample and leaves the room's
timeline running independently. Reactivation waits for the next SDK tick
to resolve the latest entry and align to its current position. A paused
room stays paused. A media failure still requires an explicit retry. Leave
the room if the account changes while playback is interrupted.

The simulator tests invoke these lifecycle hooks directly. They check
pending network cancellation, repeated songs, late callbacks, overlapping
interruptions and alignment to a newer position. Real telephony, background
entitlements, Bluetooth routing and speaker latency require device tests.
