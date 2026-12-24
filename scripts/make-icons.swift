// Draws dark-themed mobile app icons blending GuacaRust's layered glossy window style
// with iSH's vibrant terminal green, tuned for iOS Dark Mode and Samsung One UI 9 dark squircles.
// Run from repo root: swift scripts/make-icons.swift
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let n: CGFloat = 1024
let space = CGColorSpace(name: CGColorSpace.sRGB)!

func rgb(_ h: Int, _ a: CGFloat = 1) -> CGColor {
    CGColor(
        srgbRed: CGFloat((h >> 16) & 255) / 255,
        green: CGFloat((h >> 8) & 255) / 255,
        blue: CGFloat(h & 255) / 255,
        alpha: a
    )
}
func grad(_ c: [CGColor], _ l: [CGFloat]? = nil) -> CGGradient {
    CGGradient(colorsSpace: space, colors: c as CFArray, locations: l)!
}
func P(_ x: CGFloat, _ y: CGFloat) -> CGPoint { CGPoint(x: x, y: y) }
func rr(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat, _ r: CGFloat) -> CGPath {
    CGPath(roundedRect: CGRect(x: x, y: y, width: w, height: h), cornerWidth: r, cornerHeight: r, transform: nil)
}
let all: CGGradientDrawingOptions = [.drawsBeforeStartLocation, .drawsAfterEndLocation]

func shape(
    _ c: CGContext,
    _ path: CGPath,
    _ g: CGGradient,
    _ a: CGPoint,
    _ b: CGPoint,
    shadow: (CGFloat, CGFloat, CGFloat)? = nil
) {
    if let (dy, blur, alpha) = shadow {
        c.saveGState()
        c.setShadow(offset: CGSize(width: 0, height: -dy), blur: blur, color: rgb(0x000000, alpha))
        c.addPath(path)
        c.setFillColor(rgb(0x04120B))
        c.fillPath()
        c.restoreGState()
    }
    c.saveGState()
    c.addPath(path)
    c.clip()
    c.drawLinearGradient(g, start: a, end: b, options: all)
    c.restoreGState()
}

func rim(_ c: CGContext, _ path: CGPath, _ width: CGFloat, _ alpha: CGFloat) {
    let box = path.boundingBox
    c.saveGState()
    c.addPath(path)
    c.clip()
    c.addPath(path.copy(strokingWithWidth: width * 2, lineCap: .round, lineJoin: .round, miterLimit: 1))
    c.clip()
    c.drawLinearGradient(
        grad([rgb(0xFFFFFF, alpha), rgb(0xFFFFFF, alpha * 0.08)]),
        start: P(box.midX, box.minY),
        end: P(box.midX, box.maxY),
        options: all
    )
    c.restoreGState()
}

func glow(_ c: CGContext, _ at: CGPoint, _ r: CGFloat, _ color: Int, _ a: CGFloat) {
    c.drawRadialGradient(
        grad([rgb(color, a), rgb(color, 0)]),
        startCenter: at,
        startRadius: 0,
        endCenter: at,
        endRadius: r,
        options: []
    )
}

func stroke(_ points: [CGPoint], _ w: CGFloat) -> CGPath {
    let p = CGMutablePath()
    p.addLines(between: points)
    return p.copy(strokingWithWidth: w, lineCap: .round, lineJoin: .round, miterLimit: 1)
}

/// Deep obsidian/graphite dark surface that blends cleanly into Samsung One UI 9 & iOS dark mode.
func backgroundDark(_ c: CGContext) {
    shape(c, rr(0, 0, n, n, 0), grad([rgb(0x141A21), rgb(0x070A0E)]), P(0, 0), P(n, n))
    glow(c, P(320, 290), 640, 0x10B981, 0.24)
    glow(c, P(760, 780), 500, 0x22C55E, 0.12)
}

/// Deeper OLED-black variant for iOS Dark Appearance icon.
func backgroundDeep(_ c: CGContext) {
    shape(c, rr(0, 0, n, n, 0), grad([rgb(0x0E1318), rgb(0x040608)]), P(0, 0), P(n, n))
    glow(c, P(330, 300), 600, 0x22C55E, 0.22)
}

/// Layered GuacaRust-style cards infused with iSH emerald green & Debian crimson accent dot.
func terminalWindows(_ c: CGContext) {
    let back = rr(148, 188, 560, 430, 86)
    shape(
        c, back,
        grad([rgb(0x4ADE80), rgb(0x16A34A), rgb(0x065F46)]),
        P(148, 188), P(708, 618),
        shadow: (30, 70, 0.55)
    )
    rim(c, back, 5, 0.65)

    let front = rr(310, 382, 564, 448, 86)
    shape(
        c, front,
        grad([rgb(0x162229, 0.96), rgb(0x090E12, 0.99)]),
        P(310, 382), P(874, 830),
        shadow: (38, 90, 0.72)
    )
    rim(c, front, 5, 0.52)

    // Window dots: Debian rose, amber, iSH emerald
    for (i, color) in [0xF43F5E, 0xFBBF24, 0x4ADE80].enumerated() {
        c.setFillColor(rgb(color))
        c.fillEllipse(in: CGRect(x: 368 + CGFloat(i) * 52, y: 432, width: 28, height: 28))
    }

    // Crisp >_ terminal prompt with soft emerald glow
    glow(c, P(575, 650), 230, 0x22C55E, 0.22)
    shape(
        c,
        stroke([P(404, 554), P(494, 628), P(404, 702)], 48),
        grad([rgb(0xF0FDF4), rgb(0x86EFAC)]),
        P(400, 540), P(500, 718)
    )
    shape(
        c,
        stroke([P(550, 708), P(702, 708)], 48),
        grad([rgb(0x4ADE80), rgb(0x22C55E)]),
        P(548, 708), P(704, 708)
    )
}

/// Monochrome glyph for iOS Tinted mode.
func tintedGlyph(_ c: CGContext) {
    shape(c, rr(0, 0, n, n, 0), grad([rgb(0x1C1C1E), rgb(0x0B0B0D)]), P(0, 0), P(n, n))
    let card = rr(200, 240, 624, 544, 92)
    shape(c, card, grad([rgb(0x3A3A3C), rgb(0x242426)]), P(200, 240), P(824, 784))
    rim(c, card, 5, 0.45)
    shape(c, stroke([P(336, 434), P(444, 520), P(336, 606)], 54), grad([rgb(0xFFFFFF), rgb(0xD4D4D8)]), P(330, 420), P(450, 620))
    shape(c, stroke([P(508, 612), P(686, 612)], 54), grad([rgb(0xFFFFFF), rgb(0xD4D4D8)]), P(508, 612), P(686, 612))
}

func picture(_ path: String, opaque: Bool, scale: CGFloat = 1, _ drawing: [(CGContext) -> Void]) {
    let dir = URL(fileURLWithPath: path).deletingLastPathComponent()
    try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    let alpha: CGImageAlphaInfo = opaque ? .noneSkipLast : .premultipliedLast
    let c = CGContext(
        data: nil, width: Int(n), height: Int(n), bitsPerComponent: 8, bytesPerRow: 0,
        space: space, bitmapInfo: alpha.rawValue
    )!
    c.translateBy(x: 0, y: n)
    c.scaleBy(x: 1, y: -1)
    c.translateBy(x: n / 2, y: n / 2)
    c.scaleBy(x: scale, y: scale)
    c.translateBy(x: -n / 2, y: -n / 2)
    drawing.forEach { $0(c) }
    let url = URL(fileURLWithPath: path) as CFURL
    let destination = CGImageDestinationCreateWithURL(url, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(destination, c.makeImage()!, nil)
    precondition(CGImageDestinationFinalize(destination), "cannot write \(path)")
}

let iosIcons = "ios/MobileTerm/Assets.xcassets/AppIcon.appiconset"
picture("\(iosIcons)/icon.png", opaque: true, [backgroundDark, terminalWindows])
picture("\(iosIcons)/icon-dark.png", opaque: true, [backgroundDeep, terminalWindows])
picture("\(iosIcons)/icon-tinted.png", opaque: true, [tintedGlyph])

let android = "android/app/src/main/res/drawable-nodpi"
picture("\(android)/ic_launcher_back.png", opaque: true, [backgroundDark])
// Android adaptive icon safe zone (One UI 9 squircle, Pixel circle, etc.)
picture("\(android)/ic_launcher_art.png", opaque: false, scale: 0.68, [terminalWindows])
print("Generated dark iOS and Android (One UI 9) app icons.")
