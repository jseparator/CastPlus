import AppKit
import MetalKit
import CoreImage

private struct SideDetector {
    var margin = 0
    private var candidate: Int?
    private var nextSample: TimeInterval = 0

    mutating func sample(_ image: CVPixelBuffer) {
        let now = ProcessInfo.processInfo.systemUptime
        let w = CVPixelBufferGetWidth(image), h = CVPixelBufferGetHeight(image)
        guard w > h, now >= nextSample, CVPixelBufferGetPlaneCount(image) == 2 else { return }
        nextSample = now + 1
        guard CVPixelBufferLockBaseAddress(image, .readOnly) == kCVReturnSuccess else { return }
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        guard let ptr = CVPixelBufferGetBaseAddressOfPlane(image, 0) else { return }
        let y = ptr.assumingMemoryBound(to: UInt8.self)
        let stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0)
        let step = max(2, h / 360)
        let limit = (w - h / 3) / 2
        func border(_ right: Bool) -> Int? {
            var x = 0
            while x < limit {
                let column = right ? w - 1 - x : x
                var lit = 0
                for row in 0..<64 where y[(row * (h - 1) / 63) * stride + column] > 28 {
                    lit += 1
                    if lit == 4 { return x }
                }
                x += step
            }
            return nil
        }
        guard let left = border(false), let right = border(true), abs(left - right) <= 3 * step else {
            candidate = nil
            return
        }
        let distance = min(left, right)
        let proposed = distance < w / 40 ? 0 : max(0, distance - 3 * step) / 2 * 2
        if abs(proposed - margin) <= 6 {
            candidate = nil
        } else if let previous = candidate, abs(previous - proposed) <= 6 {
            margin = min(previous, proposed)
            candidate = nil
        } else {
            candidate = proposed
            nextSample = now + 0.35
        }
    }
}

final class NativeWindow: NSObject, NSWindowDelegate {
    let window: NSWindow
    let canvas: NativeCanvas

    init?(media: NativeMedia, viewMode: String, enabled: Bool, send: @escaping ([String: Any]) -> Void) {
        guard let canvas = NativeCanvas(media: media, mode: viewMode, enabled: enabled, send: send) else { return nil }
        self.canvas = canvas
        window = NSWindow(contentRect: canvas.frame, styleMask: [.titled, .closable, .miniaturizable, .resizable],
                          backing: .buffered, defer: false)
        super.init()
        window.isReleasedWhenClosed = false
        window.backgroundColor = .black
        window.collectionBehavior = .fullScreenPrimary
        window.contentMinSize = NSSize(width: 140, height: 120)
        window.contentView = canvas
        window.delegate = self
        window.center()
        canvas.updateTitle()
        window.makeFirstResponder(canvas)
        window.makeKeyAndOrderFront(nil)
    }

    func dismiss() {
        canvas.finish()
        window.delegate = nil
        window.close()
    }

    func windowWillClose(_ notification: Notification) {
        canvas.finish()
        canvas.send(["event": "closed"])
    }

    func windowDidResignKey(_ notification: Notification) { canvas.cancelDrag() }
    func windowWillStartLiveResize(_ notification: Notification) { canvas.cancelDrag() }
    func windowDidEndLiveResize(_ notification: Notification) { canvas.preferredHeight = canvas.bounds.height }
    func windowWillEnterFullScreen(_ notification: Notification) { canvas.cancelDrag() }
    func windowWillExitFullScreen(_ notification: Notification) { canvas.cancelDrag() }
    func windowWillMiniaturize(_ notification: Notification) { canvas.cancelDrag() }
    func windowDidExitFullScreen(_ notification: Notification) { canvas.resizeToVideo() }
}

final class NativeCanvas: MTKView {
    let media: NativeMedia
    let send: ([String: Any]) -> Void
    private let queue: MTLCommandQueue
    private let context: CIContext
    private let colorSpace = CGColorSpace(name: CGColorSpace.sRGB)!
    private var enabled: Bool
    private var modes: [String]
    private var mode: String { modes[0] }
    private var detector = SideDetector()
    private var last: NativeMedia.Frame?
    var playbackTime: Double? { last?.time.seconds }
    private var renderedSize = CGSize.zero
    private var ready = false
    private var pendingFirstFrame = false
    private var dirty = true
    private var pressed = false
    private var pendingMove: CGPoint?
    private var interactiveUntil: TimeInterval = 0
    private var nextScroll: TimeInterval = 0
    fileprivate var preferredHeight: CGFloat?
    private(set) var video = CGSize.zero
    private(set) var inset = 0
    private var edge: Int { mode == "soft-sides" ? fixedInset : inset }
    private var fixedInset: Int {
        guard video.width * 9 == video.height * 16 else { return 0 }
        return Int(video.width) * 3 / 64
    }
    private var cropped: CGSize { CGSize(width: video.width - CGFloat(2 * inset), height: video.height) }
    private var viewport: CGRect {
        let scale = min(bounds.width / cropped.width, bounds.height / cropped.height)
        let w = cropped.width * scale, h = cropped.height * scale
        return CGRect(x: (bounds.width - w) / 2, y: (bounds.height - h) / 2, width: w, height: h)
    }

    init?(media: NativeMedia, mode: String, enabled: Bool, send: @escaping ([String: Any]) -> Void) {
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else { return nil }
        self.media = media
        self.queue = queue
        self.context = CIContext(mtlCommandQueue: queue, options: [.cacheIntermediates: false])
        self.send = send
        self.enabled = enabled
        switch mode {
        case "trim-sides": modes = ["trim-sides", "original", "soft-sides", "auto"]
        case "soft-sides": modes = ["soft-sides", "original", "trim-sides", "auto"]
        case "compact": modes = ["auto", "original"]
        default: modes = ["auto", "original", "trim-sides", "soft-sides"]
        }
        let initialSize = NSScreen.main.map { Self.fittedSize(aspect: 16.0 / 9.0, in: $0.visibleFrame) }
            ?? CGSize(width: 800, height: 450)
        super.init(frame: CGRect(origin: .zero, size: initialSize), device: device)
        framebufferOnly = false
        colorPixelFormat = .bgra8Unorm
        preferredFramesPerSecond = 60
        enableSetNeedsDisplay = false
        isPaused = false
    }

    required init(coder: NSCoder) { fatalError() }

    func updateTitle() {
        let control = enabled ? "反控已开启" : "反控已关闭"
        let mode = interactiveUntil > 0 ? "低延迟交互" : "同步观影"
        window?.title = "CastPlus  ·  \(mode)  ·  \(control)  [C]"
    }

    private func interact() {
        let starting = interactiveUntil == 0
        interactiveUntil = ProcessInfo.processInfo.systemUptime + 5
        if starting {
            media.setInteractive(true)
            updateTitle()
        }
    }

    private func resumeViewing() {
        interactiveUntil = 0
        media.setInteractive(false)
        updateTitle()
    }

    func finish() {
        cancelDrag()
        isPaused = true
        ready = false
        media.stop()
    }

    private static func fittedSize(aspect: CGFloat, in available: CGRect, preferredHeight: CGFloat? = nil) -> CGSize {
        let target = preferredHeight ?? available.height * 0.72
        let height = min(target, available.height * 0.90, available.width * 0.94 / aspect)
        return CGSize(width: (height * aspect).rounded(), height: height.rounded())
    }

    func resizeToVideo() {
        guard video.width > 0, let window, !window.styleMask.contains(.fullScreen),
              !window.inLiveResize, let screen = window.screen ?? NSScreen.main else { return }
        let available = screen.visibleFrame
        let old = window.frame
        let size = Self.fittedSize(aspect: cropped.width / cropped.height, in: available, preferredHeight: preferredHeight)
        window.contentAspectRatio = cropped
        let full = window.frameRect(forContentRect: CGRect(origin: .zero, size: size))
        let x = min(max(available.minX, old.midX - full.width / 2), available.maxX - full.width)
        let y = min(max(available.minY, old.midY - full.height / 2), available.maxY - full.height)
        window.setFrame(CGRect(x: x, y: y, width: full.width, height: full.height), display: true)
    }

    private func updateLayout(_ image: CVPixelBuffer) {
        let size = CGSize(width: CVPixelBufferGetWidth(image), height: CVPixelBufferGetHeight(image))
        let resized = video != size
        if resized { detector = SideDetector(); video = size }
        if mode == "auto" && !pressed { detector.sample(image) }
        let next = mode == "auto" ? detector.margin : (mode == "trim-sides" ? fixedInset : 0)
        if resized || inset != next {
            cancelDrag()
            inset = next
            resizeToVideo()
        }
    }

    private func composition(_ buffer: CVPixelBuffer, size: CGSize) -> CIImage {
        var image = CIImage(cvPixelBuffer: buffer)
        if inset > 0 {
            image = image.cropped(to: CGRect(origin: CGPoint(x: inset, y: 0), size: cropped))
                .transformed(by: CGAffineTransform(translationX: -CGFloat(inset), y: 0))
        } else if mode == "soft-sides", fixedInset > 0 {
            let side = CGFloat(fixedInset)
            let center = image.cropped(to: image.extent.insetBy(dx: side, dy: 0))
            let blurred = center.clampedToExtent().applyingGaussianBlur(sigma: 16).cropped(to: image.extent)
            image = center.composited(over: blurred)
        }
        let ratio = min(size.width / cropped.width, size.height / cropped.height)
        let offset = CGPoint(x: (size.width - ratio * cropped.width) / 2, y: (size.height - ratio * cropped.height) / 2)
        let scaled = image.transformed(by: CGAffineTransform(a: ratio, b: 0, c: 0, d: ratio, tx: offset.x, ty: offset.y))
        return scaled.composited(over: CIImage(color: .black)).cropped(to: CGRect(origin: .zero, size: size))
    }

    override func draw(_ dirtyRect: NSRect) {
        if let pendingMove {
            self.pendingMove = nil
            input("touch_move", at: pendingMove)
        }
        if !pressed && interactiveUntil > 0 && ProcessInfo.processInfo.systemUptime >= interactiveUntil {
            resumeViewing()
        }
        if let frame = media.frameForDisplay() {
            last = frame
            updateLayout(frame.image)
            dirty = true
        }
        let size = drawableSize
        guard let frame = last, dirty || renderedSize != size, size.width > 0, size.height > 0,
              let drawable = currentDrawable, let buffer = queue.makeCommandBuffer() else { return }
        let image = composition(frame.image, size: size)
        context.render(image, to: drawable.texture, commandBuffer: buffer,
                       bounds: CGRect(origin: .zero, size: size), colorSpace: colorSpace)
        buffer.present(drawable)
        let first = !ready && !pendingFirstFrame
        if first { pendingFirstFrame = true }
        buffer.addCompletedHandler { [weak self] command in
            let failed = command.status == .error
            if first || failed {
                DispatchQueue.main.async {
                    guard let self, !self.isPaused else { return }
                    if failed {
                        self.finish()
                        self.send(["event": "failed", "reason": "metal"])
                    } else {
                        self.ready = true
                        self.send(["event": "ready", "left": true, "toggle": true, "wheel": 4,
                                   "arrows": 4, "right": 1, "esc": 1])
                    }
                }
            }
        }
        buffer.commit()
        renderedSize = size
        dirty = false
    }

    override var acceptsFirstResponder: Bool { true }

    private func point(_ event: NSEvent) -> CGPoint {
        let pos = convert(event.locationInWindow, from: nil)
        return CGPoint(x: pos.x, y: isFlipped ? pos.y : bounds.height - pos.y)
    }

    private func insideVideo(_ p: CGPoint) -> Bool {
        guard video.width > 0, bounds.width > 0, bounds.height > 0 else { return false }
        let rect = viewport
        let margin = CGFloat(edge - inset) * rect.width / cropped.width
        return p.x >= rect.minX + margin && p.x < rect.maxX - margin && p.y >= rect.minY && p.y < rect.maxY
    }

    private func input(_ phase: String, at position: CGPoint? = nil) {
        guard enabled, ready, video.width > 0, bounds.width > 0, bounds.height > 0 else { return }
        let p = position ?? CGPoint(x: bounds.midX, y: bounds.midY)
        let rect = viewport
        interact()
        send(["event": "pointer", "phase": phase, "time": ProcessInfo.processInfo.systemUptime,
            "point": ["x": p.x, "y": p.y, "viewport": [rect.minX, rect.minY, rect.width, rect.height],
            "crop": [CGFloat(inset), 0, cropped.width, cropped.height], "video": [video.width, video.height],
            "edge": edge, "mode": modes.count == 2 ? 0 : (["auto", "original", "trim-sides", "soft-sides"].firstIndex(of: mode) ?? 0)]])
    }

    func cancelDrag() {
        guard pressed else { return }
        pendingMove = nil
        pressed = false
        send(["event": "pointer", "phase": "touch_cancel", "time": ProcessInfo.processInfo.systemUptime])
    }

    override func mouseDown(with event: NSEvent) {
        guard enabled, ready else { return }
        cancelDrag()
        let p = point(event)
        guard insideVideo(p) else { return }
        pressed = true
        input("touch_down", at: p)
    }

    override func mouseDragged(with event: NSEvent) {
        guard pressed else { return }
        let p = point(event)
        guard insideVideo(p) else { cancelDrag(); return }
        pendingMove = p
    }

    override func mouseUp(with event: NSEvent) {
        guard pressed else { return }
        let p = point(event)
        guard insideVideo(p) else { cancelDrag(); return }
        if let pendingMove, pendingMove != p { input("touch_move", at: pendingMove) }
        pendingMove = nil
        pressed = false
        input("touch_up", at: p)
    }

    override func rightMouseDown(with event: NSEvent) {
        if !pressed { input("back_mouse", at: point(event)) }
    }

    override func scrollWheel(with event: NSEvent) {
        guard enabled, !pressed, event.momentumPhase.isEmpty,
              event.timestamp >= nextScroll else { return }
        let x = event.scrollingDeltaX, y = event.scrollingDeltaY
        guard x != 0 || y != 0 else { return }
        nextScroll = event.timestamp + 0.28
        input(abs(x) > abs(y) ? (x > 0 ? "wheel_left" : "wheel_right") : (y > 0 ? "wheel_up" : "wheel_down"), at: point(event))
    }

    override func keyDown(with event: NSEvent) {
        guard event.modifierFlags.intersection([.control, .command, .option]).isEmpty else {
            super.keyDown(with: event)
            return
        }
        guard !event.isARepeat else { return }
        switch event.keyCode {
        case 123...126:
            if !pressed { input(["arrow_left", "arrow_right", "arrow_down", "arrow_up"][Int(event.keyCode) - 123]) }
        case 53:
            if enabled {
                if !pressed { input("back_esc") }
            } else if window?.styleMask.contains(.fullScreen) == true { window?.toggleFullScreen(nil) }
        default:
            switch event.charactersIgnoringModifiers?.lowercased() {
            case "c":
                cancelDrag()
                enabled.toggle()
                if !enabled { resumeViewing() } else { updateTitle() }
                send(["event": "control", "enabled": enabled])
            case "f":
                cancelDrag()
                window?.toggleFullScreen(nil)
            case "m": media.toggleMute()
            case "w":
                cancelDrag()
                let previous = modes.removeFirst()
                modes.append(previous)
                if let last { updateLayout(last.image) }
                dirty = true
            default: super.keyDown(with: event)
            }
        }
    }
}
