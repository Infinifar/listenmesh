import Foundation
import ListenMesh

@main
struct Consumer {
    static func main() throws {
        let source = try String(contentsOfFile: CommandLine.arguments[1], encoding: .utf8)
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
        print("Swift smoke passed \(accepted) wire vectors, \(rejected) rejection cases, and clock/playback checks")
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
