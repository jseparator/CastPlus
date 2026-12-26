import AVFoundation
import VideoToolbox

enum NativeFailure: String, Error {
    case videoFormat, videoDecoder, videoDecode, audioFormat, audioRenderer, buffer, metal, transport
}

private func blockBuffer(_ data: Data) throws -> CMBlockBuffer {
    var block: CMBlockBuffer?
    guard !data.isEmpty,
          CMBlockBufferCreateWithMemoryBlock(allocator: nil, memoryBlock: nil, blockLength: data.count,
              blockAllocator: nil, customBlockSource: nil, offsetToData: 0, dataLength: data.count,
              flags: kCMBlockBufferAssureMemoryNowFlag, blockBufferOut: &block) == noErr,
          let block else { throw NativeFailure.buffer }
    let status = data.withUnsafeBytes { bytes in
        CMBlockBufferReplaceDataBytes(with: bytes.baseAddress!, blockBuffer: block,
                                      offsetIntoDestination: 0, dataLength: bytes.count)
    }
    guard status == noErr else { throw NativeFailure.buffer }
    return block
}

private final class H264Decoder {
    private var sps = Data()
    private var pps = Data()
    private var format: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    private var changed = true
    private var errors = 0

    deinit {
        if let session { VTDecompressionSessionInvalidate(session) }
    }

    private func configure() throws {
        var description: CMVideoFormatDescription?
        let status = sps.withUnsafeBytes { a in
            pps.withUnsafeBytes { b in
                let pointers = [a.bindMemory(to: UInt8.self).baseAddress!, b.bindMemory(to: UInt8.self).baseAddress!]
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(allocator: nil, parameterSetCount: 2,
                    parameterSetPointers: pointers, parameterSetSizes: [a.count, b.count],
                    nalUnitHeaderLength: 4, formatDescriptionOut: &description)
            }
        }
        guard status == noErr, let description else { throw NativeFailure.videoFormat }
        let size = CMVideoFormatDescriptionGetDimensions(description)
        guard size.width > 0, size.height > 0, size.width <= 4096, size.height <= 4096,
              size.width * size.height <= 4096 * 2304 else { throw NativeFailure.videoFormat }
        if let session { VTDecompressionSessionInvalidate(session) }
        session = nil
        let spec = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: true] as CFDictionary
        let attributes: [CFString: Any] = [
            kCVPixelBufferMetalCompatibilityKey: true,
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferIOSurfacePropertiesKey: [:] as NSDictionary
        ]
        guard VTDecompressionSessionCreate(allocator: nil, formatDescription: description,
            decoderSpecification: spec, imageBufferAttributes: attributes as CFDictionary,
            outputCallback: nil, decompressionSessionOut: &session) == noErr, let session else {
            throw NativeFailure.videoDecoder
        }
        VTSessionSetProperty(session, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        format = description
        changed = false
    }

    private func unpack(_ data: Data) throws -> (Data, Bool) {
        var frame = Data()
        frame.reserveCapacity(data.count + 16)
        var key = false
        try data.withUnsafeBytes { raw in
            let bytes = raw.bindMemory(to: UInt8.self)
            var start = 0
            func appendNAL(_ end: Int) throws {
                guard start < end else { return }
                let kind = bytes[start] & 31
                switch kind {
                case 7, 8:
                    guard end - start <= 65536 else { throw NativeFailure.videoFormat }
                    let header = Data(bytes[start..<end])
                    if kind == 7 && header != sps { sps = header; changed = true }
                    if kind == 8 && header != pps { pps = header; changed = true }
                case 1...5:
                    key = key || kind == 5
                    var size = UInt32(end - start).bigEndian
                    withUnsafeBytes(of: &size) { frame.append(contentsOf: $0) }
                    frame.append(bytes.baseAddress! + start, count: end - start)
                default: break
                }
            }
            var zeros = 0
            for i in bytes.indices {
                if bytes[i] == 0 { zeros += 1; continue }
                if bytes[i] == 1 && zeros >= 2 {
                    if start > 0 { try appendNAL(i - zeros) }
                    start = i + 1
                }
                zeros = 0
            }
            guard start > 0 else { throw NativeFailure.videoFormat }
            try appendNAL(bytes.count - zeros)
        }
        return (frame, key)
    }

    private final class Output: @unchecked Sendable {
        var image: CVPixelBuffer?
    }

    func decode(_ data: Data, at pts: CMTime) throws -> CVPixelBuffer? {
        let (frame, key) = try unpack(data)
        guard !frame.isEmpty else { return nil }
        if changed {
            guard key, !sps.isEmpty, !pps.isEmpty else { return nil }
            try configure()
        }
        guard let format, let session else { return nil }
        var sample: CMSampleBuffer?
        var size = frame.count
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        let block = try blockBuffer(frame)
        guard CMSampleBufferCreateReady(allocator: nil, dataBuffer: block, formatDescription: format,
            sampleCount: 1, sampleTimingEntryCount: 1, sampleTimingArray: &timing,
            sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample) == noErr,
            let sample else { throw NativeFailure.buffer }
        let output = Output()
        let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, _, image, _, _ in
            if status == noErr { output.image = image }
        }
        guard status == noErr, let image = output.image else {
            errors += 1
            if errors >= 3 { throw NativeFailure.videoDecode }
            changed = true
            return nil
        }
        errors = 0
        return image
    }
}

private struct AACFormat: Equatable {
    static let rates = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]
    let index: Int
    let channels: Int

    static func parse(_ data: Data) throws -> (Self, Data) {
        guard data.count >= 7, data[0] == 0xff, data[1] & 0xf6 == 0xf0 else {
            return (Self(index: 3, channels: 2), data)
        }
        let header = data[1] & 1 == 0 ? 9 : 7
        let length = Int(data[3] & 3) << 11 | Int(data[4]) << 3 | Int(data[5] >> 5)
        let index = Int((data[2] >> 2) & 15)
        let channels = Int(data[2] & 1) << 2 | Int(data[3] >> 6)
        guard data[2] >> 6 == 1, rates.indices.contains(index), (1...2).contains(channels),
              length == data.count, length > header, data[6] & 3 == 0 else { throw NativeFailure.audioFormat }
        return (Self(index: index, channels: channels), data.dropFirst(header))
    }

    func description() throws -> CMAudioFormatDescription {
        var asbd = AudioStreamBasicDescription(mSampleRate: Double(Self.rates[index]),
            mFormatID: kAudioFormatMPEG4AAC, mFormatFlags: 2, mBytesPerPacket: 0, mFramesPerPacket: 1024,
            mBytesPerFrame: 0, mChannelsPerFrame: UInt32(channels), mBitsPerChannel: 0, mReserved: 0)
        let config: [UInt8] = [0x10 | UInt8(index >> 1), UInt8((index & 1) << 7 | channels << 3)]
        var format: CMAudioFormatDescription?
        guard CMAudioFormatDescriptionCreate(allocator: nil, asbd: &asbd, layoutSize: 0, layout: nil,
            magicCookieSize: config.count, magicCookie: config, extensions: nil,
            formatDescriptionOut: &format) == noErr, let format else { throw NativeFailure.audioFormat }
        return format
    }
}

final class NativeMedia {
    static let viewingFrames = 6
    static let playoutDelay = CMTime(value: 650, timescale: 1000)
    static let resumeDuration: TimeInterval = 3

    struct VideoStats {
        var selected = 0
        var backlog = 0
        var late = 0
        var interactive = 0
        var discontinuity = 0
        var drops: Int { backlog + late + interactive + discontinuity }
    }

    struct Frame {
        let image: CVPixelBuffer
        let time: CMTime
        let received: TimeInterval
    }

    private struct Packet {
        let data: Data
        let time: CMTime
        let received: TimeInterval
    }

    private final class Track {
        let queue: DispatchQueue
        var pending = [Packet]()
        var bytes = 0
        var running = false
        var lastArrival: TimeInterval?
        var maxGapMs = 0

        init(_ name: String) {
            queue = DispatchQueue(label: "CastPlus.\(name)", qos: .userInteractive)
        }

        func clear() {
            pending.removeAll(keepingCapacity: true)
            bytes = 0
        }

        func pop() -> Packet {
            let packet = pending.removeFirst()
            bytes -= packet.data.count
            return packet
        }
    }

    private let videoTrack = Track("video")
    private let audioTrack = Track("audio")
    private let failure: (NativeFailure) -> Void
    private let decoder = H264Decoder()
    private var audio = AVSampleBufferAudioRenderer()
    private let clock = AVSampleBufferRenderSynchronizer()
    private let lock = NSLock()
    private var stopped = false
    private var awaitingKeyframe = false
    private var interactive = false
    private var resumeSync: TimeInterval = 0
    private var frames = [Frame]()
    private var videoStats = VideoStats()
    private var videoClockOffset: TimeInterval?
    private var lastDisplayTick = ProcessInfo.processInfo.systemUptime
    private var skippedAudio = 0
    private var displayWait: Int?
    private var lastVideoTime: CMTime?
    private var lastAudio: TimeInterval = 0
    private var resetAudio = false
    private var lastAudioReset: TimeInterval?
    private var audioFormat: AACFormat?
    private var audioDescription: CMAudioFormatDescription?
    private var nextAudioTime: CMTime?
    private var previousPTS: Int64?
    private var ticks: Int64 = 90000
    private var started: TimeInterval = 0
    private var resets = 0
    private var audioBlocked: TimeInterval?

    init(failure: @escaping (NativeFailure) -> Void) {
        self.failure = failure
        clock.delaysRateChangeUntilHasSufficientMediaData = false
        clock.addRenderer(audio)
    }

    func stop(_ error: NativeFailure? = nil) {
        let wasActive = lock.withLock {
            guard !stopped else { return false }
            stopped = true
            videoTrack.clear()
            audioTrack.clear()
            frames.removeAll()
            return true
        }
        guard wasActive else { return }
        audioTrack.queue.async { [self] in
            clock.rate = 0
            audio.flush()
        }
        if let error { failure(error) }
    }

    func toggleMute() { audioTrack.queue.async { [self] in audio.isMuted.toggle() } }

    func requestAudioReset() { lock.withLock { resetAudio = true } }

    func setInteractive(_ enabled: Bool) {
        lock.withLock {
            guard interactive != enabled else { return }
            interactive = enabled
            if enabled {
                keepNewestFrame()
                scheduleDrain(videoTrack)
            } else {
                resumeSync = ProcessInfo.processInfo.systemUptime
            }
        }
    }

    private func keepNewestFrame() {
        guard frames.count > 1 else { return }
        videoStats.interactive += frames.count - 1
        frames.removeFirst(frames.count - 1)
    }

    private func replaceAudioRenderer(at now: TimeInterval) {
        let old = audio
        let replacement = AVSampleBufferAudioRenderer()
        old.flush()
        clock.removeRenderer(old, at: .invalid, completionHandler: nil)
        clock.addRenderer(replacement)
        lock.withLock {
            replacement.isMuted = old.isMuted
            audio = replacement
            lastAudio = 0
        }
        audioBlocked = nil
        nextAudioTime = nil
        lastAudioReset = now
    }

    private func timestamp(_ raw: Int64) -> CMTime {
        if let previousPTS {
            let delta = ((raw - previousPTS + (1 << 32)) & 0x1_ffff_ffff) - (1 << 32)
            ticks += delta
        }
        previousPTS = raw
        if ticks < 9000 { ticks = 90000 }
        return CMTime(value: ticks, timescale: 90000)
    }

    func enqueue(_ data: Data, pts: Int64, video: Bool, keyframe: Bool) {
        let track = video ? videoTrack : audioTrack
        let now = ProcessInfo.processInfo.systemUptime
        lock.withLock {
            guard !stopped else { return }
            let time = timestamp(pts)
            if let last = track.lastArrival {
                track.maxGapMs = max(track.maxGapMs, Int((now - last) * 1000))
            }
            track.lastArrival = now
            if video {
                if frames.count >= Self.viewingFrames && now - lastDisplayTick > 0.3 {
                    videoStats.late += frames.count - 1
                    frames.removeFirst(frames.count - 1)
                }
                let overloaded = track.pending.count >= 120 || track.bytes + data.count > 16 * 1024 * 1024
                if overloaded || (interactive && keyframe && track.pending.count >= 3) {
                    videoStats.backlog += track.pending.count
                    track.clear()
                    awaitingKeyframe = true
                }
                if keyframe { awaitingKeyframe = false }
                if awaitingKeyframe {
                    videoStats.backlog += 1
                    return
                }
            } else {
                guard data.count <= 256 * 1024 else {
                    skippedAudio += 1
                    return
                }
                while track.pending.count >= 96 || track.bytes + data.count > 256 * 1024 {
                    _ = track.pop()
                    skippedAudio += 1
                }
            }
            track.pending.append(Packet(data: data, time: time, received: now))
            track.bytes += data.count
            scheduleDrain(track)
        }
    }

    private func canDrain(_ track: Track) -> Bool {
        !track.pending.isEmpty && (track !== videoTrack || interactive || frames.count < Self.viewingFrames)
    }

    private func scheduleDrain(_ track: Track) {
        guard !track.running, canDrain(track) else { return }
        track.running = true
        track.queue.async { [self] in drain(track) }
    }

    private func waitingForAudio() -> Bool {
        guard nextAudioTime != nil, audio.status != .failed, !audio.isReadyForMoreMediaData else {
            audioBlocked = nil
            return false
        }
        let now = ProcessInfo.processInfo.systemUptime
        let since = audioBlocked ?? now
        audioBlocked = since
        return now - since < 1
    }

    private func takePacket(_ track: Track) -> Packet? {
        let wait = track === audioTrack && waitingForAudio()
        return lock.withLock {
            guard canDrain(track) else {
                track.running = false
                return nil
            }
            if wait && !resetAudio {
                track.queue.asyncAfter(deadline: .now() + .milliseconds(10)) { [self] in drain(track) }
                return nil
            }
            return track.pop()
        }
    }

    private func drain(_ track: Track) {
        do {
            while let packet = takePacket(track) {
                try autoreleasepool {
                    if track === videoTrack {
                        try receiveVideo(packet)
                    } else {
                        try receiveAudio(packet.data, time: packet.time)
                    }
                }
            }
        } catch {
            stop(error as? NativeFailure ?? .buffer)
        }
    }

    private func syncAudio(_ pts: CMTime, now: TimeInterval) {
        let ahead = pts.seconds - clock.currentTime().seconds
        let outOfSync = !ahead.isFinite || ahead < -0.12 || ahead > Self.playoutDelay.seconds + 0.4
        guard started == 0 || (now - started > 0.25 && (outOfSync || clock.rate == 0)) else { return }
        audio.flush()
        if started != 0 { lock.withLock { resets += 1 } }
        started = now
        let host = CMClockGetTime(CMClockGetHostTimeClock()) + Self.playoutDelay
        clock.setRate(1, time: pts, atHostTime: host)
    }

    private func receiveVideo(_ packet: Packet) throws {
        let time = packet.time
        guard let image = try decoder.decode(packet.data, at: time) else { return }
        lock.withLock {
            guard !stopped else { return }
            if let lastVideoTime, abs((time - lastVideoTime).seconds) > 0.5 {
                videoStats.discontinuity += frames.count
                frames.removeAll(keepingCapacity: true)
                videoClockOffset = nil
            }
            lastVideoTime = time
            let index = frames.firstIndex { $0.time > time } ?? frames.count
            frames.insert(Frame(image: image, time: time, received: packet.received), at: index)
            if interactive { keepNewestFrame() }
        }
    }

    private func receiveAudio(_ data: Data, time: CMTime) throws {
        let now = ProcessInfo.processInfo.systemUptime
        let (format, bytes) = try AACFormat.parse(data)
        let requested = lock.withLock {
            defer { resetAudio = false }
            return resetAudio
        }
        let stalled = audioBlocked.map { now - $0 >= 1 } == true && !audio.isReadyForMoreMediaData
        if requested || audio.status == .failed || stalled {
            if !requested, let lastAudioReset, now - lastAudioReset < 3 { throw NativeFailure.audioRenderer }
            replaceAudioRenderer(at: now)
        }
        if audioFormat != format {
            audio.flush()
            audioDescription = try format.description()
            audioFormat = format
            nextAudioTime = nil
        }
        guard let description = audioDescription else { throw NativeFailure.audioFormat }
        let pts: CMTime
        if let nextAudioTime, abs((time - nextAudioTime).seconds) < 0.05 {
            pts = nextAudioTime
        } else {
            pts = time
        }
        syncAudio(pts, now: now)
        let block = try blockBuffer(bytes)
        var packet = AudioStreamPacketDescription(mStartOffset: 0, mVariableFramesInPacket: 1024,
                                                   mDataByteSize: UInt32(bytes.count))
        var sample: CMSampleBuffer?
        guard CMAudioSampleBufferCreateReadyWithPacketDescriptions(allocator: nil, dataBuffer: block,
            formatDescription: description, sampleCount: 1, presentationTimeStamp: pts,
            packetDescriptions: &packet, sampleBufferOut: &sample) == noErr,
            let sample else { throw NativeFailure.audioFormat }
        audio.enqueue(sample)
        nextAudioTime = pts + CMTime(value: 1024, timescale: CMTimeScale(AACFormat.rates[format.index]))
        lock.withLock { lastAudio = now }
    }

    private func viewingTime(for first: Frame, now: TimeInterval) -> TimeInterval {
        let pts = first.time.seconds
        let delay = Self.playoutDelay.seconds
        let maxWait = delay + 0.4
        let age = now - first.received
        let localTime = pts + age - delay
        var target = videoClockOffset.map { now + $0 } ?? localTime
        if now - lastAudio < 0.4 {
            let audioTime = clock.currentTime().seconds
            if audioTime.isFinite && abs(pts - audioTime) < maxWait { target = audioTime }
        }
        if abs(pts - target) > maxWait || (pts > target && age > maxWait) { target = localTime }
        videoClockOffset = target - now
        return target + max(0, 1 - (now - resumeSync) / Self.resumeDuration) * delay
    }

    func frameForDisplay() -> Frame? {
        let now = ProcessInfo.processInfo.systemUptime
        return lock.withLock {
            lastDisplayTick = now
            guard let first = frames.first else { return nil }
            var index = frames.count - 1
            if !interactive {
                let target = viewingTime(for: first, now: now)
                let tolerance = 0.5 / 60.0
                guard first.time.seconds <= target + tolerance else { return nil }
                index = frames.lastIndex { $0.time.seconds <= target - tolerance } ?? 0
                videoStats.late += index
            }
            let newest = frames[index]
            frames.removeFirst(index + 1)
            scheduleDrain(videoTrack)
            videoStats.selected += 1
            displayWait = Int(max(0, now - newest.received) * 1000)
            return newest
        }
    }

    func stats(resetGaps: Bool) -> (video: VideoStats, queued: Int, resets: Int, audio: Bool, interactive: Bool,
                     pendingVideo: Int, pendingAudio: Int, skippedAudio: Int, displayWait: Int?,
                     videoGapMs: Int, audioGapMs: Int) {
        lock.withLock {
            defer {
                if resetGaps {
                    videoTrack.maxGapMs = 0
                    audioTrack.maxGapMs = 0
                }
            }
            let playing = audio.status == .rendering && ProcessInfo.processInfo.systemUptime - lastAudio < 0.5
            return (videoStats, frames.count, resets, playing, interactive,
                    videoTrack.pending.count, audioTrack.pending.count, skippedAudio, displayWait,
                    videoTrack.maxGapMs, audioTrack.maxGapMs)
        }
    }
}
