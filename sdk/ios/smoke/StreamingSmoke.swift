#if LISTENMESH_OPENSUBSONIC
import AVFoundation
import Foundation
import ListenMesh

// This test session never leaves the simulator. Use the real URLSession and
// AVPlayer with synthetic Navidrome responses, including incomplete reads.
private final class LibraryFixture: URLProtocol, @unchecked Sendable {
    private static let queue = DispatchQueue(label: "org.listenmesh.fixture")
    // Bind each response to the request path so late callbacks from one
    // item cannot accidentally exercise the next item's test case.
    enum Mode: String, Hashable { case music, unsatisfiable, shifted, truncated, whole, held }
    struct Observations {
        var served = Set<Mode>()
        var lookups = 0
        var streams = 0
        var prefixServed = false
        var rangedSeek = false
        var lastRange = "none"
        var blocked = 0
        var cancelled = 0
        var failure: String?
    }
    private static var observations = Observations()
    static var snapshot: Observations { queue.sync { observations } }
    private static let wave = silentWave(seconds: 60)
    private static let shortWave = silentWave(seconds: 4)
    private var stopped = false
    private var waiting = false

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() { Self.queue.async { self.serve() } }
    override func stopLoading() {
        Self.queue.async {
            self.stopped = true
            if self.waiting {
                self.waiting = false
                Self.observations.cancelled += 1
            }
        }
    }

    private func form() -> String? {
        if let data = request.httpBody { return String(data: data, encoding: .utf8) }
        guard let input = request.httpBodyStream else { return nil }
        input.open()
        defer { input.close() }
        var data = Data()
        var bytes = [UInt8](repeating: 0, count: 1024)
        while data.count < 4096 {
            let count = input.read(&bytes, maxLength: bytes.count)
            if count == 0 { return String(data: data, encoding: .utf8) }
            if count < 0 { return nil }
            data.append(contentsOf: bytes.prefix(count))
        }
        return nil
    }

    private func reject(_ message: String) {
        Self.observations.failure = message
        client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
    }

    private func serve() {
        guard !stopped else { return }
        guard let url = request.url, url.scheme == "https", url.host == "music.invalid",
              let base = url.path.split(separator: "/").first, let mode = Mode(rawValue: String(base)),
              url.query == nil, url.user == nil, url.password == nil, request.httpMethod == "POST",
              request.value(forHTTPHeaderField: "Content-Type") == "application/x-www-form-urlencoded",
              let fields = form()?.components(separatedBy: "&"), fields.contains("id=song-42"),
              fields.contains("apiKey=expired") || fields.contains("apiKey=music%2B%26%3D%25") else {
            return reject("Unexpected music request or credential encoding")
        }
        let denied = fields.contains("apiKey=expired")
        if url.path == "/\(mode.rawValue)/rest/getSong.view" {
            Self.observations.lookups += 1
            let result = denied ? #"{"status":"failed","error":{"code":70}}"#
                                : #"{"status":"ok","song":{"id":"song-42","suffix":"wav"}}"#
            let data = Data("{\"subsonic-response\":\(result)}".utf8)
            reply(url, 200, ["Content-Type": "application/json", "Content-Length": String(data.count)], data)
            return
        }
        Self.observations.streams += 1
        guard url.path == "/\(mode.rawValue)/rest/stream.view", !denied, fields.contains("format=raw"),
              let range = request.value(forHTTPHeaderField: "Range"), range.hasPrefix("bytes=") else {
            return reject("Unexpected stream or unauthorized lookup")
        }
        Self.observations.lastRange = range
        let interval = range.dropFirst(6).split(separator: "-", omittingEmptySubsequences: false)
        let wave = mode == .music ? Self.wave : Self.shortWave
        let total = wave.count
        guard interval.count == 2, let start = Int(interval[0]), (0..<total).contains(start) else {
            return reject("Invalid byte range")
        }
        let last = min(total - 1, Int(interval[1]) ?? (total - 1))
        guard last >= start else { return reject("Inverted byte range") }
        var headers = [
            "Content-Type": "audio/x-wav", "Content-Length": String(last - start + 1),
            "Content-Range": "Bytes 0\(start)-0\(last)/0\(total)", "Accept-Ranges": "bytes",
        ]
        Self.observations.served.insert(mode)
        switch mode {
        case .unsatisfiable:
            return reply(url, 416, ["Content-Range": "bytes */\(total)", "Content-Length": "0"], Data())
        case .shifted:
            // Valid WAV bytes but the response claims a different interval.
            headers["Content-Range"] = "bytes \(start + 1)-\(last + 1)/\(total + 1)"
            return reply(url, 206, headers, wave.subdata(in: start..<(last + 1)))
        case .truncated:
            // Correct range headers, then EOF before completing the request.
            return reply(url, 206, headers, wave.subdata(in: start..<min(last, start + 8)))
        case .whole:
            return reply(url, 200, ["Content-Type": "audio/x-wav", "Content-Length": String(total)], wave)
        case .held:
            waiting = true
            Self.observations.blocked += 1
            return
        case .music:
            break
        }
        // Withhold seconds 15–30 even if the initial request covers the entire
        // file. Seeking to second 45 requires an independent range request.
        let prefix = 44 + 15 * 88_200
        let limit = start < 44 + 30 * 88_200 ? max(start, min(last + 1, prefix)) : last + 1
        if limit < last + 1 {
            waiting = true
            Self.observations.blocked += 1
        }
        if start < prefix && limit > 44 { Self.observations.prefixServed = true }
        if start >= 44 + 30 * 88_200 { Self.observations.rangedSeek = true }
        reply(url, 206, headers, wave.subdata(in: start..<limit))
    }

    private func reply(_ url: URL, _ status: Int, _ headers: [String: String], _ data: Data) {
        guard let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
                                             headerFields: headers) else { return reject("Invalid test response") }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        if !data.isEmpty { client?.urlProtocol(self, didLoad: data) }
        if !waiting { client?.urlProtocolDidFinishLoading(self) }
    }
}

@MainActor
func checkStreaming() async throws {
    func library(_ key: String, mode: LibraryFixture.Mode = .music) throws -> OpenSubsonicAccount {
        try OpenSubsonicAccount(server: "https://music.invalid/\(mode.rawValue)", library: "home",
                                apiKey: key, protocolClasses: [LibraryFixture.self])
    }
    var account = try library("expired")
    let foreign = Content(provider: "opensubsonic:other", id: "song-42", durationHint: nil, fingerprint: nil)
    try check(account.item(for: foreign) == nil && LibraryFixture.snapshot.lookups == 0,
              "A foreign library was sent to the music server")
    let track = try account.reference(songID: "song-42")
    let entry = QueueEntry(entryId: 1, content: track, addedBy: nil)
    let player = AVPlayer()
    player.isMuted = true
    player.automaticallyWaitsToMinimizeStalling = false
    let adapter = AVRoomPlayer(player: player) { track in
        let item = account.item(for: track)
        item?.preferredForwardBufferDuration = 1
        return item
    }
    defer { adapter.apply(target: nil) }
    @MainActor
    func wait(_ name: String, _ phase: UInt64, _ position: UInt64, until done: (PlayerSample?) -> Bool) async throws {
        checkpoint(name)
        let goal = PlaybackTarget(generation: phase, current: entry, next: nil, state: .playing,
                                  positionMs: position, nominalRate: 1_000_000, rate: 1_000_000, seek: true)
        let deadline = ProcessInfo.processInfo.systemUptime + 12
        while ProcessInfo.processInfo.systemUptime < deadline {
            adapter.apply(target: goal)
            let sample = adapter.sample()
            if let error = LibraryFixture.snapshot.failure { throw SmokeFailure(error) }
            if done(sample) { return }
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        throw SmokeFailure("Timeout during \(name), requests \(LibraryFixture.snapshot.lookups)/\(LibraryFixture.snapshot.streams), " +
                           "range \(LibraryFixture.snapshot.lastRange), blocked \(LibraryFixture.snapshot.blocked), " +
                           "status \(player.currentItem?.status.rawValue ?? -1)/\(player.timeControlStatus.rawValue), " +
                           "time \(player.currentTime().seconds), " +
                           "failure \(String(describing: adapter.failure))")
    }
    try await wait("denied access", 1, 0) { _ in adapter.failure == .itemFailed }
    try check(LibraryFixture.snapshot.lookups > 0 && LibraryFixture.snapshot.streams == 0 && adapter.sample() == nil,
              "A failed getSong response was allowed to stream")
    for mode in [LibraryFixture.Mode.unsatisfiable, .shifted, .truncated] {
        account = try library("music+&=%", mode: mode)
        try check(adapter.retry(), "Cannot retry against the range fixture")
        try await wait("range rejection \(mode.rawValue)", 1, 0) { _ in adapter.failure == .itemFailed }
        try check(LibraryFixture.snapshot.served.contains(mode) && adapter.sample() == nil &&
                  player.currentItem == nil, "Invalid range response escaped the loader")
    }
    account = try library("music+&=%")
    try check(adapter.retry(), "Cannot retry after replacing the account")
    try await wait("streamed playback", 1, 0) { sample in
        sample?.ready == true && (sample?.positionMs ?? 0) > 300
    }
    try check(LibraryFixture.snapshot.prefixServed, "AVPlayer never received the first part of the track")
    try await wait("ranged seek", 2, 45_000) { sample in
        sample?.generation == 2 && sample?.ready == true && (sample?.positionMs ?? 0) >= 45_000
    }
    try check(LibraryFixture.snapshot.rangedSeek, "Seek did not request an independent interval")
    checkpoint("stream shutdown")
    adapter.apply(target: nil)
    let deadline = ProcessInfo.processInfo.systemUptime + 3
    while LibraryFixture.snapshot.blocked > LibraryFixture.snapshot.cancelled && ProcessInfo.processInfo.systemUptime < deadline {
        try await Task.sleep(nanoseconds: 25_000_000)
    }
    try check(player.currentItem == nil && LibraryFixture.snapshot.blocked == LibraryFixture.snapshot.cancelled,
              "Incomplete range request survived leaving the room")

    account = try library("music+&=%", mode: .whole)
    try await wait("known-length 200 fallback", 3, 0) {
        $0?.ready == true && ($0?.positionMs ?? 0) > 300
    }
    try check(LibraryFixture.snapshot.served.contains(.whole), "Full-file fallback did not load")
    adapter.apply(target: nil)

    #if LISTENMESH_AV_LIFECYCLE
    account = try library("music+&=%", mode: .held)
    try await wait("active stream awaiting headers", 4, 0) { _ in
        let observed = LibraryFixture.snapshot
        return observed.served.contains(.held) && observed.blocked > observed.cancelled
    }
    // Keep a separate reference throughout to rule out deinit-only cancellation.
    guard let held = player.currentItem else { throw SmokeFailure("Missing blocked item") }
    defer { withExtendedLifetime(held) {} }
    let interruption = adapter.suspendPlayback()
    let cancelledBy = ProcessInfo.processInfo.systemUptime + 3
    while LibraryFixture.snapshot.blocked > LibraryFixture.snapshot.cancelled &&
            ProcessInfo.processInfo.systemUptime < cancelledBy {
        try await Task.sleep(nanoseconds: 25_000_000)
    }
    let observed = LibraryFixture.snapshot
    try check(observed.cancelled == observed.blocked,
              "Stream cancellation count \(observed.cancelled) of \(observed.blocked)")
    try check(player.currentItem == nil && adapter.sample() == nil && adapter.failure == nil,
              "Active playback survived interruption")
    try check(adapter.resumePlayback(after: interruption) && player.currentItem == nil,
              "Interrupted stream restarted before a fresh target")
    #endif
}
#endif
