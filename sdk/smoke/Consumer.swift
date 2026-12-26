import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif
import ListenMesh

// This fixture and all its callbacks run synchronously on the smoke-test thread.
private final class RoomFixture: RoomTransport, PlayerAdapter, @unchecked Sendable {
    var opened: (UInt64, String)?
    var closed: (UInt64, Bool)?
    var frames = [Data]()
    var target: PlaybackTarget?

    func connect(connection: UInt64, path: String) { opened = (connection, path) }
    func send(connection: UInt64, frame: Data) -> Bool {
        guard connection == opened?.0 else { return false }
        frames.append(frame)
        return true
    }
    func close(connection: UInt64, leave: Bool) { closed = (connection, leave) }
    func apply(target: PlaybackTarget?) { self.target = target }
    func sample() -> PlayerSample? {
        target.map { PlayerSample(generation: $0.generation, positionMs: $0.positionMs, ready: true,
                                  bufferedUntil: 5_000, ended: false) }
    }
}

struct Consumer {
    static func check(vectors: URL) throws -> String {
        let source = try String(contentsOf: vectors, encoding: .utf8)
        var accepted = 0
        var rejected = 0
        for line in source.split(separator: "\n") where !line.hasPrefix("#") {
            let fields = line.split(separator: " ")
            let name = fields[0]
            let hex = Array(fields[1].utf8)
            let bytes = Data(stride(from: 0, to: hex.count, by: 2).map { index in
                UInt8(String(decoding: hex[index..<index + 2], as: UTF8.self), radix: 16)!
            })
            do {
                if name.hasPrefix("client.") {
                    let envelope = try decodeClientEnvelope(bytes: bytes)
                    if name == "client.probe" {
                        precondition(envelope.epoch == 3 && envelope.revision == 5)
                        guard case let .probe(probe) = envelope.body else { preconditionFailure("Expected Probe") }
                        precondition(probe.seq == 1 && probe.t0 == 1_000_000_007)
                    }
                    let encoded = try encodeClientEnvelope(envelope: envelope)
                    precondition(encoded == bytes, "Changed client bytes for \(name)")
                } else {
                    let envelope = try decodeServerEnvelope(bytes: bytes)
                    let encoded = try encodeServerEnvelope(envelope: envelope)
                    precondition(encoded == bytes, "Changed server bytes for \(name)")
                }
                precondition(!name.contains(".reject."), "Accepted invalid fixture \(name)")
                accepted += 1
            } catch let error as LmpError {
                precondition(name.contains(".reject.") && rejects(name, with: error), "Unexpected \(name) error \(error)")
                rejected += 1
            }
        }
        precondition(accepted > 0 && rejected > 0)
        try checkPlayback()
        try checkRoomClient()
        return "Swift smoke passed \(accepted) wire vectors, \(rejected) rejection cases, and clock/playback checks"
    }

    @available(iOS 14, macOS 11, *)
    @MainActor
    static func checkRoomConnection(player: PlayerAdapter? = nil) throws {
        let player = player ?? RoomFixture()
        let id = try clientIdFromBytes(bytes: Data(0..<16))
        func makeRoom(_ server: String, _ origin: String) throws -> WebSocketRoom {
            try WebSocketRoom(server: server, origin: origin, room: "demo", clientId: id,
                              player: player, onError: { _ in preconditionFailure("Unexpected room error") })
        }
        let endpoint = "wss://room.example:4433"
        let origin = "https://player.example"
        for (server, header) in [("ws://room.example", origin), ("wss://u@room.example", origin),
                                 (endpoint + "/room", origin), (endpoint + "?token=x", origin),
                                 (endpoint, origin + "\r\nX-Test: value"), (endpoint, origin + "/")] {
            do {
                _ = try makeRoom(server, header)
                preconditionFailure("Unexpected room endpoint")
            } catch let error as URLError {
                precondition(error.code == .badURL)
            }
        }
        let room = try makeRoom(endpoint, origin)
        try room.leave()
        let status = try room.client.status()
        precondition(status == .closed)
    }

    static func checkRoomClient() throws {
        let link = try roomInviteLink(room: "demo", service: "east", library: "home")
        let joinedRoom = try roomFromInvite(link: link, service: "east", library: "home")
        precondition(link == "listenmesh://join/v1/east/home/64656d6f" && joinedRoom == "demo")
        let fixture = RoomFixture()
        let id = try clientIdFromBytes(bytes: Data(0..<16))
        let track = Content(provider: "opensubsonic:friends", id: "song-1", durationHint: nil, fingerprint: nil)
        let room = Snapshot(room: "demo", profile: .controlOnly, hostMode: .singleHost, host: id, state: .paused,
                            timeline: Timeline(baseHostTime: 0, basePosMs: 1_200, rate: 0, rev: 5),
                            queue: [QueueEntry(entryId: 7, content: track, addedBy: id)], queueRev: 5,
                            members: [Member(clientId: id, ready: false, bufferedUntil: nil)])
        let client = try RoomClient(room: room.room, clientId: id, joinToken: nil, transport: fixture, player: fixture)
        try client.start()
        guard let (connection, path) = fixture.opened else { preconditionFailure("No connection requested") }
        precondition(path == "/rooms/64656d6f")
        try client.opened(connection: connection)
        func sent() throws -> [ClientMessage] {
            try fixture.frames.map { try decodeClientEnvelope(bytes: $0).body }
        }
        func receive(_ body: ServerMessage) throws {
            let envelope = ServerEnvelope(version: protocolVersion(), epoch: 3, revision: 5, body: body)
            try client.receive(connection: connection, frame: encodeServerEnvelope(envelope: envelope))
        }
        let initial = try sent()
        guard case let .hello(hello) = initial[0], case let .extension(proof) = initial[1] else {
            preconditionFailure("Missing handshake")
        }
        precondition(hello.clockReq.transport == .stream)
        precondition(proof.name == "x.lmp.membership" && proof.payload == Data([0]))
        try receive(.welcome(Welcome(epoch: 3, snapshot: room)))
        let pending = try client.snapshot()
        precondition(pending == nil)
        try receive(.extension(Extension(name: "x.lmp.web-membership", payload: Data(repeating: 1, count: 32))))
        let joined = try client.snapshot()
        precondition(joined == room)
        try client.suggest(content: track)
        try client.tick()
        let messages = try sent()
        precondition(messages.contains {
            if case let .suggest(s) = $0 { return s.track == track }
            return false
        })
        guard let probe = messages.compactMap({ message -> Probe? in
            if case let .probe(value) = message { return value }
            return nil
        }).first else { preconditionFailure("Missing clock probe") }
        try receive(.probeReply(ProbeReply(seq: probe.seq, t0: probe.t0, t1: 1_000_000_000, t2: 1_000_000_000)))
        try client.tick()
        guard let target = fixture.target else { preconditionFailure("Missing playback target") }
        precondition(target.current.content == track && target.positionMs == 1_200 && target.state == .paused)
        try client.tick()
        let reports = try sent()
        precondition(reports.contains {
            if case let .setReady(r) = $0 { return r.ready }
            return false
        })
        try client.play()
        let commands = try sent()
        precondition(commands.contains {
            if case let .intent(i) = $0 { return i.action == .play && i.atHostTime != nil }
            return false
        })
        try client.leave()
        precondition(fixture.closed?.0 == connection && fixture.closed?.1 == true && fixture.target == nil)
    }

    static func rejects(_ name: Substring, with error: LmpError) -> Bool {
        switch error {
        case .UnsupportedVersion: return name.hasSuffix(".version")
        case .TrailingBytes: return name.hasSuffix(".trailing")
        case .InvalidExtensionName: return name.hasSuffix(".extension") || name.hasSuffix(".extension_character")
        case .MalformedEnvelope: return name.hasSuffix(".tag") || name.hasSuffix(".truncated")
        default: return false
        }
    }

    static func checkPlayback() throws {
        let envelope = ClientEnvelope(version: protocolVersion(), epoch: UInt64.max, revision: UInt64.max,
                                      body: .probe(Probe(seq: UInt32.max, t0: UInt64.max)))
        let bytes = try encodeClientEnvelope(envelope: envelope)
        let decoded = try decodeClientEnvelope(bytes: bytes)
        precondition(decoded == envelope)
        let idBytes = Data(0xa0..<0xb0)
        let clientId = try clientIdFromBytes(bytes: idBytes)
        precondition(clientIdToBytes(clientId: clientId) == idBytes)
        do {
            _ = try clientIdFromBytes(bytes: Data(repeating: 0, count: 15))
            preconditionFailure("Accepted a short client ID")
        } catch LmpError.InvalidClientId {
        }

        let local = LocalClock()
        let start = local.nowNs()
        precondition(local.nowNs() >= start)

        let clock = RoomClockEstimator()
        let reply = ProbeReply(seq: 1, t0: 1_000_000_000, t1: 8_004_000_000, t2: 8_005_000_000)
        let estimate = try clock.addProbeReply(reply: reply, receivedAtNs: 1_009_000_000, transport: .datagram)
        precondition(estimate.minRttNs == 8_000_000)
        let room = try clock.localToRoom(localNs: 2_000_000_000)
        precondition(room == 9_000_000_000)
        let stream = try clock.addProbeReply(reply: reply, receivedAtNs: 1_009_000_000, transport: .stream)
        precondition(stream.samplesUsed == 2)
        try clock.clear()
        let cleared = try clock.estimate()
        precondition(cleared == nil)

        let timeline = Timeline(baseHostTime: 3_000_000_000, basePosMs: 2_000, rate: 1_250_000, rev: 3)
        precondition(positionAt(timeline: timeline, roomNs: 5_000_000_000) == 4_500)
        let drift = PlaybackDriftController.audio()
        let slew = try drift.update(state: .playing, renderedMs: 2_006, expectedMs: 2_000)
        precondition(slew == .slew(rateDeltaMicros: -2_500))
        let seek = try drift.update(state: .playing, renderedMs: 2_221, expectedMs: 2_000)
        precondition(seek == .seek(expectedPos: 2_000))
        let settling = try drift.update(state: .playing, renderedMs: 2_006, expectedMs: 2_000)
        precondition(settling == .none)
        try drift.finishSeek()
        let resumed = try drift.update(state: .playing, renderedMs: 2_006, expectedMs: 2_000)
        precondition(resumed == slew)
    }
}
