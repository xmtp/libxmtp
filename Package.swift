// swift-tools-version: 6.1
import PackageDescription

let binary = Target.binaryTarget(
    name: "xmtp_sdkFFI",
    url: "https://github.com/xmtp/libxmtp/releases/download/libxmtp-ios-8.0.0/XmtpSdkFFI.zip",
    checksum: "04a046972dbdafc7b9c4381663993da0ad5c6fb48a6b197f757fc76e76fde57a"
)

let package = Package(
    name: "XmtpSdk",
    platforms: [.iOS(.v14), .macOS(.v11)],
    products: [.library(name: "XmtpSdk", targets: ["XmtpSdk"])],
    dependencies: [.package(url: "https://github.com/swiftlang/swift-docc-plugin", from: "1.4.0")],
    targets: [
        binary,
        .target(name: "XmtpSdk", dependencies: ["xmtp_sdkFFI"], path: "sdks/ios/Sources/XmtpSdk"),
        .testTarget(name: "XmtpSdkTests", dependencies: ["XmtpSdk"], path: "sdks/ios/Tests/XmtpSdkTests"),
    ],
    swiftLanguageModes: [.v5]
)
