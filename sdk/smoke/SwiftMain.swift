import Foundation

@main
struct SwiftMain {
    static func main() throws {
        let vectors = URL(fileURLWithPath: CommandLine.arguments[1])
        print(try Consumer.check(vectors: vectors))
    }
}
