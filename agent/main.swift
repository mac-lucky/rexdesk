// rexdesk-agent: streams this Mac's main display to rexdesk and injects its
// mouse and keyboard. Runs as a LaunchAgent in the user's GUI session
// (scripts/install-agent.sh), listens on a Unix socket that only that user can
// open (~/.rexdesk/agent.sock), and is reached from the Mac running rexdesk
// through `rex -S HOST forward`. ScreenCaptureKit captures at the size
// rexdesk asks for, VideoToolbox encodes HEVC (H.264 if HEVC cannot run in
// low-latency mode), CGEvent posts the input. Needs Screen Recording and
// Accessibility for its signed identifier com.user.rexdesk-agent.
//
// Only a peer signed by Rex (Superlogical, team AG92C3PT77) may connect: the
// Rex server is what opens the socket for `rex forward`. Then the client must
// prove it holds the agent key: the agent sends a random challenge, the client
// answers HMAC-SHA256(key, context + challenge). The key sits in this Mac's
// login Keychain in an item only this signed agent may read (anything else
// gets a prompt); `rexdesk agent-key new` on the other Mac makes it, and
// scripts/install-agent.sh there puts it here (--import-key). The build pins
// the key: scripts/install-agent.sh compiles in the SHA-256 of its hex form
// (target/agent/pin.swift, -D REXDESK_PINNED), and --import-key and every
// connection refuse any other key, so nothing here can swap in its own (built
// from main.swift alone, the agent has no pin and takes any key). So a program
// here that drives the Rex server (`rex forward` against it) still cannot
// borrow this agent's Screen Recording and Accessibility grants.
// --any-peer drops both checks (a local test with rexdesk connecting directly,
// REXDESK_AGENT_SOCKET) and exists only in a test build (swiftc -D
// REXDESK_TEST); the installed agent ignores it.
//
// Wire format, both ways: [u8 type][u32 big-endian length][payload].
// rexdesk -> agent: 1 hello / 7 resize (JSON {width,height,fps,bitrate_kbps}),
//   2 mouse move (i32 x, i32 y in stream pixels), 3 button (u8 0 left 1 right
//   2 middle, u8 down), 4 scroll (i32 dy, i32 dx, pixels), 5 key (u16 macOS
//   virtual key code, u8 0 up 1 down 2 repeat), 6 text (UTF-8), 8 keyframe request, 9 ping
//   (u64 rexdesk's clock), 10 clipboard (UTF-8, becomes this Mac's clipboard).
// agent -> rexdesk: 5 challenge (32 random bytes, first; a peer not signed by
//   Rex gets 3 error instead), 1 info (JSON {width,height,codec,proto}, before
//   the first frame of each stream: after hello, a resize that changes the
//   size, an encoder rebuild), 2 frame (u8 keyframe, u64 capture time, u64
//   encode-done time, Annex B), 3 error (JSON {message}), 4 pong (the ping's
//   u64, u64 this Mac's clock when it read it).
// rexdesk -> agent, first: 11 auth (the 32-byte HMAC of the challenge).
// Times are this Mac's uptime clock in ns (the clock ScreenCaptureKit stamps
// frames with); rexdesk works out the offset to its own from the pings.

import AppKit
import CoreGraphics
import CoreMedia
import CoreVideo
import CryptoKit
import Foundation
import ScreenCaptureKit
import Security
import VideoToolbox

func log(_ s: String) {
    FileHandle.standardError.write(("\(Date()) \(s)\n").data(using: .utf8)!)
}

/// The wire format version, sent in info; rexdesk refuses any other.
let proto = 3

/// Now on this Mac's uptime clock (mach absolute time), in ns.
func hostNanos() -> UInt64 { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }

func nanos(_ t: CMTime) -> UInt64 {
    guard t.isValid else { return hostNanos() }
    return UInt64(max(0, CMTimeConvertScale(t, timescale: 1_000_000_000, method: .roundHalfAwayFromZero).value))
}

func beBytes(_ v: UInt64) -> Data { withUnsafeBytes(of: v.bigEndian) { Data($0) } }

// MARK: - agent key

let keyQuery: [CFString: Any] = [kSecClass: kSecClassGenericPassword, kSecAttrService: "rexdesk-agent", kSecAttrAccount: "agent-key"]
/// What the HMAC covers besides the challenge, so the key proves nothing else.
let authContext = Data("rexdesk-agent auth v1\n".utf8)

func hex(_ d: Data) -> String { d.map { String(format: "%02x", $0) }.joined() }

/// SHA-256 of the key's hex form: what --key-sha256 reports and the pin holds.
func keySha(_ key: Data) -> String { hex(Data(SHA256.hash(data: Data(hex(key).utf8)))) }

#if !REXDESK_PINNED
/// The key this agent accepts, as keySha; scripts/install-agent.sh defines it
/// in target/agent/pin.swift. Without it any key goes (see the header).
let pinnedKeySha: String? = nil
#endif

/// Whether `key` is the one this agent was built for.
func pinned(_ key: Data) -> Bool { pinnedKeySha.map { $0 == keySha(key) } ?? true }

/// The agent key from the Keychain (only this signed agent reads it without a prompt).
func storedKey() -> Data? {
    var q = keyQuery
    q[kSecReturnData] = true
    q[kSecMatchLimit] = kSecMatchLimitOne
    var out: CFTypeRef?
    guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let d = out as? Data, d.count == 32 else { return nil }
    return d
}

/// --import-key FILE: the key as 64 hex digits; FILE is removed either way.
func importKey(_ path: String) -> Int32 {
    defer { unlink(path) }
    let text = ((try? String(contentsOfFile: path, encoding: .utf8)) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    // Gone before anything can stop this (a Keychain call that hangs); the
    // defer is the backstop for a read that failed.
    unlink(path)
    var key = Data()
    var i = text.startIndex
    while text.count == 64, i < text.endIndex, let b = UInt8(text[i..<text.index(i, offsetBy: 2)], radix: 16) {
        key.append(b)
        i = text.index(i, offsetBy: 2)
    }
    guard key.count == 32 else {
        print("import failed: not a 64-digit hex key")
        return 1
    }
    // Before the old key goes: the signed agent itself runs this, so the
    // Keychain asks nobody, and only the pin stops another key.
    guard pinned(key) else {
        print("import failed: not the key this agent was built for")
        return 1
    }
    SecItemDelete(keyQuery as CFDictionary)
    var add = keyQuery
    add[kSecValueData] = key
    add[kSecAttrLabel] = "rexdesk-agent key"
    let status = SecItemAdd(add as CFDictionary, nil)
    print(status == errSecSuccess ? "imported" : "import failed: OSStatus \(status)")
    return status == errSecSuccess ? 0 : 1
}

/// --key-sha256: SHA-256 of the stored key's hex form (comparable with
/// `rexdesk agent-key sha256`; says nothing about the key).
func printKeySha() -> Int32 {
    guard let key = storedKey() else {
        print("no key")
        return 1
    }
    print(keySha(key))
    return 0
}

/// Waits up to `seconds` for each read on `fd`; 0 waits for ever.
func readTimeout(_ fd: Int32, _ seconds: Int) {
    var tv = timeval(tv_sec: seconds, tv_usec: 0)
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
}

// MARK: - socket

final class Conn {
    let fd: Int32
    let writeQueue = DispatchQueue(label: "rexdesk.write")
    private(set) var pendingFrames = 0
    private let lock = NSLock()
    var closed = false
    /// Runs on writeQueue once a frame has gone out (or failed to), so a frame
    /// held back while the link was busy can follow. Set before the first frame.
    var onFrameWritten: (() -> Void)?

    init(fd: Int32) {
        self.fd = fd
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        // A write the Rex server never takes fails after this, instead of
        // holding every later message and the close behind it for ever.
        var tv = timeval(tv_sec: 10, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
    }

    func send(_ type: UInt8, _ payload: Data, isFrame: Bool = false) {
        var msg = Data([type])
        var len = UInt32(payload.count).bigEndian
        msg.append(Data(bytes: &len, count: 4))
        msg.append(payload)
        if isFrame { lock.lock(); pendingFrames += 1; lock.unlock() }
        writeQueue.async { [self] in
            msg.withUnsafeBytes { raw in
                var off = 0
                while off < raw.count && !closed {
                    let n = Darwin.write(fd, raw.baseAddress! + off, raw.count - off)
                    if n <= 0 {
                        if n < 0 && errno == EINTR { continue }
                        closed = true
                        // Nobody gets what we send: end the session (serve's read
                        // returns nil), even if the other way still works.
                        shutdown(fd, SHUT_RD)
                        break
                    }
                    off += n
                }
            }
            if isFrame {
                lock.lock(); pendingFrames -= 1; lock.unlock()
                onFrameWritten?()
            }
        }
    }

    func sendJSON(_ type: UInt8, _ obj: [String: Any]) {
        if let d = try? JSONSerialization.data(withJSONObject: obj) { send(type, d) }
    }

    var backlog: Int { lock.lock(); defer { lock.unlock() }; return pendingFrames }

    /// Reads one message; nil when the peer is gone.
    func read() -> (UInt8, Data)? {
        guard let head = readExactly(5) else { return nil }
        let type = head[0]
        let len = Int(UInt32(head[1]) << 24 | UInt32(head[2]) << 16 | UInt32(head[3]) << 8 | UInt32(head[4]))
        if len > 1 << 20 {
            // Too big to act on (rexdesk caps what it sends): skip it, keep the session.
            var left = len
            while left > 0 {
                guard let chunk = readExactly(min(left, 1 << 16)) else { return nil }
                left -= chunk.count
            }
            return (0, Data())
        }
        guard let body = readExactly(len) else { return nil }
        return (type, body)
    }

    private func readExactly(_ n: Int) -> Data? {
        var buf = Data(count: n)
        var off = 0
        while off < n {
            let r = buf.withUnsafeMutableBytes { Darwin.read(fd, $0.baseAddress! + off, n - off) }
            if r <= 0 {
                if r < 0 && errno == EINTR { continue }
                return nil
            }
            off += r
        }
        return buf
    }
}

// MARK: - encoder

/// Used only on Capture's queue.
final class Encoder {
    var session: VTCompressionSession?
    var codec = "hevc"
    var forceKey = true
    let conn: Conn
    /// What the last start was given, for a rebuild.
    private(set) var params: (width: Int, height: Int, fps: Int, bitrateKbps: Int)?
    /// An encode on that session failed; called on any thread.
    var onFailure: ((VTCompressionSession, OSStatus) -> Void)?

    init(conn: Conn) { self.conn = conn }

    func start(width: Int, height: Int, fps: Int, bitrateKbps: Int) -> Bool {
        stop()
        params = (width, height, fps, bitrateKbps)
        for (type, name) in [(kCMVideoCodecType_HEVC, "hevc"), (kCMVideoCodecType_H264, "h264")] {
            let spec = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true] as CFDictionary
            var s: VTCompressionSession?
            let status = VTCompressionSessionCreate(
                allocator: nil, width: Int32(width), height: Int32(height), codecType: type,
                encoderSpecification: spec, imageBufferAttributes: nil, compressedDataAllocator: nil,
                outputCallback: nil, refcon: nil, compressionSessionOut: &s)
            guard status == noErr, let s else {
                log("encoder \(name) low-latency unavailable: \(status)")
                continue
            }
            VTSessionSetProperty(s, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
            VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
            VTSessionSetProperty(s, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: fps as CFNumber)
            VTSessionSetProperty(s, key: kVTCompressionPropertyKey_AverageBitRate, value: (bitrateKbps * 1000) as CFNumber)
            VTSessionSetProperty(s, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: (fps * 10) as CFNumber)
            VTCompressionSessionPrepareToEncodeFrames(s)
            session = s
            codec = name
            forceKey = true
            return true
        }
        return false
    }

    func stop() {
        if let s = session {
            VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(s)
        }
        session = nil
    }

    func encode(_ pb: CVPixelBuffer, pts: CMTime) {
        guard let s = session else { return }
        var props: CFDictionary?
        if forceKey {
            props = [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary
            forceKey = false
        }
        let err = VTCompressionSessionEncodeFrame(s, imageBuffer: pb, presentationTimeStamp: pts, duration: .invalid,
                                                  frameProperties: props, infoFlagsOut: nil) { [weak self] status, _, sample in
            guard let self else { return }
            if status != noErr {
                self.onFailure?(s, status)
                return
            }
            if let sample { self.emit(sample) }
        }
        if err != noErr { onFailure?(s, err) }
    }

    /// AVCC/HVCC sample -> Annex B, with the parameter sets in front of a keyframe.
    func emit(_ sample: CMSampleBuffer) {
        guard let block = CMSampleBufferGetDataBuffer(sample) else { return }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
        let notSync = attachments?.first?[kCMSampleAttachmentKey_NotSync] as? Bool ?? false
        let key = !notSync
        let start: [UInt8] = [0, 0, 0, 1]
        var out = Data([key ? 1 : 0])
        out.append(beBytes(nanos(CMSampleBufferGetPresentationTimeStamp(sample))))
        out.append(beBytes(hostNanos()))
        if key, let fmt = CMSampleBufferGetFormatDescription(sample) {
            var count = 0
            let hevc = codec == "hevc"
            if hevc {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                                  parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            } else {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: 0, parameterSetPointerOut: nil,
                                                                  parameterSetSizeOut: nil, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            }
            for i in 0..<count {
                var ptr: UnsafePointer<UInt8>?
                var size = 0
                if hevc {
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, parameterSetIndex: i, parameterSetPointerOut: &ptr,
                                                                      parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                } else {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, parameterSetIndex: i, parameterSetPointerOut: &ptr,
                                                                      parameterSetSizeOut: &size, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
                }
                if let ptr { out.append(contentsOf: start); out.append(ptr, count: size) }
            }
        }
        var total = 0
        var base: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &total, dataPointerOut: &base) == noErr,
              let base else { return }
        base.withMemoryRebound(to: UInt8.self, capacity: total) { p in
            var off = 0
            while off + 4 <= total {
                let n = Int(UInt32(p[off]) << 24 | UInt32(p[off + 1]) << 16 | UInt32(p[off + 2]) << 8 | UInt32(p[off + 3]))
                off += 4
                if n <= 0 || off + n > total { break }
                out.append(contentsOf: start)
                out.append(p + off, count: n)
                off += n
            }
        }
        conn.send(2, out, isFrame: true)
    }
}

// MARK: - capture

final class Capture: NSObject, SCStreamOutput, SCStreamDelegate {
    // All of this and the encoder change only on `queue` (the sample handler's).
    var stream: SCStream?
    let encoder: Encoder
    let conn: Conn
    let queue = DispatchQueue(label: "rexdesk.capture")
    /// Bumped by stop(): a listing or start that ends after it is dropped.
    var generation = 0
    /// What the running stream was started for: (fitted width, height, fps, kbps).
    var running: [Int]?
    /// The newest picture, kept: ScreenCaptureKit sends nothing new while the
    /// screen stays still, so one skipped while the link was busy, or wanted
    /// again as a keyframe, would otherwise never come.
    var latest: (pb: CVPixelBuffer, pts: CMTime)?
    var latestSent = true
    var lastPts = CMTime.zero
    var lastRebuild = Date.distantPast

    init(conn: Conn) {
        self.conn = conn
        self.encoder = Encoder(conn: conn)
        super.init()
        conn.onFrameWritten = { [weak self] in self?.queue.async { self?.flushLatest() } }
        encoder.onFailure = { [weak self] s, status in self?.queue.async { self?.encoderFailed(s, status) } }
    }

    /// The largest even size with the display's aspect inside `w` x `h`.
    static func fit(display: CGRect, w: Int, h: Int) -> (Int, Int) {
        let scale = min(Double(w) / display.width, Double(h) / display.height)
        let even = { (v: Double) in max(2, Int(v) & ~1) }
        return (even(display.width * scale), even(display.height * scale))
    }

    func start(width: Int, height: Int, fps: Int, bitrateKbps: Int) {
        // rexdesk asks again on any change of its pane's pixels; one that keeps
        // the fitted size costs no restart (a black gap and a keyframe).
        let (fw, fh) = Capture.fit(display: CGDisplayBounds(CGMainDisplayID()), w: width, h: height)
        let want = [fw, fh, fps, bitrateKbps]
        if want == running { return }
        stop()
        running = want
        let gen = generation
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { [self] content, err in
            queue.async { [self] in
                guard gen == generation else { return }
                guard let content else {
                    fail("can't list displays: \(err?.localizedDescription ?? "?") (Screen Recording allowed for rexdesk-agent?)")
                    return
                }
                let main = CGMainDisplayID()
                guard let display = content.displays.first(where: { $0.displayID == main }) ?? content.displays.first else {
                    fail("no display")
                    return
                }
                let (w, h) = Capture.fit(display: CGRect(x: 0, y: 0, width: display.width, height: display.height), w: width, h: height)
                guard encoder.start(width: w, height: h, fps: fps, bitrateKbps: bitrateKbps) else {
                    fail("no hardware encoder")
                    return
                }
                // Before the stream exists, so before its first keyframe: conn
                // sends in order, and rexdesk drops frames it has no info for.
                sendInfo()
                let cfg = SCStreamConfiguration()
                cfg.width = w
                cfg.height = h
                cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
                cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                cfg.showsCursor = true
                // One more than the encoder needs: `latest` holds a surface back.
                cfg.queueDepth = 6
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let s = SCStream(filter: filter, configuration: cfg, delegate: self)
                do {
                    try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
                } catch {
                    fail("capture: \(error.localizedDescription)")
                    return
                }
                stream = s
                s.startCapture { [self] err in
                    queue.async { [self] in
                        guard gen == generation else {
                            s.stopCapture { _ in }
                            return
                        }
                        if let err {
                            fail("capture: \(err.localizedDescription) (Screen Recording allowed for rexdesk-agent?)")
                            return
                        }
                        log("streaming \(w)x\(h)@\(fps) \(encoder.codec)")
                    }
                }
            }
        }
    }

    /// Tells rexdesk why, and stops, so the same request can try again.
    func fail(_ message: String) {
        conn.sendJSON(3, ["message": message])
        stop()
    }

    func sendInfo() {
        guard let p = encoder.params else { return }
        conn.sendJSON(1, ["width": p.width, "height": p.height, "codec": encoder.codec, "proto": proto])
    }

    func stop() {
        generation += 1
        running = nil
        stream?.stopCapture { _ in }
        stream = nil
        encoder.stop()
        latest = nil
        latestSent = true
    }

    /// Encodes `latest` unless it went already or the link is still busy (the
    /// next frame written calls this again).
    func flushLatest() {
        guard !latestSent, let l = latest, conn.backlog < 3 else { return }
        // A picture that went once goes again for a keyframe request, stamped
        // now (the screen still looks like it): the encoder wants rising times.
        let pts = l.pts > lastPts ? l.pts : CMTime(value: CMTimeValue(hostNanos()), timescale: 1_000_000_000)
        encoder.encode(l.pb, pts: pts)
        latestSent = true
        lastPts = pts
    }

    /// rexdesk lost its place: the next picture is a keyframe, and the one on
    /// screen goes again as one if nothing new comes.
    func keyframe() {
        encoder.forceKey = true
        latestSent = false
        flushLatest()
    }

    /// VideoToolbox invalidates a session when its encoder service resets: that
    /// is rebuilt, once per 5 s. Anything else, or again, ends the session, as
    /// a frozen picture with no reason would.
    func encoderFailed(_ s: VTCompressionSession, _ status: OSStatus) {
        // Late failures of a session already replaced or stopped.
        guard let current = encoder.session, current === s else { return }
        log("encoder failed: OSStatus \(status)")
        if status == kVTInvalidSessionErr, Date().timeIntervalSince(lastRebuild) > 5, let p = encoder.params,
           encoder.start(width: p.width, height: p.height, fps: p.fps, bitrateKbps: p.bitrateKbps) {
            lastRebuild = Date()
            log("encoder rebuilt (\(encoder.codec))")
            sendInfo()
            latestSent = false
            flushLatest()
            return
        }
        // fail stops the encoder, so the frames failing after this one say nothing more.
        fail("encoder failed: OSStatus \(status)")
        endSession()
    }

    /// serve's read returns nil and the session ends as when rexdesk leaves;
    /// what is queued to send (an error saying why) still goes first.
    func endSession() {
        shutdown(conn.fd, SHUT_RD)
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        // A stream stopped for a newer one may still deliver.
        guard type == .screen, stream === self.stream, sample.isValid, let pb = CMSampleBufferGetImageBuffer(sample) else { return }
        // Idle frames (nothing changed) carry no new picture; .started is the first one.
        if let att = (CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first,
           let raw = att[.status] as? Int, let status = SCFrameStatus(rawValue: raw), status != .complete, status != .started {
            return
        }
        // The link is slower than the screen: keep the newest rather than queue them.
        latest = (pb, CMSampleBufferGetPresentationTimeStamp(sample))
        latestSent = false
        flushLatest()
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        queue.async { [self] in
            guard stream === self.stream else { return }
            fail("capture stopped: \(error.localizedDescription)")
            endSession()
        }
    }
}

// MARK: - input

final class Input {
    var streamW = 1.0, streamH = 1.0
    var last = CGPoint.zero
    var buttonsDown = Set<Int>()
    var flags = CGEventFlags()
    var clickCount = 0, lastClick = Date.distantPast, lastClickAt = CGPoint.zero, lastButton = -1

    func toScreen(_ x: Int32, _ y: Int32) -> CGPoint {
        let b = CGDisplayBounds(CGMainDisplayID())
        return CGPoint(x: b.minX + Double(x) / streamW * b.width, y: b.minY + Double(y) / streamH * b.height)
    }

    func move(_ x: Int32, _ y: Int32) {
        last = toScreen(x, y)
        let type: CGEventType = buttonsDown.contains(0) ? .leftMouseDragged : buttonsDown.contains(1) ? .rightMouseDragged
            : buttonsDown.contains(2) ? .otherMouseDragged : .mouseMoved
        // The button counts only for otherMouseDragged (CGEvent.h), but say it right for all.
        let btn: CGMouseButton = type == .otherMouseDragged ? .center : type == .rightMouseDragged ? .right : .left
        let e = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: last, mouseButton: btn)
        // Held modifiers too: a Shift or Option drag.
        e?.flags = flags
        e?.post(tap: .cghidEventTap)
    }

    func button(_ b: Int, down: Bool) {
        let (dn, up, btn): (CGEventType, CGEventType, CGMouseButton) = b == 0 ? (.leftMouseDown, .leftMouseUp, .left)
            : b == 1 ? (.rightMouseDown, .rightMouseUp, .right) : (.otherMouseDown, .otherMouseUp, .center)
        if down {
            buttonsDown.insert(b)
            let near = hypot(last.x - lastClickAt.x, last.y - lastClickAt.y) < 5
            // The user's own double-click speed there, and only the same button counts.
            let again = Date().timeIntervalSince(lastClick) < NSEvent.doubleClickInterval && near && b == lastButton
            clickCount = again ? clickCount + 1 : 1
            lastButton = b
            lastClick = Date()
            lastClickAt = last
        } else {
            buttonsDown.remove(b)
        }
        let e = CGEvent(mouseEventSource: nil, mouseType: down ? dn : up, mouseCursorPosition: last, mouseButton: btn)
        e?.setIntegerValueField(.mouseEventClickState, value: Int64(clickCount))
        e?.flags = flags
        e?.post(tap: .cghidEventTap)
    }

    func scroll(dy: Int32, dx: Int32) {
        let e = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0)
        // Ctrl or Cmd with the wheel zooms in browsers and design apps, which
        // read the modifiers from the wheel event itself.
        e?.flags = flags
        e?.post(tap: .cghidEventTap)
    }

    func key(_ code: UInt16, down: Bool, repeating: Bool = false) {
        let mod: CGEventFlags? = switch code {
        case 0x38, 0x3C: .maskShift
        case 0x3B, 0x3E: .maskControl
        case 0x3A, 0x3D: .maskAlternate
        case 0x37, 0x36: .maskCommand
        default: nil
        }
        if let mod { if down { flags.insert(mod) } else { flags.remove(mod) } }
        let e = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)
        e?.flags = flags
        if repeating { e?.setIntegerValueField(.keyboardEventAutorepeat, value: 1) }
        e?.post(tap: .cghidEventTap)
    }

    func text(_ s: String) {
        for ch in s {
            let utf16 = Array(String(ch).utf16)
            for down in [true, false] {
                let e = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)
                e?.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: utf16)
                e?.post(tap: .cghidEventTap)
            }
        }
    }

    /// Lets go of everything, so no key or button stays down when rexdesk leaves.
    func releaseAll() {
        for b in buttonsDown { button(b, down: false) }
        for (code, mod) in [(UInt16(0x38), CGEventFlags.maskShift), (0x3B, .maskControl), (0x3A, .maskAlternate), (0x37, .maskCommand)]
            where flags.contains(mod) { key(code, down: false) }
    }
}

#if REXDESK_TEST
/// --any-peer: accept a client that is not Rex (a local test, see the header).
let anyPeer = CommandLine.arguments.contains("--any-peer")
#else
/// The installed agent holds the grants: no flag turns its checks off.
let anyPeer = false
#endif
/// Developer ID, Superlogical's team: the Rex app and the Rex server.
let rexRequirement = "anchor apple generic and certificate leaf[subject.OU] = \"AG92C3PT77\""

/// The program at the other end of `fd` and whether Rex signed it, checked
/// by audit token (a pid could be reused).
func peer(_ fd: Int32) -> (path: String, rex: Bool, status: OSStatus) {
    var token = audit_token_t()
    var len = socklen_t(MemoryLayout<audit_token_t>.size)
    guard getsockopt(fd, SOL_LOCAL, LOCAL_PEERTOKEN, &token, &len) == 0 else { return ("unknown peer", false, OSStatus(errno)) }
    let tokenData = withUnsafeBytes(of: &token) { Data($0) }
    var code: SecCode?
    guard SecCodeCopyGuestWithAttributes(nil, [kSecGuestAttributeAudit: tokenData] as CFDictionary, [], &code) == errSecSuccess,
          let code else { return ("unknown peer", false, errSecCSGuestInvalid) }
    var path = "unknown peer"
    var staticCode: SecStaticCode?
    var url: CFURL?
    if SecCodeCopyStaticCode(code, [], &staticCode) == errSecSuccess, let staticCode,
       SecCodeCopyPath(staticCode, [], &url) == errSecSuccess, let url {
        path = (url as URL).path
    }
    var req: SecRequirement?
    guard SecRequirementCreateWithString(rexRequirement as CFString, [], &req) == errSecSuccess, let req else { return (path, false, errSecCSReqInvalid) }
    // Also checks the files on disk: a Rex update swapped under a running
    // server fails here, with its own status in the log.
    let status = SecCodeCheckValidity(code, [], req)
    return (path, status == errSecSuccess, status)
}
/// --no-prompt: never ask for permissions (a test run beside a terminal that has them).
let noPrompt = CommandLine.arguments.contains("--no-prompt")

// MARK: - session

func serve(_ conn: Conn) {
    // Who may watch and type: first the key, before any permission prompt.
    var nonce = Data(count: 32)
    _ = nonce.withUnsafeMutableBytes { SecRandomCopyBytes(kSecRandomDefault, 32, $0.baseAddress!) }
    conn.send(5, nonce)
    readTimeout(conn.fd, 10)
    let answer = conn.read()
    // rexdesk pings every 500 ms: this long without a word, the tunnel is dead
    // (half-open after the other Mac slept), and the session ends.
    readTimeout(conn.fd, 15)
    if !anyPeer {
        let refuse = { (why: String, told: String) in
            log("refused: \(why)")
            conn.sendJSON(3, ["message": told])
            conn.writeQueue.async { conn.closed = true; close(conn.fd) }
        }
        guard let key = storedKey() else {
            return refuse("no agent key in the Keychain", "rexdesk-agent has no key on that Mac: run scripts/install-agent.sh for it here")
        }
        guard pinned(key) else {
            return refuse("the Keychain key is not the pinned one",
                          "rexdesk-agent's key on that Mac is not the one it was built for: run scripts/install-agent.sh for it here")
        }
        guard let answer, answer.0 == 11,
              HMAC<SHA256>.isValidAuthenticationCode(answer.1, authenticating: authContext + nonce, using: SymmetricKey(data: key)) else {
            return refuse("wrong or missing agent key", "rexdesk-agent refused the agent key: run scripts/install-agent.sh for that Mac here")
        }
    }
    log("client authenticated")
    let capture = Capture(conn: conn)
    let input = Input()
    var fps = 60, bitrate = 20000
    if !CGPreflightScreenCaptureAccess() {
        if !noPrompt { _ = CGRequestScreenCaptureAccess() }
        conn.sendJSON(3, ["message": "rexdesk-agent has no Screen Recording permission on this Mac: allow it in System Settings > Privacy & Security > Screen & System Audio Recording, then reconnect"])
    }
    let trusted = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue(): !noPrompt] as CFDictionary)
    if !trusted {
        conn.sendJSON(3, ["message": "rexdesk-agent cannot post mouse and keyboard events: allow it in System Settings > Privacy & Security > Accessibility (the picture works without it)"])
    }
    while let (type, body) = conn.read() {
        switch type {
        case 1, 7:
            guard let obj = try? JSONSerialization.jsonObject(with: body) as? [String: Any] else { continue }
            let w = obj["width"] as? Int ?? 1920, h = obj["height"] as? Int ?? 1080
            fps = obj["fps"] as? Int ?? fps
            bitrate = obj["bitrate_kbps"] as? Int ?? bitrate
            // The same size Capture picks: the display's aspect inside w x h.
            let (sw, sh) = Capture.fit(display: CGDisplayBounds(CGMainDisplayID()), w: w, h: h)
            input.streamW = Double(sw)
            input.streamH = Double(sh)
            capture.queue.async { [fps, bitrate] in capture.start(width: w, height: h, fps: fps, bitrateKbps: bitrate) }
        case 2 where body.count == 8:
            let x = Int32(bigEndian: body.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 0, as: Int32.self) })
            let y = Int32(bigEndian: body.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 4, as: Int32.self) })
            input.move(x, y)
        case 3 where body.count == 2:
            input.button(Int(body[body.startIndex]), down: body[body.startIndex + 1] != 0)
        case 4 where body.count == 8:
            let dy = Int32(bigEndian: body.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 0, as: Int32.self) })
            let dx = Int32(bigEndian: body.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 4, as: Int32.self) })
            input.scroll(dy: dy, dx: dx)
        case 5 where body.count == 3:
            let code = UInt16(body[body.startIndex]) << 8 | UInt16(body[body.startIndex + 1])
            let state = body[body.startIndex + 2]
            input.key(code, down: state != 0, repeating: state == 2)
        case 6:
            if let s = String(data: body, encoding: .utf8) { input.text(s) }
        case 8:
            capture.queue.async { capture.keyframe() }
        case 9 where body.count == 8:
            var pong = Data(body)
            pong.append(beBytes(hostNanos()))
            conn.send(4, pong)
        case 10:
            if let s = String(data: body, encoding: .utf8) {
                // Before the Cmd+V that follows is posted.
                DispatchQueue.main.sync {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(s, forType: .string)
                }
            }
        default:
            break
        }
    }
    input.releaseAll()
    capture.queue.sync { capture.stop() }
    // After the writes still queued (the encoder's last frames, a pong), not
    // before: the fd number may go to the next client.
    conn.writeQueue.async { conn.closed = true; close(conn.fd) }
    log("client gone")
}

// MARK: - main

if let i = CommandLine.arguments.firstIndex(of: "--import-key"), i + 1 < CommandLine.arguments.count {
    exit(importKey(CommandLine.arguments[i + 1]))
}
if CommandLine.arguments.contains("--key-sha256") { exit(printKeySha()) }
let dir = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".rexdesk")
try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
chmod(dir.path, 0o700)
let path = dir.appendingPathComponent("agent.sock").path
unlink(path)
let listener = socket(AF_UNIX, SOCK_STREAM, 0)
var addr = sockaddr_un()
addr.sun_family = sa_family_t(AF_UNIX)
withUnsafeMutableBytes(of: &addr.sun_path) { raw in
    let bytes = Array(path.utf8.prefix(raw.count - 1))
    raw.copyBytes(from: bytes + [0])
}
let bound = withUnsafePointer(to: &addr) {
    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
}
guard bound == 0, listen(listener, 2) == 0 else {
    log("can't listen on \(path): \(String(cString: strerror(errno)))")
    exit(1)
}
chmod(path, 0o600)
log("listening on \(path)")
signal(SIGPIPE, SIG_IGN)
DispatchQueue.global().async {
    while true {
        let fd = accept(listener, nil, nil)
        if fd < 0 { continue }
        let (who, rex, status) = peer(fd)
        if !rex && !anyPeer {
            log("refused \(who): not signed by Rex (OSStatus \(status))")
            let conn = Conn(fd: fd)
            conn.sendJSON(3, ["message": "rexdesk-agent accepts only connections through Rex (after a Rex update on this Mac, restart its Rex server)"])
            conn.writeQueue.async { close(fd) }
            continue
        }
        log("client connected through \(who)")
        // One viewer at a time: a new one gets its own session; the old one ends
        // when its tunnel closes, or goes silent (serve's read timeout).
        DispatchQueue.global().async { serve(Conn(fd: fd)) }
    }
}
dispatchMain()
