import Foundation
import Darwin

final class NativeChannel {
    let commands: FileHandle
    let receiver: FileHandle
    private let viewMode: String
    private let log: (String) -> Void
    private var current: UInt32?
    private var player: NativeWindow?
    private var closed: DispatchSemaphore?
    private var stopped = false
    var canvas: NativeCanvas? { player?.canvas }

    init?(viewMode: String, log: @escaping (String) -> Void) {
        var pair: [Int32] = [-1, -1]
        guard socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0 else { return nil }
        for fd in pair { _ = fcntl(fd, F_SETFD, FD_CLOEXEC) }
        commands = FileHandle(fileDescriptor: pair[0], closeOnDealloc: true)
        receiver = FileHandle(fileDescriptor: pair[1], closeOnDealloc: true)
        self.viewMode = viewMode
        self.log = log
    }

    func start() {
        try? receiver.close()
        let reader = dup(commands.fileDescriptor)
        guard reader >= 0 else {
            shutdown(commands.fileDescriptor, SHUT_RD)
            return
        }
        _ = fcntl(reader, F_SETFD, FD_CLOEXEC)
        DispatchQueue.global(qos: .userInteractive).async { [weak self] in
            defer { Darwin.close(reader) }
            NativeChannel.receive(reader) { event in
                DispatchQueue.main.async { [weak self] in self?.handle(event) }
            }
        }
    }

    func stop() {
        if let canvas, let closed {
            canvas.cancelDrag()
            if (try? commands.write(contentsOf: Data("stop\n".utf8))) != nil {
                _ = closed.wait(timeout: .now() + .milliseconds(500))
            }
        }
        stopped = true
        shutdown(commands.fileDescriptor, SHUT_RDWR)
        dismiss()
    }

    private func dismiss() {
        player?.dismiss()
        player = nil
        closed = nil
        current = nil
    }

    private func post(_ fields: [String: Any], id: UInt32) {
        guard current == id, !stopped else { return }
        var message = fields
        message["id"] = id
        guard let data = try? JSONSerialization.data(withJSONObject: message) else { return }
        var line = Data("native ".utf8)
        line.append(data)
        line.append(10)
        try? commands.write(contentsOf: line)
        if let reason = fields["reason"] as? String { log("native_failure reason=\(reason)") }
    }

    private enum Event {
        case open(UInt32, NativeMedia, Bool, DispatchSemaphore)
        case close(UInt32)
        case failed(UInt32, NativeFailure)
    }

    private func handle(_ event: Event) {
        guard !stopped else { return }
        switch event {
        case let .open(id, media, enabled, signal):
            dismiss()
            current = id
            closed = signal
            player = NativeWindow(media: media, viewMode: viewMode, enabled: enabled) { [weak self] fields in
                self?.post(fields, id: id)
            }
            if player == nil { post(["event": "failed", "reason": "metal"], id: id) }
        case let .close(id):
            if current == id { dismiss() }
        case let .failed(id, reason):
            if current == id { canvas?.cancelDrag() }
            post(["event": "failed", "reason": reason.rawValue], id: id)
            if current == id { dismiss() }
        }
    }

    private static func read(_ fd: Int32, _ count: Int) -> Data? {
        var data = Data(count: count)
        let ok = data.withUnsafeMutableBytes { raw -> Bool in
            var offset = 0
            while offset < count {
                let n = Darwin.read(fd, raw.baseAddress! + offset, count - offset)
                if n < 0 && errno == EINTR { continue }
                guard n > 0 else { return false }
                offset += n
            }
            return true
        }
        return ok ? data : nil
    }

    private static func receive(_ fd: Int32, emit: @escaping (Event) -> Void) {
        var current: UInt32?
        var media: NativeMedia?
        var closed: DispatchSemaphore?
        defer {
            media?.stop()
            closed?.signal()
            if let current { emit(.failed(current, .transport)) }
            shutdown(fd, SHUT_RD)
        }
        while let header = read(fd, 20) {
            let kind = header[0]
            let id = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 4, as: UInt32.self).bigEndian }
            let pts = header.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 8, as: Int64.self).bigEndian }
            let length = header.withUnsafeBytes { Int($0.loadUnaligned(fromByteOffset: 16, as: UInt32.self).bigEndian) }
            guard length <= 11 * 1024 * 1024, let payload = read(fd, length) else { return }
            switch kind {
            case 1:
                media?.stop()
                closed?.signal()
                let signal = DispatchSemaphore(value: 0)
                closed = signal
                let playback = NativeMedia { reason in emit(.failed(id, reason)) }
                media = playback
                current = id
                emit(.open(id, playback, header[1] != 0, signal))
            case 2, 3:
                guard id == current else { continue }
                media?.enqueue(payload, pts: pts, video: kind == 2, keyframe: header[1] != 0)
            case 4:
                if id == current {
                    media?.stop()
                    media = nil
                    current = nil
                    closed?.signal()
                    closed = nil
                    emit(.close(id))
                }
            default: return
            }
        }
    }
}
