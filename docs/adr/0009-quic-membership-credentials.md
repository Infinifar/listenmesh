# ADR-0009: Bind QUIC replacement to a membership credential

Status: Proposed

## Context

A client can lose its network path while its QUIC connection still occupies a
room slot. The room needs to distinguish its reconnect attempt from another
peer using the same advertised client ID.

## Decision

Use the completed QUIC connection's TLS exporter to derive the initial resume
credential on both peers. The Welcome confirms admission and the client retains
the credential across reconnect attempts. The negotiated membership extension
carries the credential to the server on a replacement. An optional shared room
token gates admission for new memberships. See [Protocol §6.7](../protocol.md#67-reconnect-and-supersede)
and [RFC 8446 §7.5](https://www.rfc-editor.org/rfc/rfc8446#section-7.5).

The room actor checks the credential and installs a full Welcome for the
authenticated replacement at the existing room revision. The QUIC driver binds
input and disconnect notifications to the worker identity of each connection.

## Consequences

Replacement keeps the existing membership and authority. Admission and resume
material travel on the TLS-protected control stream, and the application holds
the secrets for the lifetime of the room or client session.
