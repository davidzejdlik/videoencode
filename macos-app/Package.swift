// swift-tools-version: 5.9

import PackageDescription

let package = Package(
    name: "VideoEncodeApp",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .executable(name: "VideoEncodeApp", targets: ["VideoEncodeApp"])
    ],
    targets: [
        .executableTarget(
            name: "VideoEncodeApp",
            path: "Sources/VideoEncodeApp"
        )
    ]
)
