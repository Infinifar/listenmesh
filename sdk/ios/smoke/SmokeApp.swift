import UIKit
import AVFoundation
import ListenMesh

@main
final class SmokeAppDelegate: UIResponder, UIApplicationDelegate {}

final class SmokeSceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?

    func scene(_ scene: UIScene, willConnectTo session: UISceneSession,
               options connectionOptions: UIScene.ConnectionOptions) {
        guard let scene = scene as? UIWindowScene else { return }
        let label = UILabel()
        label.text = "Checking ListenMesh and AVPlayer…"
        label.textAlignment = .center
        label.numberOfLines = 0
        label.backgroundColor = .systemBackground
        let controller = UIViewController()
        controller.view = label
        let window = UIWindow(windowScene: scene)
        window.rootViewController = controller
        self.window = window
        window.makeKeyAndVisible()

        Task { @MainActor in
            let result: String
            do {
                guard let vectors = Bundle.main.url(forResource: "v0", withExtension: "hex") else {
                    throw CocoaError(.fileNoSuchFile)
                }
                checkpoint("wire checks")
                let summary = try Consumer.check(vectors: vectors)
                checkpoint("local adapter")
                try await checkAdapters()
                var report = summary + "\nAVPlayer passed recovery, stale events, natural end and replay"
                #if LISTENMESH_OPENSUBSONIC
                checkpoint("stream initialization")
                try await checkStreaming()
                report += "\nAVPlayer passed authenticated streaming, denial, retry and ranged seek"
                #endif
                #if LISTENMESH_AV_LIFECYCLE
                checkpoint("preloading and interruption")
                try await checkPlaybackLifecycle()
                report += "\nAVPlayer passed preloading, cancellation and interruption recovery"
                #endif
                result = report
            } catch {
                result = "Swift smoke failed: \(error)"
            }
            label.text = result
            do {
                let documents = try FileManager.default.url(
                    for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
                )
                let report = documents.appendingPathComponent("listenmesh-sdk-smoke.txt")
                try result.write(to: report, atomically: true, encoding: .utf8)
            } catch {
                fatalError("Could not write the smoke test result: \(error)")
            }
        }
    }
}

// Record only fixed test names, never media requests or credentials.
func checkpoint(_ phase: String) {
    let file = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("listenmesh-progress.txt")
    try? phase.write(to: file, atomically: true, encoding: .utf8)
}

struct SmokeFailure: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}

func check(_ condition: Bool, _ message: String) throws {
    if !condition { throw SmokeFailure(message) }
}

// Two seconds of silent mono PCM. The test exercises the real AVPlayer clock
// without requiring a network service, a media library or audible output.
func silentWave(seconds: UInt32 = 2) -> Data {
    let size = seconds * 44_100 * 2
    var data = Data("RIFF".utf8)
    func append<T: FixedWidthInteger>(_ value: T) {
        withUnsafeBytes(of: value.littleEndian) { data.append(contentsOf: $0) }
    }
    append(36 + size)
    data.append(contentsOf: "WAVEfmt ".utf8)
    append(UInt32(16))
    append(UInt16(1))
    append(UInt16(1))
    append(UInt32(44_100))
    append(UInt32(88_200))
    append(UInt16(2))
    append(UInt16(16))
    data.append(contentsOf: "data".utf8)
    append(size)
    data.append(Data(count: Int(size)))
    return data
}

@MainActor
private func checkAdapters() async throws {
    let directory = FileManager.default.temporaryDirectory
    let wave = directory.appendingPathComponent("\(UUID().uuidString).wav")
    try silentWave().write(to: wave)
    defer { try? FileManager.default.removeItem(at: wave) }

    var player = AVPlayer()
    player.isMuted = true
    var resolutions = 0
    var failures = [AVRoomPlayer.Failure]()
    var url = directory.appendingPathComponent("\(UUID().uuidString).missing.wav")
    let adapter = AVRoomPlayer(player: player) { content in
        guard content.provider == "opensubsonic:home" else { return nil }
        resolutions += 1
        return AVPlayerItem(url: url)
    }
    adapter.onFailure = { _, reason in failures.append(reason) }
    defer { adapter.apply(target: nil) }
    try Consumer.checkRoomConnection(player: adapter)

    func target(_ generation: UInt64, entry: UInt64 = 1, provider: String = "opensubsonic:home",
                playing: Bool = false, position: UInt64 = 400, seek: Bool = true) -> PlaybackTarget {
        let song = Content(provider: provider, id: "song-1", durationHint: nil, fingerprint: nil)
        let rate: UInt32 = playing ? 1_000_000 : 0
        return PlaybackTarget(generation: generation, current: QueueEntry(entryId: entry, content: song, addedBy: nil),
                              next: nil, state: playing ? .playing : .paused, positionMs: position,
                              nominalRate: rate, rate: rate, seek: seek)
    }

    // Drive the same idempotent updates as RoomClient, leaving the main queue
    // free for item preparation, notifications and asynchronous seek completion.
    @MainActor
    func wait(_ label: String, _ goal: PlaybackTarget, until done: (PlayerSample?) -> Bool) async throws {
        checkpoint(label)
        let deadline = ProcessInfo.processInfo.systemUptime + 10
        while ProcessInfo.processInfo.systemUptime < deadline {
            adapter.apply(target: goal)
            if done(adapter.sample()) { return }
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        throw SmokeFailure("Timeout waiting for \(label), failures \(failures), " +
                           "time \(player.currentTime().seconds), state \(player.timeControlStatus.rawValue)")
    }

    // A missing local file produces a real item load error. Further room
    // updates keep the failed attempt idle until the app restores access.
    try await wait("missing file", target(1)) { _ in !failures.isEmpty }
    let paused = target(2, position: 650)
    adapter.apply(target: paused)
    adapter.apply(target: paused)
    try check(failures == [.itemFailed] && adapter.sample() == nil && resolutions == 1,
              "Load failure was replayed or treated as EOF")
    url = wave
    try check(adapter.retry() && !adapter.retry(), "Expected exactly one retry")
    try await wait("paused recovery", paused) { sample in
        guard let sample else { return false }
        return sample.ready && !sample.ended && sample.generation == 2 && (600...700).contains(sample.positionMs)
    }
    guard let original = player.currentItem else { throw SmokeFailure("Missing recovered item") }
    try check(resolutions == 2 && player.rate == 0, "Paused retry started playback")
    NotificationCenter.default.post(name: AVPlayerItem.didPlayToEndTimeNotification, object: original)
    try check(adapter.sample()?.ended == false, "Paused item reported EOF")

    let playing = target(3, playing: true, position: 650, seek: false)
    try await wait("playback before interruption", playing) { sample in
        sample?.ready == true && (sample?.positionMs ?? 0) > 800
    }
    let center = NotificationCenter.default
    center.post(name: AVPlayerItem.failedToPlayToEndTimeNotification, object: original)
    try await wait("interruption", playing) { _ in failures.count == 2 }
    try check(failures == [.itemFailed, .itemFailed] && adapter.sample() == nil,
              "Playback failure was treated as EOF")

    // Retry the same generation. Its old callbacks must not affect a playing
    // replacement, even though the SDK's generation is unchanged.
    let restarted = target(3, playing: true, position: 1_000, seek: false)
    adapter.apply(target: restarted)
    let oldPlayer = player
    player = AVPlayer()
    player.isMuted = true
    try check(adapter.retry(replacingPlayer: player) && oldPlayer.currentItem == nil,
              "Interrupted playback could not move to a new player")
    try await wait("playing replacement", restarted) { sample in
        sample?.ready == true && (sample?.positionMs ?? 0) > 1_150
    }
    guard let replacement = player.currentItem else { throw SmokeFailure("Missing replacement") }
    try check(replacement !== original && resolutions == 3, "Retry reused a failed item")
    center.post(name: AVPlayerItem.didPlayToEndTimeNotification, object: original)
    center.post(name: AVPlayerItem.failedToPlayToEndTimeNotification, object: original)
    try check(adapter.sample()?.ended == false && adapter.failure == nil, "Stale event affected the new item")

    // The supplied position stays at 1,000 ms, far below EOF. Only AVPlayer
    // reaching the end itself can complete this attempt.
    try await wait("natural end", restarted) { sample in
        guard let sample else { return false }
        return sample.generation == 3 && sample.ended && !sample.ready && sample.positionMs >= 1_900
    }
    adapter.apply(target: restarted)
    try check(adapter.sample()?.ended == true && failures.count == 2 && player.rate == 0,
              "End was cleared by a repeated tick")
    let replay = target(4, playing: true, position: 100, seek: false)
    try await wait("replay after EOF", replay) { sample in
        guard let sample else { return false }
        return sample.generation == 4 && sample.ready && !sample.ended && (200...1_500).contains(sample.positionMs)
    }
    try check(player.currentItem === replacement && resolutions == 3, "Replay unnecessarily reloaded the item")

    let repeated = target(5, entry: 2)
    adapter.apply(target: repeated)
    adapter.apply(target: repeated)
    try check(resolutions == 4 && player.currentItem !== replacement && player.rate == 0,
              "Repeated song did not replace the paused item exactly once")
    let foreign = target(6, entry: 3, provider: "opensubsonic:unknown")
    try await wait("unavailable song", foreign) { _ in failures.last == .unavailable }
    try check(player.currentItem == nil && adapter.sample() == nil, "Foreign song was not rejected")
    adapter.apply(target: target(7, entry: 4))
    adapter.apply(target: nil)
    try check(player.currentItem == nil && adapter.sample() == nil && player.rate == 0 &&
              adapter.failure == nil && !adapter.retry(), "Leaving retained a player or a pending retry")
}
