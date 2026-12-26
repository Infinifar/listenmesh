# Listening together with OpenSubsonic and Navidrome

The room selects a track and shares its playback timeline. Each player contacts
the music server using its own account. The room server needs no music server
credentials, media proxy, plugin or access to the files.

## Pair an Android player and an iPhone

The [Media3](../sdk/android/media3.md#stream-from-opensubsonic) and
[AVPlayer](../sdk/ios/adapters.md#stream-from-navidrome-or-opensubsonic)
examples use the development SDK. The original v0.1.3 binaries support
app-supplied resolvers. Install a recent build of each SDK for the new
authenticated stream loaders.

1. Start a [WSS listener](../web/README.md) with room `demo`. Configure
   the trusted room service alias `east` on both devices with the same
   authority and allowed Origin. For a protected room distribute the
   admission token privately. Keep it separate from the music keys.
2. Assign `home` to the same trusted catalog on each player. Sign in as
   two ordinary users with access to the first track. Test that a second
   track restricted to one user remains unavailable to the other. Ask
   the listener to select a trusted library if the mapping is unknown.
3. Connect the Android app, share the invitation from the Kotlin sample,
   queue a song from the local catalog and play it. Open the invitation
   with the Swift sample while playback is in progress. The iPhone should
   start near the current room position using its own music account.
4. Seek with the host, pause and resume. Add a second song twice. Let
   the first song end naturally. Both phones should follow each queue
   entry once, including the repeated ID. Leave and repeat in a fresh
   room with the iPhone joining first.
5. Record SDK versions, player and OS, queue entry IDs, readiness,
   command order, playback positions and any recovery delay from both
   participants. Keep raw socket frames, signed URLs, keys and token
   files out of the report. Measure audible skew separately.

The [automated Android pair](navidrome-fixture.md#two-players-in-a-live-room)
and the iOS simulator check different parts of this scenario. Only a
shared session exercises Android and iOS together.

## Try it with Navidrome

Use the [browser demo](../web/README.md) and `lmp serve-web` from this checkout.
Use a trusted copy of the demo page. The native CLI's `--audio` option takes a
local file path. A music server URL belongs in the browser's **Music server URL**
field.

1. Make the same song available to two users on one Navidrome instance.
   Each user creates a separate key under **Players & API keys** in the
   [Navidrome user menu](https://www.navidrome.org/docs/developers/subsonic-api/).
   Use ordinary accounts and revoke test keys after the demo.
2. Have both users join the same ListenMesh room and expand **OpenSubsonic /
   Navidrome**. The first member is the host. Enter each user's own key.
   Choose the same alias, for example `friends`, for this particular library.
3. On the host, enter the track's exact OpenSubsonic song ID, click **Load
   song**, then **Add to queue**. Use a song returned by your music app's
   catalog, for example `subsonic-response.searchResult3.song[0].id` from a
   [search3](https://opensubsonic.github.io/docs/endpoints/search3/) response.
   Album IDs, titles and share links identify different things.
4. On the listener, leave **Song ID** empty and click **Load song**. The page
   uses the room's current track. When the status shows **2 ready**, the host
   clicks **Play**. Try **Set speed**, **Pause** and **Seek**.
5. Enter a second ID and click **Queue another song**. Both players should
   show **Buffered next** once the second decoder can play. Click **Next** or
   let the current track finish. Neither device has to load the second song
   manually. On Android, see the [Kotlin player example](../sdk/android/README.md).

| Setting | Host at home | Listener away from home |
|---|---|---|
| Music server URL | `https://music.home.example/music` | `https://music.example.org/music` |
| Shared library alias | `friends` | `friends` |
| Music API key | Host's private key | Listener's private key |
| Song ID | ID returned by Navidrome | Leave empty |

The example URLs must route to the **same catalog**. When two installations
use different song ID namespaces, give them different aliases. The alias is
a local agreement and cannot prove that two servers host the same recording.
Only enter keys on a trusted page and verify the server URL before loading.
The page clears the key on leave and does not save it to browser storage.

## Connect another OpenSubsonic player

The [adapter](../web/opensubsonic.mjs) requires
[API key authentication](https://opensubsonic.github.io/docs/extensions/apikeyauth/)
and [HTTP form POST](https://opensubsonic.github.io/docs/extensions/formpost/).
For servers with different authentication, keep the app's own authenticated
music client and use the same track mapping. A browser needs HTTPS, except
on loopback, and a music server that permits the page origin via CORS.
Include any reverse proxy prefix in the base URL and omit `/rest`.

This example runs as a module next to the demo's JS files. Supply local
settings and a joined `RoomClient` from the app.

```js
import { OpenSubsonic } from "./opensubsonic.mjs";

const music = new OpenSubsonic({
    server: "https://music.example.org/music",
    library: "friends",
    apiKey: deviceSettings.apiKey,
});

// Call on the device choosing the song.
function addSong(client, selectedSong) {
    return client.suggest(music.reference(selectedSong.id));
}

// Call on each device once the room confirms the queue head.
async function openCurrent(client, signal) {
    const track = client.snapshot?.queue[0];
    if (!track) return null;
    const response = await music.open(track, { signal });
    if (client.snapshot?.queue[0]?.entry !== track.entry) {
        await response.body?.cancel();
        return null;
    }
    return response.body; // ReadableStream of original audio
}
```

### Browser playback

[RemotePlayer](../web/remote.mjs) keeps one decoder for the current entry and
one for the next entry. It reuses the prepared decoder only if the room entry
number, provider and song ID match. Replacing an entry or leaving the room
cancels its fetch. Two consecutive plays of the same recording have distinct
entry numbers. Only the host sends `SkipNext` after the decoder signals the
end of playback. Room delivery and decoder startup can introduce a short gap.

[The page](../web/stream.mjs) transfers each authenticated response body to
a [service worker](../web/stream-worker.mjs) through a private message port.
The browser plays an opaque same-origin URL. The worker handles only audio
requests under `.listenmesh-audio/` for the requesting tab. It never receives
the key and does not write to Cache Storage. If another application controls
the page, the demo leaves its worker alone.

For progressive playback use a browser with transferable streams, a supported
audio format and a server that supplies the raw byte length in `Content-Length`
or `getSong.song.size`. The demo uses a complete download as a fallback when
these streaming APIs or a byte count are unavailable. Some codecs require a
file trailer before they can play. Seeking outside the buffer works best if
the server honors single byte ranges on POST. A server returning the whole
file may require another forward download up to the target. If autoplay is
blocked, interact with the page and click **Load song** again.

Readiness follows the continuous buffered range containing the room target.
The player waits for 350 ms of data or the end of the file. It reports
buffering when that range is missing or a seek is in progress. A prefetched
entry cannot report readiness for the current song.

### Other players

For progressive playback in a music app, feed `response.body` to a streaming
decoder. Cancel outdated loads on a queue-head change. Check the entry ID again
before reporting readiness. Send `SetReady` with the buffered end position in
milliseconds once playback at the target is possible. Project the timeline
against the room clock when data is ready, including for late joins. The raw
stream returns the original media, so implement seeking in the player.
See [group seek](protocol.md#65-group-seek-suspension).

### Rust room integration

An app using `lmp-core` can build the same proposal and resolve an incoming
reference against the configured library. The app keeps the private base URL
and credentials in its music client.

```rust
use lmp_core::message::{ClientMessage, Content, Suggest};

const LIBRARY: &str = "opensubsonic:friends";

fn propose(song_id: &str) -> ClientMessage {
    ClientMessage::Suggest(Suggest {
        track: Content {
            provider: LIBRARY.into(),
            id: song_id.into(),
            duration_hint: None,
            fingerprint: None,
        },
        client_seq: 0,
    })
}

fn local_song_id(track: &Content) -> Option<&str> {
    (track.provider == LIBRARY && !track.id.is_empty() && track.fingerprint.is_none())
        .then_some(track.id.as_str())
}

if let ClientMessage::Suggest(mut song) = propose("8b42") {
    assert_eq!(local_song_id(&song.track), Some("8b42"));
    song.track.provider = "opensubsonic:other".into();
    assert_eq!(local_song_id(&song.track), None);
}
```

Pass `propose(song_id)` to `QuicSession::send`. For the current queue entry,
call `local_song_id(&entry.content)`. On a mismatch, stay unready and ask the
user to select the right library. Never use a room-supplied host for requests.

### Requests on each device

Both requests are form-encoded POSTs with `c=ListenMesh`, `v=1.16.1`,
`f=json`, the local `apiKey` and the unmodified `id`. Omit username, password
and token fields. Redirects are disabled to keep the key on the configured server.

| Endpoint below the base URL | Check |
|---|---|
| [`rest/getSong.view`](https://opensubsonic.github.io/docs/endpoints/getsong/) | Require a successful HTTP response, `subsonic-response.status == "ok"` and an exact `song.id` match. |
| [`rest/stream.view`](https://opensubsonic.github.io/docs/endpoints/stream/) | Add `format=raw`. Reject HTTP failures and JSON or XML error documents before decoding audio. |

An HTTP 200 response can still carry an API error. For error 44 check the
device's API key. For inaccessible songs check the user's library permissions.
Keep keys, signed URLs, request bodies and audio bytes out of room messages and logs.

## Repeat the browser test

Build `lmp-cli`, then run `bash tools/test_web_browser.sh` with Chrome installed.
The test starts an isolated room and an OpenSubsonic fixture. Two Chromium
instances request the same track with distinct keys, play, seek and change
speed before the response finishes. They then reuse the prefetched next
entry and observe its natural end. No live account is required. This checks
playback scheduling. Acoustic skew requires a [separate recording](../web/README.md#loopback-verification).
