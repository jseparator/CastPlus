import AppKit

let dir = URL(fileURLWithPath: CommandLine.arguments[1])
try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
for pts in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let pixels = pts * scale
        let image = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: pixels, pixelsHigh: pixels,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: image)
        let transform = NSAffineTransform()
        transform.scale(by: CGFloat(pixels) / 1024)
        transform.concat()
        let outline = NSBezierPath(roundedRect: NSRect(x: 92, y: 92, width: 840, height: 840), xRadius: 190, yRadius: 190)
        NSGradient(starting: NSColor(srgbRed: 0.05, green: 0.18, blue: 0.62, alpha: 1),
                   ending: NSColor(srgbRed: 0.08, green: 0.76, blue: 0.84, alpha: 1))!.draw(in: outline, angle: 64)
        NSColor.white.setStroke()
        let screen = NSBezierPath(roundedRect: NSRect(x: 239, y: 370, width: 546, height: 370), xRadius: 50, yRadius: 50)
        screen.lineWidth = 45
        screen.stroke()
        let pad = NSBezierPath(roundedRect: NSRect(x: 177, y: 233, width: 215, height: 302), xRadius: 32, yRadius: 32)
        NSColor(srgbRed: 0.10, green: 0.38, blue: 0.76, alpha: 1).setFill()
        pad.fill()
        pad.lineWidth = 36
        pad.stroke()
        NSColor.white.setFill()
        NSBezierPath(ovalIn: NSRect(x: 272, y: 262, width: 25, height: 25)).fill()
        let cast = NSBezierPath()
        cast.move(to: NSPoint(x: 500, y: 458))
        cast.line(to: NSPoint(x: 652, y: 610))
        cast.move(to: NSPoint(x: 510, y: 610))
        cast.line(to: NSPoint(x: 652, y: 610))
        cast.line(to: NSPoint(x: 652, y: 468))
        cast.lineWidth = 47
        cast.lineCapStyle = .round
        cast.lineJoinStyle = .round
        cast.stroke()
        NSGraphicsContext.restoreGraphicsState()
        let suffix = scale == 2 ? "@2x" : ""
        try image.representation(using: .png, properties: [:])!.write(to: dir.appendingPathComponent("icon_\(pts)x\(pts)\(suffix).png"))
    }
}
