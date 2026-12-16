// 生成 DMG 引导背景：亮色渐变 + 左app→右Applications 的箭头 + 文案。
// 用法: swiftc make-dmg-background.swift -o mkbg && ./mkbg <out.png>
import AppKit

let W: CGFloat = 660, H: CGFloat = 400
let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(W), pixelsHigh: Int(H),
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)

// 亮色小清新渐变（上浅蓝→下白）
let grad = NSGradient(starting: NSColor(calibratedRed: 0.90, green: 0.95, blue: 1.0, alpha: 1),
                      ending: NSColor.white)!
grad.draw(in: NSRect(x: 0, y: 0, width: W, height: H), angle: -90)

// Match the Finder icon centers in build-dmg.sh. AppKit measures from the bottom.
let arrow = NSBezierPath()
arrow.lineWidth = 7
arrow.lineCapStyle = .round
arrow.lineJoinStyle = .round
let ay: CGFloat = H - 150
arrow.move(to: NSPoint(x: 250, y: ay))
arrow.line(to: NSPoint(x: 385, y: ay))
arrow.move(to: NSPoint(x: 362, y: ay + 20))
arrow.line(to: NSPoint(x: 392, y: ay))
arrow.line(to: NSPoint(x: 362, y: ay - 20))
NSColor(calibratedRed: 0.45, green: 0.60, blue: 0.85, alpha: 0.9).setStroke()
arrow.stroke()

// Finder draws the app, Applications alias and their labels in the middle of the image.
func drawCentered(_ text: String, atY y: CGFloat, style: [NSAttributedString.Key: Any]) {
    let line = text as NSString
    let size = line.size(withAttributes: style)
    precondition(size.width <= W - 64 && y >= 50 && y + size.height <= H - 20,
                 "Installer text exceeds the Finder window's safe margins: \(text)")
    line.draw(at: NSPoint(x: (W - size.width) / 2, y: y), withAttributes: style)
}

let titleStyle: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 19, weight: .semibold),
    .foregroundColor: NSColor(calibratedRed: 0.20, green: 0.31, blue: 0.46, alpha: 1),
]
drawCentered("将 Ember 拖入「应用程序」", atY: 344, style: titleStyle)
drawCentered("Drag Ember to Applications", atY: 320, style: [
    .font: NSFont.systemFont(ofSize: 16, weight: .medium),
    .foregroundColor: NSColor(calibratedRed: 0.30, green: 0.40, blue: 0.55, alpha: 1),
])

let hintStyle: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 13),
    .foregroundColor: NSColor(calibratedRed: 0.28, green: 0.34, blue: 0.41, alpha: 1)
]
drawCentered("此测试版未经 Apple 公证。若 macOS 无法验证 Ember，请点「完成」。", atY: 147, style: hintStyle)
drawCentered("确认下载来源可信后，前往「系统设置 → 隐私与安全性 → 仍要打开」。", atY: 127, style: hintStyle)
drawCentered("Apple hasn’t notarized this beta. If macOS can’t verify Ember, click Done.", atY: 99, style: hintStyle)
drawCentered("If you trust the source, choose System Settings → Privacy & Security → Open Anyway.", atY: 79, style: hintStyle)
drawCentered("github.com/usongon/ember", atY: 51, style: [
    .font: NSFont.systemFont(ofSize: 12, weight: .medium),
    .foregroundColor: NSColor(calibratedRed: 0.30, green: 0.40, blue: 0.55, alpha: 1),
])

NSGraphicsContext.restoreGraphicsState()
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "background.png"
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
print("background: \(out)")
