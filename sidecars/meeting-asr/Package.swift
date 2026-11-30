// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "meeting-asr",
    platforms: [.macOS(.v14)],
    dependencies: [
        // Pinned to the revision measured in decision.meeting-realtime-stt.
        .package(url: "https://github.com/FluidInference/FluidAudio", revision: "993a9ff5e1bfc17400d5cb9dc63e1db553e150a1")
    ],
    targets: [
        .executableTarget(
            name: "meeting-asr",
            dependencies: [.product(name: "FluidAudio", package: "FluidAudio")]
        )
    ]
)
