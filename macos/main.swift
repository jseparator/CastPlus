import AppKit
import CoreAudio
import Darwin

private func receiverDeviceID() -> String {
    let defaults = UserDefaults.standard
    let key = "receiverDeviceID"
    let bytes: Data
    if let stored = defaults.data(forKey: key), stored.count == 32 {
        bytes = stored
    } else {
        bytes = Data((0..<32).map { _ in UInt8.random(in: .min ... .max) })
        defaults.set(bytes, forKey: key)
    }
    return bytes.map { String(format: "%02X", $0) }.joined()
}

private func defaultOutputDevice() -> AudioDeviceID? {
    var property = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice,
                                              mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
    var device = AudioDeviceID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout.size(ofValue: device))
    guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &property, 0, nil,
                                    &size, &device) == noErr, device != kAudioObjectUnknown else { return nil }
    return device
}

private func nominalRate(_ device: AudioDeviceID) -> Int? {
    var property = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyNominalSampleRate,
                                              mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
    var rate = Float64(0)
    var size = UInt32(MemoryLayout.size(ofValue: rate))
    guard AudioObjectGetPropertyData(device, &property, 0, nil, &size, &rate) == noErr,
          rate.isFinite, rate > 0, rate < 1_000_000 else { return nil }
    return Int(rate.rounded())
}

private func hasStereoOutput(_ device: AudioDeviceID) -> Bool {
    var property = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyStreamConfiguration,
                                              mScope: kAudioDevicePropertyScopeOutput,
                                              mElement: kAudioObjectPropertyElementMain)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(device, &property, 0, nil, &size) == noErr,
          size >= MemoryLayout<AudioBufferList>.size, size <= 65536 else { return false }
    let storage = UnsafeMutableRawPointer.allocate(byteCount: Int(size), alignment: MemoryLayout<AudioBufferList>.alignment)
    defer { storage.deallocate() }
    guard AudioObjectGetPropertyData(device, &property, 0, nil, &size, storage) == noErr,
          size >= MemoryLayout<AudioBufferList>.size else { return false }
    let list = storage.assumingMemoryBound(to: AudioBufferList.self)
    let capacity = 1 + (Int(size) - MemoryLayout<AudioBufferList>.size) / MemoryLayout<AudioBuffer>.stride
    guard Int(list.pointee.mNumberBuffers) <= capacity else { return false }
    return UnsafeMutableAudioBufferListPointer(list).reduce(0) { $0 + Int($1.mNumberChannels) } >= 2
}

private func waitForStereoOutput() -> Bool {
    var previous: (AudioDeviceID, Int)?
    var stable = 0
    for _ in 0..<60 {
        if let device = defaultOutputDevice(), let rate = nominalRate(device),
           rate >= 32000, hasStereoOutput(device) {
            stable = previous?.0 == device && previous?.1 == rate ? stable + 1 : 1
            if stable >= 3 { return true }
            previous = (device, rate)
        } else {
            stable = 0
            previous = nil
        }
        usleep(500_000)
    }
    return false
}

struct LocalNetwork: Equatable {
    let host: String
    let prefix: Int
}

func localNetwork() -> LocalNetwork? {
    var head: UnsafeMutablePointer<ifaddrs>?
    guard getifaddrs(&head) == 0 else { return nil }
    defer { freeifaddrs(head) }
    var cursor = head
    var options = [String: LocalNetwork]()
    while let entry = cursor {
        let info = entry.pointee
        cursor = info.ifa_next
        let name = String(cString: info.ifa_name)
        guard name.hasPrefix("en"), info.ifa_flags & UInt32(IFF_UP) != 0,
              info.ifa_flags & UInt32(IFF_RUNNING) != 0,
              let address = info.ifa_addr, address.pointee.sa_family == AF_INET,
              let mask = info.ifa_netmask else { continue }
        let ip = UnsafeRawPointer(address).assumingMemoryBound(to: sockaddr_in.self).pointee.sin_addr
        let bits = UnsafeRawPointer(mask).assumingMemoryBound(to: sockaddr_in.self).pointee.sin_addr.s_addr
        let prefix = bits.nonzeroBitCount
        guard (1...30).contains(prefix), UInt32(bigEndian: bits) == UInt32.max << (32 - prefix),
              ip.s_addr & ~bits != 0, ip.s_addr & ~bits != ~bits,
              UInt32(bigEndian: ip.s_addr) >> 16 != 0xa9fe else { continue }
        var bytes = ip
        var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
        if inet_ntop(AF_INET, &bytes, &buf, socklen_t(buf.count)) != nil {
            options[name] = LocalNetwork(host: String(cString: buf), prefix: prefix)
        }
    }
    return options["en1"] ?? options["en0"] ?? options.sorted { $0.key < $1.key }.first?.value
}

private struct AudioMonitor {
    var playbackTime: Double?
    var drift: Double?
    private var previousTime: Double?
    private var previousDrops = 0
    private var samples = 0
    private var missingSamples = 0
    private var progressing = false
    private(set) var gapSamples = 0
    private(set) var afterGap = 0
    private(set) var silentSamples = 0
    private var healthy = 0
    var armed = true

    mutating func recoveryReason(audio: Double, video: Double, peak: Double?, drops: Int, audioMoving: Bool) -> String? {
        let advancing = drops > previousDrops || (playbackTime != nil && playbackTime != previousTime)
        let late = abs(drift ?? 0) > 0.5 && drops > previousDrops
        previousDrops = drops
        previousTime = playbackTime
        drift = nil
        if audio == 0 {
            gapSamples += 1
            afterGap = 0
        } else {
            if gapSamples >= 2 {
                armed = true
                afterGap = 15
            } else {
                afterGap = max(0, afterGap - 1)
            }
            gapSamples = 0
        }
        if audio >= 10, let peak, peak < -70 {
            silentSamples += 1
        } else {
            silentSamples = 0
        }
        let missing = peak == nil && !audioMoving
        let desynced = afterGap > 0 && late && (peak ?? -.infinity) > -70
        if audio >= 10 && video >= 5 && (missing || desynced) {
            samples += 1
            missingSamples = missing ? missingSamples + 1 : 0
            progressing = progressing || (samples > 1 && advancing)
            healthy = 0
        } else {
            samples = 0
            missingSamples = 0
            progressing = false
            healthy = audio >= 10 && !missing && !late ? min(5, healthy + 1) : 0
            if healthy == 5 { armed = true }
        }
        guard armed && progressing else { return nil }
        if afterGap > 0 && missingSamples >= 2 { return "no_decode_after_gap" }
        guard samples >= 4 else { return nil }
        return desynced ? "av_drift_after_gap" : "no_decode"
    }
}

final class ReceiverApp: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private let name = Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String ?? "CastPlus"
    private var window: NSWindow!
    private var process: Process?
    private var input: FileHandle?
    private var native: NativeChannel?
    private let engine = NSPopUpButton()
    private let source = NSTextField(labelWithString: "同网段自动发现")
    private var network: LocalNetwork?
    private var listeningRequested = false
    private let status = NSTextField(labelWithString: "")
    private let detail = NSTextField(wrappingLabelWithString: "")
    private let address = NSTextField(labelWithString: "")
    private let pin = NSTextField(labelWithString: "")
    private let action = NSButton()
    private let end = NSButton()
    private let visibility = NSButton()
    private let restoreAudio = NSButton()
    private var monitor = AudioMonitor()
    private var recoveryPending = false
    private var nextAutomaticRecovery: TimeInterval = 0
    private var nextSyncReopen: TimeInterval = 0
    private var syncSettlingUntil: TimeInterval = 0
    private var hiddenPlayer = false
    private var mirrorControlEnabled = true
    private var bindingState = ""
    private var inputHint: (text: String, until: TimeInterval)?
    private var waitingForVideo = false
    private let profile = NSPopUpButton()
    private let help = NSTextField(labelWithString: "")
    private static let trimTitle = "只去侧边"
    private static let softTitle = "柔化侧边"
    private let modes = [
        ("视频 16:9", 1920, 1080, 60, 7_500_000),
        ("高清 16:9", 1920, 1080, 30, 8_000_000),
        ("省带宽 16:10", 1280, 800, 30, 3_000_000),
        ("镜像 16:10", 1280, 800, 60, 5_500_000),
        ("流畅 16:9", 1280, 720, 60, 5_500_000),
        (ReceiverApp.trimTitle, 1920, 1080, 60, 7_500_000),
        (ReceiverApp.softTitle, 1920, 1080, 60, 7_500_000),
        ("超清 16:9", 2560, 1440, 60, 16_000_000),
        ("4K 16:9", 3840, 2160, 60, 20_000_000)
    ]
    private var receivedSize = ""
    private var decoder = ""
    private var audioMoving = false
    private var decodedAudio = ""
    private var selectedAudio: Bool?
    private var lastView = ""
    private var audioBytes = 0.0
    private var audioSeconds = 0.0
    private var playerPaused = false
    private var audioState = "识别音轨中"
    private var audioPeak: Double?
    private var audioClock = false
    private var lastStats = Date.distantPast
    private var drops = 0
    private var queueMs: Int?
    private var interactive: Bool?
    private var nextLatencySample = 0.0
    private var maxQueueMs = 0
    private var maxPipeMs = 0
    private var maxVideoGapMs = 0
    private var maxAudioGapMs = 0
    private var minCacheMs: Int?
    private var peakDrift: Double?
    private var clockDifference: Double?
    private var skippedVideo = 0
    private var skippedAudio = 0
    private var resyncs = 0
    private var idleRebases = 0
    private var slowWrites = 0
    private var audioFailed = false
    private var busy = false
    private var lastFailure = ""
    private var lastEvent = ""
    private let logQueue = DispatchQueue(label: "CastPlus.log", qos: .utility)
    private var generation = 0
    private let logFile = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Logs/MatePadCast/receiver.log")

    func applicationDidFinishLaunching(_ notification: Notification) {
        signal(SIGPIPE, SIG_IGN)
        let appMenu = NSMenu()
        let root = NSMenu()
        let first = NSMenuItem()
        root.addItem(first)
        first.submenu = appMenu
        appMenu.addItem(withTitle: "退出 \(name)", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        let edit = NSMenu(title: "编辑")
        let item = NSMenuItem(title: "编辑", action: nil, keyEquivalent: "")
        root.addItem(item)
        item.submenu = edit
        edit.addItem(withTitle: "剪切", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        edit.addItem(withTitle: "拷贝", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        edit.addItem(withTitle: "粘贴", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        edit.addItem(withTitle: "全选", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        NSApp.mainMenu = root
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 484, height: 372),
                          styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
        window.title = name
        window.delegate = self
        window.isReleasedWhenClosed = false
        window.center()
        let content = window.contentView!
        func place(_ v: NSView, _ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat) {
            v.frame = NSRect(x: x, y: y, width: w, height: h)
            content.addSubview(v)
        }
        let icon = NSImageView()
        icon.image = NSImage(systemSymbolName: "airplayvideo", accessibilityDescription: "投屏")
        icon.symbolConfiguration = .init(pointSize: 30, weight: .medium)
        icon.contentTintColor = .controlAccentColor
        place(icon, 26, 295, 44, 48)
        let title = NSTextField(labelWithString: name)
        title.font = .systemFont(ofSize: 22, weight: .semibold)
        place(title, 83, 316, 180, 29)
        engine.addItem(withTitle: "原生 · 低延迟")
        if #available(macOS 15, *) {
            engine.addItem(withTitle: "兼容 · mpv")
        } else {
            engine.addItem(withTitle: "兼容 · ffplay")
        }
        engine.selectItem(at: UserDefaults.standard.bool(forKey: "compatibilityPlayer") ? 1 : 0)
        engine.target = self
        engine.action = #selector(changeMode)
        engine.toolTip = "原生播放器操作时优先显示最新画面，无操作 5 秒后恢复音画同步。遇到兼容问题时可切换播放器。"
        place(engine, 268, 313, 192, 31)
        profile.addItems(withTitles: modes.map { "\($0.0) · \($0.3) fps" })
        let saved = UserDefaults.standard.integer(forKey: "profile")
        profile.selectItem(at: modes.indices.contains(saved) ? saved : 0)
        profile.toolTip = "超清请求 2560 × 1440、60 fps、16 Mbps，4K 请求 3840 × 2160、60 fps、20 Mbps。实际画质取决于发送设备。只去侧边会保留画面完整高度，柔化侧边适合 16:9 全屏。"
        profile.target = self
        profile.action = #selector(changeMode)
        place(profile, 268, 279, 192, 31)
        address.textColor = .secondaryLabelColor
        address.font = .systemFont(ofSize: 12)
        place(address, 27, 257, 430, 19)
        status.font = .systemFont(ofSize: 17, weight: .semibold)
        place(status, 27, 230, 430, 25)
        detail.font = .systemFont(ofSize: 14)
        detail.maximumNumberOfLines = 4
        detail.lineBreakMode = .byWordWrapping
        detail.textColor = .secondaryLabelColor
        place(detail, 27, 147, 430, 77)
        pin.font = .monospacedDigitSystemFont(ofSize: 35, weight: .semibold)
        pin.textColor = .controlAccentColor
        pin.alignment = .center
        place(pin, 24, 110, 436, 48)
        visibility.bezelStyle = .rounded
        visibility.target = self
        visibility.action = #selector(togglePlayer)
        visibility.toolTip = "收起后，设备仍在投屏。如需保留播放进度，请先在手机或平板上暂停。"
        visibility.isHidden = true
        place(visibility, 63, 110, 222, 34)
        restoreAudio.bezelStyle = .rounded
        restoreAudio.target = self
        restoreAudio.action = #selector(recoverAudio)
        restoreAudio.title = "恢复声音"
        restoreAudio.toolTip = "原生播放时只重建声音输出。兼容播放时在下一个视频关键帧重开播放器。"
        restoreAudio.isHidden = true
        place(restoreAudio, 290, 110, 132, 34)
        let separator = NSBox()
        separator.boxType = .separator
        place(separator, 28, 99, 428, 1)
        let wifi = NSImageView()
        wifi.image = NSImage(systemSymbolName: "wifi", accessibilityDescription: "无线投屏")
        wifi.contentTintColor = .controlAccentColor
        place(wifi, 27, 58, 20, 21)
        source.font = .monospacedDigitSystemFont(ofSize: 13, weight: .medium)
        source.toolTip = "首次配对的设备将记入本机钥匙串。请只在自己的设备上输入配对码。"
        place(source, 54, 58, 184, 21)
        UserDefaults.standard.removeObject(forKey: "tabletAddress")
        for b in [action, end] {
            b.bezelStyle = .rounded
            b.target = self
        }
        action.action = #selector(restart)
        action.title = "重新监听"
        place(action, 241, 52, 110, 32)
        end.title = "停止接收"
        end.action = #selector(stop)
        place(end, 351, 52, 113, 32)
        help.stringValue = "最小化后仍可接收投屏。关闭此窗口会退出接收端。"
        help.font = .systemFont(ofSize: 12)
        help.textColor = .secondaryLabelColor
        place(help, 27, 20, 432, 20)
        window.makeFirstResponder(nil)
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        try? FileManager.default.createDirectory(at: logFile.deletingLastPathComponent(), withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        restart()
        Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in
            guard let self, self.listeningRequested, !self.busy,
                  self.network != localNetwork() else { return }
            self.restart()
        }
    }

    private func show(_ headline: String, _ explanation: String, _ color: NSColor = .labelColor) {
        status.stringValue = headline
        status.textColor = color
        detail.stringValue = explanation
        pin.stringValue = ""
    }

    private func log(_ event: String) {
        guard lastEvent != event || event.hasPrefix("uibc_") else { return }
        lastEvent = event
        let date = Date()
        logQueue.async { [logFile] in
            var lines = (try? String(contentsOf: logFile, encoding: .utf8))?.split(separator: "\n").suffix(359).map(String.init) ?? []
            lines.append("\(ISO8601DateFormatter().string(from: date)) \(event)")
            try? (lines.joined(separator: "\n") + "\n").write(to: logFile, atomically: true, encoding: .utf8)
        }
    }

    @objc private func stop() {
        listeningRequested = false
        source.stringValue = "已停止自动发现"
        generation += 1
        visibility.isHidden = true
        restoreAudio.isHidden = true
        hiddenPlayer = false
        let old = process
        process = nil
        native?.stop()
        native = nil
        try? input?.close()
        input = nil
        if let old = old, old.isRunning {
            old.terminate()
            old.waitUntilExit()
        }
        busy = false
        end.isEnabled = false
        action.title = "开始接收"
        show("接收已停止", "点「开始接收」后，即可在手机或平板上搜索这台 Mac。")
        log("stopped")
    }

    private func setPlayerHidden(_ hidden: Bool) {
        hiddenPlayer = hidden
        waitingForVideo = false
        recoveryPending = false
        restoreAudio.isHidden = hidden
        restoreAudio.isEnabled = !hidden
        visibility.title = hidden ? "恢复画面和声音" : "暂时收起，保持连接"
        visibility.frame.origin.x = hidden ? 131 : 63
        visibility.isHidden = false
        visibility.isEnabled = true
    }

    private func resetBufferStats() {
        audioBytes = 0
        audioSeconds = 0
        maxQueueMs = 0
        maxPipeMs = 0
        maxVideoGapMs = 0
        maxAudioGapMs = 0
        minCacheMs = nil
        peakDrift = nil
        clockDifference = nil
    }

    private func resetPlaybackStats() {
        inputHint = nil
        interactive = nil
        nextLatencySample = 0
        receivedSize = ""
        decoder = ""
        decodedAudio = ""
        selectedAudio = nil
        lastView = ""
        audioMoving = false
        playerPaused = false
        drops = 0
        queueMs = nil
        resetBufferStats()
        skippedVideo = 0
        skippedAudio = 0
        resyncs = 0
        idleRebases = 0
        slowWrites = 0
        syncSettlingUntil = 0
        lastStats = .distantPast
        audioClock = false
        audioPeak = nil
        audioFailed = false
        audioState = "识别音轨中"
        monitor = AudioMonitor()
    }

    @objc private func recoverAudio() {
        requestRecovery()
    }

    private func requestRecovery(automaticReason: String? = nil) {
        guard let input, process?.isRunning == true, busy, !hiddenPlayer, !waitingForVideo,
              !recoveryPending, visibility.isEnabled, !visibility.isHidden else { return }
        if let canvas = native?.canvas {
            canvas.media.requestAudioReset()
            monitor.armed = false
            nextAutomaticRecovery = ProcessInfo.processInfo.systemUptime + 8
            log("native_audio_reset reason=\(automaticReason ?? "manual")")
            show("正在恢复声音", "画面保持播放，收到下一帧音频时将重新打开声音输出。", .controlAccentColor)
            return
        }
        do {
            try input.write(contentsOf: Data("recover-audio\n".utf8))
            recoveryPending = true
            restoreAudio.isEnabled = false
            monitor.armed = false
            nextAutomaticRecovery = ProcessInfo.processInfo.systemUptime + 8
            log(automaticReason.map { "audio_recovery_auto reason=\($0) drops=\(drops)" } ?? "audio_recovery_manual")
            show("正在恢复声音", "已保留投屏连接，等待视频关键帧。若已暂停，请在设备上继续播放。", .controlAccentColor)
        } catch {
            show("恢复声音失败", "请检查无线投屏连接。", .systemOrange)
        }
    }

    @objc private func togglePlayer() {
        guard let input, process?.isRunning == true else { return }
        visibility.isEnabled = false
        do {
            try input.write(contentsOf: Data((hiddenPlayer ? "resume\n" : "hide\n").utf8))
        } catch {
            visibility.isEnabled = true
            show("无法切换播放状态", "请检查无线投屏连接。", .systemOrange)
        }
    }

    @objc private func changeMode() {
        if busy {
            action.title = "应用并断开"
        } else if process != nil {
            restart()
        }
    }

    @objc private func restart() {
        if process != nil { stop() }
        listeningRequested = true
        network = localNetwork()
        guard let network else {
            address.stringValue = "\(name)  等待局域网"
            source.stringValue = "等待网络连接"
            show("等待网络连接", "让投屏设备和 Mac 接入同一局域网。网络恢复后会自动开始监听。", .systemOrange)
            end.isEnabled = true
            action.title = "重新监听"
            return
        }
        let host = network.host
        source.stringValue = "同网段自动发现"
        generation += 1
        let token = generation
        lastFailure = ""
        let (title, width, height, fps, bitrate) = modes[profile.indexOfSelectedItem]
        let scaler: String
        switch height {
        case 1440: scaler = "lanczos2"
        case 2160: scaler = "lanczos"
        default: scaler = "bilinear"
        }
        let videoView: String
        if height >= 1440 {
            videoView = "auto"
            help.stringValue = "目标 \(bitrate / 1_000_000) Mbps，窗口自动跟随画面比例。按 W 显示完整原画。"
        } else if width == 1920 && height == 1080 {
            switch title {
            case Self.trimTitle:
                videoView = "trim-sides"
                help.stringValue = "按 W 看原画，再按 W 柔化两侧，适合按 F 全屏观看。"
            case Self.softTitle:
                videoView = "soft-sides"
                help.stringValue = "按 W 看原画，再按 W 只去侧边。按 F 切换全屏。"
            default:
                videoView = "auto"
                help.stringValue = "窗口自动跟随画面比例。按 W 显示完整原画，按 F 切换全屏。"
            }
        } else {
            videoView = "compact"
            help.stringValue = "按 W 切换自动比例和完整原画，按 F 切换全屏。"
        }
        UserDefaults.standard.set(profile.indexOfSelectedItem, forKey: "profile")
        let useCompatibility = engine.indexOfSelectedItem == 1
        UserDefaults.standard.set(useCompatibility, forKey: "compatibilityPlayer")
        address.stringValue = "\(host)  ·  \(width) × \(height)  ·  \(fps) fps"
        show("正在启动…", "若系统请求访问本地网络，请选择「允许」。")
        let child = Process()
        let helper = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers")
        child.executableURL = helper.appendingPathComponent("castplus-discovery")
        child.arguments = [host, "auto/\(network.prefix)", name, "--ffplay", helper.appendingPathComponent("ffplay").path,
                           "--fps", "\(fps)", "--width", "\(width)", "--height", "\(height)",
                           "--bitrate", "\(bitrate)"]
        var environment = ProcessInfo.processInfo.environment
        environment["CASTPLUS_APP_EVENTS"] = "1"
        environment["CASTPLUS_TRUST"] = "1"
        log("binding_policy storage=keychain reconnect=hichain fallback=pin diagnostics=stages oh_ack=peer_shape oh_trusted=single_confirmed")
        environment["CASTPLUS_DEVICE_ID"] = receiverDeviceID()
        environment["CASTPLUS_VIDEO_VIEW"] = videoView
        environment["CASTPLUS_SCALER"] = scaler
        environment["CASTPLUS_AAC_320"] = "1"
        log("audio_preference codec=aac target_bps=320000 sample_rate=48000 channels=2 proactive=true")
        log("video_request \(width)x\(height) fps=\(fps) bitrate=\(bitrate)")
        let resources = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources")
        let channel = useCompatibility ? nil : NativeChannel(viewMode: videoView) { [weak self] in self?.log($0) }
        environment["CASTPLUS_NATIVE"] = channel == nil ? nil : "1"
        environment["CASTPLUS_MIRROR_TAP"] = nil
        environment["CASTPLUS_MPV"] = nil
        if channel != nil {
            environment["CASTPLUS_MIRROR_TAP"] = "1"
            log("player_preference native hwdec=videotoolbox renderer=metal view=\(videoView)")
        } else if !useCompatibility {
            log("native_failure reason=socketpair")
        }
        if #available(macOS 15.0, *) {
            environment["CASTPLUS_MIRROR_TAP"] = "1"
            environment["CASTPLUS_MPV"] = helper.appendingPathComponent("mpv.app/Contents/MacOS/mpv").path
            environment["CASTPLUS_MPV_SCRIPT"] = resources.appendingPathComponent("castplus.lua").path
            environment["CASTPLUS_AUDIO_PROBE"] = Bundle.main.executableURL?.path
            environment["CASTPLUS_SIDES_SHADER"] = resources.appendingPathComponent("castplus-sides.glsl").path
            if channel == nil {
                log("player_preference mpv hwdec=videotoolbox scaler_preset=\(scaler)")
                log("playback_policy view=\(videoView) audio=follow_source")
                log("latency_auto idle_ms=5000 interactive_ms=100 viewing_ms=900 catch_up=adaptive cache=gradual crop=absolute idle_gap_ms=500")
                log("stereo_recovery enabled=\(environment["CASTPLUS_AUDIO_PROBE"] != nil) mode=ao_reload")
            }
        }
        if environment["CASTPLUS_MIRROR_TAP"] == "1" {
            log("uibc_policy scope=mirror input=left,drag,wheel_xy,arrows,right,esc default=on toggle=C transport=castplus unknown=block")
        }
        let sampleRate = defaultOutputDevice().flatMap(nominalRate) == 44100 ? 44100 : 48000
        environment["CASTPLUS_AUDIO_RATE"] = String(sampleRate)
        log("output_rate \(sampleRate)")
        child.environment = environment
        let out = Pipe()
        if let channel {
            child.standardInput = channel.receiver
            input = channel.commands
            log("native_policy interactive_frames=1 viewing_frames=\(NativeMedia.viewingFrames)"
                + " audio_lead_ms=\(NativeMedia.playoutDelay.value) idle_ms=5000")
        } else {
            let commands = Pipe()
            child.standardInput = commands
            input = commands.fileHandleForWriting
        }
        child.standardOutput = out
        let errors = Pipe()
        child.standardError = errors
        process = child
        do {
            try child.run()
            native = channel
            channel?.start()
        } catch {
            process = nil
            input = nil
            end.isEnabled = false
            action.title = "开始接收"
            show("启动失败", error.localizedDescription, .systemRed)
            return
        }
        action.title = "重新监听"
        end.isEnabled = true
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let handle = errors.fileHandleForReading
            var buffer = Data()
            while true {
                let block = handle.availableData
                if block.isEmpty { break }
                buffer.append(block)
                while let next = buffer.firstIndex(where: { $0 == 10 || $0 == 13 }) {
                    let text = String(decoding: buffer[..<next], as: UTF8.self)
                    buffer.removeSubrange(...next)
                    if text.isEmpty || (text.contains("ametadata") && !text.contains("Peak_level=")) { continue }
                    DispatchQueue.main.async { [weak self] in
                        guard let self = self, self.generation == token else { return }
                        self.playerStatus(text)
                    }
                }
                if buffer.count > 8192 { buffer.removeAll() }
            }
        }
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            var pending = Data()
            let stream = out.fileHandleForReading
            while true {
                let block = stream.availableData
                if block.isEmpty { break }
                pending.append(block)
                while let pos = pending.firstIndex(of: 10) {
                    let line = Data(pending[..<pos])
                    pending.removeSubrange(...pos)
                    DispatchQueue.main.async { [weak self] in
                        guard let self = self, self.generation == token else { return }
                        self.consume(line)
                    }
                }
            }
            DispatchQueue.main.async { [weak self] in
                guard let self = self, self.generation == token else { return }
                self.process = nil
                self.native?.stop()
                self.native = nil
                self.input = nil
                self.busy = false
                self.visibility.isHidden = true
                self.restoreAudio.isHidden = true
                self.end.isEnabled = false
                self.action.title = "开始接收"
                self.log("exited")
                self.show("接收端已退出", self.lastFailure.isEmpty ? "请检查网络或端口占用后重试。" : self.lastFailure, .systemRed)
            }
        }
    }

    private func playerStatus(_ line: String) {
        if hiddenPlayer { return }
        if let key = line.range(of: "lavfi.astats.Overall.Peak_level="),
           let field = line[key.upperBound...].split(whereSeparator: { $0.isWhitespace }).first,
           let peak = Double(field), !peak.isNaN {
            audioPeak = max(audioPeak ?? -.infinity, peak)
            return
        }
        let s = line.lowercased()
        if s.contains("video: h264"),
           let size = s.range(of: #"\b[1-9]\d{2,3}x[1-9]\d{2,3}\b"#, options: .regularExpression) {
            decoder = "ffplay 软解"
            receivedSize = String(s[size])
            log("video_size \(receivedSize)")
        }
        if let range = s.range(of: "fd="),
           let n = Int(s[range.upperBound...].drop(while: { $0 == " " }).prefix(while: { $0.isNumber })) {
            drops = n
        }
        if s.contains("sdl_openaudio") || s.contains("no more combinations to try") || s.contains("audio open failed") {
            audioState = "音频输出失败"
            audioFailed = true
            log("audio_device_error")
        } else if s.contains("could not find codec parameters") && s.contains("audio") {
            audioState = "未识别音频参数"
            audioFailed = true
            log("audio_probe_error")
        } else if s.contains("[aac") && (s.contains("invalid") || s.contains("error")) {
            log("aac_decode_warning")
        } else if s.contains("audio: aac") && s.contains("hz") && !audioFailed {
            audioState = "已识别 AAC"
            log("aac_detected")
        } else if let range = s.range(of: "a-v:") {
            if let time = s[..<range.lowerBound].split(separator: " ").last,
               let value = Double(time), value.isFinite {
                monitor.playbackTime = value
            }
            if let first = s[range.upperBound...].split(separator: " ").first,
               let difference = Double(first), difference.isFinite {
                monitor.drift = difference
                if !audioClock {
                    audioClock = true
                    audioState = "已建立音频时钟"
                    audioFailed = false
                    log("av_clock")
                }
            }
        }
    }

    private func recordLatency(_ data: [String: Any]) {
        guard let active = data["interactive"] as? Bool else { return }
        let now = ProcessInfo.processInfo.systemUptime
        if data["latencySettling"] as? Bool == true {
            syncSettlingUntil = max(syncSettlingUntil, now + 0.5)
        }
        let changed = interactive != active
        guard changed || (active && now >= nextLatencySample) else { return }
        interactive = active
        nextLatencySample = now + 1
        let mode = active ? "interactive" : "viewing"
        let target = (data["cacheTarget"] as? Double).map { Int(($0 * 1000).rounded()) } ?? -1
        let read = (data["readTarget"] as? Double).map { Int(($0 * 1000).rounded()) } ?? -1
        let speed = String(format: "%.2f", data["playbackSpeed"] as? Double ?? 1)
        let cache = data["cacheMs"] as? Int ?? -1
        let queue = data["queueMs"] as? Int ?? -1
        let videoQueue = data["videoQueueMs"] as? Int ?? -1
        let videoCache = data["videoCacheMs"] as? Int ?? -1
        let videoLag = data["videoLagMs"] as? Int ?? -1
        let reason = data["catchReason"] as? String ?? "unknown"
        let drift = (data["drift"] as? Double).map { String(format: "%.0f", $0 * 1000) } ?? "unknown"
        log("latency mode=\(mode) target_ms=\(target) read_ms=\(read) cache_ms=\(cache) queue_ms=\(queue)"
            + " video_queue_ms=\(videoQueue) video_cache_ms=\(videoCache) video_lag_ms=\(videoLag)"
            + " speed=\(speed) reason=\(reason) av_ms=\(drift)")
    }

    private func mpvStatus(_ data: [String: Any]) {
        guard busy, !hiddenPlayer, !waitingForVideo, !recoveryPending else { return }
        recordLatency(data)
        if let mode = data["viewMode"] as? String, let crop = data["crop"] as? String {
            let view = "display mode=\(mode) crop=\(crop.isEmpty ? "full" : crop)"
            if view != lastView {
                lastView = view
                log(view)
            }
        }
        if let action = data["audioSwitch"] as? String {
            log("audio_track request=\(action)")
        }
        if data["audioTrack"] != nil, let selected = data["audioSelected"] as? Bool,
           selected != selectedAudio {
            let present = data["sourceAudio"] as? Bool == true
            log("audio_track selected=\(selected) source_active=\(present)")
            if selectedAudio != nil {
                syncSettlingUntil = max(syncSettlingUntil, ProcessInfo.processInfo.systemUptime + 3)
                decodedAudio = ""
            }
            selectedAudio = selected
        }
        if let rate = data["audioRate"] as? Int, let channels = data["audioChannels"] as? Int {
            let outRate = (data["outputRate"] as? Int).map(String.init) ?? "unknown"
            let outChannels = (data["outputChannels"] as? Int).map(String.init) ?? "unknown"
            let format = "audio_decoded rate=\(rate) channels=\(channels) output_rate=\(outRate) output_channels=\(outChannels)"
            if decodedAudio != format {
                decodedAudio = format
                log(format)
            }
        }
        let active = data["decoder"] as? String ?? ""
        let label: String
        switch active {
        case "videotoolbox": label = "VideoToolbox 硬解"
        case "videotoolbox-copy": label = "VideoToolbox 硬解（回读）"
        case "no": label = "mpv 软解"
        default: label = ""
        }
        if !label.isEmpty && decoder != label {
            decoder = label
            log("player=mpv hwdec-current=\(active)")
        }
        if let w = data["width"] as? Int, let h = data["height"] as? Int, w > 0, h > 0 {
            let size = "\(w)x\(h)"
            if size != receivedSize {
                receivedSize = size
                log("video_size \(size)")
            }
        }
        playerPaused = data["paused"] as? Bool ?? false
        drops = data["drops"] as? Int ?? drops
        queueMs = data["queueMs"] as? Int
        maxQueueMs = max(maxQueueMs, data["maxQueueMs"] as? Int ?? 0)
        maxPipeMs = max(maxPipeMs, data["pipeMs"] as? Int ?? 0)
        maxVideoGapMs = max(maxVideoGapMs, data["videoGapMs"] as? Int ?? 0)
        maxAudioGapMs = max(maxAudioGapMs, data["audioGapMs"] as? Int ?? 0)
        if let buffered = data["cacheMs"] as? Int, buffered >= 0 {
            minCacheMs = min(minCacheMs ?? buffered, buffered)
        }
        skippedVideo = data["skippedVideo"] as? Int ?? skippedVideo
        skippedAudio = data["skippedAudio"] as? Int ?? skippedAudio
        resyncs = data["resyncs"] as? Int ?? resyncs
        idleRebases = data["idleRebases"] as? Int ?? idleRebases
        slowWrites = data["slowWrites"] as? Int ?? slowWrites
        monitor.playbackTime = data["time"] as? Double
        monitor.drift = data["drift"] as? Double
        if let drift = monitor.drift, abs(drift) > abs(peakDrift ?? 0) || peakDrift == nil {
            peakDrift = drift
        }
        clockDifference = data["clockDiff"] as? Double
        if let action = data["stereoAction"] as? String {
            switch action {
            case "ao_reload", "ao_reload_failed":
                syncSettlingUntil = ProcessInfo.processInfo.systemUptime + 3
                log("stereo_\(action)")
            case "waiting", "restored", "unresolved", "probe_failed":
                log("stereo_\(action)")
            default: break
            }
        }
        if let action = data["syncAction"] as? String, let drift = monitor.drift {
            let now = ProcessInfo.processInfo.systemUptime
            let offset = String(format: "%.0f", drift * 1000)
            let clock = clockDifference.map { String(format: "%.0f", $0 * 1000) } ?? "unknown"
            switch action {
            case "ao_reload", "ao_reload_failed":
                log("sync_\(action) av_ms=\(offset) clock_diff_ms=\(clock)")
                syncSettlingUntil = now + 2
            case "persistent":
                log("sync_persistent av_ms=\(offset) clock_diff_ms=\(clock)")
                if now >= nextAutomaticRecovery && now >= nextSyncReopen {
                    requestRecovery(automaticReason: "persistent_av_drift")
                    if recoveryPending {
                        nextSyncReopen = now + 60
                        return
                    }
                }
            default: break
            }
        }
        if data["audioMoving"] as? Bool == true {
            audioMoving = true
            if !audioClock {
                audioClock = true
                audioState = "音频播放中"
                log("av_clock")
            }
        }
        if let field = data["peak"] as? String, let peak = Double(field), !peak.isNaN {
            audioPeak = max(audioPeak ?? -.infinity, peak)
        }
    }

    private func consume(_ line: Data) {
        guard let data = try? JSONSerialization.jsonObject(with: line) as? [String: Any],
              let event = data["event"] as? String else { return }
        if event == "binding_trace" {
            if let attempt = data["attempt"] as? Int, let stage = data["stage"] as? String,
               let result = data["result"] as? String, let elapsed = data["elapsedMs"] as? Int,
               let total = data["totalMs"] as? Int {
                log("binding_trace attempt=\(attempt) stage=\(stage) result=\(result) elapsed_ms=\(elapsed) total_ms=\(total)")
            }
            return
        }
        if event == "binding", let state = data["status"] as? String {
            bindingState = state
            log("binding state=\(state)")
            switch state {
            case "checking":
                busy = true
                mirrorControlEnabled = true
                nextAutomaticRecovery = 0
                nextSyncReopen = 0
                resetPlaybackStats()
                show("正在验证已绑定设备", "认证成功后将直接投屏。", .controlAccentColor)
            case "verified":
                show("设备验证成功", "正在连接视频和音频…", .systemGreen)
            case "fallback_pin", "retry_pin":
                show("切换到验证码配对", "若手机或平板已经断开，请重新选择 CastPlus。", .systemOrange)
            default: break
            }
            return
        }
        if event == "uibc", let summary = data["summary"] as? String {
            log(summary)
            if summary.hasPrefix("uibc_control ") {
                mirrorControlEnabled = summary.contains("enabled=true")
                inputHint = nil
            } else if summary.hasPrefix("uibc_result ") {
                guard mirrorControlEnabled, !summary.contains("result=cancelled") else { return }
                let hint: String
                if summary.contains("result=pair_written") {
                    hint = "已发送无线点击。"
                } else if summary.contains("result=hold_written") {
                    hint = "已发送无线长按。"
                } else if summary.contains("result=swipe_written") {
                    hint = "已发送无线滑动。"
                } else if summary.contains("result=back_written") {
                    hint = "已发送返回键。"
                } else if summary.contains("result=back_declined") {
                    hint = "设备未接受返回键，本次未发送。"
                } else if summary.contains("result=move_declined") {
                    hint = "设备未接受触点移动，本次未发送。"
                } else if summary.contains("result=non_mirror") {
                    hint = "检测到非镜像投屏，已拦截操作。"
                } else if summary.contains("result=mode_unknown") {
                    hint = "尚未确认镜像模式，已拦截操作。"
                } else if summary.contains("result=geometry") || summary.contains("result=stale") {
                    hint = "画面比例已变化或操作已过期，未发送。"
                } else {
                    hint = "本次无线操作未完成，投屏可继续。"
                }
                inputHint = (hint, ProcessInfo.processInfo.systemUptime + 5)
            } else if summary.hasPrefix("uibc_block ") {
                let hint: String
                if summary.contains("reason=outside_video") || summary.contains("reason=side_margin") {
                    hint = "指针位于画面边缘或黑边，未发送。"
                } else if summary.contains("reason=long_press") || summary.contains("reason=gesture_timeout") {
                    hint = "按住时间过长，未发送。请在 4 秒内完成拖动。"
                } else {
                    hint = "未发送操作，请等画面稳定后再试。"
                }
                inputHint = (hint, ProcessInfo.processInfo.systemUptime + 4)
            }
            return
        }
        if event == "audio_negotiation" {
            if let summary = data["summary"] as? String { log(summary) }
            return
        }
        if event == "mpv_status" {
            mpvStatus(data)
            return
        }
        if busy && ["discovery", "ack", "unreachable", "unsupported"].contains(event) { return }
        if event != "stats" && !(event == "ack" && lastEvent == "discovery") { log(event) }
        switch event {
        case "ready", "ended":
            bindingState = ""
            busy = false
            source.stringValue = "同网段自动发现"
            visibility.isHidden = true
            restoreAudio.isHidden = true
            hiddenPlayer = false
            show("等待无线投屏", "在手机或平板上选择「\(name)」。\n首次输入配对码后，重连时将尝试自动认证。", .systemGreen)
        case "discovery", "ack":
            show("已响应局域网搜索", "在「无线投屏」列表中选择「\(name)」。", .controlAccentColor)
        case "unreachable":
            show("等待设备重新搜索", "请确认两端在同一局域网，且 Mac 已允许本地网络访问。", .systemOrange)
        case "unsupported":
            show("等待兼容的连接请求", "收到暂未支持的 service_msg 请求。请从手机或平板的控制中心使用无线镜像投屏。", .systemOrange)
        case "pin":
            busy = true
            mirrorControlEnabled = true
            if let ip = data["ip"] as? String { source.stringValue = "来自 \(ip)" }
            visibility.isHidden = true
            restoreAudio.isHidden = true
            hiddenPlayer = false
            nextAutomaticRecovery = 0
            nextSyncReopen = 0
            resetPlaybackStats()
            let retry = ["retry_pin", "fallback_pin"].contains(bindingState)
            let instructions = bindingState == "read_unavailable"
                ? "本次无法读取钥匙串。可使用下方六位数字进行临时配对。"
                : "投屏成功后会记住此设备。请只在自己的手机或平板上输入下方六位数字。"
            show(retry ? "请重新配对" : "投屏配对码",
                 instructions)
            let code = data["pin"] as? String ?? ""
            pin.stringValue = code.count == 6 ? "\(code.prefix(3))  \(code.suffix(3))" : code
            window.deminiaturize(nil)
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
        case "paired", "transport":
            busy = true
            show("配对成功", "正在连接视频和音频…", .systemGreen)
        case "playing":
            setPlayerHidden(false)
            if bindingState == "saved" {
                inputHint = ("已保存设备绑定，下次连接时将尝试自动认证。", ProcessInfo.processInfo.systemUptime + 6)
            } else if bindingState == "verified" {
                inputHint = ("已通过设备自动认证。", ProcessInfo.processInfo.systemUptime + 6)
            } else if ["read_unavailable", "write_unavailable"].contains(bindingState) {
                inputHint = ("钥匙串不可用，本次未保存设备绑定。", ProcessInfo.processInfo.systemUptime + 8)
            }
            show("正在投屏", "按播放器中的 F 键切换全屏，在投屏设备上停止投屏即可断开。", .systemGreen)
        case "native_start_failed":
            show("正在切换到兼容播放器", "无法打开原生播放通道。", .systemOrange)
        case "native_failed", "mpv_failed", "mpv_timeout":
            resetPlaybackStats()
            setPlayerHidden(false)
            waitingForVideo = true
            restoreAudio.isEnabled = false
            show("正在切换到备用播放器", "播放未能继续，正在等待下一个视频关键帧。", .systemOrange)
        case "hidden", "resume_failed":
            setPlayerHidden(true)
            resetPlaybackStats()
            let failed = event == "resume_failed"
            show(failed ? "播放器启动失败，可重试" : "已收起，仍在无线投屏",
                 "Mac 已停止播放，设备仍在投屏。保持本次连接即可恢复，无需再次输入配对码。",
                 failed ? .systemOrange : .systemGreen)
        case "awaiting_video":
            setPlayerHidden(false)
            waitingForVideo = true
            restoreAudio.isEnabled = false
            show("正在恢复播放", "正在等待视频关键帧。如果已暂停，请在投屏设备上继续播放。", .controlAccentColor)
        case "resumed":
            setPlayerHidden(false)
            show("正在投屏", "已恢复本次连接的播放器。", .systemGreen)
        case "reopened":
            resetPlaybackStats()
            monitor.armed = false
            setPlayerHidden(false)
            show("已重开播放器", "正在接收当前投屏的画面和声音。", .controlAccentColor)
        case "reopen_failed":
            setPlayerHidden(false)
            show("未能重开播放器", "原投屏连接仍在，可以再点「恢复声音」。", .systemOrange)
        case "stats":
            if hiddenPlayer || waitingForVideo || recoveryPending { return }
            if let canvas = native?.canvas, canvas.video.width > 0 {
                let logNative = monitor.afterGap >= 8 || Date().timeIntervalSince(lastStats) >= 5
                let snapshot = canvas.media.stats(resetGaps: logNative)
                if decoder != "原生 · VideoToolbox" {
                    decoder = "原生 · VideoToolbox"
                    log("player=native hwdec=videotoolbox renderer=metal")
                }
                if interactive != snapshot.interactive {
                    interactive = snapshot.interactive
                    log("native_mode \(snapshot.interactive ? "interactive" : "viewing")")
                }
                receivedSize = "\(Int(canvas.video.width))x\(Int(canvas.video.height))"
                let video = snapshot.video
                drops = video.drops
                audioMoving = snapshot.audio
                monitor.playbackTime = canvas.playbackTime
                if logNative {
                    let wait = snapshot.displayWait.map(String.init) ?? "unknown"
                    log("native_video size=\(receivedSize) inset=\(canvas.inset) queued_frames=\(snapshot.queued) resets=\(snapshot.resets)"
                        + " pending_video=\(snapshot.pendingVideo) pending_audio=\(snapshot.pendingAudio) skip_a=\(snapshot.skippedAudio) receive_to_draw_ms=\(wait)"
                        + " video_gap_ms=\(snapshot.videoGapMs) audio_gap_ms=\(snapshot.audioGapMs)"
                        + " selected_frames=\(video.selected) drop_backlog=\(video.backlog) drop_late=\(video.late)"
                        + " drop_interactive=\(video.interactive) drop_jump=\(video.discontinuity)")
                }
            }
            let fps = data["fps"] as? Double ?? 0
            let mbps = data["mbps"] as? Double ?? 0
            let audio = data["audio"] as? Double ?? 0
            audioBytes += data["audioBytes"] as? Double ?? 0
            audioSeconds += data["audioSeconds"] as? Double ?? 0
            let audioKbps = audioSeconds > 0 ? audioBytes * 0.008 / audioSeconds : 0
            let wait = data["maxWrite"] as? Int ?? 0
            let peak = audioPeak
            audioPeak = nil
            let moving = audioMoving
            audioMoving = false
            let gap = monitor.gapSamples
            let drift = monitor.drift
            let wasArmed = monitor.armed
            let settling = ProcessInfo.processInfo.systemUptime < syncSettlingUntil
            let reason = monitor.recoveryReason(audio: audio, video: playerPaused || settling ? 0 : fps,
                                                peak: peak, drops: drops, audioMoving: moving)
            if monitor.gapSamples == 2 {
                log("audio_frames_stopped")
            } else if audio > 0 && gap >= 2 {
                log("audio_frames_resumed gap_samples=\(gap) fps=\(Int(audio.rounded())) rearmed=\(!wasArmed)")
            }
            let level = peak.map { $0.isFinite ? String(format: "%.1f", $0) : "-inf" }
            if monitor.afterGap >= 8 || reason != nil || Date().timeIntervalSince(lastStats) >= 5 {
                lastStats = Date()
                let av = drift.map { String(format: "%.0f", $0 * 1000) } ?? "unknown"
                let avPeak = peakDrift.map { String(format: "%.0f", $0 * 1000) } ?? "unknown"
                let clock = clockDifference.map { String(format: "%.0f", $0 * 1000) } ?? "unknown"
                let write = queueMs == nil ? wait : maxPipeMs
                let queue = queueMs.map {
                    " queue_ms=\($0) queue_max_ms=\(maxQueueMs) skip_v=\(skippedVideo) skip_a=\(skippedAudio) resyncs=\(resyncs)"
                        + " idle_rebases=\(idleRebases) slow_writes=\(slowWrites)"
                        + " video_gap_ms=\(maxVideoGapMs) audio_gap_ms=\(maxAudioGapMs) cache_min_ms=\(minCacheMs.map(String.init) ?? "unknown")"
                        + " av_peak_ms=\(avPeak) clock_diff_ms=\(clock)"
                } ?? ""
                let payload = String(format: " audio_kbps=%.1f audio_bytes=%.0f audio_seconds=%.3f", audioKbps, audioBytes, audioSeconds)
                log(String(format: "stats v=%.1f a=%.1f Mbps=%.2f drops=%d write_ms=%d", fps, audio, mbps, drops, write) + payload + queue + " peak_db=\(level ?? "unknown") av_ms=\(av) armed=\(monitor.armed)")
                resetBufferStats()
            }
            if let reason, ProcessInfo.processInfo.systemUptime >= nextAutomaticRecovery {
                requestRecovery(automaticReason: reason)
                if recoveryPending { return }
            }
            let sound: String
            if playerPaused {
                sound = "播放已暂停"
            } else if audioFailed {
                sound = audioState
            } else if audio == 0 {
                sound = "等待设备发送音频"
            } else if let peak, let level {
                sound = peak < -70 ? "解码后近乎静音" : "音频峰值 \(level) dBFS"
            } else if moving {
                sound = "音频播放中"
            } else {
                sound = "已收到音频，等待解码输出"
            }
            var quality = String(format: "接收 %.0f fps  ·  %.1f Mbps  ·  丢 %d 帧", fps, mbps, drops)
            if let queueMs {
                quality += "  ·  排队 \(queueMs) ms"
                if skippedVideo > 0 { quality += "  ·  跳过 \(skippedVideo) 帧" }
            }
            let playing = [interactive == true ? "低延迟" : "正在投屏", receivedSize, decoder]
                .filter { !$0.isEmpty }.joined(separator: "  ·  ")
            let rate = audio > 0 && audioKbps > 0 ? "AAC \(Int(audioKbps.rounded())) kbps" : "音频"
            var info = "\(quality)\n\(sound)  ·  \(rate)  ·  \(Int(audio.rounded())) 帧/秒"
            if let inputHint, inputHint.until > ProcessInfo.processInfo.systemUptime {
                info += "\n\(inputHint.text)"
            } else if !audioFailed && (monitor.silentSamples >= 4 || monitor.gapSamples >= 4) {
                info += "\n若平板在出声，点投屏胶囊，再点卡片空白处切换声音。"
            } else if !decoder.isEmpty && process?.environment?["CASTPLUS_MIRROR_TAP"] == "1" {
                info += mirrorControlEnabled
                    ? "\n反控已开启，方向键可滑动。切到单应用投屏前请按 C 关闭。"
                    : "\n反控已关闭。镜像主屏时，在播放器中按 C 开启。"
            }
            show(playing, info, audioFailed ? .systemOrange : .systemGreen)
        case "error", "fatal":
            busy = false
            source.stringValue = "同网段自动发现"
            visibility.isHidden = true
            restoreAudio.isHidden = true
            hiddenPlayer = false
            lastFailure = String((data["reason"] as? String ?? "请重新发起无线投屏。").prefix(160))
            show(event == "fatal" ? "启动失败" : "连接已断开，等待重新投屏", lastFailure, .systemOrange)
        default: break
        }
    }
    func windowWillClose(_ notification: Notification) {
        if native != nil { stop() }
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
    func applicationWillTerminate(_ notification: Notification) {
        stop()
        logQueue.sync {}
    }
}

if CommandLine.arguments.dropFirst().elementsEqual(["--wait-for-stereo"]) {
    exit(waitForStereoOutput() ? 0 : 1)
}

let app = NSApplication.shared
let delegate = ReceiverApp()
app.setActivationPolicy(.regular)
app.delegate = delegate
app.run()
