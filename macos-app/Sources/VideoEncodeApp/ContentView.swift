import AppKit
import SwiftUI
import UniformTypeIdentifiers

enum StegoPayloadSource: String, CaseIterable, Identifiable {
    case file = "File"
    case text = "Secret Text"

    var id: String { rawValue }
}

struct ContentView: View {
    @AppStorage("videoencode.themeSelection") private var themeSelectionRaw: String = ThemeSelection.auto.rawValue

    @StateObject private var updater = AppUpdater()
    @State private var mode: AppMode = .encode
    @State private var selectedFile: URL?
    @State private var selectedFileSize: Int64?
    @State private var coverVideoURL: URL?
    @State private var coverVideoSize: Int64?
    @State private var payloadSource: StegoPayloadSource = .file
    @State private var secretText: String = ""
    @State private var passwordText: String = ""
    @State private var keyfileURL: URL?
    @State private var stegoRepeats: Int = 2
    @State private var showPresetExplanation: Bool = true
    @State private var showHowItWorksSheet: Bool = false
    @State private var showModelManagerSheet: Bool = false
    @State private var modelsReport: ModelsListReportDTO?
    @State private var isDownloadingModel: Bool = false
    @State private var modelStatusText: String = ""
    @State private var modelDownloadPercent: Double = 0.0

    @State private var youtubeURLText: String = ""
    @State private var outputURL: URL?
    @State private var preset: PresetOption = .max
    @State private var overwriteExisting: Bool = false

    @State private var isDropTargeted = false
    @State private var isWorking = false
    @State private var statusMessage: String = "Ready"
    @State private var errorMessage: String?

    @State private var progressEvent: CLIProgressEvent?
    @State private var elapsedSeconds: Double = 0
    @State private var timerTask: Task<Void, Never>?
    @State private var lastLoggedPhase: String?
    @State private var lastLoggedFrameTime: Date = .distantPast

    @State private var logs: [LogEntry] = []
    @State private var showLog = true

    @State private var capacityInfo: CapacityResult?
    @State private var capacityCache: [PresetOption: CapacityResult] = [:]
    @State private var encodeResult: EncodeResult?
    @State private var decodeResult: DecodeResult?
    @State private var inspectResult: InspectResult?
    @State private var copiedSHA = false
    @State private var copiedLog = false

    private var themeSelection: ThemeSelection {
        ThemeSelection(rawValue: themeSelectionRaw) ?? .auto
    }

    private var activeTheme: SeasonalTheme {
        themeSelection.resolvedTheme
    }

    var body: some View {
        ZStack {
            SeasonalBackground(theme: activeTheme)

            NavigationSplitView {
                sidebarView
            } detail: {
                detailPane
                    .background(Color.clear)
            }
        }
        .preferredColorScheme(.dark)
        .tint(activeTheme.primary)
        .frame(minWidth: 900, minHeight: 620)
        .animation(.easeInOut(duration: 0.35), value: activeTheme)
        .sheet(isPresented: $showHowItWorksSheet) {
            HowItWorksSheet(theme: activeTheme)
        }
        .sheet(isPresented: $showModelManagerSheet) {
            ModelManagerSheet(
                theme: activeTheme,
                report: $modelsReport,
                isDownloading: $isDownloadingModel,
                statusText: $modelStatusText,
                downloadPercent: $modelDownloadPercent
            )
        }
        .task(id: preset) {
            await loadCapacity()
        }
        .task {
            await updater.checkForUpdates(manual: false)
        }
        .onChange(of: mode) { _, newMode in
            errorMessage = nil
            encodeResult = nil
            decodeResult = nil
            if !isWorking {
                statusMessage = "Ready"
            }
            if newMode == .inspect, let file = selectedFile {
                Task { await runInspect(source: file.path, label: file.lastPathComponent) }
            } else if newMode == .inspect, hasValidYouTubeURL {
                Task { await runInspect(source: trimmedURL, label: trimmedURL) }
            }
        }
        .onChange(of: preset) { _, _ in
            if mode == .encode {
                if preset.isStego, let cover = coverVideoURL {
                    let base = cover.deletingPathExtension().lastPathComponent
                    outputURL = cover.deletingLastPathComponent().appendingPathComponent("\(base)_stego.mp4")
                } else if !preset.isStego, let file = selectedFile, let currentOut = outputURL {
                    let expectedName = "\(file.lastPathComponent)\(preset.fileExtension)"
                    if currentOut.deletingLastPathComponent() == file.deletingLastPathComponent(),
                       currentOut.lastPathComponent.hasPrefix(file.lastPathComponent) {
                        outputURL = file.deletingLastPathComponent().appendingPathComponent(expectedName)
                    }
                }
            }
        }
        .onDisappear {
            stopElapsedTimer()
        }
    }

    // MARK: - Sidebar

    private var sidebarView: some View {
        List {
            Section {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(spacing: 8) {
                        Image(systemName: activeTheme.symbolName)
                            .foregroundStyle(activeTheme.accent)
                            .shadow(color: activeTheme.accent.opacity(0.8), radius: 6)
                        Text(activeTheme.editionTitle)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(activeTheme.accent)
                        Spacer()
                    }
                    ThemeAccentStrip(theme: activeTheme)
                }
                .padding(.vertical, 4)
                .listRowBackground(Color.clear)
            }

            Section("Modes") {
                ForEach(AppMode.allCases) { item in
                    Button {
                        mode = item
                    } label: {
                        Label(item.rawValue, systemImage: item.symbolName)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(mode == item ? .primary : .secondary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.vertical, 5)
                            .padding(.horizontal, 8)
                            .background(
                                mode == item
                                    ? activeTheme.primary.opacity(0.28)
                                    : Color.clear,
                                in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                    .strokeBorder(
                                        mode == item ? activeTheme.primary.opacity(0.6) : Color.clear,
                                        lineWidth: 1
                                    )
                            )
                            .shadow(
                                color: mode == item ? activeTheme.primary.opacity(0.45) : .clear,
                                radius: 8
                            )
                    }
                    .buttonStyle(.plain)
                    .listRowBackground(Color.clear)
                }
            }

            Section("Seasons & Holidays") {
                themeRow(
                    selection: .auto,
                    title: "Auto (Calendar)",
                    subtitle: "Now: \(SeasonalTheme.forDate().displayName)",
                    symbol: "calendar",
                    color: activeTheme.accent
                )
                ForEach(SeasonalTheme.seasons) { item in
                    themeRow(
                        selection: ThemeSelection(rawValue: item.rawValue) ?? .auto,
                        title: item.displayName,
                        subtitle: "Season",
                        symbol: item.symbolName,
                        color: item.primary
                    )
                }
                ForEach(SeasonalTheme.holidays) { item in
                    themeRow(
                        selection: ThemeSelection(rawValue: item.rawValue) ?? .auto,
                        title: item.displayName,
                        subtitle: "Holiday",
                        symbol: item.symbolName,
                        color: item.primary
                    )
                }
            }

            Section("Utilities") {
                Button {
                    showModelManagerSheet = true
                } label: {
                    Label("Neural Models", systemImage: "square.and.arrow.down")
                        .font(.subheadline)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.vertical, 4)
                        .padding(.horizontal, 8)
                }
                .buttonStyle(.plain)
                .listRowBackground(Color.clear)
                .help("Download or manage on-demand Tier 2 neural steganography models")

                Button {
                    showHowItWorksSheet = true
                } label: {
                    Label("How It Works", systemImage: "questionmark.circle")
                        .font(.subheadline)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.vertical, 4)
                        .padding(.horizontal, 8)
                }
                .buttonStyle(.plain)
                .listRowBackground(Color.clear)
                .help("Learn how each encoding mode and safe recipient decoding work")

                Button {
                    Task { await updater.checkForUpdates(manual: true) }
                } label: {
                    HStack(spacing: 8) {
                        Label(updater.isChecking ? "Checking…" : "Check Updates", systemImage: "arrow.triangle.2.circlepath")
                            .font(.subheadline)
                        Spacer()
                        if updater.updateInfo?.updateAvailable == true && !updater.dismissed {
                            Circle()
                                .fill(activeTheme.accent)
                                .frame(width: 7, height: 7)
                                .shadow(color: activeTheme.accent.opacity(0.9), radius: 5)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.vertical, 4)
                    .padding(.horizontal, 8)
                }
                .buttonStyle(.plain)
                .disabled(updater.isChecking || updater.isInstalling)
                .listRowBackground(Color.clear)
                .help("Check GitHub Releases for app updates (SHA-256 verified)")
            }
        }
        .listStyle(.sidebar)
        .scrollContentBackground(.hidden)
        .background(.ultraThinMaterial)
        .safeAreaInset(edge: .bottom) {
            VStack(spacing: 8) {
                Divider().opacity(0.3)
                HStack(spacing: 8) {
                    Circle()
                        .fill(statusDotColor)
                        .frame(width: 7, height: 7)
                        .shadow(color: statusDotColor.opacity(0.85), radius: 4)

                    Text(statusBarText)
                        .font(.caption2)
                        .foregroundStyle(errorMessage != nil && !isWorking ? .red : .secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)

                    Spacer()

                    if isWorking || elapsedSeconds > 0 {
                        Text(Formatters.clock(elapsedSeconds))
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.tertiary)
                    }

                    Button {
                        withAnimation(.easeInOut(duration: 0.15)) {
                            showLog.toggle()
                        }
                    } label: {
                        HStack(spacing: 3) {
                            Image(systemName: "terminal")
                            Text("\(logs.count)")
                                .monospacedDigit()
                        }
                        .font(.caption2)
                    }
                    .buttonStyle(.borderless)
                    .help("Toggle Activity Log")
                }
                .padding(.horizontal, 12)
                .padding(.bottom, 10)
            }
            .background(.ultraThinMaterial)
        }
        .navigationSplitViewColumnWidth(min: 235, ideal: 260, max: 310)
    }

    private func themeRow(
        selection: ThemeSelection,
        title: String,
        subtitle: String,
        symbol: String,
        color: Color
    ) -> some View {
        let isSelected = themeSelection == selection
        return Button {
            themeSelectionRaw = selection.rawValue
        } label: {
            HStack(spacing: 8) {
                Image(systemName: symbol)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(isSelected ? color : color.opacity(0.8))
                    .shadow(color: isSelected ? color.opacity(0.8) : .clear, radius: 5)
                    .frame(width: 18)

                VStack(alignment: .leading, spacing: 1) {
                    Text(title)
                        .font(.subheadline.weight(isSelected ? .semibold : .regular))
                        .lineLimit(1)
                    Text(subtitle)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }

                Spacer()

                Circle()
                    .fill(color)
                    .frame(width: 7, height: 7)
                    .shadow(color: color.opacity(isSelected ? 0.95 : 0.45), radius: isSelected ? 6 : 3)
            }
            .padding(.vertical, 4)
            .padding(.horizontal, 8)
            .background(
                isSelected ? color.opacity(0.16) : Color.clear,
                in: RoundedRectangle(cornerRadius: 8, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(
                        isSelected ? color.opacity(0.45) : Color.clear,
                        lineWidth: 1
                    )
            )
        }
        .buttonStyle(.plain)
        .listRowBackground(Color.clear)
    }

    // MARK: - Detail Pane

    private var detailPane: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    modeHeaderCard
                    updateBannerSection

                    if mode == .encode && preset.isStego {
                        stegoPayloadSection
                    } else {
                        dropZoneCard
                    }

                    if mode == .decode || mode == .inspect {
                        youtubeAndDecryptionCard
                    }

                    controlsCard
                    statusSection
                }
                .padding(20)
            }

            if showLog {
                logPanelSection
            }
        }
        .navigationTitle("VideoEncode — \(mode.rawValue)")
    }

    // MARK: - Detail Cards

    private var modeHeaderCard: some View {
        HStack(spacing: 14) {
            Image(systemName: mode.symbolName)
                .font(.system(size: 24, weight: .semibold))
                .foregroundStyle(activeTheme.accent)
                .shadow(color: activeTheme.accent.opacity(0.65), radius: 8)
                .frame(width: 50, height: 50)
                .background(activeTheme.accent.opacity(0.14), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(activeTheme.accent.opacity(0.45), lineWidth: 1)
                )

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Text("VideoEncode")
                        .font(.title3.weight(.semibold))
                    GlassBadge(
                        text: activeTheme.displayName,
                        color: activeTheme.primary,
                        symbol: activeTheme.symbolName
                    )
                }
                Text("Lossless packer, YouTube-resilient encoder & video steganography")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if let cap = capacityInfo, mode == .encode {
                GlassBadge(
                    text: preset.isStegoSEI ? "1–10+ MB/s" : Formatters.bps(cap.totalBps),
                    color: activeTheme.glow
                )
            }
        }
        .cardStyle(glowColor: activeTheme.accent)
    }

    @ViewBuilder
    private var updateBannerSection: some View {
        let showAvailable = (updater.updateInfo?.updateAvailable == true) && !updater.dismissed
        if showAvailable || updater.isInstalling || updater.statusMessage != nil || updater.errorMessage != nil {
            let bannerColor = updater.errorMessage != nil ? Color.red : activeTheme.accent
            VStack(alignment: .leading, spacing: 6) {
                if let info = updater.updateInfo, info.updateAvailable && (!updater.dismissed || updater.isInstalling) {
                    HStack(spacing: 8) {
                        Image(systemName: "arrow.down.circle.fill")
                            .foregroundStyle(activeTheme.accent)
                        Text("Update \(info.latestVersion) available (current v\(info.currentVersion))")
                            .font(.caption.weight(.semibold))
                        Spacer()
                        if !updater.isInstalling {
                            Button("Update & Restart") {
                                Task { await updater.installUpdate() }
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(activeTheme.primary)
                            .controlSize(.small)
                            .disabled(isWorking)
                            if let releaseURL = info.releaseURL {
                                Button("Release Notes") {
                                    NSWorkspace.shared.open(releaseURL)
                                }
                                .controlSize(.small)
                            }
                            Button("Dismiss") {
                                updater.dismissed = true
                                updater.statusMessage = nil
                            }
                            .controlSize(.small)
                        }
                    }
                    if updater.isInstalling {
                        ProgressView(value: updater.progress)
                            .progressViewStyle(.linear)
                    }
                }
                if let msg = updater.statusMessage {
                    HStack {
                        Text(msg)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        Spacer()
                        if !updater.isInstalling && !showAvailable {
                            Button("Dismiss") { updater.statusMessage = nil }
                                .font(.caption2)
                                .buttonStyle(.plain)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                if let err = updater.errorMessage {
                    HStack {
                        Text(err)
                            .font(.caption2)
                            .foregroundStyle(.red)
                        Spacer()
                        if !updater.isInstalling {
                            Button("Dismiss") { updater.errorMessage = nil }
                                .font(.caption2)
                                .buttonStyle(.plain)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
            .cardStyle(padding: 12, cornerRadius: 12, glowColor: bannerColor)
        }
    }

    private var stegoPayloadSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Hidden Payload")
                    .font(.subheadline.weight(.medium))
                Spacer()
                Picker("Payload Source", selection: $payloadSource) {
                    ForEach(StegoPayloadSource.allCases) { src in
                        Text(src.rawValue).tag(src)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 210)
            }

            if payloadSource == .file {
                dropZoneInner
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    TextEditor(text: $secretText)
                        .font(.body.monospaced())
                        .scrollContentBackground(.hidden)
                        .frame(minHeight: 82, maxHeight: 130)
                        .padding(8)
                        .background(Color.black.opacity(0.28), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(activeTheme.primary.opacity(0.32), lineWidth: 1)
                        )
                    let byteCount = secretText.utf8.count
                    Text("\(byteCount.formatted()) UTF-8 bytes • Auto-compressed before embedding")
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }

            Divider().opacity(0.3)
            coverVideoRow
        }
        .cardStyle(glowColor: activeTheme.primary)
    }

    private var coverVideoRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Label("Cover Video", systemImage: "film")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(activeTheme.glow)
                    .frame(width: 108, alignment: .leading)

                Group {
                    if let cover = coverVideoURL {
                        let sizeLabel = coverVideoSize.map { " (\(Formatters.bytes($0)))" } ?? ""
                        Text("\(cover.lastPathComponent)\(sizeLabel)")
                            .foregroundStyle(.primary)
                    } else {
                        Text("Required — choose an existing .mp4 / .mov / .mkv video")
                            .foregroundStyle(.secondary)
                    }
                }
                .font(.caption.monospaced())
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .background(Color.black.opacity(0.26), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color.white.opacity(0.12), lineWidth: 1)
                )

                Button("Choose…") {
                    chooseCoverVideo()
                }
                .controlSize(.small)

                if coverVideoURL != nil {
                    Button {
                        coverVideoURL = nil
                        coverVideoSize = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.borderless)
                }
            }
            Text(
                preset.isStegoSEI
                    ? "Must be H.264 or HEVC. Video & audio streams are copied untouched (zero quality loss)."
                    : preset == .stegoAudio
                    ? "Video stream is copied untouched (-c:v copy); audio track carries the hidden FFT data."
                    : preset == .stegoChroma
                    ? "Audio & luma (Y) are untouched; only Cb/Cr chroma channels are lightly modified."
                    : "Audio is copied untouched; luma frames are lightly modified to survive re-encoding."
            )
            .font(.caption2)
            .foregroundStyle(.tertiary)
        }
    }

    private var dropZoneCard: some View {
        dropZoneInner
            .cardStyle(glowColor: isDropTargeted ? activeTheme.glow : activeTheme.primary)
    }

    private var dropZoneInner: some View {
        VStack(spacing: 10) {
            Image(systemName: selectedFile == nil ? "doc.badge.plus" : (mode == .encode ? "doc.fill" : "film.fill"))
                .font(.system(size: 30, weight: .light))
                .foregroundStyle(isDropTargeted ? activeTheme.glow : activeTheme.primary)
                .shadow(color: (isDropTargeted ? activeTheme.glow : activeTheme.primary).opacity(0.65), radius: 8)

            if let file = selectedFile {
                VStack(spacing: 2) {
                    Text(file.lastPathComponent)
                        .font(.headline)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if let size = selectedFileSize {
                        Text("\(Formatters.bytes(size)) (\(size.formatted()) B)")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
            } else {
                Text(dropPrompt)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }

            HStack(spacing: 8) {
                Button("Choose File…") {
                    chooseInputFile()
                }
                .controlSize(.small)

                if selectedFile != nil {
                    Button("Clear") {
                        clearSelection()
                    }
                    .controlSize(.small)
                    .buttonStyle(.borderless)
                }
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 18)
        .padding(.horizontal, 16)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(isDropTargeted ? activeTheme.primary.opacity(0.14) : Color.black.opacity(0.22))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(
                    isDropTargeted ? activeTheme.glow : activeTheme.primary.opacity(0.42),
                    style: StrokeStyle(lineWidth: isDropTargeted ? 2 : 1, dash: [6, 4])
                )
        )
        .onDrop(of: [.fileURL], isTargeted: $isDropTargeted, perform: handleDrop)
    }

    private var youtubeAndDecryptionCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            youtubeURLSection
            Divider().opacity(0.25)
            decryptionSection
        }
        .cardStyle(glowColor: activeTheme.glow)
    }

    private var encryptionSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Label("Encryption (AES-256-GCM)", systemImage: hasSecret ? "lock.fill" : "lock.open")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(hasSecret ? activeTheme.primary : Color.primary)
                Spacer()
                Button("Generate Keyfile…") {
                    Task { await runKeygen() }
                }
                .controlSize(.mini)
            }

            HStack(spacing: 8) {
                SecureField("Passphrase (recommended)", text: $passwordText)
                    .textFieldStyle(.roundedBorder)
                    .font(.caption)
                    .disabled(keyfileURL != nil)

                Button(keyfileURL == nil ? "Keyfile…" : keyfileURL!.lastPathComponent) {
                    chooseKeyfile()
                }
                .controlSize(.small)
                .help("Use a 256-bit keyfile instead of a passphrase")

                if keyfileURL != nil {
                    Button {
                        keyfileURL = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.borderless)
                    .help("Clear keyfile")
                }
            }

            if !hasSecret {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    Text("No password or keyfile set — payload will be hidden without encryption. Anyone with this tool can extract it.")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color.orange.opacity(0.35), lineWidth: 1)
                )
            } else {
                Text(
                    keyfileURL != nil
                        ? "Protected with 256-bit keyfile + AES-256-GCM. Share the keyfile with the recipient over a separate secure channel."
                        : "Protected with scrypt + AES-256-GCM. Filename & SHA-256 stay encrypted. Share the passphrase separately from the video."
                )
                .font(.caption2)
                .foregroundStyle(.secondary)
            }
        }
        .padding(12)
        .background(Color.black.opacity(0.24), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder((hasSecret ? activeTheme.primary : Color.white).opacity(0.18), lineWidth: 1)
        )
    }

    private var decryptionSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Label("Stego Key", systemImage: hasSecret ? "key.fill" : "key")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(hasSecret ? activeTheme.accent : .secondary)
                    .frame(width: 78, alignment: .leading)

                SecureField("Optional passphrase (encrypted stego videos only)", text: $passwordText)
                    .textFieldStyle(.roundedBorder)
                    .font(.caption)
                    .disabled(keyfileURL != nil)

                Button(keyfileURL == nil ? "Keyfile…" : keyfileURL!.lastPathComponent) {
                    chooseKeyfile()
                }
                .controlSize(.small)

                if keyfileURL != nil {
                    Button {
                        keyfileURL = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.borderless)
                }
            }
            Text("Only needed if the hidden payload was encrypted. Raw and YouTube videos leave this blank.")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
    }

    @ViewBuilder
    private var controlsCard: some View {
        Group {
            switch mode {
            case .encode:
                encodeControls
            case .decode:
                decodeControls
            case .inspect:
                inspectControls
            }
        }
        .cardStyle(glowColor: activeTheme.accent)
    }

    private var encodeControls: some View {
        VStack(alignment: .leading, spacing: 12) {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Preset")
                        .font(.subheadline.weight(.medium))
                    Spacer()
                    Picker("Preset", selection: $preset) {
                        Section("Raw Lossless (Local Storage)") {
                            ForEach([PresetOption.max, .eightKMax, .p1080Raw, .mkvLossless, .playable]) { option in
                                Text(option.title).tag(option)
                            }
                        }
                        Section("YouTube Synthetic (Survives Upload)") {
                            ForEach([PresetOption.youtube, .youtube4k, .youtubeSafe]) { option in
                                Text(option.title).tag(option)
                            }
                        }
                        Section("Steganography — Tier 1 (Built-in DSP)") {
                            ForEach([PresetOption.stegoSei, .stegoDsss, .stegoJnd, .stegoChroma, .stegoTemporal, .stegoStdm, .stegoJndWp, .stegoDwtSvd, .stegoIss, .stegoAudio, .stegoStealth, .stegoHigh, .stegoBalanced, .stegoRobust]) { option in
                                Text(option.title).tag(option)
                            }
                        }
                        Section("Steganography — Tier 2 (Neural / On-Demand)") {
                            ForEach([PresetOption.stegoVideoseal, .stegoPixelseal]) { option in
                                Text(option.title).tag(option)
                            }
                        }
                    }
                    .labelsHidden()
                    .frame(width: 290)
                }

                if let mid = preset.modelId {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 8) {
                            let modelEntry = modelsReport?.models.first(where: { $0.id == mid })
                            let wStatus: String = {
                                switch modelEntry?.weightStatus {
                                case "cached_verified": return "Weights: Verified"
                                case "corrupt_mismatch": return "Weights: Corrupt"
                                case "not_downloaded": return "Weights: Not Downloaded"
                                default: return "Weights: Checking…"
                                }
                            }()
                            let wColor: Color = modelEntry?.weightStatus == "cached_verified" ? activeTheme.primary : activeTheme.accent
                            let rStatus: String = {
                                guard let rt = modelsReport?.runtime else { return "Runtime: Checking…" }
                                return rt.ready ? "Runtime: PyTorch \(rt.torchVersion ?? "?") (\(rt.device ?? "cpu"))" : "Runtime: Missing PyTorch"
                            }()
                            let rColor: Color = (modelsReport?.runtime.ready == true) ? activeTheme.primary : activeTheme.secondary
                            GlassBadge(text: wStatus, color: wColor)
                            GlassBadge(text: rStatus, color: rColor)
                            Spacer()
                            Button("Manage Models…") {
                                showModelManagerSheet = true
                            }
                            .controlSize(.small)
                        }
                        if let rt = modelsReport?.runtime, !rt.ready {
                            HStack {
                                Text(rt.setupCommand).font(.caption2.monospaced()).foregroundStyle(.secondary).lineLimit(1)
                                Button("Copy") {
                                    NSPasteboard.general.clearContents()
                                    NSPasteboard.general.setString(rt.setupCommand, forType: .string)
                                }.controlSize(.mini)
                            }
                        }
                    }
                    .padding(10)
                    .background(Color.black.opacity(0.24), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(Color.white.opacity(0.12), lineWidth: 1)
                    )
                    .task(id: mid) {
                        if let rep = try? await CLIRunner.shared.modelsList() {
                            modelsReport = rep
                        }
                    }
                }

                Text(preset.subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if let cap = capacityInfo, !preset.isStegoSEI {
                    Text(
                        "Per frame: \(Formatters.bytes(cap.vFrameBytes)) video + " +
                        "\(Formatters.bytes(cap.aFrameBytes)) audio  •  " +
                        "\(Formatters.rateBytesPerSec(cap.totalBytesPerSec))"
                    )
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
                }

                DisclosureGroup("How this preset works", isExpanded: $showPresetExplanation) {
                    VStack(alignment: .leading, spacing: 5) {
                        Text(preset.howItWorks)
                            .font(.caption)
                            .foregroundStyle(.primary.opacity(0.9))
                        HStack(spacing: 14) {
                            Label(preset.survivesReencode, systemImage: "arrow.triangle.2.circlepath")
                            Label(preset.bestFor, systemImage: "sparkles")
                        }
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    }
                    .padding(.top, 4)
                }
                .font(.caption.weight(.medium))
                .padding(10)
                .background(Color.black.opacity(0.22), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.white.opacity(0.1), lineWidth: 1)
                )
            }

            if preset.isStego {
                if !preset.isStegoSEI {
                    HStack {
                        Text("Frame Repeats")
                            .font(.subheadline.weight(.medium))
                        Stepper(value: $stegoRepeats, in: 1...5) {
                            Text("\(stegoRepeats)× redundancy")
                                .font(.caption.monospacedDigit())
                        }
                        Spacer()
                        Text("Extra copies protect against dropped/corrupt frames")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    }
                }
                encryptionSection
            }

            outputPickerRow(
                label: "Output",
                placeholder: defaultOutputPlaceholder,
                action: chooseEncodeOutput
            )

            Button {
                Task { await runEncode() }
            } label: {
                Label(encodeButtonTitle, systemImage: preset.isStego ? "lock.doc.fill" : "play.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .tint(activeTheme.primary)
            .shadow(color: canStartEncode && !isWorking ? activeTheme.primary.opacity(0.55) : .clear, radius: 12)
            .controlSize(.large)
            .disabled(!canStartEncode || isWorking)
        }
    }

    private var youtubeURLSection: some View {
        HStack(spacing: 8) {
            Image(systemName: "link")
                .font(.caption)
                .foregroundStyle(activeTheme.glow)
            TextField("Or paste YouTube URL (https://youtube.com/watch?v=…)", text: $youtubeURLText)
                .textFieldStyle(.roundedBorder)
                .font(.caption)
                .onChange(of: youtubeURLText) { _, newValue in
                    let trimmed = newValue.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !trimmed.isEmpty, selectedFile != nil {
                        selectedFile = nil
                        selectedFileSize = nil
                    }
                }
                .onSubmit {
                    if hasValidYouTubeURL && !isWorking {
                        if mode == .inspect {
                            Task { await runInspect(source: trimmedURL, label: trimmedURL) }
                        } else if mode == .decode {
                            Task { await runDecode() }
                        }
                    }
                }

            if !youtubeURLText.isEmpty {
                Button {
                    youtubeURLText = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.borderless)
                .help("Clear URL")
            }
        }
    }

    private var decodeControls: some View {
        VStack(alignment: .leading, spacing: 12) {
            outputPickerRow(
                label: "Output",
                placeholder: hasValidYouTubeURL ? "~/Downloads (original filename)" : "Next to video file (original filename)",
                action: chooseDecodeOutputFolder
            )

            Toggle("Overwrite existing file", isOn: $overwriteExisting)
                .font(.subheadline)

            Button {
                Task { await runDecode() }
            } label: {
                Label(
                    hasValidYouTubeURL ? "Download, Decode & Verify" : "Decode & Verify",
                    systemImage: "arrow.down.circle.fill"
                )
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .tint(activeTheme.primary)
            .shadow(color: hasDecodeOrInspectSource && !isWorking ? activeTheme.primary.opacity(0.55) : .clear, radius: 12)
            .controlSize(.large)
            .disabled(!hasDecodeOrInspectSource || isWorking)
        }
    }

    private var inspectControls: some View {
        HStack {
            Text(hasValidYouTubeURL
                 ? "Downloads stream temporarily to inspect embedded metadata without extracting."
                 : "Safely reads embedded metadata & verifies encryption without writing any files.")
                .font(.caption)
                .foregroundStyle(.secondary)
            Spacer()
            Button {
                if let file = selectedFile {
                    Task { await runInspect(source: file.path, label: file.lastPathComponent) }
                } else if hasValidYouTubeURL {
                    Task { await runInspect(source: trimmedURL, label: trimmedURL) }
                }
            } label: {
                Label(hasValidYouTubeURL ? "Inspect URL" : "Refresh", systemImage: "magnifyingglass")
            }
            .buttonStyle(.borderedProminent)
            .tint(activeTheme.primary)
            .shadow(color: hasDecodeOrInspectSource && !isWorking ? activeTheme.primary.opacity(0.45) : .clear, radius: 8)
            .controlSize(.small)
            .disabled(!hasDecodeOrInspectSource || isWorking)
        }
    }

    private func outputPickerRow(label: String, placeholder: String, action: @escaping () -> Void) -> some View {
        HStack(spacing: 8) {
            Text(label)
                .font(.subheadline.weight(.medium))
                .frame(width: 52, alignment: .leading)

            Text(outputURL?.path ?? placeholder)
                .font(.caption.monospaced())
                .foregroundStyle(outputURL == nil ? .secondary : .primary)
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .background(Color.black.opacity(0.26), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color.white.opacity(0.12), lineWidth: 1)
                )

            Button("Choose…", action: action)
                .controlSize(.small)
        }
    }

    @ViewBuilder
    private var statusSection: some View {
        if isWorking {
            progressCard
        } else if let errorMessage {
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red)
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .cardStyle(padding: 14, cornerRadius: 12, glowColor: .red)
        } else {
            switch mode {
            case .encode:
                if let res = encodeResult { encodeResultCard(res) }
            case .decode:
                if let res = decodeResult { decodeResultCard(res) }
            case .inspect:
                if let res = inspectResult { inspectResultCard(res) }
            }
        }
    }

    private var progressCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(progressEvent?.message ?? statusMessage)
                    .font(.headline)
                Spacer()
                if let pct = progressEvent?.percent {
                    Text(String(format: "%.0f%%", pct))
                        .font(.title2.weight(.bold).monospacedDigit())
                        .foregroundStyle(activeTheme.glow)
                        .shadow(color: activeTheme.glow.opacity(0.6), radius: 8)
                }
                Button("Cancel") {
                    appendLog("Cancel requested…", level: .info)
                    CLIRunner.shared.cancelCurrent()
                }
                .buttonStyle(.borderedProminent)
                .tint(activeTheme.secondary)
                .controlSize(.small)
            }

            if let pct = progressEvent?.percent {
                ProgressView(value: min(max(pct, 0), 100), total: 100)
                    .progressViewStyle(.linear)
            } else {
                ProgressView()
                    .progressViewStyle(.linear)
            }

            HStack(spacing: 12) {
                if let frame = progressEvent?.frame, let total = progressEvent?.totalFrames {
                    Text("Frame \(frame)/\(total)")
                }
                if let rate = progressEvent?.throughputBytesPerSec, rate > 0 {
                    Text(Formatters.rateBytesPerSec(rate))
                }
                if let done = progressEvent?.bytesDone, let total = progressEvent?.totalBytes, total > 0 {
                    Text("\(Formatters.bytes(done)) / \(Formatters.bytes(total))")
                }
                Spacer()
                Text("Elapsed \(Formatters.clock(elapsedSeconds))")
            }
            .font(.caption2.monospacedDigit())
            .foregroundStyle(.secondary)
        }
        .cardStyle(glowColor: activeTheme.glow)
    }

    private var logPanelSection: some View {
        VStack(spacing: 0) {
            Divider().opacity(0.35)
            HStack(spacing: 8) {
                Label("Activity Log", systemImage: "terminal")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(activeTheme.accent)
                Text("(\(logs.count))")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
                Spacer()
                Button(copiedLog ? "Copied" : "Copy") {
                    let text = logs.map { "[\($0.timeString)] \($0.message)" }.joined(separator: "\n")
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(text, forType: .string)
                    copiedLog = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copiedLog = false
                    }
                }
                .controlSize(.mini)
                .buttonStyle(.borderless)
                .disabled(logs.isEmpty)

                Button("Clear") {
                    logs.removeAll()
                }
                .controlSize(.mini)
                .buttonStyle(.borderless)
                .disabled(logs.isEmpty)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 6)
            .background(.ultraThinMaterial)

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 2) {
                        if logs.isEmpty {
                            Text("No activity yet. Drop a file or run an operation.")
                                .font(.caption2.monospaced())
                                .foregroundStyle(.tertiary)
                                .padding(.vertical, 4)
                        } else {
                            ForEach(logs) { entry in
                                HStack(alignment: .top, spacing: 6) {
                                    Text(entry.timeString)
                                        .foregroundStyle(.tertiary)
                                    Text(entry.message)
                                        .foregroundStyle(logColor(entry.level))
                                        .textSelection(.enabled)
                                }
                                .font(.caption2.monospaced())
                                .id(entry.id)
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 6)
                }
                .frame(height: 120)
                .background(Color.black.opacity(0.28))
                .onChange(of: logs.count) { _, _ in
                    if let lastID = logs.last?.id {
                        withAnimation(.easeOut(duration: 0.12)) {
                            proxy.scrollTo(lastID, anchor: .bottom)
                        }
                    }
                }
            }
        }
        .background(.ultraThinMaterial)
    }

    // MARK: - Result Cards

    private func encodeResultCard(_ res: EncodeResult) -> some View {
        resultCardContainer(
            title: res.stegoMode != nil ? "Hidden Inside Cover Video" : "Encoded Successfully",
            revealURL: URL(fileURLWithPath: res.outputPath),
            sha256: res.sha256Hex,
            metrics: [
                ("Output Size", Formatters.bytes(res.outputSize), "\(res.outputSize.formatted()) B", activeTheme.primary),
                ("Bitrate", Formatters.bps(res.totalBps), "\(res.frames) frame(s)", activeTheme.glow),
                ("Elapsed", Formatters.seconds(res.elapsedSec), Formatters.seconds(res.durationSec) + " media", activeTheme.accent)
            ]
        ) {
            kvRow("Output File", URL(fileURLWithPath: res.outputPath).lastPathComponent)
            kvRow("Output Size", "\(Formatters.bytes(res.outputSize)) (\(res.outputSize.formatted()) B)")
            if let stegoMode = res.stegoMode {
                let encText = (res.encrypted == true) ? "AES-256-GCM Encrypted" : "Unencrypted (warning)"
                let comp = res.compression ?? "none"
                kvRow("Stego Mode", "\(stegoMode)  •  \(encText)")
                kvRow("Compression", "\(comp)  (\(Formatters.bytes(res.inputSize)) → \(Formatters.bytes(res.storedSize ?? res.inputSize)))")
            } else {
                kvRow(
                    "Payload Split",
                    "Video \(Formatters.bytes(res.videoPayloadBytes))  |  Audio \(Formatters.bytes(res.audioPayloadBytes))"
                )
            }
            kvRow("Frames / Duration", "\(res.frames) frames  •  \(Formatters.seconds(res.durationSec))")
            kvRow("Bitrate", "\(Formatters.bps(res.totalBps))  (elapsed \(Formatters.seconds(res.elapsedSec)))")
            kvRow("SHA-256", res.sha256Hex, monospaced: true)
        }
    }

    private func decodeResultCard(_ res: DecodeResult) -> some View {
        resultCardContainer(
            title: res.encrypted == true ? "Decrypted & SHA-256 Verified" : "Decoded & SHA-256 Verified",
            revealURL: URL(fileURLWithPath: res.outputPath),
            sha256: res.sha256Hex,
            metrics: [
                ("Restored Size", Formatters.bytes(res.fileSize), "\(res.fileSize.formatted()) B", activeTheme.primary),
                ("Frames Read", "\(res.framesRead)", res.stegoMode ?? "stream", activeTheme.glow),
                ("Elapsed", Formatters.seconds(res.elapsedSec), "SHA-256 verified", activeTheme.accent)
            ]
        ) {
            kvRow("Restored File", URL(fileURLWithPath: res.outputPath).lastPathComponent)
            kvRow("Size", "\(Formatters.bytes(res.fileSize)) (\(res.fileSize.formatted()) B)")
            if let stegoMode = res.stegoMode {
                let encText = (res.encrypted == true) ? "AES-256-GCM VERIFIED" : "Unencrypted"
                kvRow("Stego Security", "\(stegoMode)  •  \(encText)  •  comp=\(res.compression ?? "none")")
            }
            if let preview = res.textPreview, !preview.isEmpty {
                kvRow("Text Preview", preview, monospaced: true)
            }
            kvRow("Frames Read", "\(res.framesRead)  (elapsed \(Formatters.seconds(res.elapsedSec)))")
            if let fixed = res.rsCorrectedBytes {
                let dupes = res.duplicateFramesSkipped ?? 0
                let corrupt = res.corruptFramesSkipped ?? 0
                kvRow("FEC Repaired", "\(fixed.formatted()) B  (dupes skipped: \(dupes), corrupt: \(corrupt))")
            }
            kvRow(
                "Source Stream",
                "\(res.stream.width)×\(res.stream.height) @ \(res.stream.fps) fps \(res.stream.pixFmt)"
            )
            kvRow("SHA-256", res.sha256Hex, monospaced: true)
        }
    }

    private func inspectResultCard(_ res: InspectResult) -> some View {
        resultCardContainer(
            title: res.stegoMode != nil ? "Stego Payload Verified (Nothing Written)" : "Container & Payload Header",
            revealURL: URL(fileURLWithPath: res.stream.videoPath),
            sha256: res.header.sha256Hex,
            metrics: [
                ("Payload Size", Formatters.bytes(res.header.fileSize), "\(res.header.fileSize.formatted()) B", activeTheme.primary),
                ("Resolution", "\(res.stream.width)×\(res.stream.height)", "@ \(res.stream.fps) fps", activeTheme.glow),
                ("Container", Formatters.bytes(res.stream.fileSizeBytes), res.stegoMode ?? "raw/sync", activeTheme.accent)
            ]
        ) {
            kvRow("Original Name", res.header.filename)
            kvRow("Payload Size", "\(Formatters.bytes(res.header.fileSize)) (\(res.header.fileSize.formatted()) B)")
            if let stegoMode = res.stegoMode {
                let encText = (res.encrypted == true) ? "AES-256-GCM VERIFIED" : "Unencrypted"
                kvRow("Stego Mode", "\(stegoMode)  •  \(encText)  •  comp=\(res.compression ?? "none")")
            }
            kvRow(
                "Video Stream",
                "\(res.stream.width)×\(res.stream.height) @ \(res.stream.fps) fps • \(res.stream.pixFmt) (\(res.stream.vcodec ?? "unknown"))"
            )
            kvRow(
                "Audio Stream",
                "\(res.stream.sampleRate) Hz • \(res.stream.channels) ch • \(res.stream.pcmFmt)"
            )
            kvRow("Container Size", Formatters.bytes(res.stream.fileSizeBytes))
            kvRow("SHA-256", res.header.sha256Hex, monospaced: true)
        }
    }

    private func resultCardContainer<Content: View>(
        title: String,
        revealURL: URL,
        sha256: String,
        metrics: [(title: String, value: String, unit: String, color: Color)],
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label(title, systemImage: "checkmark.circle.fill")
                    .font(.headline)
                    .foregroundStyle(activeTheme.primary)
                Spacer()
                Button(copiedSHA ? "Copied" : "Copy SHA-256") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(sha256, forType: .string)
                    copiedSHA = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copiedSHA = false
                    }
                }
                .controlSize(.small)

                Button("Reveal in Finder") {
                    NSWorkspace.shared.activateFileViewerSelecting([revealURL])
                }
                .controlSize(.small)
            }

            HStack(spacing: 12) {
                ForEach(Array(metrics.enumerated()), id: \.offset) { _, m in
                    MetricTile(title: m.title, value: m.value, unit: m.unit, color: m.color)
                }
            }

            Divider().opacity(0.3)

            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 5) {
                content()
            }
        }
        .cardStyle(glowColor: activeTheme.primary)
    }

    private func kvRow(_ key: String, _ value: String, monospaced: Bool = false) -> some View {
        GridRow {
            Text(key)
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
            Text(value)
                .font(monospaced ? .caption2.monospaced() : .caption)
                .textSelection(.enabled)
                .lineLimit(3)
                .truncationMode(.middle)
        }
    }

    // MARK: - Helpers & Computed State

    private var hasSecret: Bool {
        !passwordText.isEmpty || keyfileURL != nil
    }

    private var canStartEncode: Bool {
        if preset.isStego {
            guard coverVideoURL != nil else { return false }
            if payloadSource == .text {
                return !secretText.isEmpty
            }
            return selectedFile != nil
        }
        return selectedFile != nil
    }

    private var defaultOutputPlaceholder: String {
        if preset.isStego {
            if let cover = coverVideoURL {
                let base = cover.deletingPathExtension().lastPathComponent
                return "\(base)_stego.mp4"
            }
            return "Next to cover video (<cover>_stego.mp4)"
        }
        return selectedFile.map { "\($0.lastPathComponent)\(preset.fileExtension)" } ?? "Default next to input"
    }

    private var encodeButtonTitle: String {
        if preset.isStegoSEI {
            return hasSecret ? "Encrypt & Hide in Bitstream (Zero Re-encode)" : "Hide in Bitstream (Unencrypted)"
        }
        if preset.isStego {
            return hasSecret ? "Encrypt & Embed into Cover Video (QIM)" : "Embed into Cover Video (Unencrypted)"
        }
        return "Encode to Video + Audio"
    }

    private var statusDotColor: Color {
        if isWorking { return activeTheme.glow }
        if errorMessage != nil { return .red }
        return activeTheme.primary
    }

    private var statusBarText: String {
        if isWorking {
            if let ev = progressEvent {
                var parts: [String] = [ev.message]
                if let rate = ev.throughputBytesPerSec, rate > 0 {
                    parts.append(Formatters.rateBytesPerSec(rate))
                }
                return parts.joined(separator: " • ")
            }
            return statusMessage
        }
        if errorMessage != nil {
            return "Failed — see details or log"
        }
        return statusMessage
    }

    private func logColor(_ level: LogEntry.Level) -> Color {
        switch level {
        case .info: return .primary
        case .progress: return .secondary
        case .success: return activeTheme.primary
        case .error: return .red
        }
    }

    private func appendLog(_ message: String, level: LogEntry.Level = .info) {
        logs.append(LogEntry(timestamp: Date(), level: level, message: message))
        if logs.count > 500 {
            logs.removeFirst(logs.count - 500)
        }
    }

    private func startElapsedTimer() {
        stopElapsedTimer()
        elapsedSeconds = 0
        let start = Date()
        timerTask = Task { @MainActor in
            while !Task.isCancelled {
                elapsedSeconds = Date().timeIntervalSince(start)
                try? await Task.sleep(nanoseconds: 250_000_000)
            }
        }
    }

    private func stopElapsedTimer() {
        timerTask?.cancel()
        timerTask = nil
    }

    private func handleProgressEvent(_ ev: CLIProgressEvent) {
        Task { @MainActor in
            self.progressEvent = ev
            self.statusMessage = ev.message
            let now = Date()
            if ev.phase != self.lastLoggedPhase {
                self.lastLoggedPhase = ev.phase
                self.lastLoggedFrameTime = now
                var line = ev.message
                if let pct = ev.percent {
                    line += String(format: " (%.0f%%)", pct)
                }
                self.appendLog(line, level: .progress)
            } else if now.timeIntervalSince(self.lastLoggedFrameTime) >= 1.0 {
                self.lastLoggedFrameTime = now
                var line = ev.message
                if let rate = ev.throughputBytesPerSec, rate > 0 {
                    line += " • \(Formatters.rateBytesPerSec(rate))"
                }
                self.appendLog(line, level: .progress)
            }
        }
    }

    private var trimmedURL: String {
        youtubeURLText.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var hasValidYouTubeURL: Bool {
        let lower = trimmedURL.lowercased()
        return lower.hasPrefix("http://") || lower.hasPrefix("https://")
    }

    private var hasDecodeOrInspectSource: Bool {
        selectedFile != nil || hasValidYouTubeURL
    }

    private var dropPrompt: String {
        switch mode {
        case .encode:
            return preset.isStego
                ? "Drop the secret file (photo, doc, zip…) to hide"
                : "Drop any file here to encode into video + audio"
        case .decode:
            return "Drop an encoded or stego .mp4, .mkv, or .nut file to decode"
        case .inspect:
            return "Drop an encoded or stego .mp4, .mkv, or .nut file to inspect"
        }
    }

    private func setSelectedFile(_ url: URL) {
        selectedFile = url
        youtubeURLText = ""
        selectedFileSize = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? Int64)
        errorMessage = nil
        encodeResult = nil
        decodeResult = nil
        inspectResult = nil
        progressEvent = nil
        statusMessage = "Selected \(url.lastPathComponent)"
        let sizeNote = selectedFileSize.map { " (\(Formatters.bytes($0)))" } ?? ""
        appendLog("Selected \(url.lastPathComponent)\(sizeNote)", level: .info)

        if mode == .encode && !preset.isStego {
            outputURL = url.deletingLastPathComponent()
                .appendingPathComponent("\(url.lastPathComponent)\(preset.fileExtension)")
        } else if mode != .encode {
            outputURL = nil
        }

        if mode == .inspect {
            Task { await runInspect(source: url.path, label: url.lastPathComponent) }
        }
    }

    private func clearSelection() {
        selectedFile = nil
        selectedFileSize = nil
        if mode != .encode || !preset.isStego {
            outputURL = nil
        }
        errorMessage = nil
        encodeResult = nil
        decodeResult = nil
        inspectResult = nil
        progressEvent = nil
        statusMessage = "Ready"
    }

    private func handleDrop(_ providers: [NSItemProvider]) -> Bool {
        guard let provider = providers.first(where: { $0.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) }) else {
            return false
        }
        provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { item, _ in
            var url: URL?
            if let data = item as? Data {
                url = URL(dataRepresentation: data, relativeTo: nil)
            } else if let nsURL = item as? NSURL {
                url = nsURL as URL
            } else if let directURL = item as? URL {
                url = directURL
            }
            guard let resolved = url else { return }
            DispatchQueue.main.async {
                setSelectedFile(resolved)
            }
        }
        return true
    }

    private func chooseInputFile() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.canChooseFiles = true
        if panel.runModal() == .OK, let url = panel.url {
            setSelectedFile(url)
        }
    }

    private func chooseCoverVideo() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.canChooseFiles = true
        panel.allowedContentTypes = [.mpeg4Movie, .quickTimeMovie, .movie, .video]
        if panel.runModal() == .OK, let url = panel.url {
            coverVideoURL = url
            coverVideoSize = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? Int64)
            let base = url.deletingPathExtension().lastPathComponent
            outputURL = url.deletingLastPathComponent().appendingPathComponent("\(base)_stego.mp4")
            appendLog("Cover video set to \(url.lastPathComponent)", level: .info)
        }
    }

    private func chooseKeyfile() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.canChooseFiles = true
        panel.prompt = "Select Keyfile"
        if panel.runModal() == .OK, let url = panel.url {
            keyfileURL = url
            passwordText = ""
            appendLog("Keyfile selected: \(url.lastPathComponent)", level: .info)
        }
    }

    private func chooseEncodeOutput() {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        if preset.isStego, let cover = coverVideoURL {
            panel.directoryURL = cover.deletingLastPathComponent()
            let base = cover.deletingPathExtension().lastPathComponent
            panel.nameFieldStringValue = "\(base)_stego.mp4"
        } else if let file = selectedFile {
            panel.directoryURL = file.deletingLastPathComponent()
            panel.nameFieldStringValue = "\(file.lastPathComponent)\(preset.fileExtension)"
        }
        if panel.runModal() == .OK, let url = panel.url {
            outputURL = url
            appendLog("Output path set to \(url.lastPathComponent)", level: .info)
        }
    }

    private func chooseDecodeOutputFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Select Folder"
        if panel.runModal() == .OK, let url = panel.url {
            outputURL = url
            appendLog("Output folder set to \(url.path)", level: .info)
        }
    }

    private func runKeygen() async {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = "stego_secret.key"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            let res = try await CLIRunner.shared.keygen(output: url, force: true)
            let kf = URL(fileURLWithPath: res.keyfilePath)
            keyfileURL = kf
            passwordText = ""
            appendLog("Generated 256-bit keyfile: \(kf.lastPathComponent) (chmod 600)", level: .success)
            statusMessage = "Keyfile saved to \(kf.lastPathComponent)"
        } catch {
            errorMessage = error.localizedDescription
            appendLog("Keygen failed: \(error.localizedDescription)", level: .error)
        }
    }

    private func loadCapacity() async {
        let requestedPreset = preset
        if let cached = capacityCache[requestedPreset] {
            capacityInfo = cached
            return
        }
        do {
            let result = try await CLIRunner.shared.capacity(preset: requestedPreset, duration: 1.0)
            capacityCache[requestedPreset] = result
            if preset == requestedPreset {
                capacityInfo = result
            }
        } catch {
            // Silently ignore background capacity refresh failure; actual action reports errors.
        }
    }

    private func runEncode() async {
        isWorking = true
        progressEvent = nil
        lastLoggedPhase = nil
        lastLoggedFrameTime = .distantPast
        errorMessage = nil
        encodeResult = nil
        startElapsedTimer()

        let inputArg: URL? = (preset.isStego && payloadSource == .text) ? nil : selectedFile
        let textArg: String? = (preset.isStego && payloadSource == .text) ? secretText : nil
        let coverArg: URL? = preset.isStego ? coverVideoURL : nil
        let pwArg: String? = (preset.isStego && keyfileURL == nil && !passwordText.isEmpty) ? passwordText : nil
        let kfArg: URL? = preset.isStego ? keyfileURL : nil
        let repArg: Int? = (preset.isStego && !preset.isStegoSEI) ? stegoRepeats : nil

        let label = textArg != nil ? "secret text" : (inputArg?.lastPathComponent ?? "payload")
        statusMessage = preset.isStego ? "Hiding \(label)…" : "Encoding \(label)…"
        appendLog("Starting encode: \(label) [preset=\(preset.rawValue)]", level: .info)

        defer {
            stopElapsedTimer()
            isWorking = false
        }

        do {
            let res = try await CLIRunner.shared.encode(
                input: inputArg,
                output: outputURL,
                preset: preset,
                cover: coverArg,
                text: textArg,
                password: pwArg,
                keyfile: kfArg,
                repeats: repArg,
                onProgress: { handleProgressEvent($0) },
                onLogLine: { line in
                    Task { @MainActor in appendLog(line, level: .info) }
                }
            )
            encodeResult = res
            statusMessage = "Encoded \(URL(fileURLWithPath: res.outputPath).lastPathComponent) in \(Formatters.seconds(res.elapsedSec))"
            appendLog(
                "Done: \(Formatters.bytes(res.outputSize)), \(res.frames) frame(s) in \(Formatters.seconds(res.elapsedSec))",
                level: .success
            )
        } catch {
            errorMessage = error.localizedDescription
            statusMessage = "Failed"
            appendLog("Error: \(error.localizedDescription)", level: .error)
        }
    }

    private func runDecode() async {
        let source: String
        let label: String
        let resolvedOutput: URL?

        if let video = selectedFile {
            source = video.path
            label = video.lastPathComponent
            resolvedOutput = outputURL ?? video.deletingLastPathComponent()
        } else if hasValidYouTubeURL {
            source = trimmedURL
            label = trimmedURL
            resolvedOutput = outputURL ?? FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first
        } else {
            return
        }

        isWorking = true
        progressEvent = nil
        lastLoggedPhase = nil
        lastLoggedFrameTime = .distantPast
        statusMessage = "Decoding \(label)…"
        errorMessage = nil
        decodeResult = nil
        startElapsedTimer()
        appendLog("Starting decode: \(label)", level: .info)
        defer {
            stopElapsedTimer()
            isWorking = false
        }

        let pwArg: String? = (keyfileURL == nil && !passwordText.isEmpty) ? passwordText : nil

        do {
            let res = try await CLIRunner.shared.decode(
                source: source,
                output: resolvedOutput,
                force: overwriteExisting,
                password: pwArg,
                keyfile: keyfileURL,
                onProgress: { handleProgressEvent($0) },
                onLogLine: { line in
                    Task { @MainActor in appendLog(line, level: .info) }
                }
            )
            decodeResult = res
            statusMessage = "Decoded & verified \(URL(fileURLWithPath: res.outputPath).lastPathComponent)"
            var doneMsg = "Done (SHA-256 verified): \(Formatters.bytes(res.fileSize)) in \(Formatters.seconds(res.elapsedSec))"
            if let fixed = res.rsCorrectedBytes, fixed > 0 {
                doneMsg += " • FEC fixed \(fixed) B"
            }
            appendLog(doneMsg, level: .success)
        } catch {
            errorMessage = error.localizedDescription
            statusMessage = "Failed"
            appendLog("Error: \(error.localizedDescription)", level: .error)
        }
    }

    private func runInspect(source: String, label: String) async {
        isWorking = true
        progressEvent = nil
        lastLoggedPhase = nil
        statusMessage = "Inspecting metadata…"
        errorMessage = nil
        inspectResult = nil
        startElapsedTimer()
        appendLog("Inspecting \(label)…", level: .info)
        defer {
            stopElapsedTimer()
            isWorking = false
        }

        let pwArg: String? = (keyfileURL == nil && !passwordText.isEmpty) ? passwordText : nil

        do {
            let res = try await CLIRunner.shared.inspect(
                source: source,
                password: pwArg,
                keyfile: keyfileURL,
                onLogLine: { line in
                    Task { @MainActor in appendLog(line, level: .info) }
                }
            )
            inspectResult = res
            statusMessage = "Inspected \(res.header.filename)"
            appendLog(
                "Found \(res.header.filename) (\(Formatters.bytes(res.header.fileSize)))",
                level: .success
            )
        } catch {
            errorMessage = error.localizedDescription
            statusMessage = "Failed"
            appendLog("Error: \(error.localizedDescription)", level: .error)
        }
    }
}

// MARK: - How It Works Guide Sheet

private struct HowItWorksSheet: View {
    @Environment(\.dismiss) private var dismiss
    let theme: SeasonalTheme

    var body: some View {
        ZStack {
            SeasonalBackground(theme: theme)

            VStack(spacing: 0) {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("How VideoEncode Works")
                            .font(.title3.weight(.semibold))
                        Text("Choose the right mode and share hidden files safely")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Done") { dismiss() }
                        .buttonStyle(.borderedProminent)
                        .tint(theme.primary)
                        .keyboardShortcut(.defaultAction)
                }
                .padding(18)
                .background(.ultraThinMaterial)

                Divider().opacity(0.3)

                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        sectionCard(
                            title: "1. Compare the Encoding Families",
                            icon: "square.grid.2x2"
                        ) {
                            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
                                GridRow {
                                    Text("Mode").bold()
                                    Text("Rate (1080p30)").bold()
                                    Text("Survives Re-encode?").bold()
                                    Text("Looks Normal?").bold()
                                }
                                .font(.caption2)
                                .foregroundStyle(.secondary)

                                Divider().opacity(0.3)

                                modeRow("Raw Lossless", "1–16 GB/s", "No (exact copy)", "No (noise)")
                                modeRow("YouTube Synthetic", "16–420 KB/s", "Yes (even 360p)", "No (B/W grid)")
                                modeRow("Stego SEI (Bitstream)", "1–10+ MB/s", "No (remux only)", "Yes (identical!)")
                                modeRow("Stego Audio (FFT)", "~80 B/s", "Yes (AAC/audio)", "Yes (video 100% untouched!)")
                                modeRow("Stego DSSS (Spread-Spec)", "~1.0 KB/s", "High (CRF ≤ 28)", "Near-invisible (±2 luma)")
                                modeRow("Stego Temporal (GOP-4)", "~3.4 KB/s", "Medium (CRF ≤ 24)", "Very clean stills")
                                modeRow("Stego JND (Adaptive)", "~8.9 KB/s", "Med–High (CRF ≤ 25)", "Flat/dark areas untouched!")
                                modeRow("Stego Chroma (Cb/Cr)", "~13.6 KB/s", "Medium (CRF ≤ 24)", "Luma untouched (∞ dB)")
                                modeRow("Stego QIM (Perceptual)", "33–291 KB/s", "Yes (CRF 20–28)", "Subtle–moderate")
                            }
                        }

                        sectionCard(
                            title: "2. Steganography Methods — Which should I pick?",
                            icon: "eye.slash"
                        ) {
                            bullet(
                                "Stego SEI (Zero Re-encode):",
                                "Embeds encrypted data chunks inside standard H.264/HEVC metadata packets (SEI NALUs). Zero transcoding means instant speed, huge capacity, and 100% unchanged pixels. Best for AirDrop, USB, Drive, or direct downloads. Re-uploading to YouTube/WhatsApp strips it."
                            )
                            bullet(
                                "Stego DSSS (Spatial + Temporal Spread-Spectrum):",
                                "Spreads each bit across 192 balanced 2×2 chips in 3 shuffled 16×16 luma blocks held over 4 frames using Improved Spread Spectrum (±2 luma max). Near-invisible even on solid dark backgrounds and highly resilient to compression (~1.0 KB/s)."
                            )
                            bullet(
                                "Stego JND (Content-Adaptive Texture Masking):",
                                "Scores neighbor brightness contrast per 16×16 block and skips flat/dark areas completely (0 pixel change!). Only textured regions (fur, edges, detail) carry smooth sine QIM bits (~8.9 KB/s)."
                            )
                            bullet(
                                "Stego Chroma (Cb/Cr Chrominance):",
                                "Leaves the luma (Y) brightness plane 100% untouched and modulates only the U/V color channels with smooth 16×16 sine QIM, exploiting the eye's lower sensitivity to subtle color shifts (~13.6 KB/s)."
                            )
                            bullet(
                                "Stego Temporal (Inter-Frame GOP-4):",
                                "Encodes bits in subtle temporal differences across 4-frame groups ([f0+f1] − [f2+f3]) with a normalized 2D sine window, removing spatial blockiness from still frames and screenshots (~3.4 KB/s)."
                            )
                            bullet(
                                "Stego Audio (FFT Frequency Pairs):",
                                "Copies the video stream untouched (-c:v copy) and hides shortened RS(128,96) packets in audio FFT frequency-pair magnitudes (1.5–10.5 kHz) with a 16-bit sync word (~80 B/s). Requires a non-silent audio track."
                            )
                            bullet(
                                "Stego Stealth (Smooth QIM 16×16, 2b/blk):",
                                "Uses a zero-seam 2D sine window (Δ=12, RS 159) with circular-mean multi-frame combining across the whole frame (~32.7 KB/s)."
                            )
                            bullet(
                                "Stego High / Balanced / Robust (Walsh-Hadamard QIM):",
                                "Higher-capacity uniform luma QIM modes (34–291 KB/s) for denser files when slight texture noise on flat backgrounds is acceptable (survive CRF 22–28)."
                            )
                            Text("Tip: All stego modes automatically try zlib/lzma compression first, often multiplying effective capacity 2×–10× for text and documents.")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }

                        sectionCard(
                            title: "3. How the Recipient Safely Decodes Hidden Data",
                            icon: "shield.checkered"
                        ) {
                            bullet(
                                "Step 1 — Share the key separately:",
                                "Send the video over any normal channel and send the passphrase (or generated 256-bit keyfile) over a separate secure app (e.g. Signal or in person)."
                            )
                            bullet(
                                "Step 2 — AES-256-GCM authentication:",
                                "With a passphrase or keyfile, both the payload AND its filename/SHA-256 are encrypted. In QIM modes, the key also scrambles where bits live in each frame. A wrong key or tampered video fails immediately before anything is saved."
                            )
                            bullet(
                                "Step 3 — Inspect before extracting:",
                                "Switch to Inspect mode, enter the key, and drop the video. VideoEncode shows the hidden filename, size, compression, and SHA-256 without writing any file to disk."
                            )
                            bullet(
                                "Step 4 — Safe atomic writes:",
                                "When decoding, directory traversal names like '../evil' are stripped automatically, and the output file is only committed after Reed-Solomon, AES-GCM, and SHA-256 all pass."
                            )
                        }
                    }
                    .padding(18)
                }
            }
        }
        .preferredColorScheme(.dark)
        .frame(width: 620, height: 600)
    }

    private func modeRow(_ name: String, _ rate: String, _ reenc: String, _ looks: String) -> some View {
        GridRow {
            Text(name).font(.caption.weight(.medium))
            Text(rate).font(.caption.monospacedDigit())
            Text(reenc).font(.caption)
            Text(looks).font(.caption)
        }
    }

    private func sectionCard<Content: View>(
        title: String,
        icon: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(title, systemImage: icon)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(theme.accent)
            content()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .cardStyle(padding: 14, cornerRadius: 12, glowColor: theme.glow)
    }

    private func bullet(_ lead: String, _ body: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(lead).font(.caption.weight(.semibold))
            Text(body).font(.caption).foregroundStyle(.secondary)
        }
    }
}

private struct ModelManagerSheet: View {
    @Environment(\.dismiss) private var dismiss
    let theme: SeasonalTheme
    @Binding var report: ModelsListReportDTO?
    @Binding var isDownloading: Bool
    @Binding var statusText: String
    @Binding var downloadPercent: Double

    var body: some View {
        ZStack {
            SeasonalBackground(theme: theme)

            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    Text("Neural Model Manager")
                        .font(.title3.weight(.semibold))
                    Spacer()
                    Button("Refresh") { Task { await refresh() } }
                        .controlSize(.small)
                    Button("Done") { dismiss() }
                        .buttonStyle(.borderedProminent)
                        .tint(theme.primary)
                        .keyboardShortcut(.defaultAction)
                        .controlSize(.small)
                }

                if let rep = report {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("Cache: \(rep.cacheDir)")
                                .font(.caption2.monospaced())
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                            Spacer()
                            Button("Reveal in Finder") {
                                NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: rep.cacheDir)
                            }
                            .controlSize(.mini)
                        }
                        if rep.runtime.ready {
                            GlassBadge(
                                text: "Runtime Ready: PyTorch \(rep.runtime.torchVersion ?? "?") (\(rep.runtime.device ?? "cpu"))",
                                color: theme.primary,
                                symbol: "checkmark.circle.fill"
                            )
                        } else {
                            VStack(alignment: .leading, spacing: 4) {
                                Text("PyTorch runtime missing — install in managed venv:")
                                    .font(.caption.weight(.medium))
                                    .foregroundStyle(theme.accent)
                                Text(rep.runtime.setupCommand)
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        }
                        if isDownloading {
                            HStack {
                                ProgressView(value: downloadPercent, total: 100.0)
                                Button("Cancel") { CLIRunner.shared.cancelModelDownload() }
                                    .controlSize(.small)
                            }
                        }
                        if !statusText.isEmpty {
                            Text(statusText)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .cardStyle(padding: 12, cornerRadius: 12, glowColor: theme.glow)

                    ScrollView {
                        VStack(spacing: 10) {
                            ForEach(rep.models) { model in
                                HStack {
                                    VStack(alignment: .leading, spacing: 3) {
                                        Text("\(model.displayName) (\(model.license))")
                                            .font(.subheadline.weight(.medium))
                                        Text("\(model.format) • \(Formatters.bytes(model.sizeBytes)) • \(model.weightStatus)")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    if model.weightStatus == "cached_verified" {
                                        Button("Remove") {
                                            Task {
                                                try? await CLIRunner.shared.modelsRemove(id: model.id)
                                                await refresh()
                                            }
                                        }
                                        .disabled(isDownloading)
                                        .controlSize(.small)
                                    } else {
                                        Button("Download") {
                                            Task { await download(model.id) }
                                        }
                                        .buttonStyle(.borderedProminent)
                                        .tint(theme.primary)
                                        .disabled(isDownloading)
                                        .controlSize(.small)
                                    }
                                }
                                .cardStyle(padding: 12, cornerRadius: 12, glowColor: model.weightStatus == "cached_verified" ? theme.primary : theme.accent)
                            }
                        }
                    }
                } else {
                    ProgressView("Loading model registry…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
                }
                Spacer(minLength: 0)
            }
            .padding(20)
        }
        .preferredColorScheme(.dark)
        .frame(width: 580, height: 440)
        .task { await refresh() }
    }

    private func refresh() async {
        if let rep = try? await CLIRunner.shared.modelsList() {
            report = rep
        }
    }

    private func download(_ id: String) async {
        isDownloading = true
        downloadPercent = 0
        statusText = "Downloading \(id)…"
        do {
            try await CLIRunner.shared.modelsDownload(id: id, onProgress: { ev in
                DispatchQueue.main.async {
                    if let pct = ev.percent { downloadPercent = pct }
                    statusText = ev.message
                }
            })
            statusText = "Downloaded and SHA-256 verified: \(id)"
        } catch {
            statusText = error.localizedDescription
        }
        isDownloading = false
        await refresh()
    }
}
