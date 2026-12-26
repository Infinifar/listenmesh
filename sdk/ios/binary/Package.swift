// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "ListenMesh",
    platforms: [.iOS(.v14)],
    products: [.library(name: "ListenMesh", targets: ["ListenMesh"])],
    targets: [.binaryTarget(name: "ListenMesh", path: "ListenMesh.xcframework")]
)
