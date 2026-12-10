import ApplicationServices
import Carbon.HIToolbox
import CoreGraphics
import Darwin
import Foundation

struct InputContext: Equatable {
    let keyboardActivity: SuspendingClock.Instant
    let pointerActivity: SuspendingClock.Instant
    let focusedProcess: pid_t

    func keyboardTarget(excluding panelProcess: pid_t) -> pid_t? {
        focusedProcess == panelProcess ? nil : focusedProcess
    }
}

// The AX references are immutable here and only used for identity comparison after capture.
struct KeyboardFocus: Equatable, @unchecked Sendable {
    let window: AXUIElement
    let element: AXUIElement

    static func current(for process: pid_t, within display: CGRect) -> Self? {
        let app = AXUIElementCreateApplication(process)
        guard AXUIElementSetMessagingTimeout(app, 0.25) == .success else { return nil }
        let attributes = [kAXFocusedWindowAttribute, kAXFocusedUIElementAttribute] as CFArray
        var result: CFArray?
        guard AXUIElementCopyMultipleAttributeValues(app, attributes, [], &result) == .success,
              let values = result as? [CFTypeRef], values.count == 2,
              CFGetTypeID(values[0]) == AXUIElementGetTypeID(),
              CFGetTypeID(values[1]) == AXUIElementGetTypeID() else { return nil }
        let window = values[0] as! AXUIElement
        let element = values[1] as! AXUIElement
        guard !CFEqual(window, app), !CFEqual(element, app), !CFEqual(window, element) else { return nil }
        guard [window, element].allSatisfy({ item in
            guard let frame = bounds(of: item) else { return false }
            return !frame.isEmpty && display.contains(frame)
        }) else { return nil }
        return Self(window: window, element: element)
    }

    static func bounds(of item: AXUIElement) -> CGRect? {
        let attributes = [kAXPositionAttribute, kAXSizeAttribute] as CFArray
        var result: CFArray?
        guard AXUIElementSetMessagingTimeout(item, 0.25) == .success,
              AXUIElementCopyMultipleAttributeValues(item, attributes, [], &result) == .success,
              let values = result as? [CFTypeRef], values.count == 2,
              CFGetTypeID(values[0]) == AXValueGetTypeID(),
              CFGetTypeID(values[1]) == AXValueGetTypeID() else { return nil }
        let position = values[0], size = values[1]
        var origin = CGPoint.zero, extent = CGSize.zero
        guard AXValueGetValue(position as! AXValue, .cgPoint, &origin),
              AXValueGetValue(size as! AXValue, .cgSize, &extent) else { return nil }
        return CGRect(origin: origin, size: extent)
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        CFEqual(lhs.window, rhs.window) && CFEqual(lhs.element, rhs.element)
    }
}

// AX messaging timeouts are per element. A stalled provider may outlive the
// complete query budget. Drop its result and admit no more workers until it exits.
@MainActor
final class BoundedAXProbe<Value: Sendable> {
    private var busy = false
    private var reply: CheckedContinuation<Value?, Never>?

    func query(
        budget: Duration = .milliseconds(250), lookup: @escaping @Sendable () -> Value?
    ) async -> Value? {
        guard !busy else { return nil }
        busy = true
        let deadline = ContinuousClock.now.advanced(by: budget)
        return await withCheckedContinuation { continuation in
            reply = continuation
            let timer = Task {
                try? await Task.sleep(until: deadline, clock: .continuous)
                guard !Task.isCancelled else { return }
                finish(nil)
            }
            Task {
                let focus = await Task.detached(priority: .userInitiated, operation: lookup).value
                timer.cancel()
                busy = false
                finish(ContinuousClock.now <= deadline ? focus : nil)
            }
        }
    }

    private func finish(_ focus: Value?) {
        let pending = reply
        reply = nil
        pending?.resume(returning: focus)
    }
}

typealias KeyboardFocusProbe = BoundedAXProbe<KeyboardFocus>

final class MacControlLease {
    private let lock: FileHandle

    init?(directory: URL = PanelState.directory) {
        guard let lock = try? PanelState.tryLock("input-control.lock", in: directory) else { return nil }
        self.lock = lock
    }
}

struct InputObservation {
    let id = UUID()
    let context: InputContext
    let capturedAt: SuspendingClock.Instant
    var image: CGImage? = nil
    var keyboardFocus: KeyboardFocus? = nil

    func accepts(_ frameID: UUID, context: InputContext, now: SuspendingClock.Instant) -> Bool {
        frameID == id && self.context == context && capturedAt.duration(to: now) <= .seconds(30)
    }

    func acceptsKeyboard(
        _ frameID: UUID, context: InputContext, focus: KeyboardFocus, now: SuspendingClock.Instant
    ) -> Bool {
        accepts(frameID, context: context, now: now) && keyboardFocus == focus
    }
}

enum MacInputPace: String, CaseIterable {
    case immediate = "Immediate"
    case natural = "Natural"
    case naturalFast = "Natural (Fast)"
    case slow = "Slow"

    var wireValue: String {
        self == .naturalFast ? "natural_fast" : rawValue.lowercased()
    }
}

struct TextControlStep: Decodable {
    let session_id: UUID
    let frame_id: UUID
    let action_id: UUID
    let first: Bool
    let last: Bool
    let character: String
}

struct TextControlAction {
    let id: UUID
    let context: InputContext
    let focus: KeyboardFocus
    let startedAt: SuspendingClock.Instant

    func accepts(_ id: UUID, context: InputContext, focus: KeyboardFocus, now: SuspendingClock.Instant) -> Bool {
        self.id == id && self.context == context && self.focus == focus
            && startedAt.duration(to: now) <= .seconds(100)
    }
}

func postKeyboardStroke(code: CGKeyCode, text: String? = nil, to process: pid_t) -> Bool {
    guard let source = CGEventSource(stateID: .privateState),
          let down = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true),
          let up = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false) else { return false }
    source.localEventsSuppressionInterval = 0
    if let text {
        let units = Array(text.utf16)
        down.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
        up.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
    }
    down.flags = []
    up.flags = []
    down.postToPid(process)
    up.postToPid(process)
    return true
}

struct KeyboardControlRequest: Decodable {
    enum Key: String, Decodable {
        case enter, escape, tab, backspace, delete, left, right, up, down, home, end, space, f2
        case pageUp = "page_up"
        case pageDown = "page_down"

        var code: CGKeyCode {
            switch self {
            case .enter: CGKeyCode(kVK_Return)
            case .escape: CGKeyCode(kVK_Escape)
            case .tab: CGKeyCode(kVK_Tab)
            case .backspace: CGKeyCode(kVK_Delete)
            case .delete: CGKeyCode(kVK_ForwardDelete)
            case .left: CGKeyCode(kVK_LeftArrow)
            case .right: CGKeyCode(kVK_RightArrow)
            case .up: CGKeyCode(kVK_UpArrow)
            case .down: CGKeyCode(kVK_DownArrow)
            case .home: CGKeyCode(kVK_Home)
            case .end: CGKeyCode(kVK_End)
            case .pageUp: CGKeyCode(kVK_PageUp)
            case .pageDown: CGKeyCode(kVK_PageDown)
            case .space: CGKeyCode(kVK_Space)
            case .f2: CGKeyCode(kVK_F2)
            }
        }

        func post(to process: pid_t) -> Bool {
            postKeyboardStroke(code: code, to: process)
        }
    }

    let session_id: UUID
    let frame_id: UUID
    let key: Key
}
