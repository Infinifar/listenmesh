// Keep HTTP interval validation independent of AVFoundation so the host SDK
// checks can exercise reads that the simulator's decoder may never issue.
struct SongResponse {
    let size: Int64
    let cursor: Int64
    let end: Int64
    var atEOF: Bool { cursor == end }

    init?(start: Int64, end: Int64, status: Int, range: String?, length: Int64, knownSize: Int64?) {
        guard start >= 0, end > start else { return nil }
        switch status {
        case 200:
            // Range ignored. Discard the prefix unless already at EOF.
            guard range == nil, length > 0 else { return nil }
            size = length
            cursor = start >= length ? length : 0
        case 206:
            guard let range, let total = Int64(range.split(separator: "/").last ?? ""),
                  total > start else { return nil }
            let limit = min(end, total)
            guard range == "bytes \(start)-\(limit - 1)/\(total)",
                  length < 0 || length == limit - start else { return nil }
            size = total
            cursor = start
        case 416:
            // An in-bounds range rejected by the server is still a failure.
            guard let range, let total = Int64(range.split(separator: "/").last ?? ""),
                  total > 0, start >= total, range == "bytes */\(total)" else { return nil }
            size = total
            cursor = total
        default:
            return nil
        }
        guard knownSize == nil || knownSize == size else { return nil }
        self.end = min(end, size)
    }
}
