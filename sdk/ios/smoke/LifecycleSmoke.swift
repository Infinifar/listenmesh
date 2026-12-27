#if LISTENMESH_AV_LIFECYCLE
import AVFoundation
import Foundation
import ListenMesh

// Hold a real asset probe open. Replacing its queue entry must cancel this
// request before the session's timeout, even if the head keeps playing.
private final class HeldProbe: URLProtocol, @unchecked Sendable {
    @MainActor static var started = 0
    @MainActor static var cancelled = 0
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() { DispatchQueue.main.async { Self.started += 1 } }
    override func stopLoading() { DispatchQueue.main.async { Self.cancelled += 1 } }
}

@MainActor
func checkPlaybackLifecycle() async throws {
    let wave = FileManager.default.temporaryDirectory.appendingPathComponent("\(UUID().uuidString).wav")
    try silentWave(seconds: 12).write(to: wave)
    defer { try? FileManager.default.removeItem(at: wave) }
    let account = try OpenSubsonicAccount(server: "https://music.invalid", library: "home",
                                          apiKey: "fixture", protocolClasses: [HeldProbe.self])
    let song = try account.reference(songID: "song-42")
    let pending = try account.reference(songID: "held")
    var player = AVPlayer()
    player.isMuted = true
    var items = [AVPlayerItem]()
    var missing = 0
    var probes = 0
    var failedProbe: AVPlayerItem?
    var heldResolutions = 0
    weak var heldItem: AVPlayerItem?
    let adapter = AVRoomPlayer(player: player) { track in
        if track.id == pending.id {
            heldResolutions += 1
            let item = account.item(for: track)
            heldItem = item
            return item
        }
        if track.id == "unplayable" {
            probes += 1
            if probes == 1 {
                failedProbe = AVPlayerItem(url: wave.appendingPathExtension("missing.wav"))
                return failedProbe
            }
        }
        if track.id == "missing" {
            missing += 1
            if missing == 1 { return nil }
        }
        let item = AVPlayerItem(url: wave)
        items.append(item)
        return item
    }
    adapter.preloadsNextItem = true
    defer { adapter.apply(target: nil) }

    func entry(_ id: UInt64, _ content: Content) -> QueueEntry {
        QueueEntry(entryId: id, content: content, addedBy: nil)
    }
    func target(_ generation: UInt64, _ current: QueueEntry, next: QueueEntry? = nil,
                playing: Bool = false, position: UInt64 = 100) -> PlaybackTarget {
        let rate: UInt32 = playing ? 1_000_000 : 0
        return PlaybackTarget(generation: generation, current: current, next: next,
                              state: playing ? .playing : .paused, positionMs: position,
                              nominalRate: rate, rate: rate, seek: true)
    }
    @MainActor
    func wait(_ goal: PlaybackTarget, _ label: String, until done: (PlayerSample) -> Bool) async throws {
        checkpoint(label)
        let deadline = ProcessInfo.processInfo.systemUptime + 7
        while ProcessInfo.processInfo.systemUptime < deadline {
            adapter.apply(target: goal)
            if let sample = adapter.sample(), sample.generation == goal.generation,
               sample.ready, !sample.ended, done(sample) { return }
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        throw SmokeFailure("Timeout during \(label), probes \(HeldProbe.started)/\(HeldProbe.cancelled), " +
                           "time \(player.currentTime().seconds)")
    }

    let head = entry(1, song)
    let loading = target(1, head, next: entry(2, pending))
    try await wait(loading, "initial pending preload") { _ in HeldProbe.started > 0 }
    try check(items.count == 1 && player.currentItem === items[0] && player.rate == 0,
              "Speculative playback affected the paused head")

    // Replacing only the next entry must work without a new generation.
    let again = entry(3, song)
    let repeated = target(1, head, next: again)
    try await wait(repeated, "stale cancellation") { _ in
        HeldProbe.cancelled == HeldProbe.started && items.count == 2 &&
            items[1].asset.statusOfValue(forKey: "playable", error: nil) == .loaded
    }
    let center = NotificationCenter.default
    center.post(name: AVPlayerItem.failedToPlayToEndTimeNotification, object: items[1])
    center.post(name: AVPlayerItem.didPlayToEndTimeNotification, object: items[1])
    let probeTime = items[1].currentTime()
    try check(player.currentItem === items[0] && (!probeTime.isNumeric || probeTime.seconds == 0) &&
              adapter.failure == nil && adapter.sample()?.generation == 1,
              "A preloaded item produced an active event")
    let promote = target(2, again, playing: true)
    try await wait(promote, "promotion") { $0.positionMs > 300 }
    try check(items.count == 2 && player.currentItem === items[1], "Exact repeated entry was not reused")

    // A tick cannot restart the player during interruption. A late end or
    // failed event from the old decoder must not advance the latest entry.
    let older = adapter.suspendPlayback()
    let current = adapter.suspendPlayback()
    let paused = target(3, head, next: again, position: 4_000)
    adapter.apply(target: paused)
    center.post(name: AVPlayerItem.didPlayToEndTimeNotification, object: items[1])
    try check(!adapter.resumePlayback(after: older) && player.currentItem == nil &&
              adapter.sample() == nil && player.rate == 0 && items.count == 2,
              "Interrupted output restarted from a stale session or a previous item")
    try check(adapter.resumePlayback(after: current) && !adapter.resumePlayback(after: current) &&
              adapter.sample() == nil && player.currentItem == nil, "Reactivation reused a cached target")
    let fresh = target(3, head, position: 5_000)
    try await wait(fresh, "reactivation while paused") { (4_950...5_050).contains($0.positionMs) }
    center.post(name: AVPlayerItem.failedToPlayToEndTimeNotification, object: items[1])
    try check(items.count == 3 && player.currentItem === items[2] && player.rate == 0 && adapter.failure == nil,
              "A late failure replaced the resumed head")

    let interrupted = adapter.suspendPlayback()
    let playing = target(4, head, playing: true, position: 6_000)
    adapter.apply(target: playing)
    try check(adapter.resumePlayback(after: interrupted), "Unable to reactivate")
    try await wait(playing, "restart at live position") { $0.positionMs > 6_100 }
    let declined = entry(4, try account.reference(songID: "missing"))
    let withMissing = target(4, head, next: declined, playing: true, position: 6_000)
    adapter.apply(target: withMissing)
    adapter.apply(target: withMissing)
    try check(missing == 1 && adapter.failure == nil, "Unavailable preload repeated on each tick")
    try await wait(target(5, declined), "retry on promotion") { _ in true }
    try check(missing == 2 && player.currentItem === items.last, "Promotion did not retry unavailable content")
    let another = target(5, declined, next: entry(5, pending))
    let priorProbes = HeldProbe.started
    try await wait(another, "second pending preload") { _ in HeldProbe.started > priorProbes }
    adapter.preloadsNextItem = false
    try await wait(another, "disabling prefetch") { _ in HeldProbe.cancelled == HeldProbe.started }
    // A failed head is normally retryable. Neither suspension nor reactivation
    // without a fresh target may let retry replace the engine or reload it.
    guard let failedHead = player.currentItem else { throw SmokeFailure("Missing current item") }
    center.post(name: AVPlayerItem.failedToPlayToEndTimeNotification, object: failedHead)
    try check(adapter.failure == .itemFailed, "Failed to establish retryable item failure")
    let token = adapter.suspendPlayback()
    let replacement = AVPlayer()
    replacement.isMuted = true
    adapter.apply(target: target(6, declined, position: 1_700))
    let updated = target(6, declined, position: 3_200)
    try check(!adapter.retry(replacingPlayer: replacement) && replacement.currentItem == nil &&
              player.currentItem == nil && adapter.sample() == nil && missing == 2,
              "Retry started while interrupted")
    try check(adapter.resumePlayback(after: token) && !adapter.retry(replacingPlayer: replacement),
              "Retry used a target received during interruption")
    adapter.apply(target: updated)
    try check(adapter.retry(replacingPlayer: replacement) && player.currentItem == nil,
              "Retry could not move to the replacement player after a fresh target")
    player = replacement
    try await wait(updated, "retry after reactivation") { (3_150...3_250).contains($0.positionMs) }
    try check(missing == 3 && player.currentItem === items.last && player.rate == 0,
              "Retry did not respect the paused position")

    // Return a real item on the first probe. Wait until AVFoundation reports
    // the missing file before promoting the entry and resolving it again.
    adapter.preloadsNextItem = true
    let broken = entry(6, try account.reference(songID: "unplayable"))
    let withBroken = target(6, declined, next: broken, position: 3_200)
    try await wait(withBroken, "failed asset probe") { _ in
        guard let asset = failedProbe?.asset else { return false }
        let status = asset.statusOfValue(forKey: "playable", error: nil)
        return status == .failed || (status == .loaded && !asset.isPlayable)
    }
    try check(probes == 1 && adapter.failure == nil, "Asset probe failure affected the head")
    try await wait(target(7, broken), "promotion after asset failure") { _ in true }
    try check(probes == 2 && player.currentItem === items.last && player.currentItem !== failedProbe,
              "Promotion reused an unplayable asset")

    // Promote a real, still blocked probe. Keep only a weak reference so
    // the test cannot keep the loading session alive after leaving.
    let inFlight = entry(7, pending)
    let previousLoads = heldResolutions
    try await wait(target(7, broken, next: inFlight), "in-flight asset probe") { _ in
        HeldProbe.started > HeldProbe.cancelled
    }
    adapter.apply(target: target(8, inFlight))
    try check(heldItem != nil && player.currentItem === heldItem && heldResolutions == previousLoads + 1 &&
              adapter.failure == nil && adapter.sample() == nil,
              "In-flight promotion re-resolved the entry or reported premature readiness")
    adapter.apply(target: nil)
    try check(player.rate == 0 && adapter.sample() == nil && player.currentItem == nil,
              "Leaving retained active output")
}
#endif
