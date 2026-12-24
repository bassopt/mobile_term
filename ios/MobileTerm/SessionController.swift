import CoreGraphics
import Foundation
import UIKit

@MainActor
final class ShellSessionController: ObservableObject, Identifiable {
    enum State {
        case starting
        case running(backend: String)
        case closed(error: String?)
    }

    let id = UUID()
    let title: String
    private let dataDir: String

    @Published private(set) var state = State.starting
    @Published private(set) var clipboard: String?
    private(set) var remoteText: String?
    private(set) var picture: CGImage?
    var onPicture: (CGImage?) -> Void = { _ in }

    private(set) var session: TerminalSession?
    private var canvas: CGContext?
    private var redrawPending = false
    private var redrawTask: Task<Void, Never>?
    private let background = BackgroundFlag()
    private var size: (width: UInt32, height: UInt32) = (0, 0)
    private var displayScale: CGFloat = 2.0
    private var generation = 0

    init(title: String, dataDir: String) {
        self.title = title
        self.dataDir = dataDir
    }

    var isRunning: Bool {
        if case .running = state { true } else { false }
    }

    func resize(width: CGFloat, height: CGFloat, scale: CGFloat) {
        displayScale = scale
        let wanted = (width: UInt32(max(320, width)), height: UInt32(max(240, height)))
        guard wanted != size else { return }
        size = wanted
        if let session {
            session.resize(width: wanted.width, height: wanted.height)
        } else {
            start()
        }
    }

    func setFontSize(points: Double) {
        session?.setFontSize(px: terminalFontPixels(points, scale: displayScale))
    }

    func start() {
        redrawTask?.cancel()
        redrawTask = nil
        redrawPending = false
        session?.disconnect()
        generation += 1
        state = .starting
        let fontPx = terminalFontPixels(terminalTextSize(), scale: displayScale)
        session = TerminalSession.open(
            dataDir: dataDir,
            prootPath: nil,
            imagePath: Bundle.main.url(forResource: "rootfs-riscv64.tar.xz", withExtension: nil)?.path,
            // The app's Documents folder, which the Files app shows.
            sharedDir: URL.documentsDirectory.path,
            width: max(320, size.width),
            height: max(240, size.height),
            fontPx: fontPx,
            callback: Callback(controller: self, generation: generation)
        )
    }

    func pause() {
        background.set(true)
        redrawTask?.cancel()
        redrawTask = nil
        redrawPending = false
    }

    func resume() {
        background.set(false)
        redraw()
    }

    func clipboardTaken() {
        clipboard = nil
    }

    func close() {
        redrawTask?.cancel()
        redrawTask = nil
        redrawPending = false
        generation += 1
        session?.disconnect()
        session = nil
        picture = nil
    }

    fileprivate enum Event {
        case ready(String)
        case resized(width: Int, height: Int)
        case rect(x: Int, y: Int, width: Int, height: Int, rgba: Data)
        case clipboard(String)
        case closed(error: String?)
    }

    fileprivate func handle(_ event: Event, generation: Int) {
        guard generation == self.generation else { return }
        switch event {
        case let .ready(backend):
            state = .running(backend: backend)
        case let .resized(width, height):
            resizeCanvas(width: width, height: height)
        case let .rect(x, y, width, height, rgba):
            guard let canvas, width > 0, height > 0 else { return }
            let expected = width * height * 4
            guard rgba.count >= expected else { return }
            guard let provider = CGDataProvider(data: rgba as CFData),
                  let patch = CGImage(
                    width: width,
                    height: height,
                    bitsPerComponent: 8,
                    bitsPerPixel: 32,
                    bytesPerRow: width * 4,
                    space: CGColorSpace(name: CGColorSpace.sRGB)!,
                    bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipLast.rawValue),
                    provider: provider,
                    decode: nil,
                    shouldInterpolate: false,
                    intent: .defaultIntent
                  ) else { return }
            let top = canvas.height - y - height
            canvas.draw(patch, in: CGRect(x: x, y: top, width: width, height: height))
            redraw()
        case let .clipboard(text):
            (clipboard, remoteText) = (text, text)
        case let .closed(error):
            state = .closed(error: error)
        }
    }

    private func resizeCanvas(width: Int, height: Int) {
        let old = canvas?.makeImage()
        canvas = CGContext(
            data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
        )
        canvas?.setFillColor(UIColor.black.cgColor)
        canvas?.fill(CGRect(x: 0, y: 0, width: width, height: height))
        if let old {
            canvas?.draw(old, in: CGRect(x: 0, y: height - old.height, width: old.width, height: old.height))
        }
        redraw()
    }

    /// Battery-saving frame pacing: 30 FPS normal, 15 FPS in Low Power Mode, paused in background.
    private func redraw() {
        guard !redrawPending, !background.get() else { return }
        redrawPending = true
        let current = generation
        redrawTask = Task { [weak self] in
            let interval = ProcessInfo.processInfo.isLowPowerModeEnabled ? 66 : 33
            try? await Task.sleep(for: .milliseconds(interval))
            guard let self, !Task.isCancelled, self.generation == current, !self.background.get() else {
                self?.redrawPending = false
                return
            }
            self.redrawPending = false
            self.redrawTask = nil
            self.picture = self.canvas?.makeImage()
            self.onPicture(self.picture)
        }
    }
}

@MainActor
final class SessionStore: ObservableObject {
    @Published private(set) var sessions: [ShellSessionController] = []
    @Published var activeID: UUID?
    @Published private(set) var rootfs: RootfsInfo
    @Published private(set) var downloading = false
    @Published private(set) var downloadStage: String?
    @Published private(set) var downloadProgress: Double = 0
    @Published private(set) var downloadError: String?

    let dataDir: String
    private var counter = 1

    init() {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("MobileTerm", isDirectory: true)
        try? FileManager.default.createDirectory(at: base, withIntermediateDirectories: true)
        self.dataDir = base.path
        self.rootfs = rootfsInfo(dataDir: base.path)
        newSession()
    }

    var activeSession: ShellSessionController? {
        sessions.first { $0.id == activeID }
    }

    func newSession() {
        let controller = ShellSessionController(title: "Alpine \(counter)", dataDir: dataDir)
        counter += 1
        sessions.append(controller)
        activeID = controller.id
    }

    func closeSession(_ id: UUID) {
        if let idx = sessions.firstIndex(where: { $0.id == id }) {
            sessions[idx].close()
            sessions.remove(at: idx)
        }
        if activeID == id {
            activeID = sessions.last?.id
        }
    }

    func closeAll() {
        sessions.forEach { $0.close() }
        sessions.removeAll()
        activeID = nil
    }

    func pauseAll() {
        sessions.forEach { $0.pause() }
    }

    func resumeAll() {
        sessions.forEach { $0.resume() }
    }

    func refreshRootfs() {
        // Measuring disk usage walks the whole rootfs, so keep it off the main thread.
        let dataDir = dataDir
        Task {
            rootfs = await Task.detached { rootfsInfo(dataDir: dataDir) }.value
        }
    }

    func updateDefaultShell(_ shell: String) {
        try? setDefaultShell(dataDir: dataDir, shell: shell)
        refreshRootfs()
    }

    func downloadRootfs(customURL: String?) {
        guard !downloading else { return }
        downloading = true
        downloadError = nil
        downloadProgress = 0
        downloadStage = "Starting download…"
        let dir = dataDir
        let url = customURL?.trimmingCharacters(in: .whitespacesAndNewlines)
        Task.detached { [weak self] in
            do {
                try MobileTerm.downloadRootfs(
                    dataDir: dir,
                    customUrl: (url?.isEmpty == false) ? url : nil,
                    callback: ProgressBridge { dl, total, stage in
                        Task { @MainActor [weak self] in
                            self?.downloadStage = stage
                            if total > 0 {
                                self?.downloadProgress = min(1.0, Double(dl) / Double(total))
                            }
                        }
                    }
                )
                await MainActor.run { [weak self] in
                    self?.downloading = false
                    self?.downloadStage = "Alpine installed"
                    self?.downloadProgress = 1.0
                    self?.refreshRootfs()
                }
            } catch {
                await MainActor.run { [weak self] in
                    self?.downloading = false
                    self?.downloadError = error.localizedDescription
                }
            }
        }
    }

    func resetRootfs() {
        try? MobileTerm.resetRootfs(dataDir: dataDir)
        refreshRootfs()
    }
}

private final class ProgressBridge: ProgressCallback, @unchecked Sendable {
    private let handler: (UInt64, UInt64, String) -> Void
    init(_ handler: @escaping (UInt64, UInt64, String) -> Void) { self.handler = handler }
    func onProgress(downloaded: UInt64, total: UInt64, stage: String) {
        handler(downloaded, total, stage)
    }
}

private final class BackgroundFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false
    func get() -> Bool { lock.withLock { value } }
    func set(_ v: Bool) { lock.withLock { value = v } }
}

private final class Callback: SessionCallback, @unchecked Sendable {
    private weak var controller: ShellSessionController?
    private let generation: Int

    init(controller: ShellSessionController, generation: Int) {
        self.controller = controller
        self.generation = generation
    }

    private func send(_ event: ShellSessionController.Event) {
        DispatchQueue.main.async { [weak controller, generation] in
            MainActor.assumeIsolated { controller?.handle(event, generation: generation) }
        }
    }

    func onReady(backend: String) { send(.ready(backend)) }
    func onResize(width: UInt32, height: UInt32) { send(.resized(width: Int(width), height: Int(height))) }
    func onRect(x: UInt32, y: UInt32, width: UInt32, height: UInt32, rgba: Data) {
        send(.rect(x: Int(x), y: Int(y), width: Int(width), height: Int(height), rgba: rgba))
    }
    func onClipboard(text: String) { send(.clipboard(text)) }
    func onClosed(error: String?) { send(.closed(error: error)) }
}
