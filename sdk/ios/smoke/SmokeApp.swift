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
        let result: String
        do {
            guard let vectors = Bundle.main.url(forResource: "v0", withExtension: "hex") else {
                throw CocoaError(.fileNoSuchFile)
            }
            try checkAdapters()
            result = try Consumer.check(vectors: vectors)
        } catch {
            result = "Swift smoke failed: \(error)"
        }

        do {
            let documents = try FileManager.default.url(
                for: .documentDirectory, in: .userDomainMask, appropriateFor: nil, create: true
            )
            let report = documents.appendingPathComponent("listenmesh-sdk-smoke.txt")
            try result.write(to: report, atomically: true, encoding: .utf8)
        } catch {
            fatalError("Could not write the smoke test result: \(error)")
        }

        let label = UILabel()
        label.text = result
        label.textAlignment = .center
        label.numberOfLines = 0
        label.backgroundColor = .systemBackground
        let controller = UIViewController()
        controller.view = label
        let window = UIWindow(windowScene: scene)
        window.rootViewController = controller
        self.window = window
        window.makeKeyAndVisible()
    }
}

@MainActor
private func checkAdapters() throws {
    let player = AVPlayer()
    var resolutions = 0
    let adapter = AVRoomPlayer(player: player) { content in
        guard content.provider == "opensubsonic:home" else { return nil }
        resolutions += 1
        return AVPlayerItem(asset: AVMutableComposition())
    }
    try Consumer.checkRoomConnection(player: adapter)

    func target(_ id: UInt64, _ provider: String = "opensubsonic:home") -> PlaybackTarget {
        let song = Content(provider: provider, id: "song-1", durationHint: nil, fingerprint: nil)
        return PlaybackTarget(generation: id, current: QueueEntry(entryId: id, content: song, addedBy: nil),
                              next: nil, state: .paused, positionMs: 400, nominalRate: 0, rate: 0, seek: true)
    }
    adapter.apply(target: target(1))
    guard let original = player.currentItem else { preconditionFailure("Missing player item") }
    adapter.apply(target: target(1))
    precondition(resolutions == 1 && player.currentItem === original && player.rate == 0)
    adapter.apply(target: target(2))
    precondition(resolutions == 2 && player.currentItem !== original)
    adapter.apply(target: target(2))
    guard let replacement = player.currentItem else { preconditionFailure("Missing replacement") }
    NotificationCenter.default.post(name: .AVPlayerItemDidPlayToEndTime, object: original)
    precondition(player.currentItem === replacement && resolutions == 2)
    let sample = adapter.sample()
    precondition(sample?.generation == 2 && sample?.ended == false && sample?.ready == false)
    adapter.apply(target: target(3, "opensubsonic:unknown"))
    precondition(player.currentItem == nil && adapter.sample() == nil)
    adapter.apply(target: target(4))
    adapter.apply(target: nil)
    precondition(player.currentItem == nil && adapter.sample() == nil && player.rate == 0)
}
