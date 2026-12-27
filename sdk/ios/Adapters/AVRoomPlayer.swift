#if canImport(AVFoundation)
import AVFoundation

/// Drive a dedicated AVPlayer from a WebSocketRoom on the main actor.
/// Resolve the reference using local policy and return a fresh, unattached
/// item. The resolver must return promptly. Return nil for unavailable tracks.
@available(iOS 14, macOS 11, *)
@MainActor
public final class AVRoomPlayer: PlayerAdapter {
    /// No media URLs or provider errors are copied into room state.
    public enum Failure: Equatable {
        case unavailable
        case itemFailed
        case playerFailed
    }

    /// Delivered once per failed attempt on the main queue, outside RoomClient callbacks.
    public var onFailure: ((QueueEntry, Failure) -> Void)?
    public private(set) var failure: Failure?

    /// Opt in to probing one next item. Supply an independent asset per
    /// resolution. Turn this off to cancel a pending probe immediately.
    public var preloadsNextItem = false {
        didSet { if !preloadsNextItem { preload = nil } }
    }

    private var preload: AVItemPreload?
    private var interruption: UUID?
    private var awaitingTarget = false
    private var player: AVPlayer
    private let resolve: (Content) -> AVPlayerItem?
    private var target: PlaybackTarget?
    private var observers = [NSObjectProtocol]()
    private var needsSeek = false
    private var seeking = false
    private var ended = false
    private var operation: UInt64 = 0

    public init(player: AVPlayer, resolve: @escaping (Content) -> AVPlayerItem?) {
        self.player = player
        self.resolve = resolve
    }

    deinit {
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
    }

    public nonisolated func apply(target: PlaybackTarget?) {
        MainActor.assumeIsolated { accept(target) }
    }

    public nonisolated func sample() -> PlayerSample? {
        MainActor.assumeIsolated { measurement() }
    }

    /// Stop local output during a call or when the app loses playback
    /// permission. The room continues independently. Keep the returned token
    /// for the corresponding reactivation, replacing any earlier token.
    public func suspendPlayback() -> UUID {
        let token = UUID()
        interruption = token
        awaitingTarget = false
        preload = nil
        invalidate()
        player.pause()
        replaceItem(nil)
        return token
    }

    /// Call after the app has successfully reactivated its audio session.
    /// Only a fresh target may restart playback, even for the same generation.
    @discardableResult
    public func resumePlayback(after token: UUID) -> Bool {
        guard interruption == token else { return false }
        interruption = nil
        awaitingTarget = true
        return true
    }

    /// Resolve the failed entry again at its latest room position. Supply a
    /// new, dedicated AVPlayer if the engine itself failed. Returns true when
    /// a retry was started. Readiness is still reported through sample().
    @discardableResult
    public func retry(replacingPlayer replacement: AVPlayer? = nil) -> Bool {
        guard interruption == nil, !awaitingTarget,
              failure != nil, let current = target, (replacement ?? player).status != .failed else {
            return false
        }
        if let replacement { player = replacement }
        load(current)
        return true
    }

    private func replaceItem(_ next: AVPlayerItem?) {
        if let old = player.currentItem, old !== next { old.cancelListenMeshStream() }
        player.replaceCurrentItem(with: next)
    }

    private func invalidate() {
        operation &+= 1
        for observer in observers { NotificationCenter.default.removeObserver(observer) }
        observers.removeAll()
        if seeking { player.currentItem?.cancelPendingSeeks() }
        seeking = false
        needsSeek = false
        ended = false
    }

    private func fail(_ reason: Failure) {
        guard failure == nil, let entry = target?.current else { return }
        failure = reason
        preload = nil
        invalidate()
        player.pause()
        replaceItem(nil)
        let serial = operation
        DispatchQueue.main.async { [weak self] in
            guard let self, self.operation == serial else { return }
            self.onFailure?(entry, reason)
        }
    }

    private func observe(_ item: AVPlayerItem) {
        let serial = operation
        let center = NotificationCenter.default
        observers.append(center.addObserver(
            forName: AVPlayerItem.didPlayToEndTimeNotification, object: item, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.operation == serial, self.target?.state == .playing,
                      !self.seeking, !self.needsSeek else { return }
                self.ended = true
            }
        })
        observers.append(center.addObserver(
            forName: AVPlayerItem.failedToPlayToEndTimeNotification, object: item, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.operation == serial else { return }
                self.fail(self.player.status == .failed ? .playerFailed : .itemFailed)
            }
        })
    }

    private func prepareNext(_ next: PlaybackTarget) {
        guard preloadsNextItem, failure == nil, let entry = next.next, entry != next.current else {
            preload = nil
            return
        }
        guard preload?.entry != entry else { return }
        preload = nil
        let candidate = resolve(entry.content)
        // Never let cancellation affect an asset already used by the head.
        let separate = candidate?.asset !== player.currentItem?.asset
        preload = AVItemPreload(entry: entry, item: separate ? candidate : nil)
    }

    private func load(_ next: PlaybackTarget) {
        invalidate()
        failure = nil
        player.pause()
        guard player.status != .failed else { return fail(.playerFailed) }
        let prepared = preload?.take(next.current)
        preload = nil
        guard let item = prepared ?? resolve(next.current.content) else { return fail(.unavailable) }
        needsSeek = true
        observe(item)
        replaceItem(item)
        render()
        prepareNext(next)
    }

    private func accept(_ next: PlaybackTarget?) {
        let previous = target
        target = next
        guard let next else {
            preload = nil
            awaitingTarget = false
            invalidate()
            failure = nil
            player.pause()
            replaceItem(nil)
            return
        }
        let changed = previous?.current != next.current
        if changed { failure = nil }
        guard interruption == nil else { return }
        let reload = changed || awaitingTarget
        awaitingTarget = false
        // A play, pause or rate change can update the retry position, but
        // must never re-open a failed stream on each tick.
        guard failure == nil else { return }
        if reload {
            load(next)
            return
        }
        if previous?.generation != next.generation {
            let align = needsSeek || seeking || ended || next.seek
            invalidate()
            needsSeek = align
            if let item = player.currentItem { observe(item) }
        }
        render()
        prepareNext(next)
    }

    // Both sample and apply run on every SDK tick. Check status before the
    // sample so a load failure cannot be interpreted as a natural end.
    private func checkedItem() -> AVPlayerItem? {
        guard interruption == nil, !awaitingTarget, failure == nil, target != nil else { return nil }
        if player.status == .failed {
            fail(.playerFailed)
            return nil
        }
        guard let item = player.currentItem, item.status != .failed else {
            fail(.itemFailed)
            return nil
        }
        return item
    }

    private func render() {
        guard let target, let item = checkedItem() else { return }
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
        // No clock or buffered ranges exist during an asset probe. Reading
        // them synchronously can block playback and delay failure recovery.
        guard let target, let item = checkedItem(), item.status == .readyToPlay else { return nil }
        let time = item.currentTime()
        let position = milliseconds(time)
        // Only the range containing the playhead counts. Data beyond a gap
        // cannot make a suspended player ready to resume.
        let ranges = item.loadedTimeRanges
        let range = ranges.lazy.map { $0.timeRangeValue }.first {
            CMTimeRangeContainsTime($0, time: time)
        }
        let ready = position != nil && !item.isPlaybackBufferEmpty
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
