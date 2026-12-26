# Security Policy

## Status

[Release builds](https://github.com/Infinifar/listenmesh/releases) include
the CLI, protocol library and mobile SDKs. The reference server coordinates
room membership, controls, track references and playback position. Clients
retrieve audio using their own credentials. Anyone joining a room may learn
its track IDs and membership.

Before deployment, follow the [room operator guide](docs/room-operations.md).
Restrict access to room state, require admission credentials on private rooms
and keep management and metrics endpoints on a trusted network.

## Reporting a vulnerability

Please **do not** open a public issue for security problems.

Report privately via GitHub's
[private vulnerability reporting](https://github.com/Infinifar/listenmesh/security/advisories/new).
Include:

- affected component (specification section or crate),
- a description of the issue and its impact,
- a reproduction (test case, byte sequence in hex, or message trace).

We aim to acknowledge reports within 7 days. Protocol-level issues may require a
specification change and coordinated disclosure with known implementers; we
will agree on a timeline with you.

## Scope

Reports may cover the specification, Rust crates, reference clients, mobile
SDKs, browser code and distribution tooling. Redact credentials and private
URLs from all examples and logs.
The threat model is documented in [`docs/threat-model.md`](docs/threat-model.md);
issues it lists as "open" are known and tracked publicly.

## Supported versions

| Version | Supported |
|---|---|
| Latest published 0.1.x release | Report issues against this version |
| `main` (pre-release) | Best effort |
| Older patch releases | Upgrade to the latest patch before retesting |
