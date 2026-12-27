# lmp-cli

Part of the [ListenMesh Protocol (LMP)](https://github.com/Infinifar/listenmesh) workspace.

The LAN demo prints the room playhead and plays a local file on the default
audio device. Use `--audio` with a 16-bit PCM WAV, FLAC or MP3 file with one or
two channels between 8 and 192 kHz. `--wav` is an alias. The source file may use
up to 256 MiB and the decoded PCM may use up to 512 MiB. The host publishes a
SHA-256 fingerprint in the track reference. Each audio client checks its copy
and keeps the audio local. For song IDs, use the
[OpenSubsonic browser example](../../docs/opensubsonic.md).

The current native binding uses the `lmp/0.1` ALPN for padded clock probes.
Build both the server and joining clients from a compatible revision.

Build with `cargo build --locked -p lmp-cli`. On Linux, install the ALSA
development headers (`libasound2-dev` on Debian and Ubuntu). Start the room on
a host with a reachable UDP port.

```sh
./target/debug/lmp serve 0.0.0.0:4433 demo listenmesh.test ./listenmesh.der
```

The server writes an ephemeral public certificate to a new file. Choose an
unused path for each start and give each client that certificate over a trusted
path. Use the same TLS name. The first client becomes the room host. Set
`SERVER_IP` to the room server's LAN address and use a WAV with at least 40
seconds of audio for this example.

```sh
./target/debug/lmp join "$SERVER_IP:4433" demo listenmesh.test ./listenmesh.der \
  --audio ./sample.wav --track sample --pause-after 8 --resume-after 11 \
  --seek-after 15 30000 --seconds 24
```

On another machine, join while the host timeline is running with an identical
copy of the file.

```sh
./target/debug/lmp join "$SERVER_IP:4433" demo listenmesh.test ./listenmesh.der \
  --audio ./sample.wav --seconds 20
```

The audio client reports buffer readiness when its preloaded file covers the
current playhead or group seek target. While playing, `rendered_ms` and
`expected_ms` refer to the same estimated device presentation time. Audio status
also shows `resampled_blocks` and the cumulative applied slew range in ppm. A
normal exit prints that range in `audio_summary` and reports playback callback
timing and CPAL underrun notifications in `audio_timing`. Omit `--audio` for a
playhead-only client with simulated seek readiness. Use `127.0.0.1` and separate
terminals for a local test. For IPv6, enclose the address in brackets in the socket
argument.

The client continues on its local playback schedule during a network interruption.
After reconnecting, it probes the room clock again before switching to the new
estimate for the current track.

The room transfers authority after 30 seconds without host activity, or
immediately on an explicit departure. It chooses a buffered member with the
lowest measured RTT and keeps playing on the current timeline. The status line
shows whether this client is currently the host. Pass `--reclaim-host` to
request authority back after the original host process reconnects with its
credential within 10 minutes.

To require room admission credentials, make a 32-byte random token file. Pass
`--join-token-file` with that file on the server and a private copy on each client.

```sh
(umask 077 && head -c 32 /dev/urandom > room.token)
```

For calibrated playback, pass `--output-offset-ms` with the signed, measured
residual delay on each client. To export drift histograms, add
`--metrics-addr 127.0.0.1:9000` to `serve`. The [media clock guide](../../docs/media-clock.md#7-desync-canary-and-acceptance)
describes the metrics and the 30-minute test.

With `--audio`, `--output-buffer-ms 25` requests 25 ms of frames per audio
callback. The client fits the request to the device's reported range when
available. By default it requests about 10 ms within that range, or leaves
the buffer size to the backend when the range is unknown. The device may
round the request. A larger buffer can absorb longer write delays and may
increase output latency.

On Linux, build with `cargo build -p lmp-cli --features pipewire-audio` to
prefer native PipeWire when the session server is available. The build needs
the PipeWire and D-Bus development packages and libclang alongside ALSA.
Use `--audio track.wav --output-device pipewire:<node.name>` to select a
specific sink. Find its `node.name` with `wpctl status -n`. The backend can
request real-time playback scheduling via RTKit. If the request is denied,
playback continues and the exit summary shows `realtime_denied=true`.

## Restart a room

`--track` starts playback only when joining as host with an empty queue.
The CLI waits up to five seconds (or the shorter `--seconds` limit) for the
room to confirm its own entry at the front. If another member queues first,
the CLI exits without starting playback. Its suggestion can remain in the queue.
When a saved room already contains a song, omit `--track` and supply its matching
local file. The native player follows room speeds from 0.25× to 4× through
resampling, which changes pitch. Slew statistics measure only drift correction.

Back up the private state directory before upgrading. When loading a v0.1.1
checkpoint, the server cancels a scheduled skip if a group seek might have
invalidated it. The host can request another skip. The queue and nominal
speed are preserved.

Use the backup to roll back. Version 0.1.1 cannot read the new
[scheduled skip records](../../docs/adr/0011-write-behind-room-storage.md#scheduled-skips-across-restarts).
Versions before 0.1.1 also cannot read records with a non-default nominal speed.

Use a fixed listening address and a private state directory when starting the
server. Keep any configured join token and use the same command on restart.

```sh
./target/debug/lmp serve 0.0.0.0:4433 demo listenmesh.test ./listenmesh.der \
  --state-dir "$HOME/.local/state/listenmesh/demo"
```

Stop the server with Ctrl+C or SIGTERM on Unix. After the process exits
successfully, start it again with the same state directory. It uses the stored
TLS identity and restores the room at a new epoch. Connected players keep
rendering during the restart and rejoin after the hint and backoff. Protect
the directory as it contains the server's private key and resume credentials.

After an abrupt exit, the same command recovers the latest committed snapshot.
The server allows up to 16 uncommitted revisions and schedules a write after
one second. Set `--checkpoint-revs` or `--checkpoint-ms` to change these values.
Set either to zero to commit every changed revision before publishing it.
The first start with redb can import a prior `room.postcard` checkpoint.

## Serve a sharded cluster

Write one stable node ID and published UDP address per line in `nodes.txt`.
Use lowercase ASCII letters, digits, hyphens and underscores in node IDs.
The listener's bind address may differ from its published address.

```text
alpha 127.0.0.1:4433
beta 127.0.0.1:4434
```

Initialize a private catalog. Start the two `serve-node` commands in separate
terminals. Each process opens its own redb file and serves its assigned rooms.

```sh
mkdir -p ./pins
./target/debug/lmp rebalance ./cluster ./nodes.txt
./target/debug/lmp serve-node 127.0.0.1:4433 ./cluster alpha listenmesh.test ./pins/alpha.der
./target/debug/lmp serve-node 127.0.0.1:4434 ./cluster beta listenmesh.test ./pins/beta.der
```

Use `serve-node --udp-recv-buffer <bytes>` to request a kernel receive buffer
per UDP socket. The startup line reports the smallest installed size as
`udp_recv_buffer_bytes`. The operating system can cap the request and count
buffer overhead in the reported value.

On Linux, `serve-node --udp-recv-sockets 4` opens four UDP sockets on the
node's listen address and reports `udp_recv_sockets=4`. The kernel distributes
incoming datagrams across their receive queues. All four sockets feed the
same QUIC endpoint and room actors. The default is one socket.

Give clients the routing file and certificate pins over a trusted channel.
`join-cluster` takes the same playback options as `join` and reloads the routing
file and pin on each reconnect. If you use a join token, provision it on both
nodes and provide it to the client.

```sh
./target/debug/lmp route ./cluster/routing.conf demo
./target/debug/lmp join-cluster ./cluster/routing.conf demo listenmesh.test ./pins --audio ./sample.wav
```

### Share rooms with mobile and web clients

To let SDK clients and native players join the same rooms, start each node
with a TCP entry point alongside its UDP listener. For example, start
`alpha` with the following command in place of the earlier one. Provision a
trusted PEM certificate chain and private key for the public WSS hostname
and distinct private 32-byte binary tokens for two rooms, `demo` and `friends`.

```sh
./target/debug/lmp serve-node 127.0.0.1:4433 ./cluster alpha listenmesh.test ./pins/alpha.der \
  --wss-bind 127.0.0.1:8443 --wss-bind 127.0.0.1:9443 \
  --wss-origin https://player.example --wss-cert ./chain.pem --wss-key ./key.pem \
  --require-room-tokens --room-token-file demo ./demo.bin --room-token-file friends ./friends.bin
```

The positional DER file still exports the native pin. The PEM files are
inputs for WSS. Set the exact page or SDK Origin without a trailing slash.
The four `--wss-*` options enable WSS together. Repeat `--wss-bind` for
additional TCP addresses, or use port zero for a test listener. Startup
prints `wss=ip:port,ip:port` in argument order.

Choose the same fresh-join policy on every node, including for rooms
assigned to other owners. The policy applies to QUIC and all WSS ports.
Only a node that can check a token may tell its holder that another node
owns that room. A missing list entry on the wrong node stops discovery
with an admission error. Replicating the list puts all nodes in one trust
domain. Use separate catalogs and listener groups if they cannot share
room secrets.

- For private rooms, repeat `--room-token-file <room> <path>` once per
  permitted room. With any such option present, unlisted rooms refuse
  both joins and resumes. Keep `--require-room-tokens` in the fixed
  part of deployment scripts so an empty generated list stops startup.
  For a literal option name or `--` as an ID, insert `--` before it,
  for example `--room-token-file -- --state-dir ./private.bin`.
  Room names are exact UTF-8 IDs. Supply separate 32-byte random files.
  The CLI rejects repeated rooms, reused token bytes
  and combining this mode with `--join-token-file`. Give each client only
  its own room's file and use the usual `--join-token-file` on the client.
- The legacy `--join-token-file <path>` on the **node** lets anyone with
  the shared token join every room that node serves.
- Omitting all token options opens all rooms to fresh joins. Origin
  validation alone cannot authenticate a native app.

The node reads these files at startup. Restart to change the list or
rotate tokens. Rotation preserves valid membership proofs in listed rooms.
Removing a room denies access but leaves its state on disk. Re-enabling it
can restore unexpired memberships. To start with a new membership set,
use a new room ID and a new token.

Look up the owner with `lmp route` and distribute its trusted WSS endpoints
alongside the UDP routing table. Each endpoint on that owner serves all
its rooms. For `demo`, the SDK requests `/rooms/64656d6f` with subprotocol
`lmp.v0`. Credentials travel inside the encrypted membership handshake.
Keep them out of URLs and logs. All ports share a single room limit, rate
limits and storage. They can offer alternate paths to the same node.
Changing the owner still requires a coordinated rebalance. The single-room
`serve-web` command continues to support WebTransport and WSS.

### Move rooms between nodes

Stop all nodes before applying an updated `nodes.txt` with `rebalance`.
Rebalance copies the saved rooms to a new generation and publishes
`routing.conf` atomically. Keep the published generation and distribute the new
routing file and any new pins before clients reconnect. The former node
rejects rooms that have moved. Compare the room epoch before and after a move
to verify that authority advanced.

Keep a copy of the published `routing.conf` with the database backups. A
catalog with existing generations requires its routing file to rebalance.
Use a separate catalog directory when starting a cluster alongside a
single-room `--state-dir` server. If first initialization stops before it
publishes `routing.conf` and no node has served, start again in an empty
catalog directory.

For separate hosts, keep each node's TLS identity in its local catalog. During
maintenance collect the stopped nodes' database directories for the same
generation in one management catalog. Run `rebalance` there. Install each
node's new database directory and then replace its routing file before starting
it. File locks coordinate processes that share a catalog. Operators coordinate
startup and shutdown across catalogs on different hosts.

## Measure two machines on a LAN

Build the release binary and generate the fixture from the workspace root.
Copy the WAV to both machines. It contains one coded marker per second, starting
at 250 ms. Each marker's number is its source second.

```sh
cargo build --release --locked -p lmp-cli
python3 tools/m1_audio.py make-fixture marker.wav
```

Start a single stereo recorder before the host joins. Wire the host and guest
analog outputs to the left and right recorder inputs. Use the demo commands above
with `target/release/lmp` and `--audio marker.wav`. On the host, use these times for
the pause, resume, forward seek and stop.

```text
--pause-after 22 --resume-after 28 --seek-after 61 90000 --seconds 625
```

Join the guest during the first eight seconds of host playback and keep it running
through the host's stop. Record the join, pause, resume, and seek times on the
capture time base. Check the first guest marker against when it should have started
playing. Export the recording as stereo 16-bit PCM at 44.1 kHz or higher.

Pass the expected shared marker ranges to the checker. With this schedule, marker
22 follows the pause and marker 90 follows the seek. If the guest first should
have played marker 7, run the following from the workspace root.

```sh
python3 tools/m1_audio.py compare capture.wav --expect 7:21 --expect 22:54 --expect 90:653
```

The checker gives the first onset in each range and the worst skew. It fails if
an expected marker is missing from either channel or the maximum skew is at least
50 ms. Verify the pause interval and record the first markers after join, resume
and seek as part of the [M1 exit test](../../docs/roadmap.md#m1--two-clients-one-room).

Licensed under either of MIT or Apache-2.0 at your option.
