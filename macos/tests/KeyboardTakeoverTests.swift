import ApplicationServices
import CoreGraphics
import Foundation
import IOKit.hid

@main
struct KeyboardTakeoverTests {
    @MainActor
    static func main() async throws {
        if CommandLine.arguments.count == 3, CommandLine.arguments[1] == "--hold-control" {
            let directory = URL(fileURLWithPath: CommandLine.arguments[2])
            guard let lease = MacControlLease(directory: directory) else { exit(1) }
            withExtendedLifetime(lease) {
                FileHandle.standardOutput.write(Data("ok".utf8))
                _ = FileHandle.standardInput.readDataToEndOfFile()
            }
            return
        }
        let start = SuspendingClock.now
        var policy = KeyboardTakeoverPolicy(devices: [11, 22], startedAt: 100, now: start)
        func key(_ usage: UInt32, _ value: Int, at time: Int, device: UInt64 = 11,
                 page: UInt32 = 0x07, timestamp: UInt64 = 101) -> KeyboardTakeoverPolicy.Event? {
            policy.receive(device: device, usagePage: page, usage: usage, value: value,
                           timestamp: timestamp, now: start.advanced(by: .seconds(time)))
        }
        func idle(at time: Int) -> Bool { policy.isIdle(at: start.advanced(by: .seconds(time))) }

        precondition(!idle(at: 4) && idle(at: 5), "A grant starts with a five-second quiet period")
        precondition(key(0x04, 1, at: 6) == nil, "Typing must leave capture active")
        precondition(key(0x04, 1, at: 7, device: 22) == nil)
        precondition(key(0x04, 0, at: 8) == nil)
        precondition(!idle(at: 20), "The same key is still held on the second keyboard")
        precondition(key(0x04, 0, at: 21, device: 22) == nil)
        precondition(!idle(at: 25) && idle(at: 26), "The last release starts the quiet period")

        precondition(key(0x29, 1, at: 30) == nil, "Escape alone must leave capture active")
        precondition(key(0xE0, 1, at: 31) == nil)
        precondition(key(0x29, 1, at: 32) == nil, "An already held Escape is not a new shortcut press")
        precondition(key(0x29, 0, at: 33) == nil)
        precondition(key(0xE0, 0, at: 34) == nil)
        for control: UInt32 in [0xE0, 0xE4] {
            precondition(key(control, 1, at: 40) == nil, "Ctrl alone must leave capture active")
            precondition(key(0x29, 1, at: 41, device: 22) == .stopShortcut)
            precondition(key(0x29, 0, at: 42, device: 22) == nil)
            precondition(key(control, 0, at: 43) == nil)
        }
        precondition(key(0xE0, 1, at: 50, timestamp: 99) == nil)
        precondition(key(0xE0, 1, at: 50, timestamp: 100) == nil)
        precondition(key(0xE0, 1, at: 50, device: 33) == nil)
        precondition(key(0x01, 1, at: 50, page: 0x09) == nil)
        precondition(key(0x30, 10, at: 50, page: 0x01) == nil)
        precondition(key(0, 1, at: 50) == nil, "A keyboard's empty array slot is not a key")
        precondition(idle(at: 50), "Stale input and non-keyboard reports must leave the timer alone")
        precondition(key(0x29, 1, at: 51) == nil, "Stale Ctrl presses must not trigger a shortcut")
        for error: UInt32 in 1...3 {
            precondition(key(error, 1, at: 52) == .keyboardError, "HID errors must revoke sharing")
        }

        policy = KeyboardTakeoverPolicy(
            devices: [11, 22], startedAt: 100, now: start,
            held: [.init(device: 11, usage: 0xE0), .init(device: 22, usage: 0xE4)]
        )
        precondition(!idle(at: 10), "Control held before sharing prevents idle")
        precondition(key(0xE0, 0, at: 11) == nil)
        precondition(key(0x29, 1, at: 12) == .stopShortcut,
                     "A physical Escape press with pre-held Control on another keyboard stops sharing")
        precondition(key(0x29, 0, at: 13) == nil)
        precondition(key(0xE4, 0, at: 14, device: 22) == nil)
        precondition(key(0x29, 1, at: 15) == nil, "Escape alone must leave sharing active after both releases")

        precondition(!policy.coverageChanged([22, 11]), "Initial enumeration must not revoke sharing")
        precondition(policy.coverageChanged([11]), "Losing any keyboard must revoke sharing")
        precondition(policy.coverageChanged([11, 22, 33]), "A new keyboard needs a fresh grant")
        precondition(policy.coverageChanged([11, 33]), "Replacing a keyboard must revoke sharing")
        precondition(policy.coverageChanged([]), "Losing every keyboard must revoke sharing")
        let missing = KeyboardTakeoverPolicy(devices: [], startedAt: 100, now: start)
        precondition(missing.coverageChanged([]), "An empty watcher is never ready")

        if #available(macOS 14.0, *) {
            let watcher = KeyboardTakeover()
            func registration() -> KeyboardTakeoverRegistration {
                KeyboardTakeoverRegistration(
                    manager: IOHIDManagerCreate(kCFAllocatorDefault, IOOptionBits(kIOHIDOptionsTypeNone)),
                    watcher: watcher
                )
            }
            var active: KeyboardTakeoverRegistration? = registration()
            weak var retired = active
            active?.retire()
            active = nil
            precondition(retired != nil, "Retirement must keep IOHID and its context alive until the callback returns")
            precondition(retired?.watcher == nil, "Retirement must immediately prevent queued callbacks from reaching the watcher")

            let replacement = registration()
            let deadline = Date(timeIntervalSinceNow: 1)
            while retired != nil && Date() < deadline {
                try await Task.sleep(for: .milliseconds(10))
            }
            precondition(retired == nil, "The retired manager must be released after the callback returns")
            precondition(replacement.watcher === watcher, "Old cleanup must not invalidate a restarted watcher")
            retired = replacement
            replacement.retire()
            precondition(retired?.watcher == nil, "The replacement must also revoke queued callbacks on retirement")
            try await Task.sleep(for: .milliseconds(10))
        }
        testPointerActivity(start: start)
        testKeyboardObservation(start: start)
        try testExclusiveControlLease()
        await testStalledFocusProbe()
        testMandatoryTargetNeighborhood()
        testPointerPath()
        testClickTarget()
        testScrollDirections()
        print("Input activity, keyboard observation, and HID callback checks passed.")
    }

    private static func testPointerActivity(start: SuspendingClock.Instant) {
        func at(_ seconds: Int) -> SuspendingClock.Instant { start.advanced(by: .seconds(seconds)) }
        var pointer = PointerActivityPolicy(now: start, heldButtons: [0])
        precondition(!pointer.isIdle(at: at(10)), "A button held at grant time prevents idle")
        pointer.receive(.leftMouseUp, button: 0, at: at(11))
        precondition(!pointer.isIdle(at: at(15)) && pointer.isIdle(at: at(16)))

        pointer.receive(.mouseMoved, button: 0, at: at(17))
        precondition(!pointer.isIdle(at: at(21)) && pointer.isIdle(at: at(22)))
        pointer.receive(.scrollWheel, button: 0, at: at(23))
        precondition(!pointer.isIdle(at: at(27)) && pointer.isIdle(at: at(28)))

        pointer.receive(.rightMouseDragged, button: 1, at: at(29))
        pointer.receive(.otherMouseDown, button: 2, at: at(30))
        pointer.receive(.rightMouseUp, button: 1, at: at(31))
        precondition(!pointer.isIdle(at: at(40)), "Every button must be released")
        pointer.receive(.otherMouseUp, button: 2, at: at(41))
        pointer.receive(.keyDown, button: 0, at: at(45))
        precondition(!pointer.isIdle(at: at(45)) && pointer.isIdle(at: at(46)))
    }

    private static func testKeyboardObservation(start: SuspendingClock.Instant) {
        let context = InputContext(keyboardActivity: start, pointerActivity: start, focusedProcess: 7)
        precondition(context.keyboardTarget(excluding: 7) == nil)
        precondition(context.keyboardTarget(excluding: 8) == 7)
        // Stand-ins for accessibility element identities. These calls do not message another app.
        let window = AXUIElementCreateApplication(ProcessInfo.processInfo.processIdentifier)
        let other = AXUIElementCreateSystemWide()
        let focus = KeyboardFocus(window: window, element: other)
        let observation = InputObservation(context: context, capturedAt: start, keyboardFocus: focus)
        let actionID = UUID()
        let action = TextControlAction(id: actionID, context: context, focus: focus, startedAt: start)
        let later = start.advanced(by: .seconds(1))
        precondition(observation.acceptsKeyboard(observation.id, context: context, focus: focus, now: later))
        precondition(!observation.acceptsKeyboard(UUID(), context: context, focus: focus, now: later))
        precondition(!observation.acceptsKeyboard(
            observation.id, context: context, focus: focus, now: start.advanced(by: .seconds(31))
        ))
        precondition(action.accepts(actionID, context: context, focus: focus, now: later))
        precondition(!action.accepts(UUID(), context: context, focus: focus, now: later))
        precondition(!action.accepts(actionID, context: context, focus: focus, now: start.advanced(by: .seconds(101))))

        let pointerObservation = InputObservation(context: context, capturedAt: start)
        precondition(pointerObservation.accepts(pointerObservation.id, context: context, now: later))
        precondition(!pointerObservation.acceptsKeyboard(
            pointerObservation.id, context: context, focus: focus, now: later
        ))

        for changedFocus in [
            KeyboardFocus(window: other, element: focus.element),
            KeyboardFocus(window: focus.window, element: window),
        ] {
            precondition(!observation.acceptsKeyboard(
                observation.id, context: context, focus: changedFocus, now: later
            ))
            precondition(!action.accepts(actionID, context: context, focus: changedFocus, now: later))
        }

        for changed in [
            InputContext(keyboardActivity: later, pointerActivity: start, focusedProcess: 7),
            InputContext(keyboardActivity: start, pointerActivity: later, focusedProcess: 7),
            InputContext(keyboardActivity: start, pointerActivity: start, focusedProcess: 8),
        ] {
            precondition(!observation.acceptsKeyboard(
                observation.id, context: changed, focus: focus, now: later
            ))
            precondition(!action.accepts(actionID, context: changed, focus: focus, now: later))
        }
    }

    private static func testExclusiveControlLease() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let state = root.appendingPathComponent("Application Support/org.desktopmcp")
        let cache = root.appendingPathComponent("Caches")
        try FileManager.default.createDirectory(at: cache, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        precondition(PanelState.directory.path.hasSuffix("/Library/Application Support/org.desktopmcp"))
        for terminate in [false, true] {
            let owner = Process(), signal = Pipe(), lifetime = Pipe()
            owner.executableURL = URL(fileURLWithPath: CommandLine.arguments[0])
            owner.arguments = ["--hold-control", state.path]
            owner.standardOutput = signal.fileHandleForWriting
            owner.standardInput = lifetime.fileHandleForReading
            try owner.run()
            try signal.fileHandleForWriting.close()
            try lifetime.fileHandleForReading.close()
            precondition(signal.fileHandleForReading.readData(ofLength: 2) == Data("ok".utf8))
            if !terminate { try FileManager.default.removeItem(at: cache) }
            precondition(MacControlLease(directory: state) == nil)
            if terminate { Darwin.kill(owner.processIdentifier, SIGKILL) }
            try lifetime.fileHandleForWriting.close()
            owner.waitUntilExit()
            precondition(MacControlLease(directory: state) != nil)
        }
    }

    @MainActor
    private static func testStalledFocusProbe() async {
        let probe = KeyboardFocusProbe()
        let release = DispatchSemaphore(value: 0)
        let focus = KeyboardFocus(
            window: AXUIElementCreateApplication(getpid()), element: AXUIElementCreateSystemWide()
        )
        let start = ContinuousClock.now
        let result = await probe.query(budget: .milliseconds(50)) {
            _ = release.wait(timeout: .now() + 2)
            return focus
        }
        precondition(result == nil && start.duration(to: .now) < .seconds(1))
        let second = await probe.query { preconditionFailure("Launched another stalled AX worker") }
        precondition(second == nil)
        release.signal()
        for _ in 0..<100 {
            if let recovered = await probe.query(lookup: { focus }) {
                precondition(recovered == focus)
                return
            }
            try? await Task.sleep(for: .milliseconds(10))
        }
        preconditionFailure("Timed-out AX worker prevented a fresh lookup")
    }

    private static func testMandatoryTargetNeighborhood() {
        let origin = PointerMoveStep(session_id: UUID(), frame_id: UUID(), action_id: UUID(), x: 200, y: 200,
                                     first: true, gesture: .click, verification_region: PointerRegion(x:200,y:200,width:1,height:1))
        let bounds = PointerRegion.rect(for: origin, size: CGSize(width:800,height:600))
        precondition(bounds == CGRect(x:40,y:80,width:321,height:241))
    }

    private static func testPointerPath() {
        let display = CGRect(x: -1280, y: -100, width: 1280, height: 800)
        let pixels = CGSize(width: 2560, height: 1600)
        func mappedPoint(x: UInt32, y: UInt32) -> CGPoint {
            PointerPath.point(x: x, y: y, pixels: pixels, display: display)!
        }
        let destination = mappedPoint(x: 2559, y: 1599)
        precondition(mappedPoint(x: 0, y: 0) == CGPoint(x: -1279.75, y: -99.75))
        precondition(destination == CGPoint(x: -0.25, y: 699.75))
        precondition(PointerPath.point(x: 2560, y: 0, pixels: pixels, display: display) == nil)
        precondition(PointerPath.point(x: 0, y: 1600, pixels: pixels, display: display) == nil)
        let origin = mappedPoint(x: 0, y: 0)
        let natural = PointerPath(cursor: origin, destination: destination, bounds: display, pace: .natural)
        let naturalFast = PointerPath(cursor: origin, destination: destination, bounds: display, pace: .naturalFast)
        let slow = PointerPath(cursor: origin, destination: destination, bounds: display, pace: .slow)
        let immediate = PointerPath(cursor: origin, destination: destination, bounds: display, pace: .immediate)
        precondition(natural.point(at: .zero) == origin && natural.point(at: natural.duration) == destination)
        precondition(natural.point(at: natural.duration / 2) == CGPoint(x: -640, y: 300))
        precondition(naturalFast.duration == natural.duration)
        for fraction in 0...10 {
            let elapsed = natural.duration * fraction / 10
            precondition(naturalFast.point(at: elapsed) == natural.point(at: elapsed))
        }
        precondition(slow.duration == natural.duration * 2 && immediate.point(at: .zero) == destination)
        let offDisplay = PointerPath(cursor: .zero, destination: destination, bounds: display, pace: .slow)
        precondition(offDisplay.duration == .zero && offDisplay.point(at: .zero) == destination)
    }

    private static func testClickTarget() {
        func image(changedPixel: Int?) -> CGImage {
            var rgba = [UInt8](repeating: 255, count: 4 * 4 * 4)
            if let changedPixel { rgba[changedPixel * 4] = 0 }
            let provider = CGDataProvider(data: Data(rgba) as CFData)!
            return CGImage(width: 4, height: 4, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: 16,
                           space: CGColorSpace(name: CGColorSpace.sRGB)!,
                           bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                           provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)!
        }
        let region = CGRect(x: 1, y: 0, width: 2, height: 1)
        let target = PointerTarget(region: region, image: image(changedPixel: nil), gesture: .click)
        let differentSize = target.image.cropping(to: CGRect(x: 0, y: 0, width: 2, height: 2))!
        precondition(target.compare(differentSize) == .unavailable)
        precondition(target.compare(image(changedPixel: nil)) == .matched)
        precondition(target.compare(image(changedPixel: 13)) == .matched, "Changes in the bottom row must stay outside the top row crop")
        precondition(target.compare(image(changedPixel: 1)) == .changed, "A change inside the crop must block the click")
    }

    private static func testScrollDirections() {
        let down = ScrollAxis.vertical.deltas(steps: 3)
        let up = ScrollAxis.vertical.deltas(steps: -3)
        let right = ScrollAxis.horizontal.deltas(steps: 5)
        let left = ScrollAxis.horizontal.deltas(steps: -5)
        precondition(down.vertical == -3 && down.horizontal == 0)
        precondition(up.vertical == 3 && up.horizontal == 0)
        precondition(right.vertical == 0 && right.horizontal == -5)
        precondition(left.vertical == 0 && left.horizontal == 5)
    }
}
