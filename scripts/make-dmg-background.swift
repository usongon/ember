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

// 引导箭头（AppKit 坐标 y 向上；图标 Finder y≈210 → 此处 y≈190）
let arrow = NSBezierPath()
arrow.lineWidth = 7
arrow.lineCapStyle = .round
arrow.lineJoinStyle = .round
let ay: CGFloat = 195
arrow.move(to: NSPoint(x: 250, y: ay))
arrow.line(to: NSPoint(x: 385, y: ay))
arrow.move(to: NSPoint(x: 362, y: ay + 20))
arrow.line(to: NSPoint(x: 392, y: ay))
arrow.line(to: NSPoint(x: 362, y: ay - 20))
NSColor(calibratedRed: 0.45, green: 0.60, blue: 0.85, alpha: 0.9).setStroke()
arrow.stroke()

// 文案
let title = "把 EmberBar 拖到 Applications 安装" as NSString
let tAttr: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 17, weight: .medium),
    .foregroundColor: NSColor(calibratedRed: 0.30, green: 0.40, blue: 0.55, alpha: 1),
]
let ts = title.size(withAttributes: tAttr)
title.draw(at: NSPoint(x: (W - ts.width) / 2, y: 90), withAttributes: tAttr)

let sub = "打开后点「安装 ember…」，输入一次密码即可" as NSString
let sAttr: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: 12, weight: .regular),
    .foregroundColor: NSColor(calibratedRed: 0.55, green: 0.62, blue: 0.72, alpha: 1),
]
let ss = sub.size(withAttributes: sAttr)
sub.draw(at: NSPoint(x: (W - ss.width) / 2, y: 62), withAttributes: sAttr)

NSGraphicsContext.restoreGraphicsState()
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "background.png"
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
print("background: \(out)")