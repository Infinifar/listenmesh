# Operate a private room

Use a dedicated service account. Keep the room directory and the TLS key
readable only by that account. Provision a PEM certificate chain valid for
the public host and the matching private key. Use the player's exact HTTPS
origin including a non-default port if applicable. Origin checks restrict
browsers. A native client can set an Origin header, so keep admission
authentication enabled.

The following example uses the WSS-only listener for room `demo`, with a
direct TLS connection on port 4433. Expose TCP only for this configuration.
Ensure the certificate includes the name clients use, such as
`rooms.example.org`. Make the directories on private storage and use a
new filename for the initial token. A raw admission token has 32 bytes.

```sh
umask 077
store="$HOME/.local/state/listenmesh"
mkdir -p "$store/demo"
( set -C && openssl rand 32 > "$store/demo.join" )
```

Distribute the token privately to authorized clients. Keep the key and
token out of invitations, URLs, CI logs and telemetry. Reuse the token
on ordinary restarts. Music server credentials stay on each player's
local network path to the music provider. A room server never needs them.

```sh
lmp serve-web 0.0.0.0:4433 demo https://player.example.org \
  "$store/chain.pem" "$store/key.pem" --ws-only \
  --join-token-file "$store/demo.join" --state-dir "$store/demo"
```

Check the first join and an unauthorized join before allowing clients
through the firewall. Verify that a second client sees the expected host,
queue and position. Keep the control service separate from music APIs.
Store a service alias and a trusted library mapping locally on each phone.

## Backup and restore

1. Stop the single owner with SIGINT or SIGTERM. Wait for successful exit
   and storage flush. Stop on any write error and preserve the original.
2. Copy the entire private state directory to a new, protected backup
   on separate storage. Keep the exact server build, room name, admission
   token and TLS provisioning information with the recovery records.
   Protect backups like live credentials. The database contains membership
   proofs. A multi-room deployment also needs its routing catalog and
   matching snapshots from every stopped owner.
3. Restore to a new directory. Rehearse on an isolated endpoint using the
   matching server version. Avoid exposing two authoritative copies of a
   room. Keep the original directory unmodified until recovery is verified.

```sh
# The operator provides a new path on protected storage for each snapshot.
backup=${BACKUP_ROOT:?Set private backup root}/demo-$(date -u +%Y%m%dT%H%M%SZ)
mkdir -m 700 "$backup" && cp -a "$store/demo" "$backup/state"
# After stopping the original, restore into an unused destination.
test ! -e "$store/demo-restored" && cp -a "$backup/state" "$store/demo-restored"
```

Restart with the same command and the restored path after `--state-dir`.
Verify the new epoch, host and roster, queue entry IDs and playback anchor
before reopening access. Test reconnects with the original members.
An interrupted playing timeline advances with elapsed time. A paused
timeline should retain its position. To roll back an upgrade, use the
pre-upgrade snapshot and the previous server, as described in the
[compatibility notes](../crates/lmp-cli/README.md#restart-a-room).

The server reads the admission token once at startup. Replace the token
file and restart the service to block new joins with the old token. Existing
resume proofs can still authorize returning members. If membership data
leaks, isolate that room and start a new room with fresh state and new
credentials.
