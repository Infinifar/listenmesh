# Test two OpenSubsonic accounts with Navidrome

This opt-in integration test starts a disposable [Navidrome 0.65.0](https://github.com/navidrome/navidrome/releases/tag/v0.65.0)
server. It requires Python 3.11+, the Navidrome executable and a
loopback interface. The WAV fixture requests raw audio and needs no transcoder.
Run it on a trusted, isolated machine. It takes no personal credentials or music directory.

On Linux x86-64, download the official
[tar archive](https://github.com/navidrome/navidrome/releases/download/v0.65.0/navidrome_0.65.0_linux_amd64.tar.gz)
into a new temporary directory. From the repository root, set `dist` to the
absolute path of that directory. Verify the archive before extracting it.

```sh
(
  set -e
  cd "${dist:?Set dist to the directory containing the archive}"
  echo '27a0509daa301c42a8e2b72acbec5152ac549b53f34f882eb48354c68ee7a3e8  navidrome_0.65.0_linux_amd64.tar.gz' | sha256sum -c -
  tar -xzf navidrome_0.65.0_linux_amd64.tar.gz navidrome
) &&
NAVIDROME_BIN="$dist/navidrome" python3.11 -B tools/test_navidrome_fixture.py -v
```

For offline GitLab jobs, cache the executable as
`$HOME/.cache/listenmesh/navidrome-0.65.0` or set `NAVIDROME_BIN`.
The [CI wrapper](../tools/ci_navidrome.sh) checks its SHA-256 before
use and downloads the pinned archive only if neither is supplied.

The [fixture](../tools/navidrome_fixture.py) starts a new server on
`127.0.0.1` and a temporary port. It creates a setup administrator, two
ordinary users, independent API keys and two libraries. The server's data
directory, cache, home and generated audio live under a temporary directory.
Leaving the context shuts down the server and removes the directory.
A forced stop of the test runner can interrupt cleanup.

| Synthetic song | Length | First user | Second user |
|---|---:|---|---|
| `one` | 48 s | allowed | allowed |
| `two` | 2 s | allowed | allowed |
| `private` | 2 s | allowed | denied |

The [test](../tools/test_navidrome_fixture.py) checks authenticated form
POSTs to `getSong` and raw `stream`, byte ranges, and the exact duration
and format of the 44.1 kHz mono PCM16 WAVs. Navidrome 0.65.0 can answer
both endpoints for an inaccessible track with HTTP 200 and a JSON
OpenSubsonic error 70. Check the response envelope and the stream's media
type before passing bytes to a decoder.

For an integration harness, use `with navidrome(binary) as server` from
`tools/navidrome_fixture.py`. Keep `server.keys` private to the music
clients. Resolve the local song names through `server.songs` and submit
the resulting IDs to `server.url` using the player's local account. The
server URL omits `/rest`. Do not put keys in room invites or log request
bodies. The native Navidrome setup API is version-specific. The standalone
test only validates the music server, so run the
[paired player tests](../sdk/README.md) separately.

## Two players in a live room

Follow the [Android prerequisites](../sdk/README.md#run-the-language-tests).
Set `dist` as above and build both the CLI and the Android SDK.

```sh
cargo build --locked -p lmp-cli
python3.11 -B sdk/build.py --android
python3.11 -B sdk/android/package.py
NAVIDROME_BIN="$dist/navidrome" python3.11 -B sdk/android/smoke.py \
  --aar target/listenmesh-android-dist/listenmesh.aar \
  --room-server target/debug/lmp --output target/navidrome-pair
```

The two emulators share one music catalog over ADB reverse and one
authenticated WSS room. A test-only loopback relay maps two disposable
account aliases and track names to Navidrome keys and song IDs, forwards
the form requests, and gates the final audio bytes. It opens no public
port. The music requests never pass through the room server. The listener
confirms access, plays before EOF, seeks with the host, and plays two
consecutive copies of the same short song. A second run swaps the roles
and delays the guest until playback has started. The logs report paused
decoder positions. Acoustic synchronization needs a separate recording.
