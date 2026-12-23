import Foundation

enum CLIError: LocalizedError {
    case scriptNotFound(String)
    case pythonNotFound
    case cancelled
    case processFailed(code: Int32, message: String)
    case invalidJSON(String)

    var errorDescription: String? {
        switch self {
        case .scriptNotFound(let hint):
            return "Could not locate videoencode.py (\(hint))."
        case .pythonNotFound:
            return "Could not locate python3 interpreter."
        case .cancelled:
            return "Operation cancelled."
        case .processFailed(let code, let message):
            let cleaned = message.trimmingCharacters(in: .whitespacesAndNewlines)
            return cleaned.isEmpty ? "CLI exited with status \(code)." : cleaned
        case .invalidJSON(let detail):
            return "Failed to parse CLI response: \(detail)"
        }
    }
}

final class CLIRunner {
    static let shared = CLIRunner()

    private static let pythonCandidates = [
        "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
        "/opt/homebrew/bin/python3",
        "/usr/local/bin/python3",
        "/usr/bin/python3"
    ]

    private let decoder = JSONDecoder()
    private let stateLock = NSLock()
    private var activeMediaProcess: Process?
    private var mediaCancelled = false
    private var activeModelProcess: Process?
    private var modelCancelled = false

    private init() {}

    func cancelCurrent() {
        stateLock.lock()
        mediaCancelled = true
        let proc = activeMediaProcess
        stateLock.unlock()
        if let proc, proc.isRunning {
            proc.terminate()
        }
    }

    func cancelModelDownload() {
        stateLock.lock()
        modelCancelled = true
        let proc = activeModelProcess
        stateLock.unlock()
        if let proc, proc.isRunning {
            proc.terminate()
        }
    }

    func locateBundledNativeCLI() -> URL? {
        let fm = FileManager.default
        let candidate = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/videoencode")
        if fm.isExecutableFile(atPath: candidate.path) {
            return candidate
        }
        return nil
    }

    func locateScript() throws -> URL {
        let fm = FileManager.default

        if let envRoot = ProcessInfo.processInfo.environment["VIDEOENCODE_ROOT"], !envRoot.isEmpty {
            let candidate = URL(fileURLWithPath: envRoot).appendingPathComponent("videoencode.py")
            if fm.isExecutableFile(atPath: candidate.path) || fm.fileExists(atPath: candidate.path) {
                return candidate
            }
        }

        let startURLs: [URL] = [
            Bundle.main.bundleURL,
            URL(fileURLWithPath: fm.currentDirectoryPath)
        ]

        for start in startURLs {
            var dir = start
            for _ in 0..<8 {
                let candidate = dir.appendingPathComponent("videoencode.py")
                if fm.fileExists(atPath: candidate.path) {
                    return candidate
                }
                let parent = dir.deletingLastPathComponent()
                if parent.path == dir.path {
                    break
                }
                dir = parent
            }
        }

        throw CLIError.scriptNotFound("checked VIDEOENCODE_ROOT, bundle parents, and current working directory")
    }

    func locatePython() throws -> String {
        let fm = FileManager.default
        for path in Self.pythonCandidates where fm.isExecutableFile(atPath: path) {
            return path
        }
        throw CLIError.pythonNotFound
    }

    private func buildEnvironment() -> [String: String] {
        var env = ProcessInfo.processInfo.environment
        let extraPaths = [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/Library/Frameworks/Python.framework/Versions/Current/bin"
        ]
        let existing = env["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin"
        env["PATH"] = (extraPaths + [existing]).joined(separator: ":")
        return env
    }

    func run(
        arguments: [String],
        trackForCancel: Bool = true,
        isModelOperation: Bool = false,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> Data {
        let nativeCLI = locateBundledNativeCLI()
        let executableURL: URL
        let processArgs: [String]
        if let nativeCLI {
            executableURL = nativeCLI
            processArgs = arguments
        } else {
            let scriptURL = try locateScript()
            let pythonPath = try locatePython()
            executableURL = URL(fileURLWithPath: pythonPath)
            processArgs = [scriptURL.path] + arguments
        }
        let env = buildEnvironment()

        return try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let process = Process()
                process.executableURL = executableURL
                process.arguments = processArgs
                process.environment = env
                process.currentDirectoryURL = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first ?? FileManager.default.homeDirectoryForCurrentUser

                let stdoutPipe = Pipe()
                let stderrPipe = Pipe()
                process.standardOutput = stdoutPipe
                process.standardError = stderrPipe

                let bufferLock = NSLock()
                var stderrBuffer = Data()
                var rawErrorLines: [String] = []
                let lineDecoder = JSONDecoder()

                func handleLine(_ line: String) {
                    let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !trimmed.isEmpty else { return }
                    if trimmed.hasPrefix("PROGRESS:") {
                        let jsonPart = String(trimmed.dropFirst("PROGRESS:".count))
                        if let data = jsonPart.data(using: .utf8),
                           let event = try? lineDecoder.decode(CLIProgressEvent.self, from: data) {
                            onProgress?(event)
                        }
                    } else {
                        bufferLock.lock()
                        rawErrorLines.append(trimmed)
                        bufferLock.unlock()
                        onLogLine?(trimmed)
                    }
                }

                func consumeChunk(_ chunk: Data) {
                    guard !chunk.isEmpty else { return }
                    var linesToProcess: [String] = []
                    bufferLock.lock()
                    stderrBuffer.append(chunk)
                    var searchStart = stderrBuffer.startIndex
                    while let newlineIndex = stderrBuffer[searchStart...].firstIndex(of: 0x0A) {
                        let lineData = stderrBuffer[searchStart..<newlineIndex]
                        searchStart = stderrBuffer.index(after: newlineIndex)
                        if let line = String(data: lineData, encoding: .utf8) {
                            linesToProcess.append(line)
                        }
                    }
                    if searchStart > stderrBuffer.startIndex {
                        stderrBuffer.removeSubrange(..<searchStart)
                    }
                    bufferLock.unlock()
                    for line in linesToProcess {
                        handleLine(line)
                    }
                }

                let stderrHandle = stderrPipe.fileHandleForReading
                stderrHandle.readabilityHandler = { handle in
                    let data = handle.availableData
                    consumeChunk(data)
                }

                if trackForCancel {
                    self.stateLock.lock()
                    if isModelOperation {
                        self.activeModelProcess = process
                        self.modelCancelled = false
                    } else {
                        self.activeMediaProcess = process
                        self.mediaCancelled = false
                    }
                    self.stateLock.unlock()
                }

                do {
                    try process.run()
                } catch {
                    stderrHandle.readabilityHandler = nil
                    if trackForCancel {
                        self.stateLock.lock()
                        if isModelOperation {
                            self.activeModelProcess = nil
                        } else {
                            self.activeMediaProcess = nil
                        }
                        self.stateLock.unlock()
                    }
                    continuation.resume(throwing: error)
                    return
                }

                let stdoutData = stdoutPipe.fileHandleForReading.readDataToEndOfFile()
                process.waitUntilExit()

                stderrHandle.readabilityHandler = nil
                let remaining = stderrHandle.readDataToEndOfFile()
                consumeChunk(remaining)

                // Flush any trailing unterminated line
                var trailing: String?
                bufferLock.lock()
                if !stderrBuffer.isEmpty {
                    trailing = String(data: stderrBuffer, encoding: .utf8)
                    stderrBuffer.removeAll()
                }
                bufferLock.unlock()
                if let trailing {
                    handleLine(trailing)
                }

                var cancelled = false
                if trackForCancel {
                    self.stateLock.lock()
                    if isModelOperation {
                        cancelled = self.modelCancelled
                        self.activeModelProcess = nil
                        self.modelCancelled = false
                    } else {
                        cancelled = self.mediaCancelled
                        self.activeMediaProcess = nil
                        self.mediaCancelled = false
                    }
                    self.stateLock.unlock()
                }

                if cancelled {
                    continuation.resume(throwing: CLIError.cancelled)
                    return
                }

                if process.terminationStatus != 0 {
                    bufferLock.lock()
                    let errMsg = rawErrorLines.joined(separator: "\n")
                    bufferLock.unlock()
                    let outStr = String(data: stdoutData, encoding: .utf8) ?? ""
                    let msg = errMsg.isEmpty ? outStr : errMsg
                    continuation.resume(throwing: CLIError.processFailed(code: process.terminationStatus, message: msg))
                    return
                }

                continuation.resume(returning: stdoutData)
            }
        }
    }

    private func runJSON<T: Decodable>(
        _ arguments: [String],
        as type: T.Type,
        trackForCancel: Bool = true,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> T {
        let data = try await run(
            arguments: arguments + ["--json"],
            trackForCancel: trackForCancel,
            onProgress: onProgress,
            onLogLine: onLogLine
        )
        do {
            return try decoder.decode(T.self, from: data)
        } catch {
            let preview = String(data: data, encoding: .utf8) ?? "<binary>"
            throw CLIError.invalidJSON("\(error.localizedDescription)\n\(preview.prefix(400))")
        }
    }

    func encode(
        input: URL?,
        output: URL?,
        preset: PresetOption,
        cover: URL? = nil,
        text: String? = nil,
        password: String? = nil,
        keyfile: URL? = nil,
        repeats: Int? = nil,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> EncodeResult {
        var args = ["encode"]
        if let input {
            args.append(input.path)
        }
        args.append(contentsOf: ["--preset", preset.rawValue, "--progress"])
        if let cover {
            args.append(contentsOf: ["--cover", cover.path])
        }
        if let text {
            args.append(contentsOf: ["--text", text])
        }
        if let password, !password.isEmpty {
            args.append(contentsOf: ["--password", password])
        }
        if let keyfile {
            args.append(contentsOf: ["--keyfile", keyfile.path])
        }
        if let repeats {
            args.append(contentsOf: ["--repeats", String(repeats)])
        }
        if let output {
            args.append(contentsOf: ["-o", output.path])
        }
        return try await runJSON(
            args,
            as: EncodeResult.self,
            trackForCancel: true,
            onProgress: onProgress,
            onLogLine: onLogLine
        )
    }

    func decode(
        source: String,
        output: URL?,
        force: Bool,
        password: String? = nil,
        keyfile: URL? = nil,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> DecodeResult {
        var args = ["decode", source, "--progress"]
        if let output {
            args.append(contentsOf: ["-o", output.path])
        }
        if force {
            args.append("--force")
        }
        if let password, !password.isEmpty {
            args.append(contentsOf: ["--password", password])
        }
        if let keyfile {
            args.append(contentsOf: ["--keyfile", keyfile.path])
        }
        return try await runJSON(
            args,
            as: DecodeResult.self,
            trackForCancel: true,
            onProgress: onProgress,
            onLogLine: onLogLine
        )
    }

    func decode(
        video: URL,
        output: URL?,
        force: Bool,
        password: String? = nil,
        keyfile: URL? = nil,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> DecodeResult {
        try await decode(
            source: video.path,
            output: output,
            force: force,
            password: password,
            keyfile: keyfile,
            onProgress: onProgress,
            onLogLine: onLogLine
        )
    }

    func inspect(
        source: String,
        password: String? = nil,
        keyfile: URL? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> InspectResult {
        var args = ["info", source]
        if let password, !password.isEmpty {
            args.append(contentsOf: ["--password", password])
        }
        if let keyfile {
            args.append(contentsOf: ["--keyfile", keyfile.path])
        }
        return try await runJSON(
            args,
            as: InspectResult.self,
            trackForCancel: true,
            onLogLine: onLogLine
        )
    }

    func inspect(
        video: URL,
        password: String? = nil,
        keyfile: URL? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws -> InspectResult {
        try await inspect(
            source: video.path,
            password: password,
            keyfile: keyfile,
            onLogLine: onLogLine
        )
    }

    func keygen(output: URL, force: Bool = true) async throws -> KeygenResult {
        var args = ["keygen", "-o", output.path]
        if force {
            args.append("--force")
        }
        return try await runJSON(args, as: KeygenResult.self, trackForCancel: false)
    }

    func capacity(preset: PresetOption, duration: Double = 1.0) async throws -> CapacityResult {
        try await runJSON(
            ["capacity", "--preset", preset.rawValue, "--duration", String(duration)],
            as: CapacityResult.self,
            trackForCancel: false
        )
    }

    func modelsList() async throws -> ModelsListReportDTO {
        try await runJSON(["models", "list"], as: ModelsListReportDTO.self, trackForCancel: false)
    }

    func modelsDownload(
        id: String,
        force: Bool = false,
        onProgress: ((CLIProgressEvent) -> Void)? = nil,
        onLogLine: ((String) -> Void)? = nil
    ) async throws {
        var args = ["models", "download", id, "--progress"]
        if force { args.append("--force") }
        _ = try await run(
            arguments: args,
            trackForCancel: true,
            isModelOperation: true,
            onProgress: onProgress,
            onLogLine: onLogLine
        )
    }

    func modelsRemove(id: String) async throws {
        _ = try await run(arguments: ["models", "remove", id], trackForCancel: false)
    }

    func modelsVerify(id: String?) async throws {
        var args = ["models", "verify"]
        if let id { args.append(id) }
        _ = try await run(arguments: args, trackForCancel: false)
    }
}
