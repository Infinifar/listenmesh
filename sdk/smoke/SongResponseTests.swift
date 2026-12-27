@main
struct SongResponseTests {
    static func main() {
        func read(_ start: Int64, _ status: Int, _ range: String?, _ length: Int64,
                  knownSize: Int64? = nil) -> SongResponse? {
            SongResponse(start: start, end: start + 4, status: status, range: range,
                         length: length, knownSize: knownSize)
        }

        for offset: Int64 in [10, 11] {
            // Even a nonempty 416 error document must not reach the decoder.
            for response in [read(offset, 416, "bytes */10", 37),
                             read(offset, 416, "Bytes */010", 37), read(offset, 200, nil, 10)] {
                precondition(response?.atEOF == true && response?.size == 10 && response?.end == 10)
            }
        }
        precondition(read(8, 416, "bytes */10", 0) == nil)
        precondition(read(10, 416, "bytes */10", 0, knownSize: 11) == nil)
        for range in [nil, "bytes */0", "bytes */-1", "bytes */+10", "bytes 0-9/10", "bytes */10/10"] {
            precondition(read(10, 416, range, 0) == nil)
        }
        precondition(read(0, 200, nil, 0) == nil)
        precondition(read(8, 200, nil, -1) == nil)
        precondition(read(8, 200, "bytes 8-9/10", 10) == nil)
        let full = read(8, 200, nil, 10)
        precondition(full?.cursor == 0 && full?.end == 10 && full?.atEOF == false)
        for range in ["bytes 8-9/10", "Bytes 008-009/010"] {
            let partial = read(8, 206, range, 2, knownSize: 10)
            precondition(partial?.cursor == 8 && partial?.end == 10 && partial?.atEOF == false)
        }
        for range in ["items 8-9/10", "bytes +8-9/10", "bytes 8-9/*",
                      "bytes 8-9/9223372036854775808", "bytes 8-9/10, bytes 8-9/10"] {
            precondition(read(8, 206, range, 2) == nil)
        }
        precondition(read(8, 206, "bytes 8-11/16", -1)?.end == 12)
        precondition(read(8, 206, "bytes 8-9/10", 1) == nil)
        precondition(read(8, 206, "bytes 9-9/10", 1) == nil)
        precondition(read(8, 403, "bytes */8", 0) == nil)
        print("Swift stream responses passed partial, ignored, EOF and invalid ranges")
    }
}
