#if canImport(AVFoundation)
import AVFoundation

/// One speculative asset. Keep the item off the real player until its exact
/// queue entry becomes current. AVFoundation owns all asynchronous work, so
/// completion cannot affect the current item's observers or readiness.
@available(iOS 14, macOS 11, *)
final class AVItemPreload {
    let entry: QueueEntry
    private var item: AVPlayerItem?
    private static let keys = ["playable", "tracks", "duration"]

    init(entry: QueueEntry, item: AVPlayerItem?) {
        self.entry = entry
        self.item = item
        // Start the media probe on iOS 14 as well as newer systems. This can
        // trigger initial byte-range requests through an asset resource loader.
        item?.asset.loadValuesAsynchronously(forKeys: Self.keys) {}
    }

    /// Transfer an in-flight or successful load. A failed or unavailable
    /// speculative item gets a normal resolution attempt on promotion.
    func take(_ current: QueueEntry) -> AVPlayerItem? {
        guard current == entry, let item, item.status != .failed else { return nil }
        for key in Self.keys {
            let status = item.asset.statusOfValue(forKey: key, error: nil)
            if status == .failed || status == .cancelled { return nil }
            if key == "playable", status == .loaded, !item.asset.isPlayable { return nil }
        }
        self.item = nil
        return item
    }

    deinit {
        item?.cancelListenMeshStream()
        item?.asset.cancelLoading()
    }
}
#endif
