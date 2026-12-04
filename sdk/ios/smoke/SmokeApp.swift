import UIKit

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
