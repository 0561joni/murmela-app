// swift-tools-version: 6.2
// Resident live-pair helper: Nemotron streaming preview + Parakeet v3 final pass.
import PackageDescription

let package = Package(
    name: "MurmelaFluidWorker",
    platforms: [.macOS(.v14)],
    dependencies: [
        // Pinned to v0.18.5 by exact revision (see manifest.json). The
        // NemoTextProcessing trait links a prebuilt binary and is not needed.
        .package(
            url: "https://github.com/FluidInference/FluidAudio.git",
            revision: "84f3724aa6fd7b53cb90360270acdf0276665fb4",
            traits: []
        )
    ],
    targets: [
        .executableTarget(
            name: "MurmelaFluidWorker",
            dependencies: [.product(name: "FluidAudio", package: "FluidAudio")],
            swiftSettings: [.swiftLanguageMode(.v6)]
        )
    ]
)
