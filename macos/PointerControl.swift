import CoreGraphics
import Foundation

struct PointerMoveStep: Decodable {
    let session_id: UUID
    let frame_id: UUID
    let action_id: UUID
    let x: UInt32
    let y: UInt32
    let first: Bool
    let gesture: PointerGesture?
    let verification_region: PointerRegion?
}

struct PointerCommit: Decodable {
    let session_id: UUID
    let action_id: UUID
    let return_hover_frame: Bool?
}

struct PointerRegion: Decodable {
    let x: UInt32
    let y: UInt32
    let width: UInt32
    let height: UInt32

    static func rect(for step: PointerMoveStep, size: CGSize) -> CGRect? {
        let point = CGPoint(x: CGFloat(step.x), y: CGFloat(step.y))
        let extent = CGRect(origin: .zero, size: size)
        guard extent.contains(point) else { return nil }
        guard let region = step.verification_region else {
            return CGRect(x: point.x - 160, y: point.y - 120, width: 321, height: 241).intersection(extent)
        }
        let rect = CGRect(x: CGFloat(region.x), y: CGFloat(region.y),
                          width: CGFloat(region.width), height: CGFloat(region.height))
        guard !rect.isEmpty, extent.contains(rect), rect.contains(point) else { return nil }
        let baseline = CGRect(x: point.x - 160, y: point.y - 120, width: 321, height: 241).intersection(extent)
        return baseline.union(rect)
    }
}

enum ScrollAxis: String, Decodable {
    case vertical, horizontal

    // Quartz wheel deltas run opposite to the MCP convention.
    func deltas(steps: Int32) -> (vertical: Int32, horizontal: Int32) {
        switch self {
        case .vertical: (-steps, 0)
        case .horizontal: (0, -steps)
        }
    }
}

enum PointerGesture: Decodable {
    case click
    case scroll(ScrollAxis, Int32)

    private enum Kind: String, Decodable { case click, scroll }
    private enum Keys: String, CodingKey { case kind, axis, steps }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: Keys.self)
        switch try values.decode(Kind.self, forKey: .kind) {
        case .click:
            self = .click
        case .scroll:
            let steps = try values.decode(Int32.self, forKey: .steps)
            guard (-24...24).contains(steps), steps != 0 else {
                throw DecodingError.dataCorruptedError(forKey: .steps, in: values, debugDescription: "Invalid scroll steps")
            }
            self = .scroll(try values.decode(ScrollAxis.self, forKey: .axis), steps)
        }
    }
}

struct PointerTarget {
    let region: CGRect
    let image: CGImage
    let gesture: PointerGesture

    enum Comparison: Equatable, Sendable { case matched, changed, unavailable }

    func compare(_ latest: CGImage) -> Comparison {
        guard latest.width == image.width, latest.height == image.height,
              let before = Self.pixels(image, region: region),
              let after = Self.pixels(latest, region: region) else { return .unavailable }
        return before == after ? .matched : .changed
    }

    private static func pixels(_ image: CGImage, region: CGRect) -> Data? {
        guard let crop = image.cropping(to: region),
              let space = CGColorSpace(name: CGColorSpace.sRGB),
              let bitmap = CGContext(data: nil, width: crop.width, height: crop.height,
                                     bitsPerComponent: 8, bytesPerRow: crop.width * 4,
                                     space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue),
              let data = bitmap.data else { return nil }
        bitmap.draw(crop, in: CGRect(x: 0, y: 0, width: crop.width, height: crop.height))
        return Data(bytes: data, count: bitmap.bytesPerRow * bitmap.height)
    }
}

struct PointerPath {
    let destination: CGPoint
    let origin: CGPoint
    let duration: Duration

    init(cursor: CGPoint, destination: CGPoint, bounds: CGRect, pace: MacInputPace) {
        self.destination = destination
        origin = bounds.contains(cursor) ? cursor : destination
        let distance = hypot(destination.x - origin.x, destination.y - origin.y)
        let travel = min(800, max(100, 85 + 11 * sqrt(distance)))
        let factor: Int64 = switch pace {
        case .immediate: 0
        case .natural, .naturalFast: 1
        case .slow: 2
        }
        duration = distance == 0 ? .zero : .milliseconds(Int64(travel.rounded()) * factor)
    }

    static func point(x: UInt32, y: UInt32, pixels: CGSize, display: CGRect) -> CGPoint? {
        guard !display.isEmpty, CGFloat(x) < pixels.width, CGFloat(y) < pixels.height else { return nil }
        return CGPoint(
            x: display.minX + (CGFloat(x) + 0.5) * display.width / pixels.width,
            y: display.minY + (CGFloat(y) + 0.5) * display.height / pixels.height
        )
    }

    func point(at elapsed: Duration) -> CGPoint {
        if elapsed >= duration { return destination }
        let t = Double(elapsed / duration)
        let eased = t * t * t * (10 + t * (-15 + 6 * t))
        return CGPoint(
            x: origin.x + (destination.x - origin.x) * eased,
            y: origin.y + (destination.y - origin.y) * eased
        )
    }
}

struct PointerControlAction {
    let id: UUID
    let context: InputContext
    let startedAt: SuspendingClock.Instant
    let path: PointerPath
    let target: PointerTarget?
    var verifiedAt: SuspendingClock.Instant? = nil
    var remainingScroll: Int32? = nil

    private static let marker = Int64.random(in: 1...Int64.max)

    static func isLocalPanelEvent(_ event: CGEvent) -> Bool {
        event.getIntegerValueField(.eventSourceUnixProcessID) == Int64(ProcessInfo.processInfo.processIdentifier)
            && event.getIntegerValueField(.eventSourceUserData) == marker
    }

    private static func source() -> CGEventSource? {
        guard let source = CGEventSource(stateID: .privateState) else { return nil }
        source.userData = marker
        source.localEventsSuppressionInterval = 0
        return source
    }

    static func move(to point: CGPoint) -> Bool {
        guard let source = source() else { return false }
        guard let event = CGEvent(mouseEventSource: source, mouseType: .mouseMoved,
                                  mouseCursorPosition: point, mouseButton: .left) else { return false }
        event.post(tap: .cgSessionEventTap)
        return true
    }

    static func click(at point: CGPoint) -> Bool {
        guard let source = source(),
              let down = CGEvent(mouseEventSource: source, mouseType: .leftMouseDown,
                                 mouseCursorPosition: point, mouseButton: .left),
              let up = CGEvent(mouseEventSource: source, mouseType: .leftMouseUp,
                               mouseCursorPosition: point, mouseButton: .left) else { return false }
        down.setIntegerValueField(.mouseEventClickState, value: 1)
        up.setIntegerValueField(.mouseEventClickState, value: 1)
        down.post(tap: .cgSessionEventTap)
        up.post(tap: .cgSessionEventTap)
        return true
    }

    static func scroll(at point: CGPoint, axis: ScrollAxis, steps: Int32) -> Bool {
        let deltas = axis.deltas(steps: steps)
        guard let source = source(),
              let event = CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 2,
                                  wheel1: deltas.vertical, wheel2: deltas.horizontal, wheel3: 0) else { return false }
        event.location = point
        event.post(tap: .cgSessionEventTap)
        return true
    }
}
