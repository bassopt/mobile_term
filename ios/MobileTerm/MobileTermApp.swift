import SwiftUI

let terminalTextSizeKey = "terminalTextSize"
let defaultTerminalTextSize: Double = 15

func terminalTextSize() -> Double {
    let saved = UserDefaults.standard.double(forKey: terminalTextSizeKey)
    return saved >= 10 ? saved : defaultTerminalTextSize
}

func terminalFontPixels(_ points: Double, scale: CGFloat) -> Float {
    Float(points * scale)
}

@main
struct MobileTermApp: App {
    @StateObject private var store = SessionStore()
    private let cover = PrivacyCover()
    @Environment(\.scenePhase) private var scenePhase

    init() {
        if let font = Bundle.main.path(forResource: "DejaVuSansMono", ofType: "ttf") {
            setenv("MTERM_FONT_PATH", font, 1)
        }
        if let emoji = Bundle.main.path(forResource: "NotoColorEmoji", ofType: "ttf") {
            setenv("MTERM_EMOJI_FONT_PATH", emoji, 1)
        }
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(store)
                .preferredColorScheme(.dark)
                .tint(Color("AccentColor"))
                .onReceive(NotificationCenter.default.publisher(for: UIApplication.willTerminateNotification)) { _ in
                    store.closeAll()
                }
                .onReceive(NotificationCenter.default.publisher(for: UIScene.willDeactivateNotification)) { note in
                    if let scene = note.object as? UIWindowScene { cover.show(in: scene) }
                }
                .onReceive(NotificationCenter.default.publisher(for: UIScene.didActivateNotification)) { note in
                    if let scene = note.object as? UIWindowScene { cover.hide(in: scene) }
                }
        }
        .onChange(of: scenePhase) { _, phase in
            switch phase {
            case .background: store.pauseAll()
            case .active: store.resumeAll()
            default: break
            }
        }
    }
}

/// Hides terminal contents in the app switcher, matching GuacaRust.
@MainActor
private final class PrivacyCover {
    private var windows: [ObjectIdentifier: UIWindow] = [:]

    func show(in scene: UIWindowScene) {
        guard windows[ObjectIdentifier(scene)] == nil else { return }
        let window = UIWindow(windowScene: scene)
        window.windowLevel = .alert + 1
        window.rootViewController = UIHostingController(rootView: ZStack {
            Color.black.ignoresSafeArea()
            Image(systemName: "terminal.fill").font(.largeTitle).foregroundStyle(.gray)
        })
        window.isHidden = false
        windows[ObjectIdentifier(scene)] = window
    }

    func hide(in scene: UIWindowScene) {
        windows.removeValue(forKey: ObjectIdentifier(scene))?.isHidden = true
    }
}
