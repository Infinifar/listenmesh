#if canImport(AVFoundation)
import AVFoundation

/// Drive a dedicated AVPlayer from a WebSocketRoom on the main actor.
/// Resolve the reference using local policy and return a fresh, unattached
/// item. The resolver must return promptly. Return nil for unavailable tracks.
@available(iOS 14, macOS 11, *)
@MainActor
public final class AVRoomPlayer: PlayerAdapter {
    private let player: AVPlayer
    private let resolve: (Content) -> AVPlayerItem?
    private var target: PlaybackTarget?
    private var observer: NSObjectProtocol?
    private var needsSeek = false
    private var seeking = false
    private var ended = false
    private var operation: UInt64 = 0

    public init(player: AVPlayer, resolve: @escaping (Content) -> AVPlayerItem?) {
        self.player = player
        self.resolve = resolve
    }

    deinit {
        if let observer { NotificationCenter.default.removeObserver(observer) }
    }

    public nonisolated func apply(target: PlaybackTarget?) {
        MainActor.assumeIsolated { accept(target) }
    }

    public nonisolated func sample() -> PlayerSample? {
        MainActor.assumeIsolated { measurement() }
    }

    private func accept(_ next: PlaybackTarget?) {
        let replaced = target?.current != next?.current
        if replaced || target?.generation != next?.generation || next == nil {
            operation &+= 1
            if let observer { NotificationCenter.default.removeObserver(observer) }
            observer = nil
            if seeking { player.currentItem?.cancelPendingSeeks() }
            // A previous end notification cannot complete a newly issued timeline.
            needsSeek = replaced || needsSeek || seeking || ended || next?.seek == true
            seeking = false
            if needsSeek { ended = false }
            if replaced || next == nil {
                player.pause()
                player.replaceCurrentItem(with: next.flatMap { resolve($0.current.content) })
            }
            if let item = player.currentItem {
                let serial = operation
                observer = NotificationCenter.default.addObserver(
                    forName: .AVPlayerItemDidPlayToEndTime, object: item, queue: .main
                ) { [weak self] _ in
                    guard let self else { return }
                    MainActor.assumeIsolated {
                        guard self.operation == serial,
                              self.target?.state == .playing, !self.seeking, !self.needsSeek else { return }
                        self.ended = true
                    }
                }
            }
        }
        target = next
        render()
    }

    private func render() {
        guard let target, let item = player.currentItem else { return }
        let playing = target.state == .playing && target.rate > 0
        if !playing || needsSeek || ended { player.pause() }
        guard item.status == .readyToPlay, !seeking else { return }

        if needsSeek {
            guard let position = Int64(exactly: target.positionMs) else { return }
            // Joining past the end may never produce an end notification.
            if let duration = milliseconds(item.duration), duration > 0, target.positionMs >= duration {
                ended = true
                needsSeek = false
                return
            }
            let serial = operation
            needsSeek = false
            seeking = true
            let time = CMTime(value: position, timescale: 1000)
            item.seek(to: time, toleranceBefore: .zero, toleranceAfter: .zero) { [weak self] finished in
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.operation == serial else { return }
                    self.seeking = false
                    self.needsSeek = !finished
                    if finished { self.render() }
                }
            }
        } else if playing && !ended {
            let desired = Float(target.rate) / 1_000_000
            if player.rate != desired { player.rate = desired }
        }
    }

    private func measurement() -> PlayerSample? {
        guard let target, let item = player.currentItem else { return nil }
        let time = item.currentTime()
        let position = milliseconds(time)
        // Only the range containing the playhead counts. Data beyond a gap
        // cannot make a suspended player ready to resume.
        let ranges = item.loadedTimeRanges
        let range = ranges.lazy.map { $0.timeRangeValue }.first {
            CMTimeRangeContainsTime($0, time: time)
        }
        let ready = position != nil && item.status == .readyToPlay && !item.isPlaybackBufferEmpty
            && (ranges.isEmpty || range != nil) && !needsSeek && !seeking && !ended
            && (target.state != .playing || player.timeControlStatus == .playing)
        return PlayerSample(generation: target.generation, positionMs: position ?? 0, ready: ready,
                            bufferedUntil: range.flatMap { milliseconds(CMTimeRangeGetEnd($0)) },
                            ended: ended && target.state == .playing)
    }

    private func milliseconds(_ time: CMTime) -> UInt64? {
        let value = time.seconds * 1000
        guard value.isFinite, value >= 0, value < Double(UInt64.max) else { return nil }
        return UInt64(value)
    }
}
#endif
