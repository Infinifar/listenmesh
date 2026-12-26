import Foundation

@main
struct SwiftMain {
    @MainActor
    static func main() throws {
        if #available(macOS 11, *) {
            try Consumer.checkRoomConnection()
        }
        let vectors = URL(fileURLWithPath: CommandLine.arguments[1])
        print(try Consumer.check(vectors: vectors))
    }
}
