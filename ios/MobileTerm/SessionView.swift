import GameController
import SwiftUI
import UIKit

private enum Keysym {
    static let backspace: UInt32 = 0xff08, tab: UInt32 = 0xff09, enter: UInt32 = 0xff0d, escape: UInt32 = 0xff1b
    static let left: UInt32 = 0xff51, up: UInt32 = 0xff52, right: UInt32 = 0xff53, down: UInt32 = 0xff54
    static let control: UInt32 = 0xffe3, alt: UInt32 = 0xffe9, delete: UInt32 = 0xffff
    static let home: UInt32 = 0xff50, end: UInt32 = 0xff57, pageUp: UInt32 = 0xff55, pageDown: UInt32 = 0xff56
    static let insert: UInt32 = 0xff63, f1: UInt32 = 0xffbe, shift: UInt32 = 0xffe1
}

struct SessionView: View {
    @ObservedObject var controller: ShellSessionController
    let onClose: () -> Void
    let onSidebar: () -> Void
    @State private var control = false
    @State private var alt = false
    @State private var keyboardShown = false
    @State private var moreKeys = false
    /// Battery-saving default: disabled so idle sessions do not prevent auto-lock.
    @AppStorage("keepScreenAwake") private var keepScreenAwake = false

    var body: some View {
        VStack(spacing: 0) {
            ZStack {
                ScreenView(
                    controller: controller,
                    control: $control,
                    alt: $alt,
                    keyboardShown: $keyboardShown
                )
                .padding(.horizontal, 14)
                .padding(.top, 4)
                overlay
            }
            ScrollView(.horizontal, showsIndicators: false) {
                controls.padding(.horizontal, 10).padding(.vertical, 6)
            }
        }
        .padding(.bottom, 10)
        .ignoresSafeArea(.container, edges: .bottom)
        .background(.black)
        .onChange(of: controller.isRunning, initial: true) { _, _ in updateIdleTimer() }
        .onChange(of: keepScreenAwake) { _, _ in updateIdleTimer() }
        .onReceive(NotificationCenter.default.publisher(for: .NSProcessInfoPowerStateDidChange)) { _ in
            updateIdleTimer()
        }
        .onDisappear { UIApplication.shared.isIdleTimerDisabled = false }
    }

    private func updateIdleTimer() {
        UIApplication.shared.isIdleTimerDisabled =
            controller.isRunning && keepScreenAwake && !ProcessInfo.processInfo.isLowPowerModeEnabled
    }

    @ViewBuilder private var overlay: some View {
        switch controller.state {
        case .running: EmptyView()
        case .starting: ProgressView("Starting Alpine…")
        case let .closed(error):
            VStack(spacing: 12) {
                Text("The shell has exited").font(.title2)
                if let error { Text(error) }
                Button("Restart shell", action: controller.start).buttonStyle(.borderedProminent)
                Button("Close", action: onClose)
            }
            .padding(20)
            .background(.regularMaterial, in: .rect(cornerRadius: 18))
            .padding()
        }
    }

    private var controls: some View {
        HStack {
            Button("Shells", systemImage: "sidebar.left", action: onSidebar).labelStyle(.iconOnly)
            if case let .running(backend) = controller.state {
                Text(backend).font(.caption).foregroundStyle(Color(red: 0.29, green: 0.87, blue: 0.50))
            }
            Button("Keyboard", systemImage: "keyboard") { keyboardShown.toggle() }
            Button(control ? "Ctrl ✓" : "Ctrl") { control.toggle() }
            Button(alt ? "Alt ✓" : "Alt") { alt.toggle() }
            Button("Esc") { press(Keysym.escape) }
            Button("Tab") { press(Keysym.tab) }
            Button("←") { press(Keysym.left) }.accessibilityLabel("Left")
            Button("↑") { press(Keysym.up) }.accessibilityLabel("Up")
            Button("↓") { press(Keysym.down) }.accessibilityLabel("Down")
            Button("→") { press(Keysym.right) }.accessibilityLabel("Right")
            Button("Fn") { moreKeys = true }
                .accessibilityLabel("Function and navigation keys")
                .popover(isPresented: $moreKeys) { functionKeys }
            Menu("tmux") {
                Button("New window") { tmux("c") }
                Button("Split left/right") { tmux("%") }
                Button("Split top/bottom") { tmux("\"") }
                Button("Next window") { tmux("n") }
                Button("Zoom") { tmux("z") }
                Button("Detach") { tmux("d") }
            }
            if let text = controller.clipboard {
                Button("Copy", systemImage: "doc.on.doc") {
                    copyToPasteboard(text)
                    controller.clipboardTaken()
                }
                .buttonStyle(.borderedProminent)
                Text(preview(text)).font(.caption).lineLimit(1).frame(maxWidth: 180)
            }
            Button("Paste", systemImage: "doc.on.clipboard") { controller.paste() }
            Button("Close", systemImage: "xmark", action: onClose)
        }
        .buttonStyle(.bordered)
    }

    private var functionKeys: some View {
        let keys: [(String, UInt32)] = (1...12).map { ("F\($0)", Keysym.f1 + UInt32($0 - 1)) } + [
            ("Home", Keysym.home), ("End", Keysym.end), ("PgUp", Keysym.pageUp), ("PgDn", Keysym.pageDown),
            ("Ins", Keysym.insert), ("Del", Keysym.delete),
        ]
        return LazyVGrid(columns: Array(repeating: GridItem(.fixed(72)), count: 4), spacing: 10) {
            ForEach(keys, id: \.1) { name, keysym in
                Button {
                    press(keysym)
                    moreKeys = false
                } label: {
                    Text(name).frame(maxWidth: .infinity)
                }
            }
        }
        .buttonStyle(.bordered)
        .padding()
        .presentationCompactAdaptation(.popover)
    }

    private func press(_ keysym: UInt32) {
        press([control ? Keysym.control : nil, alt ? Keysym.alt : nil, keysym].compactMap { $0 })
        (control, alt) = (false, false)
    }

    private func press(_ keysyms: [UInt32]) {
        controller.session?.sendShortcut(keysyms: keysyms)
    }

    private func tmux(_ command: String) {
        controller.session?.sendTmux(command: command)
    }
}

private struct ScreenView: UIViewRepresentable {
    @ObservedObject var controller: ShellSessionController
    @Binding var control: Bool
    @Binding var alt: Bool
    @Binding var keyboardShown: Bool

    func makeUIView(context: Context) -> TerminalScreen {
        TerminalScreen(controller: controller)
    }

    func updateUIView(_ view: TerminalScreen, context: Context) {
        view.onTap = {
            if !keyboardShown { keyboardShown = true }
        }
        view.control = control
        view.alt = alt
        view.onModifiersUsed = { (control, alt) = (false, false) }
        view.onKeyboardHidden = { if keyboardShown { keyboardShown = false } }
        if keyboardShown != view.isFirstResponder {
            let shown = keyboardShown
            DispatchQueue.main.async { _ = shown ? view.becomeFirstResponder() : view.resignFirstResponder() }
        }
    }
}

private func preview(_ text: String) -> String {
    let start = text.prefix(40).split(whereSeparator: \.isWhitespace).joined(separator: " ")
    return "“\(start)\(text.count > 40 ? "…" : "")”"
}

private func copyToPasteboard(_ text: String) {
    UIPasteboard.general.setItems(
        [[UIPasteboard.typeAutomatic: text]],
        options: [.localOnly: true, .expirationDate: Date.now.addingTimeInterval(600)]
    )
}

extension ShellSessionController {
    fileprivate func paste() {
        guard let text = UIPasteboard.general.string, !text.isEmpty else { return }
        session?.sendClipboard(text: text)
    }
}

private final class TerminalScreen: UIView, UITextInput, UIGestureRecognizerDelegate {
    private let controller: ShellSessionController
    private let pictureLayer = CALayer()
    private var picture: CGImage?
    private var scrolled: CGFloat = 0
    var control = false
    var alt = false
    var onModifiersUsed: () -> Void = {}
    var onTap: () -> Void = {}
    private var requested = CGSize.zero
    weak var inputDelegate: UITextInputDelegate?
    lazy var tokenizer: UITextInputTokenizer = UITextInputStringTokenizer(textInput: self)
    var markedTextStyle: [NSAttributedString.Key: Any]?
    /// Text an input method is still composing.
    private var marked = ""
    /// Where the space-bar cursor was when it last moved the terminal's.
    private var floating: CGPoint?
    private let pinch = UIPinchGestureRecognizer()
    private var pinchStart = defaultTerminalTextSize
    var onKeyboardHidden: () -> Void = {}

    init(controller: ShellSessionController) {
        self.controller = controller
        super.init(frame: .zero)
        pictureLayer.anchorPoint = .zero
        pictureLayer.actions = ["contents": NSNull(), "bounds": NSNull(), "position": NSNull()]
        layer.addSublayer(pictureLayer)
        clipsToBounds = true
        pinch.addTarget(self, action: #selector(pinched))
        pinch.delegate = self
        addGestureRecognizer(pinch)
        addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(tapped)))
        addGestureRecognizer(UILongPressGestureRecognizer(target: self, action: #selector(pressedLong)))
        let drag = UIPanGestureRecognizer(target: self, action: #selector(dragged))
        drag.maximumNumberOfTouches = 1
        addGestureRecognizer(drag)
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(scrolledWithFingers))
        scroll.minimumNumberOfTouches = 2
        scroll.allowedScrollTypesMask = .all
        scroll.delegate = self
        addGestureRecognizer(scroll)
        controller.onPicture = { [weak self] in self?.show($0) }
        show(controller.picture)
    }

    @available(*, unavailable) required init?(coder: NSCoder) { fatalError("not used") }

    func show(_ picture: CGImage?) {
        let resized = picture?.width != self.picture?.width || picture?.height != self.picture?.height
        self.picture = picture
        pictureLayer.contents = picture
        if resized { setNeedsLayout() }
    }

    private var factor: CGFloat {
        guard let picture else { return 1 }
        return min(bounds.width / CGFloat(picture.width), bounds.height / CGFloat(picture.height))
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        if let picture {
            let size = CGSize(width: CGFloat(picture.width) * factor, height: CGFloat(picture.height) * factor)
            pictureLayer.frame = CGRect(origin: .zero, size: size)
        }
        guard bounds.width > 0, bounds.height > 0 else { return }
        if bounds.size == requested { return }
        requested = bounds.size
        let scale = traitCollection.displayScale
        controller.resize(width: bounds.width * scale, height: bounds.height * scale, scale: scale)
    }

    private func send(_ point: CGPoint, _ buttons: UInt32) {
        guard let picture, factor > 0 else { return }
        let x = min(max(0, point.x / factor), CGFloat(picture.width - 1))
        let y = min(max(0, point.y / factor), CGFloat(picture.height - 1))
        controller.session?.sendMouse(x: UInt32(x), y: UInt32(y), buttons: buttons)
    }

    private func click(_ point: CGPoint, _ button: UInt32) {
        for buttons in [0, button, 0] { send(point, buttons) }
    }

    @objc private func tapped(_ gesture: UITapGestureRecognizer) {
        click(gesture.location(in: self), 1)
        onTap()
    }

    @objc private func pressedLong(_ gesture: UILongPressGestureRecognizer) {
        let point = gesture.location(in: self)
        switch gesture.state {
        case .began:
            controller.session?.sendKey(keysym: Keysym.shift, pressed: true)
            send(point, 0)
            send(point, 1)
        case .changed:
            send(point, 1)
        default:
            send(point, 0)
            controller.session?.sendKey(keysym: Keysym.shift, pressed: false)
        }
    }

    @objc private func pinched(_ gesture: UIPinchGestureRecognizer) {
        if gesture.state == .began { pinchStart = terminalTextSize() }
        guard gesture.state == .changed else { return }
        let size = min(max((pinchStart * gesture.scale).rounded(), 10), 32)
        guard size != terminalTextSize() else { return }
        UserDefaults.standard.set(size, forKey: terminalTextSizeKey)
        controller.setFontSize(points: size)
    }

    func gestureRecognizer(
        _ gestureRecognizer: UIGestureRecognizer,
        shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer
    ) -> Bool {
        gestureRecognizer === pinch || other === pinch
    }

    @objc private func dragged(_ gesture: UIPanGestureRecognizer) {
        let point = gesture.location(in: self)
        switch gesture.state {
        case .began:
            let moved = gesture.translation(in: self)
            let start = CGPoint(x: point.x - moved.x, y: point.y - moved.y)
            send(start, 0)
            send(start, 1)
        case .changed: send(point, 1)
        default:
            send(point, 0)
        }
    }

    @objc private func scrolledWithFingers(_ gesture: UIPanGestureRecognizer) {
        if gesture.state == .began { scrolled = 0 }
        if pinch.state == .changed, abs(pinch.scale - 1) > 0.05 || abs(pinch.velocity) > 0.3 { return }
        let distance = gesture.translation(in: self).y
        while abs(distance - scrolled) > 20 {
            let down = distance < scrolled
            scrolled += down ? -20 : 20
            click(gesture.location(in: self), down ? 16 : 8)
        }
    }

    // MARK: Keyboard

    override var canBecomeFirstResponder: Bool { true }
    var hasText: Bool { true }
    var autocorrectionType: UITextAutocorrectionType { get { .no } set {} }
    var autocapitalizationType: UITextAutocapitalizationType { get { .none } set {} }
    var smartQuotesType: UITextSmartQuotesType { get { .no } set {} }
    var smartDashesType: UITextSmartDashesType { get { .no } set {} }

    override func resignFirstResponder() -> Bool {
        defer { onKeyboardHidden() }
        return super.resignFirstResponder()
    }

    var spellCheckingType: UITextSpellCheckingType { get { .no } set {} }
    var inlinePredictionType: UITextInlinePredictionType { get { .no } set {} }

    func insertText(_ text: String) {
        marked = ""
        if control || alt, let scalar = (control ? text.lowercased() : text).unicodeScalars.first, scalar.isASCII {
            let modifiers = [control ? Keysym.control : nil, alt ? Keysym.alt : nil].compactMap { $0 }
            controller.session?.sendShortcut(keysyms: modifiers + [scalar.value == 10 ? Keysym.enter : scalar.value])
            onModifiersUsed()
        } else {
            controller.session?.typeText(text: text)
        }
    }

    func deleteBackward() {
        controller.session?.sendShortcut(keysyms: [Keysym.backspace])
    }

    private static let named: [UIKeyboardHIDUsage: UInt32] = {
        var keys: [UIKeyboardHIDUsage: UInt32] = [
            .keyboardEscape: Keysym.escape, .keyboardTab: Keysym.tab, .keyboardLeftArrow: Keysym.left,
            .keyboardRightArrow: Keysym.right, .keyboardUpArrow: Keysym.up, .keyboardDownArrow: Keysym.down,
            .keyboardDeleteForward: Keysym.delete, .keyboardHome: Keysym.home, .keyboardEnd: Keysym.end,
            .keyboardPageUp: Keysym.pageUp, .keyboardPageDown: Keysym.pageDown, .keyboardInsert: Keysym.insert,
        ]
        let functions: [UIKeyboardHIDUsage] = [
            .keyboardF1, .keyboardF2, .keyboardF3, .keyboardF4, .keyboardF5, .keyboardF6,
            .keyboardF7, .keyboardF8, .keyboardF9, .keyboardF10, .keyboardF11, .keyboardF12,
        ]
        for (number, key) in functions.enumerated() { keys[key] = Keysym.f1 + UInt32(number) }
        return keys
    }()

    private var held: (key: UIKeyboardHIDUsage, timer: Timer)?

    private func stopRepeating() {
        held?.timer.invalidate()
        held = nil
    }

    private func repeatWhileHeld(_ key: UIKeyboardHIDUsage, _ keysyms: [UInt32]) {
        stopRepeating()
        let timer = Timer(fire: .now.addingTimeInterval(0.45), interval: 0.05, repeats: true) { [weak controller] _ in
            MainActor.assumeIsolated { controller?.session?.sendShortcut(keysyms: keysyms) }
        }
        RunLoop.main.add(timer, forMode: .common)
        held = (key, timer)
    }

    override func willMove(toWindow window: UIWindow?) {
        super.willMove(toWindow: window)
        if window == nil { stopRepeating() }
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        var unhandled = presses
        for press in presses {
            guard let key = press.key else { continue }
            var keysyms: [UInt32] = []
            if key.modifierFlags.contains(.control) { keysyms.append(Keysym.control) }
            if key.modifierFlags.contains(.alternate) { keysyms.append(Keysym.alt) }
            if key.modifierFlags.contains(.shift) { keysyms.append(Keysym.shift) }
            if let keysym = Self.named[key.keyCode] {
                keysyms.append(keysym)
            } else if key.modifierFlags.contains(.control),
                      let scalar = key.charactersIgnoringModifiers.unicodeScalars.first,
                      (0x20...0x7e).contains(scalar.value) {
                keysyms.append(scalar.value)
            } else {
                continue
            }
            controller.session?.sendShortcut(keysyms: keysyms)
            repeatWhileHeld(key.keyCode, keysyms)
            unhandled.remove(press)
        }
        if !unhandled.isEmpty { super.pressesBegan(unhandled, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if let held, presses.contains(where: { $0.key?.keyCode == held.key }) { stopRepeating() }
        super.pressesEnded(presses, with: event)
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        stopRepeating()
        super.pressesCancelled(presses, with: event)
    }
}

// MARK: Space-bar cursor

/// iOS only turns the space bar into a trackpad for a view that has a document
/// with a cursor in it. This one is a stand-in: blank, with the cursor always in
/// the middle. Moving it becomes arrow keys.
private final class Position: UITextPosition {
    let offset: Int
    init(_ offset: Int) { self.offset = min(max(offset, 0), Document.length) }
}

private final class Range: UITextRange {
    let from: Position, to: Position
    init(_ from: Int, _ to: Int) { (self.from, self.to) = (Position(min(from, to)), Position(max(from, to))) }
    override var start: UITextPosition { from }
    override var end: UITextPosition { to }
    override var isEmpty: Bool { from.offset == to.offset }
}

private enum Document {
    static let length = 200
    static let text = String(repeating: " ", count: length)
}

extension TerminalScreen {
    func beginFloatingCursor(at point: CGPoint) { floating = point }

    func updateFloatingCursor(at point: CGPoint) {
        guard var from = floating else { return }
        // One arrow per step of travel; lines need more, so that a sideways
        // slide doesn't wander into the shell's history.
        let column: CGFloat = 9, line: CGFloat = 28
        while true {
            let dx = point.x - from.x, dy = point.y - from.y
            if abs(dx) >= column, abs(dx) / column >= abs(dy) / line {
                controller.session?.sendShortcut(keysyms: [dx < 0 ? Keysym.left : Keysym.right])
                from.x += dx < 0 ? -column : column
            } else if abs(dy) >= line {
                controller.session?.sendShortcut(keysyms: [dy < 0 ? Keysym.up : Keysym.down])
                from.y += dy < 0 ? -line : line
                from.x = point.x
            } else {
                break
            }
        }
        floating = from
    }

    func endFloatingCursor() { floating = nil }

    var selectedTextRange: UITextRange? {
        get { Range(Document.length / 2, Document.length / 2) }
        set {}
    }
    var markedTextRange: UITextRange? {
        marked.isEmpty ? nil : Range(Document.length / 2, Document.length / 2 + marked.utf16.count)
    }
    func setMarkedText(_ markedText: String?, selectedRange: NSRange) { marked = markedText ?? "" }
    func unmarkText() {
        let text = marked
        if !text.isEmpty { insertText(text) }
    }

    var beginningOfDocument: UITextPosition { Position(0) }
    var endOfDocument: UITextPosition { Position(Document.length) }

    func text(in range: UITextRange) -> String? {
        guard let range = range as? Range else { return nil }
        return String(Document.text.dropFirst(range.from.offset).prefix(range.to.offset - range.from.offset))
    }
    func replace(_ range: UITextRange, withText text: String) { insertText(text) }
    func textRange(from: UITextPosition, to: UITextPosition) -> UITextRange? {
        guard let from = from as? Position, let to = to as? Position else { return nil }
        return Range(from.offset, to.offset)
    }
    func position(from: UITextPosition, offset: Int) -> UITextPosition? {
        guard let from = from as? Position, (0...Document.length).contains(from.offset + offset) else { return nil }
        return Position(from.offset + offset)
    }
    func position(from: UITextPosition, in direction: UITextLayoutDirection, offset: Int) -> UITextPosition? {
        position(from: from, offset: direction == .left || direction == .up ? -offset : offset)
    }
    func compare(_ position: UITextPosition, to other: UITextPosition) -> ComparisonResult {
        let a = (position as? Position)?.offset ?? 0, b = (other as? Position)?.offset ?? 0
        return a == b ? .orderedSame : a < b ? .orderedAscending : .orderedDescending
    }
    func offset(from: UITextPosition, to: UITextPosition) -> Int {
        ((to as? Position)?.offset ?? 0) - ((from as? Position)?.offset ?? 0)
    }
    func position(within range: UITextRange, farthestIn direction: UITextLayoutDirection) -> UITextPosition? {
        direction == .left || direction == .up ? range.start : range.end
    }
    func characterRange(byExtending position: UITextPosition, in direction: UITextLayoutDirection) -> UITextRange? {
        guard let position = position as? Position else { return nil }
        let back = direction == .left || direction == .up
        return Range(position.offset, back ? 0 : Document.length)
    }
    func baseWritingDirection(for position: UITextPosition, in direction: UITextStorageDirection) -> NSWritingDirection {
        .leftToRight
    }
    func setBaseWritingDirection(_ writingDirection: NSWritingDirection, for range: UITextRange) {}

    // The middle of the view, so that the cursor has room to move every way.
    func caretRect(for position: UITextPosition) -> CGRect { CGRect(x: bounds.midX, y: bounds.midY - 10, width: 2, height: 20) }
    func firstRect(for range: UITextRange) -> CGRect { caretRect(for: range.start) }
    func selectionRects(for range: UITextRange) -> [UITextSelectionRect] { [] }
    func closestPosition(to point: CGPoint) -> UITextPosition? { Position(Document.length / 2) }
    func closestPosition(to point: CGPoint, within range: UITextRange) -> UITextPosition? { range.start }
    func characterRange(at point: CGPoint) -> UITextRange? { nil }
}
