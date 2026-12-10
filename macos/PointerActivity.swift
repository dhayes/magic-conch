import CoreGraphics
import Foundation

let inputHandoffDelay: Duration = .seconds(5)

struct PointerActivityPolicy {
    static let eventTypes: [CGEventType] = [
        .mouseMoved, .scrollWheel,
        .leftMouseDown, .leftMouseUp, .leftMouseDragged,
        .rightMouseDown, .rightMouseUp, .rightMouseDragged,
        .otherMouseDown, .otherMouseUp, .otherMouseDragged,
    ]

    private var heldButtons: Set<Int64>
    private(set) var lastActivity: SuspendingClock.Instant

    init(now: SuspendingClock.Instant, heldButtons: Set<Int64> = []) {
        self.heldButtons = heldButtons
        lastActivity = now
    }

    mutating func receive(_ type: CGEventType, button: Int64, at now: SuspendingClock.Instant) {
        switch type {
        case .leftMouseDown, .rightMouseDown, .otherMouseDown,
             .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
            heldButtons.insert(button)
        case .leftMouseUp, .rightMouseUp, .otherMouseUp:
            heldButtons.remove(button)
        case .mouseMoved, .scrollWheel:
            break
        default:
            return
        }
        lastActivity = now
    }

    func isIdle(at now: SuspendingClock.Instant) -> Bool {
        heldButtons.isEmpty && lastActivity.duration(to: now) >= inputHandoffDelay
    }
}

@MainActor
final class PointerActivity {
    private var tap: CFMachPort?
    private var source: CFRunLoopSource?
    private var policy: PointerActivityPolicy?

    var isIdle: Bool? {
        guard let tap, CGEvent.tapIsEnabled(tap: tap) else { return nil }
        return policy?.isIdle(at: SuspendingClock.now)
    }

    var lastActivity: SuspendingClock.Instant? { policy?.lastActivity }

    func start() {
        stop()
        let mask = PointerActivityPolicy.eventTypes.reduce(CGEventMask(0)) { mask, type in
            mask | (1 << type.rawValue)
        }
        let context = Unmanaged.passUnretained(self).toOpaque()
        // Listen to this login session without filtering or modifying any event.
        guard let tap = CGEvent.tapCreate(
            tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly,
            eventsOfInterest: mask, callback: { _, type, event, context in
                if let context {
                    MainActor.assumeIsolated {
                        let watcher = Unmanaged<PointerActivity>.fromOpaque(context).takeUnretainedValue()
                        watcher.receive(type, event: event)
                    }
                }
                return Unmanaged.passUnretained(event)
            }, userInfo: context
        ), let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0) else { return }

        let heldButtons = (0...31).compactMap { number -> Int64? in
            guard let button = CGMouseButton(rawValue: UInt32(number)),
                  CGEventSource.buttonState(.combinedSessionState, button: button) else { return nil }
            return Int64(number)
        }
        policy = PointerActivityPolicy(now: SuspendingClock.now, heldButtons: Set(heldButtons))
        self.tap = tap
        self.source = source
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
    }

    func stop() {
        policy = nil
        if let source {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes)
        }
        if let tap {
            CFMachPortInvalidate(tap)
        }
        source = nil
        tap = nil
    }

    private func receive(_ type: CGEventType, event: CGEvent) {
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            policy = nil
            return
        }
        if PointerControlAction.isLocalPanelEvent(event) { return }
        policy?.receive(type, button: event.getIntegerValueField(.mouseEventButtonNumber), at: SuspendingClock.now)
    }
}
