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
            guard let (bounds, total) = Self.contentRange(range), total > start else { return nil }
            let limit = min(end, total)
            let positions = bounds.split(separator: "-", omittingEmptySubsequences: false)
            guard positions.count == 2, Self.decimal(positions[0]) == start,
                  Self.decimal(positions[1]) == limit - 1,
                  length < 0 || length == limit - start else { return nil }
            size = total
            cursor = start
        case 416:
            // An in-bounds range rejected by the server is still a failure.
            guard let (bounds, total) = Self.contentRange(range), bounds == "*",
                  total > 0, start >= total else { return nil }
            size = total
            cursor = total
        default:
            return nil
        }
        guard knownSize == nil || knownSize == size else { return nil }
        self.end = min(end, size)
    }

    // RFC 9110 sections 14.1 and 14.4 allow mixed case and padded decimals.
    private static func contentRange(_ header: String?) -> (Substring, Int64)? {
        guard let header else { return nil }
        let unitAndRange = header.split(separator: " ", omittingEmptySubsequences: false)
        guard unitAndRange.count == 2, unitAndRange[0].lowercased() == "bytes" else { return nil }
        let parts = unitAndRange[1].split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 2, let total = decimal(parts[1]) else { return nil }
        return (parts[0], total)
    }

    private static func decimal(_ text: Substring) -> Int64? {
        guard !text.isEmpty, text.utf8.allSatisfy({ (48...57).contains($0) }) else { return nil }
        return Int64(text)
    }
}
