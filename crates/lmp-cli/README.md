# lmp-cli

Part of the [ListenMesh Protocol (LMP)](https://github.com/Infinifar/listenmesh) workspace.

The LAN demo prints room membership and the synchronized playhead over QUIC.
The track is a content reference. See the [roadmap](../../docs/roadmap.md) for
audio output and group seeking.

Build with `cargo build --locked -p lmp-cli`. Start the room on a host with a
reachable UDP port:

```sh
./target/debug/lmp serve 0.0.0.0:4433 demo listenmesh.test ./listenmesh.der
```

The server writes an ephemeral public certificate to a new file. Choose an
unused path for each start and give each client that certificate over a trusted
path. Use the same TLS name. The first client becomes the room host. Run the
following with `SERVER_IP` set to the server's LAN address:

```sh
./target/debug/lmp join "$SERVER_IP:4433" demo listenmesh.test ./listenmesh.der \
  --track sample.wav --pause-after 8 --seconds 14
```

On another machine, join while the host timeline is running:

```sh
./target/debug/lmp join "$SERVER_IP:4433" demo listenmesh.test ./listenmesh.der --seconds 8
```

Use `127.0.0.1` and separate terminals for a local smoke test. For IPv6, enclose
the address in brackets in the socket argument.

Licensed under either of MIT or Apache-2.0 at your option.
