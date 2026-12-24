import AppKit
import CryptoKit
import Foundation

struct AppUpdateInfo: Equatable {
    let currentVersion: String
    let latestVersion: String
    let updateAvailable: Bool
    let releaseURL: URL?
    let releaseNotes: String
    let assetName: String
    let assetDownloadURL: URL
    let assetSize: Int64
    let checksumsDownloadURL: URL?
}

enum AppUpdateError: LocalizedError {
    case missingPublishedRelease
    case missingAsset(String, String)
    case missingChecksums(String)
    case missingChecksumEntry(String)
    case sha256Mismatch(expected: String, actual: String)
    case httpError(String)
    case mountFailed(String)
    case appNotFoundInDMG

    var errorDescription: String? {
        switch self {
        case .missingPublishedRelease:
            return "No published GitHub release found yet. Publish a versioned release tag (e.g. v0.1.0) to enable updates."
        case .missingAsset(let tag, let asset):
            return "Release \(tag) does not contain expected asset '\(asset)'."
        case .missingChecksums(let tag):
            return "Release \(tag) is missing SHA256SUMS.txt; refusing to install unverified update."
        case .missingChecksumEntry(let asset):
            return "No valid SHA-256 entry for '\(asset)' found in SHA256SUMS.txt."
        case .sha256Mismatch(let expected, let actual):
            return "SHA-256 verification failed: expected \(expected), got \(actual)."
        case .httpError(let msg):
            return msg
        case .mountFailed(let msg):
            return "Failed to mount update DMG: \(msg)"
        case .appNotFoundInDMG:
            return "Mounted update DMG does not contain VideoEncode.app."
        }
    }
}

private struct GitHubReleaseResponse: Decodable {
    let tag_name: String
    let html_url: String
    let body: String?
    let assets: [GitHubReleaseAsset]
}

private struct GitHubReleaseAsset: Decodable {
    let name: String
    let browser_download_url: String
    let size: Int64
}

@MainActor
final class AppUpdater: ObservableObject {
    static let githubRepo = "davidzejdlik/videoencode"
    static let expectedAssetName = "videoencode-macos-arm64.dmg"
    static let checksumsAssetName = "SHA256SUMS.txt"

    @Published var updateInfo: AppUpdateInfo?
    @Published var isChecking = false
    @Published var isInstalling = false
    @Published var progress: Double = 0
    @Published var statusMessage: String?
    @Published var errorMessage: String?
    @Published var dismissed = false

    private var currentVersion: String {
        (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String) ?? "1.0.0"
    }

    static func parseSemver(_ tag: String) -> (Int, Int, Int)? {
        var trimmed = tag.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("v") || trimmed.hasPrefix("V") {
            trimmed.removeFirst()
        }
        let core = trimmed.split(whereSeparator: { $0 == "-" || $0 == "+" }).first.map(String.init) ?? trimmed
        let parts = core.split(separator: ".")
        guard parts.count == 3,
              let major = Int(parts[0]),
              let minor = Int(parts[1]),
              let patch = Int(parts[2]) else {
            return nil
        }
        return (major, minor, patch)
    }

    static func isNewerVersion(current: String, latest: String) -> Bool {
        guard let cur = parseSemver(current), let lat = parseSemver(latest) else {
            return false
        }
        return lat > cur
    }

    static func parseSHA256Sums(content: String, filename: String) -> String? {
        let target = filename.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !target.isEmpty else { return nil }
        let hexChars = CharacterSet(charactersIn: "0123456789abcdefABCDEF")

        for rawLine in content.components(separatedBy: .newlines) {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty || line.hasPrefix("#") { continue }
            guard let wsIdx = line.firstIndex(where: { $0.isWhitespace }) else { continue }
            let hash = String(line[..<wsIdx]).trimmingCharacters(in: .whitespaces)
            var rest = String(line[wsIdx...]).trimmingCharacters(in: .whitespaces)
            if rest.hasPrefix("*") {
                rest.removeFirst()
                rest = rest.trimmingCharacters(in: .whitespaces)
            }
            let baseName = rest.split(whereSeparator: { $0 == "/" || $0 == "\\" }).last.map(String.init) ?? rest
            if (rest == target || baseName == target),
               hash.count == 64,
               hash.unicodeScalars.allSatisfy({ hexChars.contains($0) }) {
                return hash.lowercased()
            }
        }
        return nil
    }

    func checkForUpdates(manual: Bool) async {
        guard !isChecking && !isInstalling else { return }
        isChecking = true
        if manual {
            errorMessage = nil
            statusMessage = nil
        }
        defer { isChecking = false }

        guard let url = URL(string: "https://api.github.com/repos/\(Self.githubRepo)/releases/latest") else {
            return
        }
        var request = URLRequest(url: url, timeoutInterval: 15)
        request.setValue("videoencode/\(currentVersion)", forHTTPHeaderField: "User-Agent")
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")

        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            guard let http = response as? HTTPURLResponse else {
                throw AppUpdateError.httpError("Invalid HTTP response while checking for updates.")
            }
            if http.statusCode == 404 {
                throw AppUpdateError.missingPublishedRelease
            }
            guard (200...299).contains(http.statusCode) else {
                throw AppUpdateError.httpError("GitHub API returned HTTP \(http.statusCode).")
            }

            let release = try JSONDecoder().decode(GitHubReleaseResponse.self, from: data)
            guard let asset = release.assets.first(where: { $0.name == Self.expectedAssetName }),
                  let assetURL = URL(string: asset.browser_download_url) else {
                throw AppUpdateError.missingAsset(release.tag_name, Self.expectedAssetName)
            }

            let checksumsURL = release.assets
                .first(where: { $0.name == Self.checksumsAssetName })
                .flatMap { URL(string: $0.browser_download_url) }

            let available = Self.isNewerVersion(current: currentVersion, latest: release.tag_name)
            let info = AppUpdateInfo(
                currentVersion: currentVersion,
                latestVersion: release.tag_name,
                updateAvailable: available,
                releaseURL: URL(string: release.html_url),
                releaseNotes: release.body ?? "",
                assetName: asset.name,
                assetDownloadURL: assetURL,
                assetSize: asset.size,
                checksumsDownloadURL: checksumsURL
            )
            updateInfo = info
            if available {
                dismissed = false
                statusMessage = nil
                errorMessage = nil
            } else if manual {
                statusMessage = "You're up to date (v\(currentVersion))."
            }
        } catch {
            if manual {
                errorMessage = error.localizedDescription
            }
        }
    }

    func installUpdate() async {
        guard let info = updateInfo, !isInstalling else { return }
        guard let checksumsURL = info.checksumsDownloadURL else {
            errorMessage = AppUpdateError.missingChecksums(info.latestVersion).localizedDescription
            return
        }

        isInstalling = true
        progress = 0
        errorMessage = nil
        statusMessage = "Fetching \(Self.checksumsAssetName)..."

        let fm = FileManager.default
        let tempDir = fm.temporaryDirectory.appendingPathComponent("videoencode-update-\(UUID().uuidString)")
        let dmgURL = tempDir.appendingPathComponent(info.assetName)

        defer {
            isInstalling = false
        }

        do {
            try fm.createDirectory(at: tempDir, withIntermediateDirectories: true)

            var sumsReq = URLRequest(url: checksumsURL, timeoutInterval: 15)
            sumsReq.setValue("videoencode/\(currentVersion)", forHTTPHeaderField: "User-Agent")
            let (sumsData, sumsResp) = try await URLSession.shared.data(for: sumsReq)
            guard let sumsHTTP = sumsResp as? HTTPURLResponse, (200...299).contains(sumsHTTP.statusCode),
                  let sumsText = String(data: sumsData, encoding: .utf8) else {
                throw AppUpdateError.httpError("Failed to download \(Self.checksumsAssetName).")
            }
            guard let expectedSHA = Self.parseSHA256Sums(content: sumsText, filename: info.assetName) else {
                throw AppUpdateError.missingChecksumEntry(info.assetName)
            }

            statusMessage = "Downloading \(info.latestVersion)..."
            var dlReq = URLRequest(url: info.assetDownloadURL, timeoutInterval: 120)
            dlReq.setValue("videoencode/\(currentVersion)", forHTTPHeaderField: "User-Agent")
            let (bytes, dlResp) = try await URLSession.shared.bytes(for: dlReq)
            guard let dlHTTP = dlResp as? HTTPURLResponse, (200...299).contains(dlHTTP.statusCode) else {
                throw AppUpdateError.httpError("Failed to download \(info.assetName).")
            }

            let expectedLength = dlResp.expectedContentLength > 0 ? dlResp.expectedContentLength : info.assetSize
            fm.createFile(atPath: dmgURL.path, contents: nil)
            let handle = try FileHandle(forWritingTo: dmgURL)
            var hasher = SHA256()
            var buffer: [UInt8] = []
            buffer.reserveCapacity(65_536)
            var totalRead: Int64 = 0
            var lastUIUpdate = Date()

            do {
                for try await byte in bytes {
                    buffer.append(byte)
                    if buffer.count >= 65_536 {
                        let chunk = Data(buffer)
                        try handle.write(contentsOf: chunk)
                        hasher.update(data: chunk)
                        totalRead += Int64(buffer.count)
                        buffer.removeAll(keepingCapacity: true)
                        if Date().timeIntervalSince(lastUIUpdate) >= 0.15 {
                            if expectedLength > 0 {
                                progress = min(0.95, Double(totalRead) / Double(expectedLength) * 0.95)
                            }
                            lastUIUpdate = Date()
                        }
                    }
                }
                if !buffer.isEmpty {
                    let chunk = Data(buffer)
                    try handle.write(contentsOf: chunk)
                    hasher.update(data: chunk)
                    totalRead += Int64(buffer.count)
                }
                try handle.close()
            } catch {
                try? handle.close()
                try? fm.removeItem(at: tempDir)
                throw error
            }

            progress = 0.97
            statusMessage = "Verifying SHA-256 checksum..."
            let actualSHA = hasher.finalize().map { String(format: "%02x", $0) }.joined()
            guard actualSHA == expectedSHA else {
                try? fm.removeItem(at: tempDir)
                throw AppUpdateError.sha256Mismatch(expected: expectedSHA, actual: actualSHA)
            }

            let bundleURL = Bundle.main.bundleURL
            if bundleURL.pathExtension == "app" {
                progress = 0.99
                statusMessage = "Installing \(info.latestVersion) and restarting..."
                try mountAndScheduleReplace(
                    dmgURL: dmgURL,
                    tempDir: tempDir,
                    targetAppURL: bundleURL
                )
                NSApplication.shared.terminate(nil)
            } else {
                progress = 1.0
                statusMessage = "Verified SHA-256 (\(actualSHA.prefix(12))…). Opened \(info.assetName)."
                NSWorkspace.shared.open(dmgURL)
            }
        } catch {
            try? fm.removeItem(at: tempDir)
            errorMessage = error.localizedDescription
            statusMessage = nil
        }
    }

    private func mountAndScheduleReplace(dmgURL: URL, tempDir: URL, targetAppURL: URL) throws {
        let mountDir = tempDir.appendingPathComponent("mount")
        try FileManager.default.createDirectory(at: mountDir, withIntermediateDirectories: true)

        let attach = Process()
        attach.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
        attach.arguments = ["attach", dmgURL.path, "-mountpoint", mountDir.path, "-nobrowse", "-readonly", "-quiet"]
        let errPipe = Pipe()
        attach.standardError = errPipe
        try attach.run()
        attach.waitUntilExit()
        guard attach.terminationStatus == 0 else {
            let errText = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            throw AppUpdateError.mountFailed(errText.trimmingCharacters(in: .whitespacesAndNewlines))
        }

        let sourceApp = mountDir.appendingPathComponent("VideoEncode.app")
        guard FileManager.default.fileExists(atPath: sourceApp.path) else {
            let detach = Process()
            detach.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
            detach.arguments = ["detach", mountDir.path, "-quiet"]
            try? detach.run()
            detach.waitUntilExit()
            throw AppUpdateError.appNotFoundInDMG
        }

        let pid = ProcessInfo.processInfo.processIdentifier
        let scriptURL = tempDir.appendingPathComponent("apply_update.sh")
        let sq: (String) -> String = { "'" + $0.replacingOccurrences(of: "'", with: "'\\''") + "'" }
        let script = """
        #!/bin/sh
        while kill -0 \(pid) 2>/dev/null; do
          sleep 0.25
        done
        rm -rf \(sq(targetAppURL.path))
        ditto \(sq(sourceApp.path)) \(sq(targetAppURL.path))
        hdiutil detach \(sq(mountDir.path)) -quiet || true
        open \(sq(targetAppURL.path))
        rm -rf \(sq(tempDir.path))
        """
        try script.write(to: scriptURL, atomically: true, encoding: .utf8)

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sh")
        proc.arguments = [scriptURL.path]
        proc.standardOutput = nil
        proc.standardError = nil
        try proc.run()
    }
}
