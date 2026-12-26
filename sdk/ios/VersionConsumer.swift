// Injected as the only application logic in an external, version-pinned app.
import AVFoundation
import Foundation
import ListenMesh

@MainActor
func verifyVersion() async throws -> String {
    let args = ProcessInfo.processInfo.arguments
    guard let key = args.firstIndex(of: "--fixture"), args.count >= key + 3,
          let step = Int(args[key + 1]) else { throw SmokeFailure("Missing fixture") }
    let server = args[key + 2]
    let framework = Bundle(for: AVRoomPlayer.self)
    guard framework.bundleURL.lastPathComponent == "ListenMesh.framework",
          let version = framework.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
    else { throw SmokeFailure("Missing ListenMesh framework version") }
    let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    let saved = docs.appendingPathComponent("position-\(step)")
    let previous: UInt64? = try step == 0 ? 0 : UInt64(String(contentsOf: saved, encoding: .utf8))
    guard let previous else { throw SmokeFailure("Lost app data") }
    let wave = FileManager.default.temporaryDirectory.appendingPathComponent("song.wav")
    try silentWave(seconds: 60).write(to: wave)
    let track = Content(provider: "local", id: "song-42", durationHint: nil, fingerprint: nil)
    let engine = AVPlayer()
    engine.isMuted = true
    let adapter = AVRoomPlayer(player: engine) { $0 == track ? AVPlayerItem(url: wave) : nil }
    let id = try clientIdFromBytes(bytes: Data((0..<16).map { _ in UInt8.random(in: 0...255) }))
    var failed = false
    let room = try WebSocketRoom(server: server, origin: "https://player.example", room: "demo",
                                 clientId: id, joinToken: Data(repeating: 7, count: 32),
                                 player: adapter) { _ in failed = true }
    defer { if (try? room.client.status()) != .closed { try? room.leave() } }
    #if LISTENMESH_ROUTE_ISSUES
    guard step == 1, args.count >= key + 4 else { throw SmokeFailure("Missing candidate route fixtures") }
    let alternate = args[key + 3]
    let expected: [RoomRouteIssue] = [.wrongNode, .roomUnavailable]
    var issues: [RoomRouteIssue] = []
    var retries = 0
    room.onRouteIssue = { issues.append($0) }
    #else
    try check(step != 1, "Candidate did not enable route checks")
    #endif
    try room.start()
    var stage = "join"
    var cut = UInt64(0)
    var resumed = UInt64(0)
    let deadline = ProcessInfo.processInfo.systemUptime + 45
    while ProcessInfo.processInfo.systemUptime < deadline {
        try await Task.sleep(nanoseconds: 25_000_000)
        let client = room.client
        let status = try client.status()
        try check(!failed && status != .closed && adapter.failure == nil, "Failure during \(stage), \(status)")
        if stage == "cut" && status == .reconnecting { stage = "resume" }
        #if LISTENMESH_ROUTE_ISSUES
        if stage == "resume", let issue = try client.routeIssue() {
            try check(retries < expected.count && issue == expected[retries], "Unexpected route failure")
            do {
                try room.retryRoute(server: server + "/rooms/untrusted")
                throw SmokeFailure("Accepted a non-authority URL")
            } catch let error as URLError where error.code == .badURL {}
            // Multiple timer ticks must not notify twice or clear the blocked route.
            try await Task.sleep(nanoseconds: 300_000_000)
            try check(client.status() == .reconnecting && client.routeIssue() == issue,
                      "Invalid retry changed the blocked route")
            try check(issues == Array(expected.prefix(retries + 1)), "Missing or duplicate route callback")
            try room.retryRoute(server: retries == 0 ? alternate + "/" : server)
            try check(client.routeIssue() == nil, "Explicit retry did not clear the route failure")
            retries += 1
            continue
        }
        #endif
        guard status == .joined, let snapshot = try client.snapshot() else { continue }
        try check(snapshot.host == id && snapshot.members.map(\.clientId) == [id], "Membership changed")
        let sample = adapter.sample()
        let ms = sample?.positionMs ?? 0
        let ready = sample?.ready == true
        switch stage {
        case "join":
            if step == 0 {
                try check(snapshot.queue.isEmpty, "Expected a new room")
                try client.suggest(content: track)
            } else {
                try check(snapshot.queue.map(\.content) == [track] && snapshot.timeline.basePosMs == previous,
                          "Room changed across SDK replacement")
            }
            stage = "prepare"
        case "prepare":
            if ready, snapshot.members[0].ready, try client.canControl() {
                try client.play()
                stage = "playing"
            }
        case "playing":
            if ready && snapshot.state == .playing && ms > previous + 400 {
                cut = ms
                try Data().write(to: docs.appendingPathComponent("cut-\(step)"))
                stage = "cut"
            }
        case "resume":
            if ready, snapshot.state == .playing, ms > cut, try client.canControl() {
                resumed = ms
                try client.pause()
                stage = "paused"
            }
        case "paused":
            if ready && snapshot.state == .paused && snapshot.timeline.basePosMs >= resumed {
                let position = snapshot.timeline.basePosMs
                try String(position).write(to: docs.appendingPathComponent("position-\(step + 1)"),
                                           atomically: true, encoding: .utf8)
                try room.leave()
                try await Task.sleep(nanoseconds: 500_000_000)
                #if LISTENMESH_ROUTE_ISSUES
                try check(retries == 2 && issues == expected, "Expected both route failures before resuming")
                let evidence = "routes 4014 4015 "
                #else
                let evidence = ""
                #endif
                return evidence + "version \(version) step \(step) \(previous) \(cut) \(resumed) \(position)"
            }
        default: break
        }
    }
    throw SmokeFailure("Version consumer timed out during \(stage)")
}
